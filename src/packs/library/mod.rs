//! v2 `library` pack：课程、资料、作业、题目与资产物化（设计 §6 行 4–11）。

macro_rules! fail {
    ($e:expr $(,)?) => {
        return Err($e)
    };
}
pub mod course;
pub mod homework;
use crate::kernel::command::Command;
pub use crate::packs::shared::media as assets;
pub use crate::packs::shared::media::{
    create_materialize_run, materialize_sync, run_materialize, MaterializeTask,
};
pub use crate::packs::shared::question::build_question_set;
pub fn commands() -> Vec<Box<dyn Command>> {
    let mut commands = course::commands();
    commands.extend(homework::commands());
    commands
}
