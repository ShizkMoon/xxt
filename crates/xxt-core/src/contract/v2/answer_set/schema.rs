//! 由契约与题集派生的答案 JSON Schema。

use super::*;

pub(super) const HTML_TAG_PATTERN: &str =
    r"<!--|<!\[CDATA\[|<![A-Za-z]|<\?[A-Za-z]|</?[A-Za-z][A-Za-z0-9:_-]*(?:[\s/][^<>]*)?>";
pub(super) const FORBIDDEN_CONTROL_PATTERN: &str =
    r"[\u0000-\u0008\u000B\u000C\u000E-\u001F\u007F-\u009F\uFEFF]";

pub(super) fn plain_text_schema() -> Value {
    json!({
        "type": "string",
        "minLength": 1,
        "maxLength": MAX_ANSWER_TEXT_CHARS,
        "allOf": [
            { "pattern": "\\S" },
            { "not": { "pattern": FORBIDDEN_CONTROL_PATTERN } },
            { "not": { "pattern": HTML_TAG_PATTERN } }
        ]
    })
}

pub(super) fn payload_schema<T: JsonSchema>() -> Value {
    let mut generator = SchemaSettings::draft2020_12()
        .with(|settings| settings.inline_subschemas = true)
        .into_generator();
    let mut value = generator.subschema_for::<T>().to_value();
    if let Some(object) = value.as_object_mut() {
        object.remove("$schema");
        object.remove("$defs");
        object.insert("additionalProperties".to_owned(), Value::Bool(false));
    }
    value
}

pub(super) fn override_property(schema: &mut Value, property: &str, value: Value) {
    let object = schema
        .as_object_mut()
        .expect("derived payload schema must be an object");
    let properties = object
        .entry("properties")
        .or_insert_with(|| Value::Object(serde_json::Map::new()))
        .as_object_mut()
        .expect("derived payload properties must be an object");
    properties.insert(property.to_owned(), value);
}

pub(super) fn override_properties(schema: &mut Value, properties: Value) {
    for (name, value) in properties
        .as_object()
        .expect("override properties must be an object")
    {
        override_property(schema, name, value.clone());
    }
}

pub(super) fn option_key_item_schema(options: &[QuestionOption]) -> Value {
    let mut keys: Vec<&str> = Vec::new();
    for option in options {
        if !keys.contains(&option.key.as_str()) {
            keys.push(option.key.as_str());
        }
    }
    if keys.is_empty() {
        json!({ "not": {} })
    } else {
        json!({ "type": "string", "enum": keys })
    }
}

pub(super) fn question_item_schema(question: &Question) -> Value {
    let qid = question.qid.as_str();
    let (kind, payload) = match &question.response {
        QuestionResponse::Choice { options } => {
            let mut payload = payload_schema::<ChoiceAnswer>();
            override_property(
                &mut payload,
                "option_keys",
                json!({
                    "type": "array",
                    "minItems": 1,
                    "maxItems": 1,
                    "items": option_key_item_schema(options)
                }),
            );
            ("choice", payload)
        }
        QuestionResponse::MultiChoice { options } => {
            let mut payload = payload_schema::<MultiChoiceAnswer>();
            override_property(
                &mut payload,
                "option_keys",
                json!({
                    "type": "array",
                    "minItems": 1,
                    "items": option_key_item_schema(options),
                    "uniqueItems": true
                }),
            );
            ("multi_choice", payload)
        }
        QuestionResponse::FillBlank { blanks } => ("fill_blank", fill_blank_payload_schema(blanks)),
        QuestionResponse::Judge {} => ("judge", payload_schema::<JudgeAnswer>()),
        QuestionResponse::Text { .. } => ("text", text_payload_schema()),
        QuestionResponse::Composite {} => {
            ("composite", composite_payload_schema(&question.children))
        }
        QuestionResponse::Unsupported { .. } => {
            unreachable!("unsupported questions are handled before item schema generation")
        }
    };

    let mut properties = serde_json::Map::new();
    properties.insert("qid".to_owned(), json!({ "const": qid }));
    properties.insert(kind.to_owned(), payload);
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["qid", kind],
        "properties": properties
    })
}

pub(super) fn fill_blank_payload_schema(blanks: &[BlankSlot]) -> Value {
    let mut payload = payload_schema::<FillBlankAnswer>();
    let blanks_schema = if blanks.is_empty() {
        json!({ "not": {} })
    } else {
        let prefix_items: Vec<Value> = blanks
            .iter()
            .map(|slot| {
                let mut item = payload_schema::<BlankAnswer>();
                override_properties(
                    &mut item,
                    json!({
                        "index": { "type": "integer", "const": slot.index },
                        "text": plain_text_schema()
                    }),
                );
                item
            })
            .collect();
        json!({
            "type": "array",
            "minItems": blanks.len(),
            "maxItems": blanks.len(),
            "prefixItems": prefix_items
        })
    };
    override_property(&mut payload, "blanks", blanks_schema);
    payload
}

pub(super) fn artifact_payload_schema() -> Value {
    let mut schema = payload_schema::<Artifact>();
    override_properties(
        &mut schema,
        json!({
            "path": {
                "type": "string",
                "minLength": 1,
                "pattern": "^(?:/|[A-Za-z]:[\\\\/]|blob:[0-9A-Fa-f]{64}$)"
            },
            "filename": {
                "oneOf": [
                    { "type": "null" },
                    {
                        "type": "string",
                        "minLength": 1,
                        "maxLength": 255,
                        "allOf": [
                            { "pattern": "\\S" },
                            { "pattern": "^[^/\\\\\\u0000-\\u001F\\u007F-\\u009F\\uFEFF]+$" },
                            { "not": { "enum": [".", ".."] } }
                        ]
                    }
                ]
            },
            "mime": {
                "type": "string",
                "minLength": 3,
                "maxLength": 255,
                "pattern": "^[A-Za-z0-9!#$&^_.+-]+/[A-Za-z0-9!#$&^_.+-]+$"
            },
            "sha256": {
                "oneOf": [
                    { "type": "null" },
                    {
                        "type": "string",
                        "pattern": "^[0-9A-Fa-f]{64}$"
                    }
                ]
            }
        }),
    );
    schema
}

pub(super) fn text_payload_schema() -> Value {
    let mut payload = payload_schema::<TextAnswer>();
    override_properties(
        &mut payload,
        json!({
            "text": plain_text_schema(),
            "artifacts": {
                "oneOf": [
                    { "type": "null" },
                    {
                        "type": "array",
                        "items": artifact_payload_schema()
                    }
                ]
            }
        }),
    );
    payload
}

pub(super) fn composite_payload_schema(children: &[Question]) -> Value {
    if !composite_children_supported(children) {
        return json!({ "not": {} });
    }
    let mut properties = serde_json::Map::new();
    let mut required = Vec::with_capacity(children.len());
    for child in children {
        let child_schema = match &child.response {
            QuestionResponse::Choice { options } => option_key_item_schema(options),
            QuestionResponse::MultiChoice { options } => {
                let item = option_key_item_schema(options);
                if item.get("not").is_some() {
                    json!({ "not": {} })
                } else {
                    json!({
                        "type": "array",
                        "minItems": 1,
                        "uniqueItems": true,
                        "items": item
                    })
                }
            }
            QuestionResponse::FillBlank { blanks } => fill_blank_payload_schema(blanks),
            QuestionResponse::Judge {} => json!({ "type": "boolean" }),
            QuestionResponse::Text { .. } => text_payload_schema(),
            _ => json!({ "not": {} }),
        };
        properties.insert(child.qid.clone(), child_schema);
        required.push(Value::String(child.qid.clone()));
    }
    json!({
        "type": "object",
        "additionalProperties": false,
        "required": ["answers"],
        "properties": {
            "answers": {
                "type": "object",
                "additionalProperties": false,
                "required": required,
                "properties": properties
            }
        }
    })
}

pub(super) fn blocked_answer_schema(reason: &str) -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "AnswerSet",
        "description": reason,
        "not": {}
    })
}

/// 生成该题集对应的答案 JSON Schema（draft 2020-12）。
///
/// 题集含 unsupported 题或题型与 raw code 不一致时，schema 明确拒绝所有答案；否则按
/// qid 逐题限定：单选恰好一个、多选非空唯一、填空按槽位顺序、判断为 bool、简答为纯文本，
/// 并拒绝缺失、重复、未知 qid。与 [`validate_answers_with`] 使用同一套边界。
pub fn answer_schema(question_set: &QuestionSet) -> Value {
    if let Some(summary) = unsupported_summary(question_set) {
        return blocked_answer_schema(&format!(
            "question set contains {} unsupported question(s); no answers are accepted",
            summary.unsupported_count
        ));
    }
    for question in &question_set.questions {
        if !response_matches_raw_answer_type(question.raw_answer_type, &question.response) {
            return blocked_answer_schema(
                "question set contains an inconsistent question; no answers are accepted",
            );
        }
    }

    let item_schemas: Vec<Value> = question_set
        .questions
        .iter()
        .map(question_item_schema)
        .collect();
    let answers_schema = if item_schemas.is_empty() {
        json!({ "type": "array", "maxItems": 0 })
    } else {
        let per_question: Vec<Value> = item_schemas
            .iter()
            .map(|item| {
                json!({
                    "contains": item,
                    "minContains": 1,
                    "maxContains": 1
                })
            })
            .collect();
        json!({
            "type": "array",
            "minItems": question_set.questions.len(),
            "maxItems": question_set.questions.len(),
            "items": { "oneOf": item_schemas },
            "allOf": per_question
        })
    };

    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "AnswerSet",
        "type": "object",
        "additionalProperties": false,
        "required": ["schema_version", "answers"],
        "properties": {
            "schema_version": { "const": AnswerSetVersion::AS_STR },
            "answers": answers_schema
        }
    })
}
