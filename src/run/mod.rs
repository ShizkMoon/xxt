//! run 层：真正发请求之前的编排（闸门、任务池接线）。
//!
//! A3 只有 `gate` 与它用的 `clock`：端点分类在 `crate::proto::class`，节奏与退避在这里。

pub mod clock;
pub mod gate;
