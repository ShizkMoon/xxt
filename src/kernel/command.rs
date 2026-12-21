//! 命令注册项：元数据、类型派生的 JSON Schema 与类型化 handler（设计 §5.6）。
//!
//! 每条命令只有一个定义点：`CommandMeta`（id / cli / 摘要 / scope / effect / 幂等 / 持久 /
//! 可停顿原因 / 是否需 profile）+ 输入输出类型 + handler。manifest 与 `schema <id>` 都从
//! 这里派生，不存在第二份手写清单。
//!
//! handler 与 `Command::invoke` 返回手写的装箱 future，`Send` 约束保证命令 future 可交给
//! `tokio::spawn` 或 HTTP 服务；不引入 `async-trait` 依赖。

use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use xxt_core::contract::v2::manifest::{
    Effect, ManifestCommand, PauseKind, SchemaPart, SchemaRef, Scope,
};

use crate::kernel::dispatcher::Context;
use crate::kernel::error::KernelError;
use crate::kernel::registry::Registry;

/// 装箱的异步结果；`Send` 约束让调用方可以把命令 future 交给多线程运行时。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 命令元数据。字段与 `xxt.manifest/v1` 的一行一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandMeta {
    /// 点分命令 id（如 `homework.files`）；唯一。
    pub id: &'static str,
    /// CLI argv 词序列（不含程序名，如 `["homework", "files"]`）。
    pub cli: &'static [&'static str],
    /// 一句话摘要。
    pub summary: &'static str,
    /// 所需权限：read / act / admin。
    pub scope: Scope,
    /// 是否必须给出 profile（登录与首登 challenge 例外）。
    pub requires_profile: bool,
    /// 副作用类别：read / materialize / write。
    pub effect: Effect,
    /// 同一输入重复调用是否幂等。
    pub idempotent: bool,
    /// 是否产生 durable run / 长任务。
    pub durable: bool,
    /// durable 命令可能停下来的等待原因。
    pub pauses: &'static [PauseKind],
}

/// 从 Rust 类型派生 JSON Schema 原文（JSON Schema 2020-12）。
///
/// 外层 `contract` 不读盘、不手写 schema：manifest 的 `args` / `output` 与 `schema <id>` 都走这里。
pub fn schema_for<T: JsonSchema>() -> Value {
    schemars::schema_for!(T).as_value().clone()
}

/// 一条命令的静态定义：元数据 + 输入 / 输出 JSON Schema。
#[derive(Debug, Clone)]
pub struct CommandSpec {
    meta: CommandMeta,
    args_schema: Value,
    output_schema: Value,
}

impl CommandSpec {
    pub fn new<A, O>(meta: CommandMeta) -> Self
    where
        A: JsonSchema,
        O: JsonSchema,
    {
        Self {
            meta,
            args_schema: schema_for::<A>(),
            output_schema: schema_for::<O>(),
        }
    }

    pub fn meta(&self) -> &CommandMeta {
        &self.meta
    }

    pub fn id(&self) -> &'static str {
        self.meta.id
    }

    pub fn args_schema(&self) -> &Value {
        &self.args_schema
    }

    pub fn output_schema(&self) -> &Value {
        &self.output_schema
    }

    /// 该命令在 `xxt.manifest/v1` 里的一行；schema 引用指向 `xxt schema <id>` 的对应字段。
    pub fn manifest_command(&self) -> ManifestCommand {
        ManifestCommand {
            id: self.meta.id.to_string(),
            cli: self.meta.cli.iter().map(|word| word.to_string()).collect(),
            summary: self.meta.summary.to_string(),
            scope: self.meta.scope,
            requires_profile: self.meta.requires_profile,
            args: SchemaRef {
                command: self.meta.id.to_string(),
                part: SchemaPart::Args,
            },
            output: SchemaRef {
                command: self.meta.id.to_string(),
                part: SchemaPart::Output,
            },
            effect: self.meta.effect,
            idempotent: self.meta.idempotent,
            durable: self.meta.durable,
            pauses: self.meta.pauses.to_vec(),
        }
    }
}

/// 类型化异步 handler：拿到已按输入类型反序列化的参数，返回输出类型。
///
/// 用闭包或函数构造，例如 `|ctx, registry, args| Box::pin(async move { ... })`；
/// 返回的 future 必须 `Send`。同步逻辑直接在 async 块里执行即可。
pub type Handler<A, O> = Arc<
    dyn for<'a> Fn(&'a mut Context, &'a Registry, A) -> BoxFuture<'a, Result<O, KernelError>>
        + Send
        + Sync,
>;

/// 一条可调用的命令。dispatcher 只依赖这个 trait，不关心参数与输出类型。
pub trait Command: Send + Sync {
    fn spec(&self) -> &CommandSpec;

    /// 调用命令。`args` 已经过 dispatcher 的输入 schema 校验；这里再按类型反序列化。
    /// 返回的 future 是 `Send`，可被 `tokio::spawn` / HTTP 服务直接驱动。
    fn invoke<'a>(
        &'a self,
        ctx: &'a mut Context,
        registry: &'a Registry,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, KernelError>>;
}

/// 把类型化 handler 包成 [`Command`]：负责参数反序列化与输出序列化。
pub struct TypedCommand<A, O> {
    spec: CommandSpec,
    handler: Handler<A, O>,
    _types: PhantomData<fn(A) -> O>,
}

impl<A, O> TypedCommand<A, O>
where
    A: JsonSchema,
    O: JsonSchema,
{
    /// 用 handler 闭包或函数构造命令；`F` 必须对所有借用生命周期都满足 handler 契约。
    pub fn new<F>(meta: CommandMeta, handler: F) -> Self
    where
        F: for<'a> Fn(&'a mut Context, &'a Registry, A) -> BoxFuture<'a, Result<O, KernelError>>
            + Send
            + Sync
            + 'static,
    {
        Self::from_handler(meta, Arc::new(handler))
    }

    /// 用已装箱的 [`Handler`] 构造命令，便于多个命令共享同一个 handler 或动态分发。
    pub fn from_handler(meta: CommandMeta, handler: Handler<A, O>) -> Self {
        Self {
            spec: CommandSpec::new::<A, O>(meta),
            handler,
            _types: PhantomData,
        }
    }
}

impl<A, O> Command for TypedCommand<A, O>
where
    A: DeserializeOwned + JsonSchema + Send + Sync + 'static,
    O: Serialize + JsonSchema + Send + 'static,
{
    fn spec(&self) -> &CommandSpec {
        &self.spec
    }

    fn invoke<'a>(
        &'a self,
        ctx: &'a mut Context,
        registry: &'a Registry,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, KernelError>> {
        Box::pin(async move {
            let typed: A = serde_json::from_value(args).map_err(|err| {
                KernelError::invalid_args(format!(
                    "参数不符合 {} 的输入 schema：{err}",
                    self.spec.id()
                ))
            })?;
            let output = (self.handler)(ctx, registry, typed).await?;
            serde_json::to_value(output).map_err(|err| {
                KernelError::internal(format!("序列化 {} 的输出失败：{err}", self.spec.id()))
            })
        })
    }
}
