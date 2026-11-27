//! A tool call's processes die with the call. The runtime starts each call's
//! child in its own process group and kills the whole group when the call ends,
//! however it ends, so a process the tool left running in the background never
//! outlives the call into a warm pod's next one. Other calls' groups are left
//! alone.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use proto_common::tool_result_frame::Frame;
use proto_common::ToolResultFrame;
use shared::scrub::ScrubSet;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use toolset_runtime::execute::stream_frames;
use toolset_runtime::parts::IMAGE_ROOT;

mod common;
use common::{alive, KillOnDrop};

fn no_scrub() -> ScrubSet {
    ScrubSet::from_env_var("__UNSET_PROCESS_GROUP_TEST_SCRUB__")
}

fn sh(script: &str) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c").arg(script);
    cmd
}

fn first_stdout(frame: Option<ToolResultFrame>) -> String {
    match frame.and_then(|f| f.frame) {
        Some(Frame::Stdout(s)) => s.trim().to_string(),
        other => panic!("expected a stdout frame carrying a pid, got {other:?}"),
    }
}

async fn wait_dead(pid: &str, what: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while alive(pid) {
        assert!(std::time::Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The dispatcher exits while a background process it started still holds its
/// stdout. The call still ends, and the background process is dead.
#[tokio::test]
async fn a_finished_call_kills_its_background_process_and_does_not_hang() {
    let (tx, mut rx) = mpsc::channel(64);
    let cancel = CancellationToken::new();
    tokio::time::timeout(
        Duration::from_secs(10),
        stream_frames(
            sh("sleep 300 & echo $!; exit 0"),
            &cancel,
            None,
            &no_scrub(),
            Path::new(IMAGE_ROOT),
            tx,
        ),
    )
    .await
    .expect("the call ends although a background process holds its stdout");
    let pid = first_stdout(rx.recv().await);
    let _cleanup = KillOnDrop(pid.clone());
    wait_dead(
        &pid,
        "the finished call's background process is still running",
    )
    .await;
}

/// The same for a builtin: the Shell tool's command exits while its background
/// process holds the output pipe.
#[tokio::test]
async fn a_finished_shell_builtin_kills_its_background_process_and_does_not_hang() {
    let dir = tempfile::tempdir().unwrap();
    let args = HashMap::from([("command".to_string(), "sleep 300 & echo $!".to_string())]);
    let cancel = CancellationToken::new();
    let result = tokio::time::timeout(
        Duration::from_secs(10),
        toolset_runtime::stdlib::dispatch_builtin(
            "Shell",
            &args,
            dir.path().to_str().unwrap(),
            toolset_runtime::stdlib::DEFAULT_MAX_OUTPUT_CHARS,
            &cancel,
        ),
    )
    .await
    .expect("the Shell call ends although a background process holds its stdout");
    let pid = result.stdout.trim().to_string();
    assert!(!pid.is_empty(), "the command printed its background pid");
    let _cleanup = KillOnDrop(pid.clone());
    wait_dead(&pid, "the Shell call's background process is still running").await;
}

/// Closing the call's stream, by cancel or by the receiver going away, kills
/// the background process, not only the dispatcher.
#[tokio::test]
async fn a_closed_call_stream_kills_its_background_process() {
    for by_cancel in [true, false] {
        let (tx, mut rx) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        let producer_cancel = cancel.clone();
        let producer = tokio::spawn(async move {
            stream_frames(
                sh("sleep 300 & echo $!; while true; do echo tick; sleep 0.05; done"),
                &producer_cancel,
                None,
                &no_scrub(),
                Path::new(IMAGE_ROOT),
                tx,
            )
            .await;
        });
        let pid = first_stdout(
            tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .expect("the call prints"),
        );
        let _cleanup = KillOnDrop(pid.clone());
        assert!(alive(&pid), "the background process runs before the close");

        if by_cancel {
            cancel.cancel();
            tokio::time::timeout(Duration::from_secs(5), async {
                while rx.recv().await.is_some() {}
            })
            .await
            .expect("the cancelled call's stream ends");
        } else {
            drop(rx);
        }
        tokio::time::timeout(Duration::from_secs(5), producer)
            .await
            .expect("the call ends once its stream closes")
            .unwrap();
        wait_dead(
            &pid,
            &format!("background process survived a closed stream (cancel: {by_cancel})"),
        )
        .await;
    }
}

/// Two calls run at once in one warm pod. When one ends, its group dies and the
/// other call's process keeps running.
#[tokio::test]
async fn ending_one_call_leaves_a_concurrent_calls_process_running() {
    let (kept_tx, mut kept_rx) = mpsc::channel(64);
    let kept_cancel = CancellationToken::new();
    let producer_cancel = kept_cancel.clone();
    let kept = tokio::spawn(async move {
        stream_frames(
            sh("echo $$; exec sleep 300"),
            &producer_cancel,
            None,
            &no_scrub(),
            Path::new(IMAGE_ROOT),
            kept_tx,
        )
        .await;
    });
    let kept_pid = first_stdout(kept_rx.recv().await);
    let _kept_cleanup = KillOnDrop(kept_pid.clone());

    let (tx, mut rx) = mpsc::channel(64);
    let cancel = CancellationToken::new();
    tokio::time::timeout(
        Duration::from_secs(10),
        stream_frames(
            sh("sleep 300 & echo $!; exit 0"),
            &cancel,
            None,
            &no_scrub(),
            Path::new(IMAGE_ROOT),
            tx,
        ),
    )
    .await
    .expect("the ending call finishes");
    let pid = first_stdout(rx.recv().await);
    let _cleanup = KillOnDrop(pid.clone());
    wait_dead(&pid, "the ended call's background process is still running").await;
    assert!(
        alive(&kept_pid),
        "the concurrent call's process must keep running"
    );

    kept_cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), kept)
        .await
        .expect("the kept call ends on cancel")
        .unwrap();
}
