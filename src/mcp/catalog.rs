//! MCP 工具目录：命令到工具名映射、描述与输入 Schema。

use serde_json::{Map, Value, json};
use xxt_core::contract::v2::manifest::Effect;

use crate::kernel::error::KernelError;
use crate::kernel::registry::Registry;

pub(crate) const TOOL_PREFIX: &str = "xxt_";

#[derive(Debug, Clone)]
pub(crate) struct Tool {
    pub(crate) command_id: String,
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) input_schema: Value,
    pub(crate) annotations: Value,
}

impl Tool {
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

pub(crate) fn tool_name(id: &str) -> String {
    format!("{TOOL_PREFIX}{}", id.replace('.', "_"))
}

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
