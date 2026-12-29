//! xxt-core：纯契约库。
//!
//! 边界（architecture.md §4.2）：只放契约类型、纯校验与版本/错误映射；
//! 不引入 tokio、reqwest、rusqlite、clap、`std::fs`、`std::net` 等 IO 依赖。
//! 文件访问（artifact 探测与哈希）由运行时在契约层之外完成。

#![forbid(unsafe_code)]

pub mod contract;
