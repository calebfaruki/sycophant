use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::runner::run_output;

pub(crate) fn wait_for(
    desc: &str,
    secs: u64,
    mut check: impl FnMut() -> bool,
) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(secs);
    loop {
        if check() {
            ok(desc);
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("timed out after {secs}s waiting for: {desc}"));
        }
        sleep(Duration::from_secs(2));
    }
}

pub(crate) fn step(msg: &str) {
    eprintln!("\n\x1b[1;36m==> {msg}\x1b[0m");
}

pub(crate) fn ok(msg: &str) {
    eprintln!("\x1b[1;32m \u{2713}\x1b[0m {msg}");
}

pub(crate) fn warn(msg: &str) {
    eprintln!("\x1b[1;33m \u{26a0}\x1b[0m {msg}");
}

pub(crate) fn delete_cr(kind: &str, name: &str, namespace: &str) -> Result<bool, String> {
    let result = run_output(
        "kubectl",
        &["delete", kind, name, "-n", namespace, "--ignore-not-found"],
    )?;
    Ok(result.contains("deleted"))
}
