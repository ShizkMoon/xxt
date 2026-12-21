//! MCP 工具清单：由内核注册表 / 远程 manifest 派生，不另写命令清单。
//!
//! 工具名把命令 id 的点替换为下划线并加 `xxt_` 前缀（如 `xxt_account_login`），
//! 描述保留原命令 id，输入 schema 复用命令的 args JSON Schema。

use serde_json::{json, Map, Value};
use xxt_core::contract::v2::manifest::Effect;

use crate::kernel::error::KernelError;
use crate::kernel::registry::Registry;

/// 工具名前缀：避免与客户端内置工具冲突，并保持名称稳定唯一。
pub(crate) const TOOL_PREFIX: &str = "xxt_";

/// 一条 MCP 工具的只读描述。
#[derive(Debug, Clone)]
pub(crate) struct Tool {
    pub(crate) command_id: String,
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) input_schema: Value,
    pub(crate) annotations: Value,
}

impl Tool {
    /// 从 manifest 行与 args schema 构造工具；不伪造未提供的字段。
    pub(crate) fn new(
        id: &str,
        summary: &str,
        effect: Effect,
        idempotent: bool,
        args_schema: &Value,
    ) -> Self {
        Self {
            command_id: id.to_string(),
            name: tool_name(id),
            description: format!("{summary}（命令 id: {id}）"),
            input_schema: normalize_input_schema(args_schema),
            annotations: json!({
                "readOnlyHint": matches!(effect, Effect::Read),
                "destructiveHint": matches!(effect, Effect::Write),
                "idempotentHint": idempotent,
            }),
        }
    }

    fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
            "annotations": self.annotations,
        })
    }
}

/// 命令 id → 工具名：点转下划线，加 `xxt_` 前缀。
pub(crate) fn tool_name(id: &str) -> String {
    format!("{TOOL_PREFIX}{}", id.replace('.', "_"))
}

/// 工具集合：名称唯一，按 manifest 顺序输出。
pub(crate) struct Catalog {
    tools: Vec<Tool>,
}

impl Catalog {
    pub(crate) fn new(tools: Vec<Tool>) -> Result<Self, KernelError> {
        let mut names = std::collections::HashSet::with_capacity(tools.len());
        for tool in &tools {
            if !names.insert(tool.name.as_str()) {
                return Err(KernelError::internal(format!(
                    "MCP 工具名重复：{}",
                    tool.name
                )));
            }
        }
        Ok(Self { tools })
    }

    /// 本机清单：直接来自注册表（与 `xxt manifest` 的 30 条一致）。
    pub(crate) fn from_registry(registry: &Registry) -> Result<Self, KernelError> {
        let manifest = registry.manifest();
        let mut tools = Vec::with_capacity(manifest.commands.len());
        for command in &manifest.commands {
            let spec = registry
                .lookup(&command.id)
                .ok_or_else(|| KernelError::internal(format!("注册表缺少命令：{}", command.id)))?;
            tools.push(Tool::new(
                &command.id,
                &command.summary,
                command.effect,
                command.idempotent,
                spec.args_schema(),
            ));
        }
        Self::new(tools)
    }

    /// 工具名 → 命令 id；从已加载的清单解析，不再按本地注册表过滤。
    pub(crate) fn command_id(&self, tool_name: &str) -> Option<&str> {
        self.tools
            .iter()
            .find(|tool| tool.name == tool_name)
            .map(|tool| tool.command_id.as_str())
    }

    pub(crate) fn to_tools_json(&self) -> Value {
        Value::Array(self.tools.iter().map(Tool::to_json).collect())
    }
}

/// 把命令参数 schema 规整成合法的 `type: object` 工具输入 schema，禁止未知字段。
fn normalize_input_schema(raw: &Value) -> Value {
    let mut object = match raw.as_object() {
        Some(object) => object.clone(),
        None => Map::new(),
    };
    match object.get("type").and_then(Value::as_str) {
        Some("object") => {}
        _ => {
            object.insert("type".to_string(), json!("object"));
        }
    }
    if !object
        .get("properties")
        .is_some_and(|properties| properties.is_object())
    {
        object.insert("properties".to_string(), json!({}));
    }
    object.insert("additionalProperties".to_string(), json!(false));
    Value::Object(object)
}
