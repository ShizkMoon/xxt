//! v2 `study` pack：课程任务点推进、quiz 停顿/认领/提交与素材物化（设计 §5.1–§5.3、
//! §5.5–§5.8、§6 行 13–18）。
//!
//! 子系统边界：
//! - `state`：`StudyState` checkpoint 形状、任务点类型与 quiz 策略（纯函数）；
//! - `worker`：`run_study` 执行器（视频/音频上报链、文档/阅读 fail-closed、quiz 物化）；
//! - `quiz`：`study.answer` 提交状态机、`failed(WriteUnknown)` 只读回查；
//! - `commands`：六条命令的 manifest 定义与 handler。

mod captcha;
pub mod commands;
pub mod quiz;
pub mod state;
pub mod worker;

use crate::kernel::command::Command;

pub use commands::resume_run;
pub use quiz::resume_study_run;
pub use worker::{
    RandomSource, RecordingSleeper, Sleeper, StudyOptions, ThreadRandom, TokioSleeper, run_study,
    run_study_with,
};

/// study pack 的全部 6 条命令。
pub fn commands() -> Vec<Box<dyn Command>> {
    commands::commands()
}
