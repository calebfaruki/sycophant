use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Mutex;

pub struct Activity {
    pub in_flight: AtomicI64,
    pub completed: AtomicI64,
    pub last_activity: Mutex<Instant>,
}

impl Activity {
    pub fn new() -> Self {
        Self {
            in_flight: AtomicI64::new(0),
            completed: AtomicI64::new(0),
            last_activity: Mutex::new(Instant::now()),
        }
    }

    pub async fn touch(&self) {
        *self.last_activity.lock().await = Instant::now();
    }
}

impl Default for Activity {
    fn default() -> Self {
        Self::new()
    }
}

pub struct ShutdownWatcher {
    activity: Arc<Activity>,
}

impl ShutdownWatcher {
    pub fn new(activity: Arc<Activity>) -> Self {
        Self { activity }
    }

    pub async fn wait(self, keepalive: bool, idle_window: Duration) {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            if self.activity.in_flight.load(Ordering::SeqCst) > 0 {
                continue;
            }
            if !keepalive && self.activity.completed.load(Ordering::SeqCst) >= 1 {
                return;
            }
            if self.activity.last_activity.lock().await.elapsed() >= idle_window {
                return;
            }
        }
    }
}
