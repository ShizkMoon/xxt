//! xxt-proto：学习通协议层。
//!
//! 职责（D2）：类型、端点注册表、HTML/JSON 解析、登录加密、enc 计算、cookie jar、
//! `Transport` 与退避/写不重放/9010 识别策略。
//!
//! 边界：不落盘、不开终端、不自建 socket。对外副作用只有 `tracing` 事件与注入的
//! `Transport`。这条边界靠 crate 依赖方向在编译期成立，删掉它协议层就会长出文件写入
//! 与终端输出，parser 单测要先 mock 一个终端（architecture.md §2.3）。

pub mod class;
pub mod endpoints;
pub mod error;
pub mod fixtures;
pub mod media;
pub mod model;
pub mod parse;
pub mod session;
pub mod transport;

pub use error::ProtoError;
