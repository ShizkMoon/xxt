//! 异步等待缝：长轮询（`events wait`）与后台心跳在测试里注入不真睡的实现。
//!
//! `Context` 持有可选的 [`Waiter`]；命令未注入时用 [`TokioWaiter`] 真等。

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use tokio::sync::watch;

/// 装箱 future：与 `kernel::command::BoxFuture` 同形，单独定义避免模块循环依赖。
pub type WaitFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// 等待一段时间或一次事件通知，返回实际消耗的时间。
pub type EventWaitFuture<'a> = Pin<Box<dyn Future<Output = Duration> + Send + 'a>>;

/// 等待一段时间的注入点。
pub trait Waiter: Send + Sync {
    fn wait<'a>(&'a self, duration: Duration) -> WaitFuture<'a>;

    /// 等到 `duration` 到期，或 `events` 收到一次写入通知；返回实际等待时长。
    ///
    /// 默认实现用 `tokio::select!` 阻塞在注入的 `wait` 与 `watch` 通知上，不忙轮询；
    /// 兜底每 100 ms 回查一次，保证跨进程 / 未经通知事件也在 ≤200 ms 内可见。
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

/// 生产默认：`tokio::time::sleep`。
#[derive(Debug, Clone, Copy, Default)]
pub struct TokioWaiter;

impl Waiter for TokioWaiter {
    fn wait<'a>(&'a self, duration: Duration) -> WaitFuture<'a> {
        Box::pin(async move {
            tokio::time::sleep(duration).await;
        })
    }
}

/// 假时钟等待器：不真睡，记录每次等待时长；测试用它驱动长轮询。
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

    /// 假等待器不阻塞：记录请求的等待时长并按完整时长流逝返回，驱动固定步长超时测试。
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
