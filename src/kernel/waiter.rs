//! 等待抽象：运行通知与事件等待的最小异步接口。

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use tokio::sync::watch;

pub type WaitFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

pub type EventWaitFuture<'a> = Pin<Box<dyn Future<Output = Duration> + Send + 'a>>;

pub trait Waiter: Send + Sync {
    fn wait<'a>(&'a self, duration: Duration) -> WaitFuture<'a>;

    fn wait_for_event<'a>(
        &'a self,
        duration: Duration,
        events: &'a mut watch::Receiver<u64>,
    ) -> EventWaitFuture<'a> {
        Box::pin(async move {
            let started = std::time::Instant::now();
            let slice = duration.min(Duration::from_millis(100));
            tokio::select! {
                _ = self.wait(slice) => {}
                changed = events.changed() => {
                    if changed.is_err() {
                        self.wait(slice).await;
                    }
                }
            }
            started.elapsed().min(duration)
        })
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct TokioWaiter;

impl Waiter for TokioWaiter {
    fn wait<'a>(&'a self, duration: Duration) -> WaitFuture<'a> {
        Box::pin(async move {
            tokio::time::sleep(duration).await;
        })
    }
}

#[derive(Debug, Default)]
pub struct RecordingWaiter {
    waits: std::sync::Mutex<Vec<Duration>>,
}

impl RecordingWaiter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn waits(&self) -> Vec<Duration> {
        self.waits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Waiter for RecordingWaiter {
    fn wait<'a>(&'a self, duration: Duration) -> WaitFuture<'a> {
        self.waits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(duration);
        Box::pin(async move {})
    }

    fn wait_for_event<'a>(
        &'a self,
        duration: Duration,
        _events: &'a mut watch::Receiver<u64>,
    ) -> EventWaitFuture<'a> {
        self.waits
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(duration);
        Box::pin(async move { duration })
    }
}
