//! 异步等待缝：长轮询（`events wait`）与后台心跳在测试里注入不真睡的实现。
//!
//! `Context` 持有可选的 [`Waiter`]；命令未注入时用 [`TokioWaiter`] 真等。

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

/// 装箱 future：与 `kernel::command::BoxFuture` 同形，单独定义避免模块循环依赖。
pub type WaitFuture<'a> = Pin<Box<dyn Future<Output = ()> + Send + 'a>>;

/// 等待一段时间的注入点。
pub trait Waiter: Send + Sync {
    fn wait<'a>(&'a self, duration: Duration) -> WaitFuture<'a>;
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
}
