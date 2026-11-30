use std::collections::HashMap;

use proto_common::tool_result_frame::Frame;
use proto_common::{ToolOutcome, ToolResultFrame};
use shared::scrub::ScrubSet;
use tokio_util::sync::CancellationToken;

pub struct CommandResult {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
    pub terminated_by_signal: Option<i32>,
}

pub(crate) fn spawn_reader<R>(handle: Option<R>) -> tokio::task::JoinHandle<Vec<u8>>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        if let Some(mut h) = handle {
            let _ = h.read_to_end(&mut buf).await;
        }
        buf
    })
}

struct GroupKill(Option<nix::unistd::Pid>);

impl GroupKill {
    fn new(child: &tokio::process::Child) -> Self {
        Self(child.id().map(|id| nix::unistd::Pid::from_raw(id as i32)))
    }

    fn kill(&mut self) {
        if let Some(pgid) = self.0.take() {
            let _ = nix::sys::signal::killpg(pgid, nix::sys::signal::Signal::SIGKILL);
        }
    }
}

impl Drop for GroupKill {
    fn drop(&mut self) {
        self.kill();
    }
}

pub(crate) async fn run_supervised_child(
    mut cmd: tokio::process::Command,
    cancel: &CancellationToken,
    timeout: Option<std::time::Duration>,
) -> Result<CommandResult, std::io::Error> {
    use std::os::unix::process::ExitStatusExt;

    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.process_group(0);
    let mut child = cmd.spawn()?;
    let mut group = GroupKill::new(&child);

    let stdout_task = spawn_reader(child.stdout.take());
    let stderr_task = spawn_reader(child.stderr.take());

    enum Outcome {
        Exited(std::process::ExitStatus),
        Killed(Option<std::process::ExitStatus>),
        TimedOut,
    }

    let deadline = async {
        match timeout {
            Some(d) => tokio::time::sleep(d).await,
            None => std::future::pending::<()>().await,
        }
    };

    let outcome = tokio::select! {
        biased;
        _ = cancel.cancelled() => {
            group.kill();
            Outcome::Killed(child.wait().await.ok())
        }
        _ = deadline => {
            group.kill();
            let _ = child.wait().await;
            Outcome::TimedOut
        }
        res = child.wait() => Outcome::Exited(res?),
    };
    group.kill();

    let stdout = String::from_utf8_lossy(&stdout_task.await.unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_task.await.unwrap_or_default()).into_owned();

    Ok(match outcome {
        Outcome::Exited(status) => CommandResult {
            stdout,
            stderr,
            exit_code: status.code().unwrap_or(-1),
            terminated_by_signal: status.signal(),
        },
        Outcome::Killed(status) => CommandResult {
            stdout,
            stderr,
            exit_code: -1,
            terminated_by_signal: status.and_then(|s| s.signal()).or(Some(9)),
        },
        Outcome::TimedOut => CommandResult {
            stdout: String::new(),
            stderr: format!(
                "command timed out after {}s",
                timeout.map(|d| d.as_secs()).unwrap_or(0)
            ),
            exit_code: -1,
            terminated_by_signal: None,
        },
    })
}

pub const TOOLSET_DISPATCH: &str = "/etc/toolset/dispatch";

pub fn compose_dispatch_command(
    tool_name: &str,
    args: &HashMap<String, String>,
    working_dir: &str,
) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(TOOLSET_DISPATCH);
    cmd.arg(tool_name);
    cmd.current_dir(working_dir);
    for (env_name, val) in args {
        cmd.env(env_name, val);
    }
    cmd
}

pub async fn stream_frames(
    mut cmd: tokio::process::Command,
    cancel: &CancellationToken,
    timeout: Option<std::time::Duration>,
    scrub: &ScrubSet,
    image_root: &std::path::Path,
    tx: tokio::sync::mpsc::Sender<ToolResultFrame>,
) {
    use tokio::io::AsyncBufReadExt;

    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::piped());
    cmd.process_group(0);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = tx
                .send(ToolResultFrame {
                    frame: Some(Frame::Stdout(scrub.apply(&format!("execution error: {e}")))),
                })
                .await;
            let _ = tx
                .send(crate::parts::complete_frame(ToolOutcome::Failed, -1))
                .await;
            return;
        }
    };
    let mut group = GroupKill::new(&child);

    let mut stdout_lines = child
        .stdout
        .take()
        .map(|h| tokio::io::BufReader::new(h).lines());
    let mut stderr_lines = child
        .stderr
        .take()
        .map(|h| tokio::io::BufReader::new(h).lines());
    let mut stdout_open = stdout_lines.is_some();
    let mut stderr_open = stderr_lines.is_some();

    let deadline = async {
        match timeout {
            Some(d) => tokio::time::sleep(d).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(deadline);

    let mut image_error = false;
    let mut aborted = false;
    let mut timed_out = false;
    let mut exited = None;

    while stdout_open || stderr_open {
        tokio::select! {
            biased;
            _ = cancel.cancelled(), if !aborted => {
                group.kill();
                aborted = true;
            }
            _ = &mut deadline, if !aborted => {
                group.kill();
                aborted = true;
                timed_out = true;
            }
            status = child.wait(), if exited.is_none() => {
                group.kill();
                exited = Some(status);
            }
            line = next_line(&mut stdout_lines), if stdout_open => match line {
                Some(l) => {
                    let (frame, err) = crate::parts::stdout_line_frame(&l, scrub, image_root);
                    if err {
                        image_error = true;
                    }
                    if let Some(f) = frame {
                        if tx.send(f).await.is_err() {
                            return;
                        }
                    }
                }
                None => stdout_open = false,
            },
            line = next_line(&mut stderr_lines), if stderr_open => match line {
                Some(l) => {
                    if tx.send(crate::parts::stderr_line_frame(&l, scrub)).await.is_err() {
                        return;
                    }
                }
                None => stderr_open = false,
            },
        }
    }

    let status = match exited {
        Some(status) => status.ok(),
        None => child.wait().await.ok(),
    };
    let exit_code = if aborted {
        -1
    } else {
        status.and_then(|s| s.code()).unwrap_or(-1)
    };

    if timed_out {
        let msg = format!(
            "command timed out after {}s",
            timeout.map(|d| d.as_secs()).unwrap_or(0)
        );
        let _ = tx.send(crate::parts::stderr_line_frame(&msg, scrub)).await;
    }

    let outcome = if aborted && !timed_out {
        ToolOutcome::Canceled
    } else if timed_out || exit_code != 0 || image_error {
        ToolOutcome::Failed
    } else {
        ToolOutcome::Done
    };
    let _ = tx
        .send(crate::parts::complete_frame(outcome, exit_code))
        .await;
}

async fn next_line<R>(lines: &mut Option<tokio::io::Lines<R>>) -> Option<String>
where
    R: tokio::io::AsyncBufRead + Unpin,
{
    match lines {
        Some(l) => l.next_line().await.ok().flatten(),
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    fn argv_strings(cmd: &tokio::process::Command) -> Vec<String> {
        let std_cmd = cmd.as_std();
        std::iter::once(std_cmd.get_program())
            .chain(std_cmd.get_args())
            .map(|s: &OsStr| s.to_string_lossy().into_owned())
            .collect()
    }

    fn env_pairs(cmd: &tokio::process::Command) -> HashMap<String, String> {
        cmd.as_std()
            .get_envs()
            .filter_map(|(k, v)| {
                v.map(|val| {
                    (
                        k.to_string_lossy().into_owned(),
                        val.to_string_lossy().into_owned(),
                    )
                })
            })
            .collect()
    }

    #[test]
    fn compose_runs_dispatch_with_only_the_tool_name_in_the_workspace_dir() {
        let mut args = HashMap::new();
        args.insert("QUERY".into(), "evil".into());
        let cmd = compose_dispatch_command("notion-search", &args, "/workspace");
        assert_eq!(
            argv_strings(&cmd),
            vec!["/etc/toolset/dispatch", "notion-search"]
        );
        assert_eq!(
            cmd.as_std().get_current_dir().map(|p| p.to_str().unwrap()),
            Some("/workspace")
        );
    }

    #[test]
    fn compose_special_chars_pass_verbatim_in_env() {
        let mut args = HashMap::new();
        args.insert("Q".into(), r#"foo"; rm -rf /; #"#.into());
        let cmd = compose_dispatch_command("t", &args, "/w");
        assert_eq!(
            env_pairs(&cmd).get("Q"),
            Some(&r#"foo"; rm -rf /; #"#.to_string())
        );
    }
}
