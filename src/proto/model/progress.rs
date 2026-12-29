//! 进度模型：完成数与总数归一化及剩余量计算。

use serde::Serialize;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub done: u32,
    pub total: u32,
}

impl Progress {
    pub fn new(done: u32, total: u32) -> Self {
        Self { done, total }
    }

    pub fn left(self) -> u32 {
        self.total.saturating_sub(self.done)
    }
}
