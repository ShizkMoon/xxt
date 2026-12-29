//! 命令契约：元数据、输入输出 Schema、处理函数与依赖声明。

use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;

use schemars::JsonSchema;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use xxt_core::contract::v2::manifest::{
    Effect, ManifestCommand, PauseKind, SchemaPart, SchemaRef, Scope,
};

use crate::kernel::dispatcher::Context;
use crate::kernel::error::KernelError;
use crate::kernel::registry::Registry;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandMeta {
    pub id: &'static str,
    pub cli: &'static [&'static str],
    pub summary: &'static str,
    pub scope: Scope,
    pub requires_profile: bool,
    pub effect: Effect,
    pub idempotent: bool,
    pub durable: bool,
    pub pauses: &'static [PauseKind],
}

pub fn schema_for<T: JsonSchema>() -> Value {
    schemars::schema_for!(T).as_value().clone()
}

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

pub type Handler<A, O> = Arc<
    dyn for<'a> Fn(&'a mut Context, &'a Registry, A) -> BoxFuture<'a, Result<O, KernelError>>
        + Send
        + Sync,
>;

pub trait Command: Send + Sync {
    fn spec(&self) -> &CommandSpec;

    fn invoke<'a>(
        &'a self,
        ctx: &'a mut Context,
        registry: &'a Registry,
        args: Value,
    ) -> BoxFuture<'a, Result<Value, KernelError>>;
}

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
    pub fn new<F>(meta: CommandMeta, handler: F) -> Self
    where
        F: for<'a> Fn(&'a mut Context, &'a Registry, A) -> BoxFuture<'a, Result<O, KernelError>>
            + Send
            + Sync
            + 'static,
    {
        Self::from_handler(meta, Arc::new(handler))
    }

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
