//! `xxt mcp`：MCP stdio 服务端（JSON-RPC 2.0，一行一条 JSON）。
//!
//! 无 `--server` 时走本机 CLI 同一装配（dispatcher + Store + RuntimeServices），工具集与
//! `xxt manifest` 的 30 条 Agent 命令一一对应；有 `--server` + key 时复用 [`crate::serve::RemoteClient`]
//! 与现有远程 CLI 路由。stdout 只写协议响应，诊断只写 stderr。

mod catalog;
mod protocol;

use std::sync::Arc;

use serde_json::Value;

use crate::cli::local;
use crate::cli::remote;
use crate::cli::{Cli, CliError};
use crate::kernel::error::KernelError;

use catalog::{tool_name, Catalog, Tool};

/// 支持的 MCP 协议版本（从新到旧）；未匹配时回应最新版本。
pub(crate) const SUPPORTED_PROTOCOL_VERSIONS: &[&str] =
    &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
pub(crate) const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";
/// `initialize` 返回的简短使用说明。
pub(crate) const INSTRUCTIONS: &str = "xxt MCP 服务端：tools/list 列出 xxt 的 Agent 命令，tools/call 直接分发到本机或 --server 远程服务。";

/// 启动 `xxt mcp`：校验远程参数后进入 stdio 协议循环。
pub async fn run(cli: &Cli) -> Result<(), CliError> {
    if cli.server.is_none() && cli.key_file.is_some() {
        return Err(KernelError::invalid_args("--key-file 需要配合 --server 使用").into());
    }
    let local_services = if cli.server.is_some() {
        // 启动即校验 --server / key / --allow-insecure，参数错误走既有 CLI 错误信封。
        remote::build_client(cli)?;
        None
    } else {
        // 本机模式先完成一次 Store 迁移与主密钥初始化，并共享同一套 RuntimeServices。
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
        // 协议开始后 stdout 只写 JSON-RPC 行：运行期 I/O 失败不回流 CLI 错误信封。
        Err(err) => {
            eprintln!("xxt mcp 终止：{}", err.message());
            Err(CliError::Silent(err.exit_code()))
        }
    }
}

struct Server {
    cli: Arc<Cli>,
    dispatcher: Arc<crate::kernel::dispatcher::Dispatcher>,
    local_services: Option<Arc<crate::kernel::services::RuntimeServices>>,
    catalog: tokio::sync::Mutex<Option<Arc<Catalog>>>,
}

impl Server {
    /// 工具清单：本机从注册表派生；远程从 key 可见的 `/v1/manifest` 派生，
    /// schema 取本地注册表（同一命令 id），未知命令再向服务端 `/v1/schema/{id}` 取。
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

    /// 工具名 → 命令 id；从已加载的 Catalog 解析（远程清单可含本地没有的命令）。
    async fn tool_id(&self, name: &str) -> Result<Option<String>, KernelError> {
        let catalog = self.catalog().await?;
        Ok(catalog.command_id(name).map(str::to_string))
    }

    /// 远程专用路由在加载 catalog / 发 HTTP 前先做严格参数校验。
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

    /// 执行一条命令：本机走 CLI dispatcher，远程走现有远程 CLI 路由（保持 HTTP 方法与响应处理）。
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

/// 远程 `manifest` 捷径不经过 dispatcher，这里按同一输入 schema 拒绝任何参数。
fn ensure_manifest_args(args: &Value) -> Result<(), KernelError> {
    match args.as_object() {
        Some(map) if map.is_empty() => Ok(()),
        _ => Err(KernelError::invalid_args(
            "参数不符合 manifest 的输入 schema：不接受任何字段",
        )),
    }
}

/// 远程 `schema` 捷径的输入校验：只允许非空字符串 `id`。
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
    use serde_json::json;
    use xxt_core::contract::v2::manifest::Effect;

    use super::*;

    #[test]
    fn tool_names_are_stable_and_unique() {
        let catalog = Catalog::from_registry(local::dispatcher().unwrap().registry()).unwrap();
        let tools = catalog.to_tools_json();
        let tools = tools.as_array().unwrap();
        assert_eq!(tools.len(), 30);
        let mut names: Vec<&str> = tools
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), 30);
        assert!(names.contains(&"xxt_manifest"));
        assert!(names.contains(&"xxt_account_status"));
        assert!(names.contains(&"xxt_temp_clean"));
        for tool in tools {
            assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
            assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{tool}");
            let name = tool["name"].as_str().unwrap();
            assert!(name.starts_with("xxt_"));
            assert!(!name.contains('.'));
            assert!(tool["annotations"]["readOnlyHint"].is_boolean());
            assert!(tool["annotations"]["idempotentHint"].is_boolean());
            assert!(tool["annotations"]["destructiveHint"].is_boolean());
            assert!(tool.get("outputSchema").is_none());
        }
        let manifest = tools
            .iter()
            .find(|tool| tool["name"] == "xxt_manifest")
            .unwrap();
        assert!(manifest["description"]
            .as_str()
            .unwrap()
            .contains("manifest"));
    }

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
        assert!(schema_arg(&json!({})).is_err());
        assert!(schema_arg(&json!({"id": ""})).is_err());
        assert!(schema_arg(&json!({"id": "x", "extra": 1})).is_err());
    }
}
