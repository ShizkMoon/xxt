//! 命令注册表：ID 唯一性、Schema 缓存与内置命令装载。

use schemars::JsonSchema;
use serde::Deserialize;
use xxt_core::contract::v2::SchemaDocVersion;
use xxt_core::contract::v2::manifest::{Effect, Manifest, Scope};
use xxt_core::contract::v2::schema::SchemaDoc;

use crate::kernel::command::{BoxFuture, Command, CommandMeta, CommandSpec, TypedCommand};
use crate::kernel::dispatcher::Context;
use crate::kernel::error::KernelError;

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

pub struct Registry {
    entries: Vec<Entry>,
}

fn builtin_meta(
    id: &'static str,
    cli: &'static [&'static str],
    summary: &'static str,
) -> CommandMeta {
    CommandMeta {
        id,
        cli,
        summary,
        scope: Scope::Read,
        requires_profile: false,
        effect: Effect::Read,
        idempotent: true,
        durable: false,
        pauses: &[],
    }
}

fn builtin_commands() -> Vec<Box<dyn Command>> {
    vec![
        Box::new(TypedCommand::new(
            builtin_meta(
                "manifest",
                &["manifest"],
                "列出全部命令与元数据（xxt.manifest/v1）",
            ),
            manifest_handler,
        )),
        Box::new(TypedCommand::new(
            builtin_meta(
                "schema",
                &["schema"],
                "输出指定命令的输入与输出 JSON Schema（xxt.schema/v1）",
            ),
            schema_handler,
        )),
    ]
}

impl Registry {
    pub fn builtin() -> Result<Self, RegistryError> {
        Self::builtin_with(Vec::new())
    }

    pub fn builtin_with<I>(extra: I) -> Result<Self, RegistryError>
    where
        I: IntoIterator<Item = Box<dyn Command>>,
    {
        let mut commands = builtin_commands();
        commands.extend(extra);
        Self::from_commands(commands)
    }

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
        self.entry(id).map(|entry| entry.command.spec())
    }

    pub(crate) fn entry(&self, id: &str) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|entry| entry.command.spec().id() == id)
    }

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

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ManifestArgs {}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SchemaArgs {
    #[schemars(length(min = 1))]
    id: String,
}

fn manifest_handler<'a>(
    _ctx: &'a mut Context,
    registry: &'a Registry,
    _args: ManifestArgs,
) -> BoxFuture<'a, Result<Manifest, KernelError>> {
    Box::pin(async move { Ok(registry.manifest()) })
}

fn schema_handler<'a>(
    _ctx: &'a mut Context,
    registry: &'a Registry,
    args: SchemaArgs,
) -> BoxFuture<'a, Result<SchemaDoc, KernelError>> {
    Box::pin(async move {
        registry
            .schema(&args.id)
            .ok_or_else(|| KernelError::unknown_command(&args.id))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};
    #[test]
    fn schema_doc_is_derived_from_the_registered_types() {
        let registry = Registry::builtin().unwrap();
        let doc = registry.schema("schema").expect("schema 命令存在");
        assert_eq!(
            serde_json::to_value(&doc).unwrap()["schema_version"],
            "xxt.schema/v1"
        );
        let args = &doc.args;
        assert_eq!(
            (
                args["type"].as_str(),
                args["additionalProperties"].as_bool()
            ),
            (Some("object"), Some(false))
        );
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
        let meta = builtin_meta("manifest", &["manifest"], "重复");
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
        assert!(matches!(
            Registry::from_commands(commands).err().unwrap(),
            RegistryError::DuplicateId("manifest")
        ));
    }
}
