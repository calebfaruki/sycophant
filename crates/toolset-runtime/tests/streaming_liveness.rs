use proto_common::tool_result_frame::Frame;
use shared::scrub::ScrubSet;
use std::path::Path;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use toolset_runtime::execute::stream_frames;
use toolset_runtime::parts::IMAGE_ROOT;

fn no_scrub() -> ScrubSet {
    ScrubSet::from_env_var("__UNSET_LIVENESS_TEST_SCRUB__")
}

#[tokio::test]
async fn a_stdout_frame_is_emitted_while_the_child_is_still_running() {
    let mut cmd = tokio::process::Command::new("sh");
    cmd.arg("-c").arg("echo first line; sleep 30");

    let cancel = CancellationToken::new();
    let (tx, mut rx) = tokio::sync::mpsc::channel(64);

    let producer_cancel = cancel.clone();
    let scrub = no_scrub();
    let handle = tokio::spawn(async move {
        stream_frames(
            cmd,
            &producer_cancel,
            None,
            &scrub,
            Path::new(IMAGE_ROOT),
            tx,
        )
        .await;
    });

    let first = tokio::time::timeout(Duration::from_secs(3), rx.recv())
        .await
        .expect(
            "a stdout frame must arrive WHILE the child is still running (incremental \
             streaming), not only after the child exits",
        )
        .expect("the producer must send at least one frame before EOF");

    match first.frame {
        Some(Frame::Stdout(s)) => assert!(
            s.contains("first line"),
            "the first streamed frame carries the child's first stdout line, got {s:?}"
        ),
        other => panic!(
            "the first streamed frame must be the stdout line the child already wrote, \
             got {other:?}"
        ),
    }

    assert!(
        !handle.is_finished(),
        "the stdout frame was observed before the child terminated — the producer must \
         still be supervising the running child"
    );

    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
}
