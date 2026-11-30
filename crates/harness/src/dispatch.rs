use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use proto_common::tool_result_frame::Frame;
use proto_common::{ToolComplete, ToolOutcome, ToolResultFrame};
use shared::auth::AGENT_PREFIX;
use shared::scheduling::SchedulingConfig;
use shared::toolset::{ToolsetConfig, ToolsetSecret, WORKSPACE_MOUNT_PATH};
use tokio::sync::{mpsc, Mutex, RwLock};
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};
use uuid::Uuid;

use toolset_proto::run_tool_command::Command;
use toolset_proto::tool_job_client::ToolJobClient;
use toolset_proto::{RunToolCommand, ToolCallAssignment};

use std::pin::Pin;

use model_provider::{
    assemble_turn_complete, error_turn_event, stream_event_to_turn_event, Format, LlmProvider,
    ProviderConfig, StreamEvent,
};
use toolset_proto::inference_job_client::InferenceJobClient;
use toolset_proto::run_inference_command::Command as InferenceCommandArm;
#[cfg(test)]
use toolset_proto::turn_event;
use toolset_proto::{RunInferenceCommand, TurnAssignment, TurnEvent, TurnRequest};

use crate::clients::{InferenceRpc, TurnSource};
use crate::config::Mode;
use crate::model_config::{ModelConfig, ModelTable, LOCAL_INFERENCE_PORT};
use crate::{job, TOOL_JOB_PORT};

const RESULT_CHANNEL_CAPACITY: usize = 64;

const READY_TIMEOUT: Duration = Duration::from_secs(30);

const TOOL_KEEPALIVE_IDLE_SECONDS: u64 = 600;

const KEEPALIVE_ATTACH_MARGIN: Duration = Duration::from_secs(60);

fn attachable(active: &ActiveJob, now: Instant) -> bool {
    if active.job_id.is_empty() || active.keepalive_seconds == 0 {
        return false;
    }
    let window = Duration::from_secs(active.keepalive_seconds);
    now.saturating_duration_since(active.last_activity) + KEEPALIVE_ATTACH_MARGIN < window
}

struct ToolResultGuard {
    tx: mpsc::Sender<ToolResultFrame>,
    cancel: CancellationToken,
    complete: bool,
}

impl ToolResultGuard {
    fn new(tx: mpsc::Sender<ToolResultFrame>, cancel: CancellationToken) -> Self {
        Self {
            tx,
            cancel,
            complete: false,
        }
    }

    fn sender(&self) -> &mpsc::Sender<ToolResultFrame> {
        &self.tx
    }

    fn mark_complete(&mut self) {
        self.complete = true;
    }
}

impl Drop for ToolResultGuard {
    fn drop(&mut self) {
        if !self.complete {
            let outcome = if self.cancel.is_cancelled() {
                ToolOutcome::Canceled
            } else {
                ToolOutcome::Failed
            };
            let _ = self.tx.try_send(ToolResultFrame {
                frame: Some(Frame::Complete(ToolComplete {
                    outcome: outcome as i32,
                    exit_code: -1,
                })),
            });
        }
    }
}

pub(crate) struct PendingCall {
    pub(crate) call_id: String,
    tool_name: String,
    pub(crate) args: HashMap<String, String>,
    working_dir: String,
    target_job_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordEviction {
    Removed,
    NoRecord,
    SupersededByAnotherJob,
}

#[derive(Clone)]
pub(crate) struct ActiveJob {
    pub(crate) job_name: String,
    pub(crate) job_id: String,
    pub(crate) tool_name: String,
    pub(crate) keepalive_seconds: u64,
    pub(crate) last_activity: Instant,
}

struct SpawnConfig {
    kube_client: Option<kube::Client>,
    namespace: String,
    service_name: String,
    agent: String,
    workspace_pvc: String,
    scheduling: SchedulingConfig,
    toolset_config: Arc<RwLock<ToolsetConfig>>,
}

pub(crate) struct DispatchState {
    pending_calls: RwLock<HashMap<String, Vec<PendingCall>>>,
    result_txs: RwLock<HashMap<String, ToolResultGuard>>,
    call_ids: RwLock<HashMap<String, String>>,
    call_cancel_tokens: RwLock<HashMap<String, CancellationToken>>,
    active_jobs: RwLock<HashMap<String, ActiveJob>>,
    tool_dispatch_locks: RwLock<HashMap<String, Arc<Mutex<()>>>>,
    spawn: SpawnConfig,
    #[cfg(test)]
    pub(crate) begun: std::sync::Mutex<Vec<(String, String, Vec<String>)>>,
}

impl DispatchState {
    pub(crate) fn new(
        kube_client: Option<kube::Client>,
        namespace: String,
        service_name: String,
        agent: String,
        mode: &Mode,
        scheduling: SchedulingConfig,
        toolset_config: Arc<RwLock<ToolsetConfig>>,
    ) -> Arc<Self> {
        let workspace_pvc = format!("{AGENT_PREFIX}{}-workspace", mode.workspace_agent(&agent));
        Arc::new(Self {
            pending_calls: RwLock::new(HashMap::new()),
            result_txs: RwLock::new(HashMap::new()),
            call_ids: RwLock::new(HashMap::new()),
            call_cancel_tokens: RwLock::new(HashMap::new()),
            active_jobs: RwLock::new(HashMap::new()),
            tool_dispatch_locks: RwLock::new(HashMap::new()),
            spawn: SpawnConfig {
                kube_client,
                namespace,
                service_name,
                agent,
                workspace_pvc,
                scheduling,
                toolset_config,
            },
            #[cfg(test)]
            begun: std::sync::Mutex::new(Vec::new()),
        })
    }

    async fn enqueue_call(&self, call: PendingCall) {
        self.pending_calls
            .write()
            .await
            .entry(call.tool_name.clone())
            .or_default()
            .push(call);
    }

    pub(crate) async fn dequeue_call(&self, tool_name: &str, job_id: &str) -> Option<PendingCall> {
        if job_id.is_empty() {
            return None;
        }
        let mut pending = self.pending_calls.write().await;
        let calls = pending.get_mut(tool_name)?;
        let index = calls.iter().position(|c| c.target_job_id == job_id)?;
        Some(calls.remove(index))
    }

    async fn remove_pending_call(&self, tool_name: &str, call_id: &str) -> bool {
        let mut pending = self.pending_calls.write().await;
        let Some(calls) = pending.get_mut(tool_name) else {
            return false;
        };
        let before = calls.len();
        calls.retain(|c| c.call_id != call_id);
        calls.len() != before
    }

    async fn set_result_tx(
        &self,
        call_id: String,
        tool_name: String,
        tx: mpsc::Sender<ToolResultFrame>,
        cancel: CancellationToken,
    ) {
        self.result_txs
            .write()
            .await
            .insert(call_id.clone(), ToolResultGuard::new(tx, cancel));
        self.call_ids.write().await.insert(call_id, tool_name);
    }

    async fn take_result_tx(&self, call_id: &str) -> Option<ToolResultGuard> {
        self.result_txs.write().await.remove(call_id)
    }

    async fn retire_calls_for_tool_job(&self, tool_name: &str) {
        let evicted: Vec<PendingCall> = self
            .pending_calls
            .write()
            .await
            .remove(tool_name)
            .unwrap_or_default();
        drop(self.take_result_txs_for_tool_job(tool_name).await);
        for call in &evicted {
            self.fire_call_cancel(&call.call_id).await;
        }
    }

    async fn take_result_txs_for_tool_job(&self, tool_name: &str) -> Vec<ToolResultGuard> {
        let call_ids: Vec<String> = {
            let shadow = self.call_ids.read().await;
            shadow
                .iter()
                .filter(|(_, tool)| tool.as_str() == tool_name)
                .map(|(c, _)| c.clone())
                .collect()
        };
        let mut guards = Vec::with_capacity(call_ids.len());
        {
            let mut txs = self.result_txs.write().await;
            for call_id in &call_ids {
                if let Some(g) = txs.remove(call_id) {
                    guards.push(g);
                }
            }
        }
        {
            let mut shadow = self.call_ids.write().await;
            for call_id in &call_ids {
                shadow.remove(call_id);
            }
        }
        guards
    }

    async fn register_call_cancel(&self, call_id: String, token: CancellationToken) {
        self.call_cancel_tokens.write().await.insert(call_id, token);
    }

    pub(crate) async fn fire_call_cancel(&self, call_id: &str) -> bool {
        match self.call_cancel_tokens.write().await.remove(call_id) {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    async fn finish_call(&self, call_id: &str) {
        self.call_cancel_tokens.write().await.remove(call_id);
        self.call_ids.write().await.remove(call_id);
    }

    async fn get_active_job(&self, tool_name: &str) -> Option<ActiveJob> {
        self.active_jobs.read().await.get(tool_name).cloned()
    }

    pub(crate) async fn set_active_job(&self, job: ActiveJob) {
        self.active_jobs
            .write()
            .await
            .insert(job.tool_name.clone(), job);
    }

    async fn remove_active_job_named(&self, tool_name: &str, job_name: &str) -> RecordEviction {
        let mut jobs = self.active_jobs.write().await;
        let named = match jobs.get(tool_name) {
            Some(job) => job.job_name == job_name,
            None => return RecordEviction::NoRecord,
        };
        if !named {
            return RecordEviction::SupersededByAnotherJob;
        }
        jobs.remove(tool_name);
        RecordEviction::Removed
    }

    async fn bump_last_activity(&self, tool_name: &str, job_name: &str) {
        let mut jobs = self.active_jobs.write().await;
        if let Some(job) = jobs.get_mut(tool_name) {
            if job.job_name == job_name {
                job.last_activity = Instant::now();
            }
        }
    }

    #[cfg(test)]
    pub(crate) async fn pending_call_count(&self) -> usize {
        self.pending_calls.read().await.values().map(Vec::len).sum()
    }

    async fn tool_dispatch_lock(&self, tool_name: &str) -> Arc<Mutex<()>> {
        if let Some(m) = self.tool_dispatch_locks.read().await.get(tool_name) {
            return m.clone();
        }
        self.tool_dispatch_locks
            .write()
            .await
            .entry(tool_name.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }

    pub(crate) async fn begin_call(
        self: &Arc<Self>,
        tool_name: &str,
        toolset_name: &str,
        args: HashMap<String, String>,
        secrets: &[ToolsetSecret],
    ) -> Result<(String, mpsc::Receiver<ToolResultFrame>), String> {
        #[cfg(test)]
        {
            let mut names: Vec<String> = secrets.iter().map(|s| s.secret.clone()).collect();
            names.sort();
            self.begun.lock().unwrap().push((
                tool_name.to_string(),
                toolset_name.to_string(),
                names,
            ));
        }
        let entry = {
            let toolsets = self.spawn.toolset_config.read().await;
            toolsets
                .get(toolset_name)
                .ok_or_else(|| format!("toolset {toolset_name} not found"))?
                .clone()
        };

        let call_id = Uuid::new_v4().to_string();
        let working_dir = WORKSPACE_MOUNT_PATH.to_string();

        let mut needs_dial = false;
        let mut target_job_id = String::new();
        let mut target_job_name = String::new();

        {
            let dispatch_lock = self.tool_dispatch_lock(tool_name).await;
            let _guard = dispatch_lock.lock().await;

            if let Some(client) = self.spawn.kube_client.as_ref() {
                needs_dial = true;
                let should_spawn = match self.get_active_job(tool_name).await {
                    None => true,
                    Some(active) if !attachable(&active, Instant::now()) => true,
                    Some(active) => {
                        target_job_id = active.job_id.clone();
                        target_job_name = active.job_name.clone();
                        false
                    }
                };

                if should_spawn {
                    let job_spec = job::build_tool_job(
                        tool_name,
                        toolset_name,
                        &entry,
                        &call_id,
                        &self.spawn.namespace,
                        &self.spawn.service_name,
                        &self.spawn.agent,
                        &self.spawn.workspace_pvc,
                        &self.spawn.scheduling,
                        secrets,
                    );
                    let job_name = job_spec
                        .metadata
                        .name
                        .clone()
                        .expect("build_tool_job always sets metadata.name");
                    match tokio::time::timeout(
                        Duration::from_secs(10),
                        job::create_job(client, &self.spawn.namespace, &job_spec),
                    )
                    .await
                    {
                        Ok(Ok(_)) => {
                            info!(call_id = %call_id, tool = %tool_name, "tool Job created")
                        }
                        Ok(Err(e)) => return Err(format!("failed to create tool Job: {e}")),
                        Err(_) => return Err("k8s API timed out creating tool Job".to_string()),
                    }
                    target_job_name = job_name.clone();
                    self.set_active_job(ActiveJob {
                        job_name,
                        job_id: call_id.clone(),
                        tool_name: tool_name.to_string(),
                        keepalive_seconds: if entry.keepalive {
                            TOOL_KEEPALIVE_IDLE_SECONDS
                        } else {
                            0
                        },
                        last_activity: Instant::now(),
                    })
                    .await;
                    target_job_id = call_id.clone();
                }
            } else {
                target_job_id = self
                    .get_active_job(tool_name)
                    .await
                    .map(|active| active.job_id)
                    .unwrap_or_default();
            }
        }

        let (result_tx, result_rx) = mpsc::channel::<ToolResultFrame>(RESULT_CHANNEL_CAPACITY);
        let cancel = CancellationToken::new();
        self.set_result_tx(
            call_id.clone(),
            tool_name.to_string(),
            result_tx,
            cancel.clone(),
        )
        .await;
        self.register_call_cancel(call_id.clone(), cancel).await;
        self.enqueue_call(PendingCall {
            call_id: call_id.clone(),
            tool_name: tool_name.to_string(),
            args,
            working_dir,
            target_job_id: target_job_id.clone(),
        })
        .await;

        info!(call_id = %call_id, tool = %tool_name, "call enqueued");

        let retired = target_job_id.is_empty()
            || self
                .get_active_job(tool_name)
                .await
                .is_none_or(|active| active.job_id != target_job_id);
        if retired && self.remove_pending_call(tool_name, &call_id).await {
            self.finish_call(&call_id).await;
            drop(self.take_result_tx(&call_id).await);
            return Err(format!(
                "the tool job for {tool_name} was retired before the call reached it"
            ));
        }

        if needs_dial {
            self.spawn_dial_driver(tool_name.to_string(), target_job_id, target_job_name);
        }

        Ok((call_id, result_rx))
    }

    fn spawn_dial_driver(
        self: &Arc<Self>,
        tool_name: String,
        target_job_id: String,
        job_name: String,
    ) {
        let state = self.clone();
        tokio::spawn(async move {
            let Some(call) = state.dequeue_call(&tool_name, &target_job_id).await else {
                return;
            };
            let call_id = call.call_id;
            let assignment = ToolCallAssignment {
                call_id: call_id.clone(),
                working_dir: call.working_dir,
                args: call.args,
            };
            let Some(mut guard) = state.take_result_tx(&call_id).await else {
                return;
            };
            let cancel = guard.cancel.clone();
            let sender = guard.sender().clone();
            guard.mark_complete();
            drop(guard);

            let endpoint = format!(
                "http://{}:{TOOL_JOB_PORT}",
                pod_dial_name(
                    &target_job_id,
                    &state.spawn.service_name,
                    &state.spawn.namespace
                )
            );
            let cancelled = cancel.clone();
            let completed = dial_and_run(
                endpoint,
                assignment,
                sender,
                cancel,
                READY_TIMEOUT,
                call_id.clone(),
                tool_name.clone(),
            )
            .await;
            state.finish_call(&call_id).await;
            if completed {
                state.bump_last_activity(&tool_name, &job_name).await;
            } else if !cancelled.is_cancelled() {
                warn!(
                    call_id = %call_id,
                    tool = %tool_name,
                    job = %job_name,
                    "tool call ended without a terminal; failing the call and evicting its record"
                );
                if state.remove_active_job_named(&tool_name, &job_name).await
                    == RecordEviction::Removed
                {
                    state.retire_calls_for_tool_job(&tool_name).await;
                }
            }
        });
    }

    #[cfg(test)]
    pub(crate) async fn forward_result_frames<S>(
        &self,
        call_id: String,
        mut stream: S,
    ) -> Result<(), tonic::Status>
    where
        S: tokio_stream::Stream<Item = Result<ToolResultFrame, tonic::Status>> + Unpin,
    {
        let Some(mut guard) = self.take_result_tx(&call_id).await else {
            return Ok(());
        };

        let mut saw_terminal = false;
        while let Some(frame) = stream.next().await {
            let frame = frame?;
            if matches!(frame.frame, Some(Frame::Complete(_))) {
                saw_terminal = true;
            }
            let _ = guard.sender().send(frame).await;
        }

        if saw_terminal {
            guard.mark_complete();
        }
        drop(guard);

        self.finish_call(&call_id).await;
        Ok(())
    }
}

fn pod_dial_name(job_id: &str, service: &str, namespace: &str) -> String {
    format!("{job_id}.{service}.{namespace}.svc.cluster.local")
}

const DIAL_BACKOFF: Duration = Duration::from_millis(100);

pub(crate) const DIAL_ATTEMPT_TIMEOUT: Duration = Duration::from_secs(2);

async fn dial_and_run(
    endpoint: String,
    assignment: ToolCallAssignment,
    result_tx: mpsc::Sender<ToolResultFrame>,
    cancel: CancellationToken,
    ready_window: Duration,
    call_id: String,
    tool_name: String,
) -> bool {
    let mut guard = ToolResultGuard::new(result_tx, cancel.clone());

    let deadline = Instant::now() + ready_window;
    let mut attempt: u32 = 0;
    let mut client = loop {
        if cancel.is_cancelled() {
            return false;
        }
        attempt += 1;
        let reason = match tokio::time::timeout(
            DIAL_ATTEMPT_TIMEOUT,
            ToolJobClient::connect(endpoint.clone()),
        )
        .await
        {
            Ok(Ok(client)) => break client,
            Ok(Err(err)) => err.to_string(),
            Err(_) => "timed out".to_string(),
        };
        warn!(
            call_id = %call_id,
            tool = %tool_name,
            endpoint = %endpoint,
            attempt,
            error = %reason,
            "tool pod dial failed, retrying"
        );
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(DIAL_BACKOFF).await;
    };

    info!(
        call_id = %call_id,
        tool = %tool_name,
        endpoint = %endpoint,
        "tool pod connected"
    );

    let (out_tx, out_rx) = mpsc::channel::<RunToolCommand>(4);
    out_tx
        .send(RunToolCommand {
            command: Some(Command::Assignment(assignment)),
        })
        .await
        .expect("out_rx is held until run below");

    let response = match client.run(ReceiverStream::new(out_rx)).await {
        Ok(response) => response,
        Err(err) => {
            warn!(
                call_id = %call_id,
                tool = %tool_name,
                endpoint = %endpoint,
                error = %err,
                "tool pod stream failed"
            );
            return false;
        }
    };

    let mut frames = response.into_inner();
    let mut saw_terminal = false;
    loop {
        let frame = tokio::select! {
            _ = cancel.cancelled() => return false,
            frame = frames.next() => frame,
        };
        let Some(frame) = frame else { break };
        let frame = match frame {
            Ok(frame) => frame,
            Err(err) => {
                warn!(
                    call_id = %call_id,
                    tool = %tool_name,
                    error = %err,
                    "tool pod frame stream failed"
                );
                break;
            }
        };
        let terminal = matches!(frame.frame, Some(Frame::Complete(_)));
        let _ = guard.sender().send(frame).await;
        if terminal {
            saw_terminal = true;
            break;
        }
    }

    if saw_terminal {
        guard.mark_complete();
    }
    saw_terminal
}

fn local_service_base_url(key: &str, namespace: &str) -> String {
    format!("http://inf-{key}.{namespace}.svc.cluster.local:{LOCAL_INFERENCE_PORT}/v1")
}

fn parse_format(format: &str) -> Result<Format, String> {
    serde_json::from_str::<Format>(&format!("\"{format}\""))
        .map_err(|_| format!("unknown model format {format:?}"))
}

struct ErrorTurnSource {
    message: Option<String>,
}

impl ErrorTurnSource {
    fn new(message: String) -> Self {
        Self {
            message: Some(message),
        }
    }
}

#[async_trait::async_trait]
impl TurnSource for ErrorTurnSource {
    async fn next_event(&mut self) -> Option<Result<TurnEvent, String>> {
        self.message.take().map(|m| Ok(error_turn_event(m)))
    }
}

type ProviderStream = Pin<Box<dyn tokio_stream::Stream<Item = Result<StreamEvent, String>> + Send>>;

struct ProviderTurnSource {
    provider: Box<dyn LlmProvider>,
    config: ProviderConfig,
    system: Option<String>,
    tools: Vec<proto_common::ToolDefinition>,
    messages: Vec<proto_common::Message>,
    stream: Option<ProviderStream>,
    events: Vec<StreamEvent>,
    finished: bool,
}

impl ProviderTurnSource {
    fn new(provider: Box<dyn LlmProvider>, config: ProviderConfig, request: TurnRequest) -> Self {
        Self {
            provider,
            config,
            system: request.system,
            tools: request.tools,
            messages: request.messages,
            stream: None,
            events: Vec::new(),
            finished: false,
        }
    }
}

#[async_trait::async_trait]
impl TurnSource for ProviderTurnSource {
    async fn next_event(&mut self) -> Option<Result<TurnEvent, String>> {
        if self.finished {
            return None;
        }
        if self.stream.is_none() {
            match self
                .provider
                .call(
                    &self.messages,
                    self.system.as_deref(),
                    &self.tools,
                    None,
                    &self.config,
                )
                .await
            {
                Ok(stream) => self.stream = Some(stream),
                Err(e) => {
                    self.finished = true;
                    return Some(Ok(error_turn_event(format!("model call failed: {e}"))));
                }
            }
        }
        let stream = self.stream.as_mut().expect("stream opened above");
        loop {
            match stream.next().await {
                Some(Ok(event)) => {
                    self.events.push(event.clone());
                    if let StreamEvent::Done { stop_reason } = &event {
                        self.finished = true;
                        return Some(Ok(assemble_turn_complete(&self.events, stop_reason)));
                    }
                    if let Some(frame) = stream_event_to_turn_event(&event) {
                        return Some(Ok(frame));
                    }
                }
                Some(Err(e)) => {
                    self.finished = true;
                    return Some(Ok(error_turn_event(format!("model stream error: {e}"))));
                }
                None => {
                    self.finished = true;
                    return Some(Ok(error_turn_event(
                        "model stream ended without completion".to_string(),
                    )));
                }
            }
        }
    }
}

struct RemoteTurnSource {
    frames: tonic::Streaming<TurnEvent>,
    _out_tx: mpsc::Sender<RunInferenceCommand>,
}

#[async_trait::async_trait]
impl TurnSource for RemoteTurnSource {
    async fn next_event(&mut self) -> Option<Result<TurnEvent, String>> {
        self.frames
            .next()
            .await
            .map(|r| r.map_err(|e| format!("stream error: {e}")))
    }
}

async fn dial_inference(
    endpoint: String,
    assignment: TurnAssignment,
    ready_window: Duration,
) -> Result<RemoteTurnSource, String> {
    let deadline = Instant::now() + ready_window;
    let mut client = loop {
        match tokio::time::timeout(
            DIAL_ATTEMPT_TIMEOUT,
            InferenceJobClient::connect(endpoint.clone()),
        )
        .await
        {
            Ok(Ok(client)) => break client,
            _ => {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "inference pod at {endpoint} did not answer within the readiness window"
                    ));
                }
                tokio::time::sleep(DIAL_BACKOFF).await;
            }
        }
    };

    let (out_tx, out_rx) = mpsc::channel::<RunInferenceCommand>(4);
    out_tx
        .send(RunInferenceCommand {
            command: Some(InferenceCommandArm::Assignment(assignment)),
        })
        .await
        .map_err(|_| "inference outbound half closed before the assignment was sent".to_string())?;

    let response = client
        .run(ReceiverStream::new(out_rx))
        .await
        .map_err(|e| format!("inference Run failed: {e}"))?;

    Ok(RemoteTurnSource {
        frames: response.into_inner(),
        _out_tx: out_tx,
    })
}

pub(crate) struct InferenceDispatch {
    models: Arc<RwLock<ModelTable>>,
    model: Option<String>,
    kube: Option<kube::Client>,
    namespace: String,
    service_name: String,
    agent: String,
    scheduling: SchedulingConfig,
}

impl InferenceDispatch {
    pub(crate) fn new(
        models: Arc<RwLock<ModelTable>>,
        model: Option<String>,
        kube: Option<kube::Client>,
        namespace: String,
        service_name: String,
        agent: String,
        scheduling: SchedulingConfig,
    ) -> Self {
        Self {
            models,
            model,
            kube,
            namespace,
            service_name,
            agent,
            scheduling,
        }
    }

    async fn open(
        &self,
        key: &str,
        config: &ModelConfig,
        request: TurnRequest,
    ) -> Box<dyn TurnSource> {
        let format = match parse_format(config.format()) {
            Ok(format) => format,
            Err(e) => return Box::new(ErrorTurnSource::new(e)),
        };
        match config {
            ModelConfig::Local { .. } => {
                let base_url = local_service_base_url(key, &self.namespace);
                let provider = format.build(&base_url);
                let provider_config = ProviderConfig {
                    model: config.model().to_string(),
                    api_key: String::new(),
                };
                Box::new(ProviderTurnSource::new(provider, provider_config, request))
            }
            ModelConfig::Remote {
                base_url,
                image,
                secret,
                ..
            } => {
                let Some(kube) = self.kube.clone() else {
                    return Box::new(ErrorTurnSource::new(
                        "a remote model needs a kube client to create its inference job"
                            .to_string(),
                    ));
                };
                let call_id = Uuid::new_v4().to_string();
                let job_spec = job::build_inference_job(
                    &call_id,
                    &self.namespace,
                    &self.service_name,
                    &self.agent,
                    key,
                    &self.scheduling,
                    image,
                    config.format(),
                    config.model(),
                    base_url,
                    secret.as_deref(),
                );
                if let Err(e) = job::create_job(&kube, &self.namespace, &job_spec).await {
                    return Box::new(ErrorTurnSource::new(format!(
                        "failed to create inference job: {e}"
                    )));
                }
                let endpoint = format!(
                    "http://{}:{TOOL_JOB_PORT}",
                    pod_dial_name(&call_id, &self.service_name, &self.namespace)
                );
                let assignment = TurnAssignment {
                    system: request.system,
                    tools: request.tools,
                    messages: request.messages,
                };
                match dial_inference(endpoint, assignment, READY_TIMEOUT).await {
                    Ok(source) => Box::new(source),
                    Err(e) => Box::new(ErrorTurnSource::new(e)),
                }
            }
        }
    }
}

#[async_trait::async_trait]
impl InferenceRpc for InferenceDispatch {
    async fn turn(&mut self, request: TurnRequest) -> Result<Box<dyn TurnSource>, String> {
        let Some(key) = self.model.clone() else {
            return Ok(Box::new(ErrorTurnSource::new(
                "this agent names no model; the harness refuses to default a model".to_string(),
            )));
        };
        let Some(config) = self.models.read().await.get(&key).cloned() else {
            return Ok(Box::new(ErrorTurnSource::new(format!(
                "unknown model {key:?}"
            ))));
        };
        Ok(self.open(&key, &config, request).await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_config::tests::{model_cm, REMOTE};

    fn state() -> Arc<DispatchState> {
        DispatchState::new(
            None,
            "ns".to_string(),
            "capability-ag".to_string(),
            "ag".to_string(),
            &Mode::Agent {
                relay_gateway_addr: String::new(),
                harness_image: String::new(),
            },
            SchedulingConfig::default(),
            Arc::new(RwLock::new(ToolsetConfig::empty())),
        )
    }

    #[test]
    fn a_sub_agents_tool_jobs_mount_its_parents_workspace() {
        let mode = Mode::Dispatch {
            path: "sub/0a1b2c3d".into(),
            mandate: "m".into(),
            parent: "one".into(),
        };
        let state = DispatchState::new(
            None,
            "ns".to_string(),
            "capability-ag".to_string(),
            "sub".to_string(),
            &mode,
            SchedulingConfig::default(),
            Arc::new(RwLock::new(ToolsetConfig::empty())),
        );
        assert_eq!(state.spawn.workspace_pvc, "ag-one-workspace");
    }

    fn active(tool: &str, job_id: &str) -> ActiveJob {
        ActiveJob {
            job_name: format!("tool-{tool}-{job_id}"),
            job_id: job_id.to_string(),
            tool_name: tool.to_string(),
            keepalive_seconds: 600,
            last_activity: Instant::now(),
        }
    }

    fn queued(call_id: &str, tool: &str, job_id: &str) -> PendingCall {
        PendingCall {
            call_id: call_id.to_string(),
            tool_name: tool.to_string(),
            args: HashMap::new(),
            working_dir: "/w".to_string(),
            target_job_id: job_id.to_string(),
        }
    }

    #[test]
    fn a_warm_pod_is_attachable_only_inside_its_idle_window() {
        let job = active("shell", "job-a");
        let t0 = job.last_activity;
        assert!(attachable(&job, t0), "just used: attach");
        assert!(
            attachable(&job, t0 + Duration::from_secs(500)),
            "idle 500s of a 600s window, outside the 60s margin: attach"
        );
        assert!(
            !attachable(&job, t0 + Duration::from_secs(540)),
            "inside the margin: spawn fresh"
        );
        assert!(
            !attachable(&job, t0 + Duration::from_secs(601)),
            "past the window, the pod has exited: spawn fresh"
        );
    }

    #[test]
    fn one_shot_and_unnamed_records_are_never_attachable() {
        let mut one_shot = active("shell", "job-a");
        one_shot.keepalive_seconds = 0;
        assert!(!attachable(&one_shot, one_shot.last_activity));
        let unnamed = active("shell", "");
        assert!(!attachable(&unnamed, unnamed.last_activity));
    }

    #[tokio::test]
    async fn a_call_is_claimed_only_by_the_job_it_names() {
        let state = state();
        state.enqueue_call(queued("call-a", "shell", "job-a")).await;
        assert!(state.dequeue_call("shell", "job-b").await.is_none());
        assert_eq!(
            state.dequeue_call("shell", "job-a").await.unwrap().call_id,
            "call-a"
        );

        state.enqueue_call(queued("targetless", "shell", "")).await;
        assert!(state.dequeue_call("shell", "job-a").await.is_none());
        assert!(state.dequeue_call("shell", "").await.is_none());
    }

    #[tokio::test]
    async fn an_unclaimable_entry_does_not_block_the_calls_behind_it() {
        let state = state();
        state
            .enqueue_call(queued("orphan", "shell", "dead-job"))
            .await;
        state.enqueue_call(queued("live", "shell", "job-a")).await;
        assert_eq!(
            state.dequeue_call("shell", "job-a").await.unwrap().call_id,
            "live"
        );
    }

    #[tokio::test]
    async fn a_call_cancelled_during_the_dial_keeps_the_active_job() {
        let state = state();
        let job = active("shell", "job-a");
        state.set_active_job(job.clone()).await;
        let (tx, mut rx) = mpsc::channel::<ToolResultFrame>(RESULT_CHANNEL_CAPACITY);
        let call = queued("call-a", "shell", "job-a");
        let cancel = CancellationToken::new();
        state
            .set_result_tx(
                "call-a".to_string(),
                "shell".to_string(),
                tx,
                cancel.clone(),
            )
            .await;
        state.enqueue_call(call).await;

        state.spawn_dial_driver("shell".to_string(), "job-a".to_string(), job.job_name);
        while state
            .pending_calls
            .read()
            .await
            .values()
            .any(|c| !c.is_empty())
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        cancel.cancel();

        let frame = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("the cancelled dial ends on a terminal")
            .expect("a terminal frame");
        assert!(matches!(frame.frame, Some(Frame::Complete(_))), "{frame:?}");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(state.get_active_job("shell").await.is_some());
    }

    #[tokio::test]
    async fn remove_active_job_named_matches_only_that_job() {
        let state = state();
        state.set_active_job(active("shell", "job-a")).await;
        assert_eq!(
            state
                .remove_active_job_named("shell", "tool-shell-job-b")
                .await,
            RecordEviction::SupersededByAnotherJob
        );
        assert_eq!(
            state
                .remove_active_job_named("shell", "tool-shell-job-a")
                .await,
            RecordEviction::Removed
        );
        assert_eq!(
            state
                .remove_active_job_named("shell", "tool-shell-job-a")
                .await,
            RecordEviction::NoRecord
        );
    }

    #[tokio::test]
    async fn dropped_guard_fires_synthetic_failed_terminal() {
        let state = state();
        let (tx, mut rx) = mpsc::channel::<ToolResultFrame>(RESULT_CHANNEL_CAPACITY);
        state
            .set_result_tx(
                "call-1".to_string(),
                "shell".to_string(),
                tx,
                CancellationToken::new(),
            )
            .await;
        let guard = state.take_result_tx("call-1").await.expect("present");
        drop(guard);
        let frame = rx.recv().await.expect("a synthetic terminal must arrive");
        match frame.frame {
            Some(Frame::Complete(c)) => assert_eq!(c.outcome, ToolOutcome::Failed as i32),
            other => panic!("expected a FAILED terminal, got {other:?}"),
        }
    }

    #[test]
    fn parse_format_reads_the_configured_spellings() {
        assert_eq!(parse_format("openai").unwrap(), Format::OpenAi);
        assert_eq!(parse_format("anthropic").unwrap(), Format::Anthropic);
        assert_eq!(parse_format("gemini").unwrap(), Format::Gemini);
        assert!(parse_format("not-a-format").is_err());
    }

    #[tokio::test]
    async fn an_agent_with_no_model_fails_closed() {
        let mut dispatch = inference(Arc::new(RwLock::new(ModelTable::default())), None);
        let mut source = dispatch
            .turn(TurnRequest::default())
            .await
            .expect("turn opens a source");
        let first = source.next_event().await.expect("one error frame");
        let Some(turn_event::Event::Error(e)) = first.unwrap().event else {
            panic!("expected an error frame")
        };
        assert!(e.message.contains("names no model"), "{}", e.message);
        assert!(
            source.next_event().await.is_none(),
            "the fail-closed source ends after the single error frame"
        );
    }

    #[tokio::test]
    async fn an_agent_with_an_unknown_model_fails_closed() {
        let mut dispatch = inference(
            Arc::new(RwLock::new(ModelTable::default())),
            Some("deepseek"),
        );
        let message = turn_error(&mut dispatch).await;
        assert!(message.contains("unknown model \"deepseek\""), "{message}");
        assert!(!message.contains("kube client"), "{message}");
    }

    fn inference(table: Arc<RwLock<ModelTable>>, model: Option<&str>) -> InferenceDispatch {
        InferenceDispatch::new(
            table,
            model.map(str::to_string),
            None,
            "ns".to_string(),
            "capability-ag".to_string(),
            "ag".to_string(),
            SchedulingConfig::default(),
        )
    }

    async fn turn_error(dispatch: &mut InferenceDispatch) -> String {
        let mut source = dispatch
            .turn(TurnRequest::default())
            .await
            .expect("turn opens a source");
        match source.next_event().await.map(|e| e.unwrap().event) {
            Some(Some(turn_event::Event::Error(e))) => e.message,
            other => panic!("expected an error frame, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn a_turn_resolves_a_model_added_after_the_dispatcher_was_built() {
        let table = Arc::new(RwLock::new(ModelTable::default()));
        let mut dispatch = inference(table.clone(), Some("deepseek"));
        *table.write().await = ModelTable::merge_configmaps(&[model_cm("deepseek", REMOTE)]).0;
        let message = turn_error(&mut dispatch).await;
        assert!(message.contains("kube client"), "{message}");
    }

    struct FakeProvider {
        events: Vec<StreamEvent>,
    }

    #[async_trait::async_trait]
    impl LlmProvider for FakeProvider {
        async fn call(
            &self,
            _messages: &[proto_common::Message],
            _system: Option<&str>,
            _tools: &[proto_common::ToolDefinition],
            _params: Option<&serde_json::Map<String, serde_json::Value>>,
            _config: &ProviderConfig,
        ) -> Result<
            Pin<Box<dyn tokio_stream::Stream<Item = Result<StreamEvent, String>> + Send>>,
            String,
        > {
            let events = self.events.clone();
            Ok(Box::pin(tokio_stream::iter(
                events.into_iter().map(Ok::<StreamEvent, String>),
            )))
        }

        fn managed_fields(&self) -> &'static [&'static str] {
            &[]
        }
    }

    fn provider_source(stop_reason: &str) -> ProviderTurnSource {
        let provider = Box::new(FakeProvider {
            events: vec![
                StreamEvent::ContentDelta {
                    text: "hi".to_string(),
                },
                StreamEvent::Done {
                    stop_reason: stop_reason.to_string(),
                },
            ],
        });
        let config = ProviderConfig {
            model: "m".to_string(),
            api_key: String::new(),
        };
        ProviderTurnSource::new(provider, config, TurnRequest::default())
    }

    #[tokio::test]
    async fn provider_turn_source_maps_tool_use_stop_reason() {
        let mut source = provider_source("tool_use");
        let first = source
            .next_event()
            .await
            .expect("the streamed content delta")
            .expect("a forwarded frame");
        assert!(
            matches!(first.event, Some(turn_event::Event::ContentDelta(_))),
            "the provider stream must open and forward the content delta first"
        );
        let second = source
            .next_event()
            .await
            .expect("the assembled completion")
            .expect("a completion frame");
        match second.event {
            Some(turn_event::Event::Complete(tc)) => assert_eq!(
                tc.stop_reason,
                proto_common::StopReason::ToolUse as i32,
                "a tool_use terminal must map to ToolUse, not the EndTurn default"
            ),
            other => panic!("expected a TurnComplete, got {other:?}"),
        }
    }
}

#[cfg(test)]
mod dial_client_tests {
    use std::net::TcpListener;
    use std::pin::Pin;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use proto_common::tool_result_frame::Frame;
    use proto_common::{ToolOutcome, ToolResultFrame};
    use tokio::sync::mpsc;
    use tokio_stream::wrappers::ReceiverStream;
    use tokio_stream::{Stream, StreamExt};
    use tokio_util::sync::CancellationToken;
    use tonic::transport::Server;
    use tonic::{Request, Response, Status, Streaming};

    use toolset_proto::run_tool_command::Command;
    use toolset_proto::tool_job_server::{ToolJob, ToolJobServer};
    use toolset_proto::{RunToolCommand, ToolCallAssignment};

    use super::{dial_and_run, RESULT_CHANNEL_CAPACITY};
    use crate::test_doubles::{done_terminal, stdout_frame, wait_until};

    struct FakePod {
        inbound: Arc<Mutex<Vec<RunToolCommand>>>,
        frames: Vec<ToolResultFrame>,
    }

    type FrameStream = Pin<Box<dyn Stream<Item = Result<ToolResultFrame, Status>> + Send>>;

    #[tonic::async_trait]
    impl ToolJob for FakePod {
        type RunStream = FrameStream;

        async fn run(
            &self,
            request: Request<Streaming<RunToolCommand>>,
        ) -> Result<Response<Self::RunStream>, Status> {
            let mut inbound = request.into_inner();
            let log = self.inbound.clone();
            let frames = self.frames.clone();
            let (tx, rx) = mpsc::channel::<Result<ToolResultFrame, Status>>(16);
            tokio::spawn(async move {
                if let Some(Ok(cmd)) = inbound.next().await {
                    log.lock().unwrap().push(cmd);
                    for f in &frames {
                        let _ = tx.send(Ok(f.clone())).await;
                    }
                }
            });
            Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
        }
    }

    struct ReadingPod {
        inbound: Arc<Mutex<Vec<RunToolCommand>>>,
        ended: Arc<AtomicBool>,
    }

    #[tonic::async_trait]
    impl ToolJob for ReadingPod {
        type RunStream = FrameStream;

        async fn run(
            &self,
            request: Request<Streaming<RunToolCommand>>,
        ) -> Result<Response<Self::RunStream>, Status> {
            let mut inbound = request.into_inner();
            let log = self.inbound.clone();
            let ended = self.ended.clone();
            let (tx, rx) = mpsc::channel::<Result<ToolResultFrame, Status>>(16);
            tokio::spawn(async move {
                while let Some(Ok(cmd)) = inbound.next().await {
                    log.lock().unwrap().push(cmd);
                }
                ended.store(true, Ordering::SeqCst);
                drop(tx);
            });
            Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
        }
    }

    fn serve<P: ToolJob>(pod: P) -> String {
        let reserve = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = reserve.local_addr().unwrap();
        drop(reserve);
        tokio::spawn(async move {
            Server::builder()
                .add_service(ToolJobServer::new(pod))
                .serve(addr)
                .await
                .unwrap();
        });
        format!("http://{addr}")
    }

    fn assignment(call_id: &str) -> ToolCallAssignment {
        ToolCallAssignment {
            call_id: call_id.to_string(),
            working_dir: "/workspace".to_string(),
            args: Default::default(),
        }
    }

    #[tokio::test]
    async fn the_assignment_goes_first_and_pod_frames_return_on_that_stream() {
        let inbound = Arc::new(Mutex::new(Vec::new()));
        let endpoint = serve(FakePod {
            inbound: inbound.clone(),
            frames: vec![stdout_frame("hello-from-pod"), done_terminal()],
        });

        let (tx, mut rx) = mpsc::channel::<ToolResultFrame>(RESULT_CHANNEL_CAPACITY);
        dial_and_run(
            endpoint,
            assignment("call-abc"),
            tx,
            CancellationToken::new(),
            Duration::from_secs(5),
            "call-abc".to_string(),
            "test-tool".to_string(),
        )
        .await;

        let first = rx.recv().await.expect("a forwarded frame");
        assert!(
            matches!(first.frame, Some(Frame::Stdout(ref s)) if s == "hello-from-pod"),
            "the pod's output frame must reach the call channel unchanged"
        );
        let last = rx.recv().await.expect("terminal");
        assert!(
            matches!(last.frame, Some(Frame::Complete(ref c)) if c.outcome == ToolOutcome::Done as i32),
            "the pod's terminal must reach the call channel"
        );

        let log = inbound.lock().unwrap();
        match log.first().and_then(|c| c.command.as_ref()) {
            Some(Command::Assignment(a)) => assert_eq!(a.call_id, "call-abc"),
            other => panic!("first message must be the assignment, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn cancel_ends_the_pods_inbound_stream_and_sends_no_cancel_message() {
        let inbound = Arc::new(Mutex::new(Vec::new()));
        let ended = Arc::new(AtomicBool::new(false));
        let endpoint = serve(ReadingPod {
            inbound: inbound.clone(),
            ended: ended.clone(),
        });

        let cancel = CancellationToken::new();
        let (tx, _rx) = mpsc::channel::<ToolResultFrame>(RESULT_CHANNEL_CAPACITY);
        let driver = tokio::spawn(dial_and_run(
            endpoint,
            assignment("c"),
            tx,
            cancel.clone(),
            Duration::from_secs(5),
            "c".to_string(),
            "test-tool".to_string(),
        ));

        wait_until("the pod receives the assignment", || {
            !inbound.lock().unwrap().is_empty()
        })
        .await;
        cancel.cancel();
        wait_until("the pod sees its inbound stream end", || {
            ended.load(Ordering::SeqCst)
        })
        .await;
        tokio::time::timeout(Duration::from_secs(5), driver)
            .await
            .expect("the call driver must return once the call is cancelled")
            .unwrap();

        let log = inbound.lock().unwrap();
        assert_eq!(
            log.len(),
            1,
            "only the assignment may cross the stream, got {log:?}"
        );
        assert!(
            matches!(log[0].command, Some(Command::Assignment(_))),
            "the one message must be the assignment, got {log:?}"
        );
    }

    #[tokio::test]
    async fn an_unresolvable_pod_fails_the_call_after_the_ready_window() {
        let reserve = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = reserve.local_addr().unwrap();
        drop(reserve);

        let window = Duration::from_millis(400);
        let (tx, mut rx) = mpsc::channel::<ToolResultFrame>(RESULT_CHANNEL_CAPACITY);
        let started = Instant::now();
        dial_and_run(
            format!("http://{dead}"),
            assignment("c"),
            tx,
            CancellationToken::new(),
            window,
            "c".to_string(),
            "test-tool".to_string(),
        )
        .await;

        let frame = rx.recv().await.expect("a terminal must arrive");
        assert!(
            matches!(frame.frame, Some(Frame::Complete(ref c)) if c.outcome == ToolOutcome::Failed as i32),
            "an unreachable pod fails the call with a FAILED terminal"
        );
        assert!(
            started.elapsed() >= window - Duration::from_millis(50),
            "the harness must retry for the full readiness window before failing"
        );
    }

    #[tokio::test]
    async fn a_call_cancelled_before_its_pod_connects_ends_canceled() {
        let reserve = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = reserve.local_addr().unwrap();
        drop(reserve);

        let cancel = CancellationToken::new();
        cancel.cancel();
        let (tx, mut rx) = mpsc::channel::<ToolResultFrame>(RESULT_CHANNEL_CAPACITY);
        dial_and_run(
            format!("http://{dead}"),
            assignment("c"),
            tx,
            cancel,
            Duration::from_secs(5),
            "c".to_string(),
            "test-tool".to_string(),
        )
        .await;

        let frame = rx.recv().await.expect("a terminal must arrive");
        match frame.frame {
            Some(Frame::Complete(c)) => {
                assert_eq!(c.outcome, ToolOutcome::Canceled as i32);
            }
            other => panic!("expected a Complete terminal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn stream_ending_without_terminal_yields_synthetic_failed() {
        let endpoint = serve(FakePod {
            inbound: Arc::new(Mutex::new(Vec::new())),
            frames: vec![stdout_frame("partial-output")],
        });

        let (tx, mut rx) = mpsc::channel::<ToolResultFrame>(RESULT_CHANNEL_CAPACITY);
        let saw_terminal = dial_and_run(
            endpoint,
            assignment("c"),
            tx,
            CancellationToken::new(),
            Duration::from_secs(5),
            "c".to_string(),
            "test-tool".to_string(),
        )
        .await;

        let first = rx.recv().await.expect("the pod's partial frame");
        assert!(
            matches!(first.frame, Some(Frame::Stdout(ref s)) if s == "partial-output"),
            "the pod's streamed frame must reach the call channel"
        );
        let last = rx.recv().await.expect("a synthetic terminal must arrive");
        match last.frame {
            Some(Frame::Complete(c)) => assert_eq!(c.outcome, ToolOutcome::Failed as i32),
            other => panic!("expected a synthetic FAILED terminal, got {other:?}"),
        }
        assert!(
            !saw_terminal,
            "no terminal Complete streamed, so dial_and_run must report false"
        );
    }
}

#[cfg(test)]
mod dial_inference_tests {
    use std::net::TcpListener;
    use std::pin::Pin;
    use std::time::{Duration, Instant};

    use tokio::sync::mpsc;
    use tokio_stream::wrappers::ReceiverStream;
    use tokio_stream::{Stream, StreamExt};
    use tonic::transport::Server;
    use tonic::{Request, Response, Status, Streaming};

    use toolset_proto::inference_job_server::{InferenceJob, InferenceJobServer};
    use toolset_proto::{RunInferenceCommand, TurnAssignment, TurnEvent};

    use super::{dial_inference, turn_event, TurnSource};
    use crate::test_doubles::content_delta;

    struct FakeInferencePod {
        events: Vec<TurnEvent>,
    }

    type FrameStream = Pin<Box<dyn Stream<Item = Result<TurnEvent, Status>> + Send>>;

    #[tonic::async_trait]
    impl InferenceJob for FakeInferencePod {
        type RunStream = FrameStream;

        async fn run(
            &self,
            request: Request<Streaming<RunInferenceCommand>>,
        ) -> Result<Response<Self::RunStream>, Status> {
            let mut inbound = request.into_inner();
            let events = self.events.clone();
            let (tx, rx) = mpsc::channel::<Result<TurnEvent, Status>>(16);
            tokio::spawn(async move {
                if inbound.next().await.is_some() {
                    for e in events {
                        let _ = tx.send(Ok(e)).await;
                    }
                }
            });
            Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
        }
    }

    fn serve(pod: FakeInferencePod) -> String {
        let reserve = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = reserve.local_addr().unwrap();
        drop(reserve);
        tokio::spawn(async move {
            Server::builder()
                .add_service(InferenceJobServer::new(pod))
                .serve(addr)
                .await
                .unwrap();
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn dial_inference_returns_the_pods_event_stream() {
        let endpoint = serve(FakeInferencePod {
            events: vec![content_delta("served"), content_delta("more")],
        });

        let mut source =
            dial_inference(endpoint, TurnAssignment::default(), Duration::from_secs(5))
                .await
                .expect("a reachable pod returns its stream");

        let first = source
            .next_event()
            .await
            .expect("a streamed event")
            .expect("an ok frame");
        assert!(
            matches!(
                first.event,
                Some(turn_event::Event::ContentDelta(ref d)) if d.text == "served"
            ),
            "the pod's first model event must reach the returned source unchanged"
        );
    }

    #[tokio::test]
    async fn dial_inference_fails_after_the_ready_window_when_no_pod_answers() {
        let reserve = TcpListener::bind("127.0.0.1:0").unwrap();
        let dead = reserve.local_addr().unwrap();
        drop(reserve);

        let window = Duration::from_millis(400);
        let started = Instant::now();
        let result =
            dial_inference(format!("http://{dead}"), TurnAssignment::default(), window).await;

        assert!(
            result.is_err(),
            "an unreachable pod must return an error, not a stream or a hang"
        );
        assert!(
            started.elapsed() >= window - Duration::from_millis(50),
            "dial_inference must retry for the full readiness window before failing"
        );
    }
}
