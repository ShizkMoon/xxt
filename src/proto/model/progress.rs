use serde::Serialize;

/// 「已完成 / 总数」一对。章节任务点、作业进度、截止看板共用这一个形状，
/// 分成三个同构类型只会让调用方多写三次转换。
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
