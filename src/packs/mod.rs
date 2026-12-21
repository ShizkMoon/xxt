//! v2 能力包：按 profile / 账号与挑战拆分，命令集合由各包 `commands()` 暴露。

pub mod account;
pub mod answer;
pub mod captcha;
pub mod control;
pub mod library;
pub mod study;

use crate::kernel::command::Command;

/// account + captcha + library + answer + study + control 六个包的全部命令，供后续 CLI / HTTP 一次注册。
pub fn commands() -> Vec<Box<dyn Command>> {
    let mut commands = account::commands();
    commands.extend(captcha::commands());
    commands.extend(library::commands());
    commands.extend(answer::commands());
    commands.extend(study::commands());
    commands.extend(control::commands());
    commands
}
