use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::Duration;

use crate::cli::ConnectCmd;
use crate::commands::command::find_tenant_ns;
use crate::commands::common::{ok, step, wait_for, warn};
use crate::runner::{run_output, run_passthrough, run_silent};

const HEADSCALE_USER: &str = "sysadmin";
fn local_port() -> u16 {
    std::env::var("SYCO_HEADSCALE_PORT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8080)
}

pub(crate) fn run(cmd: ConnectCmd) -> Result<(), String> {
    let ns = find_tenant_ns(&cmd.tenant, None)?;

    step("Joining the tailnet");
    if !run_silent("tailscale", &["version"]) {
        warn("tailscale CLI not found — install Tailscale and retry");
        return Err("tailscale CLI not found on this host".into());
    }
    ok("tailscale CLI present");

    wait_for("headscale Available", 180, || {
        run_silent(
            "kubectl",
            &[
                "wait",
                "--for=condition=Available",
                "--timeout=5s",
                "-n",
                &ns,
                "deploy/headscale",
            ],
        )
    })?;

    let port = local_port();

    let _ = run_silent(
        "sh",
        &[
            "-c",
            &format!("lsof -ti tcp:{port} | while read pid; do kill \"$pid\" 2>/dev/null; done"),
        ],
    );
    let forward_str = format!("{port}:8080");
    let port_forward = start_port_forward(&ns, &forward_str)?;
    sleep(Duration::from_secs(2));

    let result = do_tailnet_join(&ns);

    drop(port_forward);

    result
}

fn do_tailnet_join(ns: &str) -> Result<(), String> {
    step("Minting pre-auth key");
    let key = create_preauthkey(ns)?;
    ok("pre-auth key minted");

    let keyfile = crate::commands::sysadmin::TempFile::new("authkey", &key)?;
    let keyfile_path = keyfile.path();

    step("Joining tailscale to the headscale server");
    let _ = run_passthrough("sudo", &["tailscale", "logout"]);

    let login_server = format!("http://localhost:{}", local_port());
    let auth_key = format!("file:{keyfile_path}");
    run_passthrough(
        "sudo",
        &[
            "tailscale",
            "up",
            "--reset",
            &format!("--login-server={login_server}"),
            &format!("--auth-key={auth_key}"),
            "--force-reauth",
            "--timeout=30s",
        ],
    )?;
    ok("tailscale up succeeded");

    drop(keyfile);

    eprintln!("\n\x1b[1;32m==> Connected.\x1b[0m This host has joined the tenant tailnet.");
    Ok(())
}

fn create_preauthkey(ns: &str) -> Result<String, String> {
    let _ = run_output(
        "kubectl",
        &[
            "exec",
            "-n",
            ns,
            "deploy/headscale",
            "--",
            "headscale",
            "users",
            "create",
            HEADSCALE_USER,
        ],
    );

    let users_json = run_output(
        "kubectl",
        &[
            "exec",
            "-n",
            ns,
            "deploy/headscale",
            "--",
            "headscale",
            "users",
            "list",
            "-o",
            "json",
        ],
    )?;
    let users: serde_json::Value = serde_json::from_str(&users_json)
        .map_err(|e| format!("failed to parse headscale users: {e}"))?;
    let user_id = users
        .as_array()
        .into_iter()
        .flatten()
        .find(|u| u["name"].as_str() == Some(HEADSCALE_USER))
        .and_then(|u| {
            u["id"]
                .as_u64()
                .or_else(|| u["id"].as_str().and_then(|s| s.parse().ok()))
        })
        .ok_or_else(|| format!("headscale user {HEADSCALE_USER} has no id"))?;

    let key_output = run_output(
        "kubectl",
        &[
            "exec",
            "-n",
            ns,
            "deploy/headscale",
            "--",
            "headscale",
            "preauthkeys",
            "create",
            "-u",
            &user_id.to_string(),
            "-e",
            "24h",
        ],
    )?;

    let key = key_output
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(|l| l.trim().to_string())
        .ok_or_else(|| "headscale preauthkeys create returned no key".to_string())?;
    Ok(key)
}

fn start_port_forward(ns: &str, port_map: &str) -> Result<Child, String> {
    Command::new("sh")
        .args([
            "-c",
            &format!(
                "while true; do kubectl port-forward -n {ns} svc/headscale {port_map} --address 127.0.0.1 2>/dev/null; sleep 1; done"
            ),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed to start port-forward: {e}"))
}
