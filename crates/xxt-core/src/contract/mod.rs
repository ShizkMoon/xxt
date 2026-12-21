//! 契约入口：当前只导出 v2 命令面契约（`contract::v2`）。
//!
//! 旧 v1 契约模块与手写 JSON Schema 已删除；旧错误类别 `ErrorType` 迁到 `v2::error`，
//! 这里保留 `contract::ErrorType` 路径，供内核的类别与退出码映射使用。

pub mod v2;

pub use v2::ErrorType;
