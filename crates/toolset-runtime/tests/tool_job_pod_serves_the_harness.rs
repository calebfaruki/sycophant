use std::collections::HashMap;
use std::time::Duration;

use proto_common::tool_result_frame::Frame;
use tokio_stream::StreamExt;
use tonic::transport::Server;

use toolset_proto::run_tool_command::Command;
use toolset_proto::tool_job_client::ToolJobClient;
use toolset_proto::tool_job_server::ToolJobServer;
use toolset_proto::{RunToolCommand, ToolCallAssignment};

#[tokio::test]
async fn the_pod_serves_run_executes_the_assignment_and_streams_frames_back() {
    let reserve = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = reserve.local_addr().unwrap();
    drop(reserve);

    let service = toolset_runtime::ToolJobService::new("Write", toolset_runtime::parts::IMAGE_ROOT);
    tokio::spawn(async move {
        Server::builder()
            .add_service(ToolJobServer::new(service))
            .serve(addr)
            .await
            .unwrap();
    });

    let mut client = loop {
        match ToolJobClient::connect(format!("http://{addr}")).await {
            Ok(c) => break c,
            Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
        }
    };

    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("written.txt");
    let mut args = HashMap::new();
    args.insert("path".to_string(), target.to_str().unwrap().to_string());
    args.insert("content".to_string(), "job-served-this".to_string());

    let first = RunToolCommand {
        command: Some(Command::Assignment(ToolCallAssignment {
            call_id: "call-1".to_string(),
            working_dir: dir.path().to_str().unwrap().to_string(),
            args,
        })),
    };

    let response = client
        .run(tokio_stream::once(first).chain(tokio_stream::pending()))
        .await
        .expect("the pod must serve Run");
    let mut frames = response.into_inner();

    let mut saw_terminal = false;
    while let Some(frame) = frames.next().await {
        let frame = frame.expect("a frame");
        if matches!(frame.frame, Some(Frame::Complete(_))) {
            saw_terminal = true;
        }
    }

    assert!(
        saw_terminal,
        "the pod must stream a terminal frame back on the Run connection"
    );
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        "job-served-this",
        "the pod must execute the tool named in the first RunToolCommand assignment"
    );
}
