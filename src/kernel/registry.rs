//! 命令注册表：唯一清单。manifest 与 `schema <id>` 都从这里的注册项派生（设计 §5.6）。
//!
//! 注册表构造后只读：每个注册项在构造时编译一次输入 JSON Schema 校验器，dispatcher 每次
//! 调用只需查表。没有全局可变状态；`Registry` 由调用方显式持有。
//!
//! 内置命令只有 `manifest` 与 `schema`；能力包通过 [`Registry::builtin_with`] 追加命令，
//! 或通过 [`Registry::from_commands`] 自建集合。构造时按 id 排序并拒绝重复 id，因此 manifest
//! 顺序稳定、`schema <id>` 可查任意已注册命令。通用控制命令（`run.status` / `run.resume` /
//! `events.wait` / `temp.clean`）由 `packs::control` 提供；`temp.clean` 的保护集从
//! challenge / run checkpoint / write_intents / study claim 现算。

use schemars::JsonSchema;
use serde::Deserialize;
use xxt_core::contract::v2::manifest::{Effect, Manifest, Scope};
use xxt_core::contract::v2::schema::SchemaDoc;
use xxt_core::contract::v2::SchemaDocVersion;

use crate::kernel::command::{BoxFuture, Command, CommandMeta, CommandSpec, TypedCommand};
use crate::kernel::dispatcher::Context;
use crate::kernel::error::KernelError;

/// 注册表构造失败：schema 编译不了或命令 id 重复。
#[derive(Debug, thiserror::Error)]
pub enum RegistryError {
    #[error("命令 {command} 的输入 schema 无法编译：{message}")]
    ArgsSchema {
        command: &'static str,
        message: String,
    },
    #[error("重复的命令 id：{0}")]
    DuplicateId(&'static str),
}

impl From<RegistryError> for KernelError {
    fn from(err: RegistryError) -> Self {
        KernelError::internal(err.to_string())
    }
}

pub(crate) struct Entry {
    pub(crate) command: Box<dyn Command>,
    pub(crate) args_validator: jsonschema::Validator,
}

/// 已注册命令的只读集合，按命令 id 排序。
pub struct Registry {
    entries: Vec<Entry>,
}

fn builtin_commands() -> Vec<Box<dyn Command>> {
    vec![
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "manifest",
                cli: &["manifest"],
                summary: "列出全部命令与元数据（xxt.manifest/v1）",
                scope: Scope::Read,
                requires_profile: false,
                effect: Effect::Read,
                idempotent: true,
                durable: false,
                pauses: &[],
            },
            manifest_handler,
        )),
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "schema",
                cli: &["schema"],
                summary: "输出指定命令的输入与输出 JSON Schema（xxt.schema/v1）",
                scope: Scope::Read,
                requires_profile: false,
                effect: Effect::Read,
                idempotent: true,
                durable: false,
                pauses: &[],
            },
            schema_handler,
        )),
    ]
}

impl Registry {
    /// 全部内置命令。顺序在构造时按 id 归一，manifest 输出稳定。
    pub fn builtin() -> Result<Self, RegistryError> {
        Self::builtin_with(Vec::new())
    }

    /// 内置命令加上若干 pack 的命令。可以传入 `pack_a.into_iter().chain(pack_b)` 合并多个包；
    /// 与内置命令或彼此之间重复的命令 id 在构造时返回 [`RegistryError::DuplicateId`]。
    /// 合并后仍按 id 排序，manifest 输出稳定。
    pub fn builtin_with<I>(extra: I) -> Result<Self, RegistryError>
    where
        I: IntoIterator<Item = Box<dyn Command>>,
    {
        let mut commands = builtin_commands();
        commands.extend(extra);
        Self::from_commands(commands)
    }

    /// 从任意命令集合构造注册表（不含内置命令；测试与自定义组合用）。构造时编译每条命令的输入 schema 校验器。
    pub fn from_commands(mut commands: Vec<Box<dyn Command>>) -> Result<Self, RegistryError> {
        commands.sort_by_key(|command| command.spec().id());
        for pair in commands.windows(2) {
            let (left, right) = (&pair[0], &pair[1]);
            if left.spec().id() == right.spec().id() {
                return Err(RegistryError::DuplicateId(left.spec().id()));
            }
        }
        let mut entries = Vec::with_capacity(commands.len());
        for command in commands {
            let spec = command.spec();
            let args_validator = jsonschema::validator_for(spec.args_schema()).map_err(|err| {
                RegistryError::ArgsSchema {
                    command: spec.id(),
                    message: err.to_string(),
                }
            })?;
            entries.push(Entry {
                command,
                args_validator,
            });
        }
        Ok(Self { entries })
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn lookup(&self, id: &str) -> Option<&CommandSpec> {
        self.entries
            .iter()
            .find(|entry| entry.command.spec().id() == id)
            .map(|entry| entry.command.spec())
    }

    pub(crate) fn entry(&self, id: &str) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|entry| entry.command.spec().id() == id)
    }

    /// `xxt.manifest/v1`：按注册项派生，不手写第二份清单。
    pub fn manifest(&self) -> Manifest {
        Manifest {
            schema_version: xxt_core::contract::v2::ManifestVersion,
            commands: self
                .entries
                .iter()
                .map(|entry| entry.command.spec().manifest_command())
                .collect(),
        }
    }

    /// `xxt.schema/v1`：指定命令的输入与输出 JSON Schema；未知 id 返回 `None`。
    pub fn schema(&self, id: &str) -> Option<SchemaDoc> {
        let spec = self.lookup(id)?;
        Some(SchemaDoc {
            schema_version: SchemaDocVersion,
            id: spec.id().to_string(),
            args: spec.args_schema().clone(),
            output: spec.output_schema().clone(),
        })
    }
}

/// `manifest` 的输入：无参数；多给任何字段都是输入错误。
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ManifestArgs {}

/// `schema` 的输入：命令 id。非空由 schema 的 `minLength` 约束，未知 id 由 handler 拒绝。
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SchemaArgs {
    #[schemars(length(min = 1))]
    id: String,
}

fn manifest_handler<'a>(
    ctx: &'a mut Context,
    registry: &'a Registry,
    args: ManifestArgs,
) -> BoxFuture<'a, Result<Manifest, KernelError>> {
    Box::pin(async move { manifest_handler_async(ctx, registry, args).await })
}

async fn manifest_handler_async(
    _ctx: &mut Context,
    registry: &Registry,
    _args: ManifestArgs,
) -> Result<Manifest, KernelError> {
    Ok(registry.manifest())
}

fn schema_handler<'a>(
    ctx: &'a mut Context,
    registry: &'a Registry,
    args: SchemaArgs,
) -> BoxFuture<'a, Result<SchemaDoc, KernelError>> {
    Box::pin(async move { schema_handler_async(ctx, registry, args).await })
}

async fn schema_handler_async(
    _ctx: &mut Context,
    registry: &Registry,
    args: SchemaArgs,
) -> Result<SchemaDoc, KernelError> {
    registry
        .schema(&args.id)
        .ok_or_else(|| KernelError::unknown_command(&args.id))
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;

    #[test]
    fn builtin_registry_has_manifest_and_schema_and_no_stubs() {
        let registry = Registry::builtin().unwrap();
        let manifest = registry.manifest();
        let ids: Vec<&str> = manifest
            .commands
            .iter()
            .map(|command| command.id.as_str())
            .collect();
        assert_eq!(ids, vec!["manifest", "schema"]);
    }

    #[test]
    fn manifest_rows_carry_all_designed_metadata() {
        let registry = Registry::builtin().unwrap();
        let manifest = registry.manifest();
        assert_eq!(
            serde_json::to_value(&manifest).unwrap()["schema_version"],
            "xxt.manifest/v1"
        );
        for row in &manifest.commands {
            assert!(!row.cli.is_empty(), "{} 缺 cli 路径", row.id);
            assert_eq!(row.cli.join(" ").replace(' ', "."), row.id);
            assert!(!row.summary.is_empty());
            assert_eq!(row.scope, Scope::Read);
            assert!(!row.requires_profile);
            assert_eq!(row.effect, Effect::Read);
            assert!(row.idempotent);
            assert!(!row.durable);
            assert!(row.pauses.is_empty());
            assert_eq!(row.args.command, row.id);
            assert_eq!(row.output.command, row.id);
        }
    }

    #[test]
    fn schema_doc_is_derived_from_the_registered_types() {
        let registry = Registry::builtin().unwrap();
        let doc = registry.schema("schema").expect("schema 命令存在");
        assert_eq!(
            serde_json::to_value(&doc).unwrap()["schema_version"],
            "xxt.schema/v1"
        );
        let args = &doc.args;
        assert_eq!(args["type"], "object");
        assert_eq!(args["additionalProperties"], false);
        assert!(args["properties"]["id"]["minLength"] == 1);
        assert!(registry.schema("missing").is_none());

        let manifest_doc = registry.schema("manifest").unwrap();
        assert_eq!(
            manifest_doc.output["properties"]["schema_version"]["const"],
            "xxt.manifest/v1"
        );
        assert_eq!(manifest_doc.args["type"], "object");
        assert_eq!(manifest_doc.args["additionalProperties"], false);
        assert!(
            manifest_doc
                .args
                .get("properties")
                .and_then(|properties| properties.as_object())
                .is_none_or(|properties| properties.is_empty()),
            "manifest 无参数：properties 省略或为空"
        );
    }

    #[test]
    fn duplicate_ids_are_rejected() {
        let meta = CommandMeta {
            id: "manifest",
            cli: &["manifest"],
            summary: "重复",
            scope: Scope::Read,
            requires_profile: false,
            effect: Effect::Read,
            idempotent: true,
            durable: false,
            pauses: &[],
        };
        fn handler<'a>(
            _ctx: &'a mut Context,
            _registry: &'a Registry,
            _args: ManifestArgs,
        ) -> BoxFuture<'a, Result<Value, KernelError>> {
            Box::pin(async { Ok(json!({})) })
        }
        let commands: Vec<Box<dyn Command>> = vec![
            Box::new(TypedCommand::new(meta, handler)),
            Box::new(TypedCommand::new(meta, handler)),
        ];
        let err = Registry::from_commands(commands).err().unwrap();
        assert!(matches!(err, RegistryError::DuplicateId("manifest")));
    }
}
