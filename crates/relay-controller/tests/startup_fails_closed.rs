use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const UNREACHABLE_KUBECONFIG: &str = r#"apiVersion: v1
kind: Config
clusters:
  - name: unreachable
    cluster:
      server: https://127.0.0.1:1
contexts:
  - name: unreachable
    context:
      cluster: unreachable
      user: unreachable
current-context: unreachable
users:
  - name: unreachable
    user:
      token: not-a-real-token
"#;

#[test]
fn relay_exits_nonzero_when_a_watcher_never_syncs() {
    let dir = std::env::temp_dir().join(format!("syco-startup-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let kubeconfig = dir.join("kubeconfig.yaml");
    std::fs::write(&kubeconfig, UNREACHABLE_KUBECONFIG).expect("write kubeconfig");

    let mut child = Command::new(env!("CARGO_BIN_EXE_relay-controller"))
        .env("KUBECONFIG", &kubeconfig)
        .env("RELAY_NAMESPACE", "startup-probe")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn relay-controller");

    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        match child.try_wait().expect("try wait") {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                panic!("relay-controller still running after 20s; it must fail closed, not serve");
            }
            None => std::thread::sleep(Duration::from_millis(100)),
        }
    };

    assert!(
        !status.success(),
        "relay-controller exited {status}; an unreachable API server must be a startup failure"
    );

    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("stderr piped")
        .read_to_string(&mut stderr)
        .expect("read stderr");

    assert!(
        stderr.contains("watcher initial sync"),
        "the exit must name a watcher sync as the cause; stderr was:\n{stderr}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
