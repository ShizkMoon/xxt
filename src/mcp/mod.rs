//! MCP stdio 服务入口：复用本机或远程命令面，不另建业务实现。

mod catalog;
mod protocol;

use std::sync::Arc;

use serde_json::Value;

use crate::cli::local;
use crate::cli::remote;
use crate::cli::{Cli, CliError};
use crate::kernel::error::KernelError;

use catalog::{Catalog, Tool, tool_name};

pub(crate) const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
pub(crate) const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";
pub(crate) const INSTRUCTIONS: &str = "xxt MCP 服务端：tools/list 列出 xxt 的 Agent 命令，tools/call 直接分发到本机或 --server 远程服务。";

pub async fn run(cli: &Cli) -> Result<(), CliError> {
    if cli.server.is_none() && cli.key_file.is_some() {
        return Err(KernelError::invalid_args("--key-file 需要配合 --server 使用").into());
    }
    let local_services = if cli.server.is_some() {
        remote::build_client(cli)?;
        None
    } else {
        let locations = local::locations(cli)?;
        crate::kernel::store::Store::open(locations.db_file()).map_err(KernelError::from)?;
        Some(local::services(&locations)?)
    };
    let dispatcher = Arc::new(local::dispatcher()?);
    let server = Arc::new(Server {
        cli: Arc::new(cli.clone()),
        dispatcher,
        local_services,
        catalog: tokio::sync::Mutex::new(None),
    });
    match protocol::serve(server).await {
        Ok(()) => Ok(()),
        Err(err) => {
            eprintln!("xxt mcp 终止：{}", err.message());
            Err(CliError::Silent(err.exit_code()))
        }
    }
}

struct Server {
    cli: Arc<Cli>,
    dispatcher: Arc<crate::kernel::dispatcher::Dispatcher>,
    local_services: Option<Arc<crate::services::RuntimeServices>>,
    catalog: tokio::sync::Mutex<Option<Arc<Catalog>>>,
}

impl Server {
    async fn catalog(&self) -> Result<Arc<Catalog>, KernelError> {
        let mut guard = self.catalog.lock().await;
        if let Some(catalog) = guard.as_ref() {
            return Ok(Arc::clone(catalog));
        }
        let loaded = Arc::new(self.load_catalog().await?);
        *guard = Some(Arc::clone(&loaded));
        Ok(loaded)
    }

    async fn load_catalog(&self) -> Result<Catalog, KernelError> {
        if self.cli.server.is_none() {
            return Catalog::from_registry(self.dispatcher.registry());
        }
        let client = remote::build_client(&self.cli)?;
        let manifest = client.manifest().await?;
        let registry = self.dispatcher.registry();
        let mut tools = Vec::with_capacity(manifest.commands.len());
        for command in &manifest.commands {
            let schema = match registry.lookup(&command.id) {
                Some(spec) => spec.args_schema().clone(),
                None => client.schema(&command.id).await?.args,
            };
            tools.push(Tool::new(
                &command.id,
                &command.summary,
                command.effect,
                command.idempotent,
                &schema,
            ));
        }
        Catalog::new(tools)
    }

    async fn tool_id(&self, name: &str) -> Result<Option<String>, KernelError> {
        let catalog = self.catalog().await?;
        Ok(catalog.command_id(name).map(str::to_string))
    }

    fn preflight_remote_args(&self, name: &str, args: &Value) -> Result<(), KernelError> {
        if self.cli.server.is_none() {
            return Ok(());
        }
        if name == tool_name("events.wait") {
            remote::validate_events_wait_args(args)?;
        } else if name == tool_name("run.status") {
            remote::validate_run_status_args(args)?;
        }
        Ok(())
    }

    async fn invoke(&self, id: &str, args: Value) -> Result<Value, KernelError> {
        if self.cli.server.is_none() {
            if let Some(services) = &self.local_services {
                return local::invoke_with_shared_services(
                    &self.cli,
                    id,
                    args,
                    &self.dispatcher,
                    Arc::clone(services),
                )
                .await;
            }
            return local::invoke_with_dispatcher(&self.cli, id, args, &self.dispatcher).await;
        }
        match id {
            "manifest" => {
                ensure_manifest_args(&args)?;
                remote::manifest(&self.cli).await
            }
            "schema" => {
                let schema_id = schema_arg(&args)?;
                remote::schema(&self.cli, &schema_id).await
            }
            _ => remote::command(&self.cli, id, args).await,
        }
    }
}

fn ensure_manifest_args(args: &Value) -> Result<(), KernelError> {
    match args.as_object() {
        Some(map) if map.is_empty() => Ok(()),
        _ => Err(KernelError::invalid_args(
            "参数不符合 manifest 的输入 schema：不接受任何字段",
        )),
    }
}

fn schema_arg(args: &Value) -> Result<String, KernelError> {
    let Some(map) = args.as_object() else {
        return Err(KernelError::invalid_args(
            "参数不符合 schema 的输入 schema：必须是对象",
        ));
    };
    if map.len() != 1 || !map.contains_key("id") {
        return Err(KernelError::invalid_args(
            "参数不符合 schema 的输入 schema：只接受 id",
        ));
    }
    match map.get("id").and_then(Value::as_str) {
        Some(id) if !id.is_empty() => Ok(id.to_string()),
        _ => Err(KernelError::invalid_args(
            "参数不符合 schema 的输入 schema：id 必须是非空字符串",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use xxt_core::contract::v2::manifest::Effect;
    #[test]
    fn schema_normalization_forces_object_and_closed_properties() {
        let tool = Tool::new(
            "demo.cmd",
            "摘要",
            Effect::Write,
            false,
            &json!({"type": "object", "properties": {"x": {"type": "string"}}}),
        );
        assert_eq!(tool.input_schema["type"], "object");
        assert_eq!(tool.input_schema["additionalProperties"], false);
        assert_eq!(tool.annotations["readOnlyHint"], false);
        assert_eq!(tool.annotations["destructiveHint"], true);
        assert_eq!(tool.annotations["idempotentHint"], false);
    }
    #[test]
    fn remote_shortcut_args_are_validated() {
        assert!(ensure_manifest_args(&json!({})).is_ok());
        assert!(ensure_manifest_args(&json!({"x": 1})).is_err());
        assert_eq!(
            schema_arg(&json!({"id": "temp.clean"})).unwrap(),
            "temp.clean"
        );
        for bad in [json!({}), json!({"id": ""}), json!({"id": "x", "extra": 1})] {
            assert!(schema_arg(&bad).is_err(), "{bad}");
        }
    }
}
