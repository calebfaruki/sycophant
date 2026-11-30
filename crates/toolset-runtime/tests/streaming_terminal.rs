use proto_common::tool_result_frame::Frame;
use proto_common::{ToolComplete, ToolOutcome, ToolResultFrame};
use shared::scrub::ScrubSet;
use std::path::Path;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use toolset_runtime::execute::stream_frames;
use toolset_runtime::parts::IMAGE_ROOT;

fn no_scrub() -> ScrubSet {
    ScrubSet::from_env_var("__UNSET_TERMINAL_TEST_SCRUB__")
}

fn last_complete(frames: &[ToolResultFrame]) -> &ToolComplete {
    match frames.last().and_then(|f| f.frame.as_ref()) {
        Some(Frame::Complete(c)) => c,
        other => panic!("the last frame must be the terminal ToolComplete, got {other:?}"),
    }
}

fn stdout_text(frames: &[ToolResultFrame]) -> String {
    frames
        .iter()
        .filter_map(|f| match f.frame.as_ref() {
            Some(Frame::Stdout(s)) => Some(s.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn stderr_text(frames: &[ToolResultFrame]) -> String {
    frames
        .iter()
        .filter_map(|f| match f.frame.as_ref() {
            Some(Frame::Stderr(s)) => Some(s.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn collect(
    cmd: tokio::process::Command,
    cancel: &CancellationToken,
    timeout: Option<Duration>,
    scrub: &ScrubSet,
) -> Vec<ToolResultFrame> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);
    tokio::time::timeout(
        Duration::from_secs(10),
        stream_frames(cmd, cancel, timeout, scrub, Path::new(IMAGE_ROOT), tx),
    )
    .await
    .expect("stream_frames must reach its terminal and return");
    let mut frames = Vec::new();
    while let Some(f) = rx.recv().await {
        frames.push(f);
    }
    frames
}

fn sh(script: &str) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c").arg(script);
    cmd
}

#[tokio::test]
async fn non_zero_exit_terminal_carries_the_code_and_is_error() {
    let cancel = CancellationToken::new();
    let frames = collect(sh("exit 7"), &cancel, None, &no_scrub()).await;
    let c = last_complete(&frames);
    assert_eq!(
        c.exit_code, 7,
        "the terminal carries the child's real exit code"
    );
    assert_ne!(
        c.outcome(),
        ToolOutcome::Done,
        "a non-zero exit flags the terminal as an error"
    );
}

#[tokio::test]
async fn zero_exit_terminal_is_not_an_error() {
    let cancel = CancellationToken::new();
    let frames = collect(sh("exit 0"), &cancel, None, &no_scrub()).await;
    let c = last_complete(&frames);
    assert_eq!(c.exit_code, 0, "a clean exit carries exit code 0");
    assert_eq!(
        c.outcome(),
        ToolOutcome::Done,
        "a zero exit is not flagged as an error"
    );
}

#[tokio::test]
async fn cancelled_run_terminal_is_the_killed_sentinel() {
    let cancel = CancellationToken::new();
    let fire = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        fire.cancel();
    });
    let frames = collect(sh("sleep 30"), &cancel, None, &no_scrub()).await;
    let c = last_complete(&frames);
    assert_eq!(
        c.exit_code, -1,
        "a cancel-killed child reports the -1 sentinel, not a real exit code"
    );
    assert_eq!(
        c.outcome(),
        ToolOutcome::Canceled,
        "a cancel-killed run terminates as CANCELED"
    );
}

#[tokio::test]
async fn timed_out_run_terminal_is_the_killed_sentinel_with_a_notice() {
    let cancel = CancellationToken::new();
    let frames = collect(
        sh("sleep 30"),
        &cancel,
        Some(Duration::from_millis(100)),
        &no_scrub(),
    )
    .await;
    let c = last_complete(&frames);
    assert_eq!(c.exit_code, -1, "a timed-out child reports the -1 sentinel");
    assert_eq!(
        c.outcome(),
        ToolOutcome::Failed,
        "a timed-out run terminates as FAILED"
    );
    assert!(
        stderr_text(&frames).contains("timed out"),
        "the timeout path emits a stderr notice, got {:?}",
        stderr_text(&frames)
    );
}

#[tokio::test]
async fn signal_killed_child_terminal_falls_back_to_minus_one() {
    let cancel = CancellationToken::new();
    let frames = collect(sh("kill -9 $$"), &cancel, None, &no_scrub()).await;
    let c = last_complete(&frames);
    assert_eq!(
        c.exit_code, -1,
        "a signal death has no exit code, so the terminal falls back to -1"
    );
    assert_ne!(
        c.outcome(),
        ToolOutcome::Done,
        "a signal-killed run terminates as an error"
    );
}

#[tokio::test]
async fn spawn_failure_terminal_is_the_error_sentinel() {
    let cancel = CancellationToken::new();
    let mut cmd = tokio::process::Command::new("/no/such/dispatch-binary-xyzzy");
    cmd.arg("noop");
    let frames = collect(cmd, &cancel, None, &no_scrub()).await;
    let c = last_complete(&frames);
    assert_eq!(
        c.exit_code, -1,
        "an unspawnable command terminates at the -1 sentinel"
    );
    assert_ne!(
        c.outcome(),
        ToolOutcome::Done,
        "a spawn failure terminates as an error"
    );
    assert!(
        stdout_text(&frames).contains("execution error"),
        "the spawn failure surfaces a scrubbed error frame, got {:?}",
        stdout_text(&frames)
    );
}

#[tokio::test]
async fn unassemblable_image_marker_flags_the_terminal_error_on_zero_exit() {
    let cancel = CancellationToken::new();
    let frames = collect(
        sh("printf '\\037TOOLSET-IMAGE\\037image/png\\037/no/such/scratch.png\\n'; exit 0"),
        &cancel,
        None,
        &no_scrub(),
    )
    .await;
    let c = last_complete(&frames);
    assert_eq!(c.exit_code, 0, "the child itself exited clean");
    assert_ne!(
        c.outcome(),
        ToolOutcome::Done,
        "an unassemblable image reference flags the terminal as an error despite the zero exit"
    );
}

#[tokio::test]
async fn asymmetric_pipe_eof_still_streams_the_open_pipe() {
    let cancel = CancellationToken::new();
    let frames = collect(
        sh("echo out; exec 1>&-; sleep 0.2; echo err 1>&2"),
        &cancel,
        None,
        &no_scrub(),
    )
    .await;
    assert!(
        stdout_text(&frames).contains("out"),
        "the early stdout line streams, got {:?}",
        stdout_text(&frames)
    );
    assert!(
        stderr_text(&frames).contains("err"),
        "the stderr line written after stdout EOF must still stream, got {:?}",
        stderr_text(&frames)
    );
}
