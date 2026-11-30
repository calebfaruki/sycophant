use std::future::Future;
use std::time::Duration;

use tokio::time::sleep;
use tracing::{error, warn};

pub async fn run_watcher_forever<F, Fut, E>(name: &'static str, mut f: F) -> !
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), E>>,
    E: std::fmt::Display,
{
    let mut delay = Duration::from_secs(1);
    let max_delay = Duration::from_secs(30);
    loop {
        match f().await {
            Ok(()) => warn!(watcher = %name, "returned Ok unexpectedly; restarting"),
            Err(e) => error!(
                watcher = %name,
                error = %e,
                delay_secs = delay.as_secs(),
                "errored; restarting after backoff",
            ),
        }
        sleep(delay).await;
        delay = (delay * 2).min(max_delay);
    }
}

pub fn spawn_watcher_task<F, Fut, E>(name: &'static str, f: F) -> tokio::task::JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), E>> + Send,
    E: std::fmt::Display + Send,
{
    tokio::spawn(async move {
        run_watcher_forever(name, f).await;
    })
}

pub async fn spawn_and_await_ready<T, F, Fut, E>(
    task_name: &'static str,
    subject: &'static str,
    client: kube::Client,
    namespace: String,
    table: T,
    watch_fn: F,
) -> Result<(), String>
where
    T: Clone + Send + 'static,
    F: Fn(kube::Client, String, T, tokio::sync::watch::Sender<bool>) -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), E>> + Send,
    E: std::fmt::Display + Send,
{
    let (ready_tx, mut ready_rx) = tokio::sync::watch::channel(false);
    spawn_watcher_task(task_name, move || {
        watch_fn(
            client.clone(),
            namespace.clone(),
            table.clone(),
            ready_tx.clone(),
        )
    });

    let synced = tokio::time::timeout(Duration::from_secs(10), ready_rx.wait_for(|&v| v))
        .await
        .is_ok();
    if synced {
        tracing::info!("{} watcher initial sync complete", subject);
        Ok(())
    } else {
        Err(format!(
            "{subject} watcher initial sync did not complete within 10s"
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;
    use tokio::time::Duration as TokioDuration;

    #[tokio::test(start_paused = true)]
    async fn run_watcher_forever_restarts_on_error() {
        let calls = Arc::new(AtomicU64::new(0));
        let calls_inner = calls.clone();

        let task = tokio::spawn(async move {
            run_watcher_forever("test", move || {
                let calls = calls_inner.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Err::<(), _>("synthetic error")
                }
            })
            .await
        });

        tokio::time::sleep(TokioDuration::from_secs(30)).await;

        task.abort();
        assert!(
            calls.load(Ordering::SeqCst) >= 4,
            "expected at least 4 restarts within 30s, got {}",
            calls.load(Ordering::SeqCst),
        );
    }

    #[tokio::test(start_paused = true)]
    async fn run_watcher_forever_restarts_on_ok() {
        let calls = Arc::new(AtomicU64::new(0));
        let calls_inner = calls.clone();

        let task = tokio::spawn(async move {
            run_watcher_forever("test", move || {
                let calls = calls_inner.clone();
                async move {
                    calls.fetch_add(1, Ordering::SeqCst);
                    Ok::<(), &'static str>(())
                }
            })
            .await
        });

        tokio::time::sleep(TokioDuration::from_secs(10)).await;

        task.abort();
        assert!(
            calls.load(Ordering::SeqCst) >= 2,
            "Ok returns must still trigger restart, got {} calls",
            calls.load(Ordering::SeqCst),
        );
    }

    #[tokio::test(start_paused = true)]
    async fn spawn_watcher_task_drives_loop() {
        let calls = Arc::new(AtomicU64::new(0));
        let calls_inner = calls.clone();

        let handle = spawn_watcher_task("test", move || {
            let calls = calls_inner.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                Err::<(), _>("synthetic error")
            }
        });

        tokio::time::sleep(TokioDuration::from_secs(30)).await;
        handle.abort();
        assert!(
            calls.load(Ordering::SeqCst) >= 4,
            "expected at least 4 restarts within 30s, got {}",
            calls.load(Ordering::SeqCst),
        );
    }
}
