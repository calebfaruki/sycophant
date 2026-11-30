use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use proto_common::ToolResultFrame;
use shared::keepalive::{Activity, ShutdownWatcher};
use shared::scrub::ScrubSet;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::{Stream, StreamExt};
use tokio_util::sync::CancellationToken;
use tonic::{Request, Response, Status, Streaming};

use toolset_proto::run_tool_command::Command;
use toolset_proto::tool_job_server::ToolJob;
use toolset_proto::RunToolCommand;

use crate::{execute, parts, stdlib};
use tracing::info;

const RESULT_CHANNEL_CAPACITY: usize = 64;

pub struct ToolJobService {
    tool_name: String,
    scrub: Arc<ScrubSet>,
    image_root: Arc<PathBuf>,
    activity: Arc<Activity>,
}

impl ToolJobService {
    pub fn new(tool_name: impl Into<String>, image_root: impl Into<PathBuf>) -> Self {
        Self {
            tool_name: tool_name.into(),
            scrub: Arc::new(ScrubSet::from_env_var("TOOLSET_SCRUB_SECRETS")),
            image_root: Arc::new(image_root.into()),
            activity: Arc::new(Activity::new()),
        }
    }

    pub fn shutdown_watcher(&self) -> ShutdownWatcher {
        ShutdownWatcher::new(self.activity.clone())
    }
}

type FrameStream = Pin<Box<dyn Stream<Item = Result<ToolResultFrame, Status>> + Send>>;

#[tonic::async_trait]
impl ToolJob for ToolJobService {
    type RunStream = FrameStream;

    async fn run(
        &self,
        request: Request<Streaming<RunToolCommand>>,
    ) -> Result<Response<Self::RunStream>, Status> {
        let mut inbound = request.into_inner();

        let first = inbound
            .next()
            .await
            .ok_or_else(|| {
                Status::invalid_argument("the harness must send an assignment before any command")
            })?
            .map_err(|e| Status::internal(format!("assignment stream error: {e}")))?;
        let assignment = match first.command {
            Some(Command::Assignment(a)) => a,
            _ => {
                return Err(Status::invalid_argument(
                    "the first RunToolCommand must be the tool-call assignment",
                ))
            }
        };

        info!(call_id = %assignment.call_id, "tool call received");

        let cancel = CancellationToken::new();
        let watch = cancel.clone();
        tokio::spawn(async move {
            while let Some(Ok(_)) = inbound.next().await {}
            watch.cancel();
        });

        self.activity.in_flight.fetch_add(1, Ordering::SeqCst);
        self.activity.touch().await;

        let (tx, rx) = tokio::sync::mpsc::channel::<ToolResultFrame>(RESULT_CHANNEL_CAPACITY);
        let tool_name = self.tool_name.clone();
        let scrub = self.scrub.clone();
        let image_root = self.image_root.clone();
        let activity = self.activity.clone();
        tokio::spawn(async move {
            let working_dir = if assignment.working_dir.is_empty() {
                "/workspace"
            } else {
                assignment.working_dir.as_str()
            };

            info!(call_id = %assignment.call_id, "tool assignment processed");

            if stdlib::BUILTIN_NAMES.contains(&tool_name.as_str()) {
                let result = stdlib::dispatch_builtin(
                    &tool_name,
                    &assignment.args,
                    working_dir,
                    stdlib::DEFAULT_MAX_OUTPUT_CHARS,
                    &cancel,
                )
                .await;
                for frame in parts::frames_for(
                    &result.stdout,
                    &result.stderr,
                    result.exit_code,
                    &scrub,
                    &image_root,
                ) {
                    if tx.send(frame).await.is_err() {
                        break;
                    }
                }
            } else {
                let cmd =
                    execute::compose_dispatch_command(&tool_name, &assignment.args, working_dir);
                execute::stream_frames(cmd, &cancel, None, &scrub, &image_root, tx).await;
            }

            activity.completed.fetch_add(1, Ordering::SeqCst);
            activity.in_flight.fetch_sub(1, Ordering::SeqCst);
            activity.touch().await;

            info!(call_id = %assignment.call_id, "tool result sent");
        });

        let stream = ReceiverStream::new(rx).map(Ok::<ToolResultFrame, Status>);
        Ok(Response::new(Box::pin(stream)))
    }
}
