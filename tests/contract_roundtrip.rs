//! 十一份 schema 与 `src/contract` 的一致性（architecture.md §15.1）。
//!
//! 每条用例都成对跑：`jsonschema` 读 `schemas/*.json`，手写类型读同一份 golden。两者必须
//! 同时接受合法实例、同时拒收反例；只要一边松一边紧，就说明文档的字段表与代码分叉了。

use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

use xxt::contract::answer_set::AnswerSet;
use xxt::contract::asset_manifest::AssetManifest;
use xxt::contract::captcha::{CaptchaAnswer, CaptchaChallenge, CaptchaResult};
use xxt::contract::error::ErrorEnvelope;
use xxt::contract::question_set::QuestionSet;
use xxt::contract::write::{WritePreview, WriteResult};
use xxt::contract::{JobStatus, OperationResult, SchemaVersion, SCHEMA_VERSION};

/// (schema 文件主干, golden 文件主干, 版本)。主干相同：`question-set.v1.json` ↔ `question-set.json`。
const CASES: [(&str, SchemaVersion); 11] = [
    ("question-set", SchemaVersion::QuestionSet),
    ("asset-manifest", SchemaVersion::AssetManifest),
    ("answer-set", SchemaVersion::AnswerSet),
    ("write-preview", SchemaVersion::WritePreview),
    ("write-result", SchemaVersion::WriteResult),
    ("captcha-challenge", SchemaVersion::CaptchaChallenge),
    ("captcha-answer", SchemaVersion::CaptchaAnswer),
    ("captcha-result", SchemaVersion::CaptchaResult),
    ("job-status", SchemaVersion::JobStatus),
    ("operation-result", SchemaVersion::OperationResult),
    ("error", SchemaVersion::Error),
];

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn schema_path(stem: &str) -> PathBuf {
    root().join("schemas").join(format!("{stem}.v1.json"))
}

fn golden_path(stem: &str) -> PathBuf {
    root()
        .join("tests")
        .join("fixtures")
        .join("contract")
        .join(format!("{stem}.json"))
}

fn read_json(path: &Path) -> Value {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("读 {} 失败：{err}", path.display()));
    serde_json::from_str(&text)
        .unwrap_or_else(|err| panic!("{} 不是合法 JSON：{err}", path.display()))
}

/// 手写类型的往返：反序列化再序列化回 `Value`。错误就是「这条反例被拒收」。
fn reserialize(stem: &str, value: &Value) -> Result<Value, String> {
    match stem {
        "question-set" => round::<QuestionSet>(value),
        "asset-manifest" => round::<AssetManifest>(value),
        "answer-set" => round::<AnswerSet>(value),
        "write-preview" => round::<WritePreview>(value),
        "write-result" => round::<WriteResult>(value),
        "captcha-challenge" => round::<CaptchaChallenge>(value),
        "captcha-answer" => round::<CaptchaAnswer>(value),
        "captcha-result" => round::<CaptchaResult>(value),
        "job-status" => round::<JobStatus>(value),
        "operation-result" => round::<OperationResult>(value),
        "error" => round::<ErrorEnvelope>(value),
        other => panic!("{other} 没有对应的手写类型"),
    }
}

fn round<T>(value: &Value) -> Result<Value, String>
where
    T: DeserializeOwned + Serialize,
{
    let typed: T = serde_json::from_value(value.clone()).map_err(|err| err.to_string())?;
    serde_json::to_value(&typed).map_err(|err| err.to_string())
}

fn validator(schema: &Value) -> jsonschema::Validator {
    jsonschema::validator_for(schema).unwrap_or_else(|err| panic!("schema 自身不合法：{err}"))
}

#[test]
fn eleven_schema_files_carry_their_own_version_as_id() {
    let mut names: Vec<String> = std::fs::read_dir(root().join("schemas"))
        .expect("schemas/ 必须存在")
        .map(|entry| {
            entry
                .expect("目录项可读")
                .file_name()
                .into_string()
                .expect("文件名是 UTF-8")
        })
        .filter(|name| name.ends_with(".json"))
        .collect();
    names.sort();
    assert_eq!(names.len(), 11, "schemas/ 下恰好十一份 v1 文件：{names:?}");

    for (stem, version) in CASES {
        let schema = read_json(&schema_path(stem));
        assert_eq!(
            schema["$id"],
            version.as_str(),
            "{stem}: $id 必须与 schema_version 同值"
        );
        assert_eq!(
            schema["properties"]["schema_version"]["const"],
            version.as_str(),
            "{stem}: properties.schema_version 必须是同一个常量"
        );
        assert_eq!(
            schema["additionalProperties"], false,
            "{stem}: 顶层必须 additionalProperties:false"
        );
        assert_eq!(
            schema["$schema"], "https://json-schema.org/draft/2020-12/schema",
            "{stem}: draft 2020-12"
        );
        assert!(golden_path(stem).is_file(), "{stem}: 缺 golden fixture");
    }

    let expected: Vec<String> = SchemaVersion::ALL
        .iter()
        .map(|version| version.as_str().to_owned())
        .collect();
    let actual: Vec<String> = names
        .iter()
        .map(|name| {
            read_json(&root().join("schemas").join(name))["$id"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(actual.len(), expected.len());
    for version in &expected {
        assert!(actual.contains(version), "schemas/ 缺 {version}");
    }
}

#[test]
fn every_golden_roundtrips_byte_stable() {
    for (stem, version) in CASES {
        let golden = read_json(&golden_path(stem));
        assert_eq!(
            golden["schema_version"],
            version.as_str(),
            "{stem}: golden 的 schema_version 与用例表不符"
        );

        // 值等价：字段集与取值一一对上，键序不算差异。
        let roundtripped = reserialize(stem, &golden).expect("golden 必须能被手写类型接受");
        assert_eq!(roundtripped, golden, "{stem}: 往返后字段集变了");

        // 字节稳定：第二遍序列化必须与第一遍逐字节相同。
        let once = serde_json::to_string(&roundtripped).expect("序列化失败");
        let again = serde_json::to_string(&reserialize(stem, &golden).expect("再读一次"))
            .expect("再序列化失败");
        assert_eq!(once, again, "{stem}: 序列化不字节稳定");
        assert!(!once.contains('\n'), "{stem}: 单行输出不能带换行");
    }
}

#[test]
fn every_golden_validates_against_its_schema() {
    for (stem, _) in CASES {
        let schema = read_json(&schema_path(stem));
        let golden = read_json(&golden_path(stem));
        let validator = validator(&schema);
        let errors: Vec<String> = validator
            .iter_errors(&golden)
            .map(|err| format!("{} at {}", err, err.instance_path()))
            .collect();
        assert!(
            errors.is_empty(),
            "{stem}: golden 未通过 schema：{errors:?}"
        );
    }
}

#[test]
fn both_sides_reject_an_unknown_field() {
    for (stem, _) in CASES {
        let schema = read_json(&schema_path(stem));
        let mut instance = read_json(&golden_path(stem));
        instance
            .as_object_mut()
            .expect("顶层是对象")
            .insert("xxt_unknown_field".to_owned(), Value::Bool(true));

        assert!(
            !validator(&schema).is_valid(&instance),
            "{stem}: schema 必须拒收未知顶层字段"
        );
        assert!(
            reserialize(stem, &instance).is_err(),
            "{stem}: 手写类型必须拒收未知顶层字段"
        );
    }
}

#[test]
fn both_sides_reject_a_missing_required_field() {
    for (stem, _) in CASES {
        let schema = read_json(&schema_path(stem));
        let mut instance = read_json(&golden_path(stem));
        instance
            .as_object_mut()
            .expect("顶层是对象")
            .remove("schema_version");

        assert!(
            !validator(&schema).is_valid(&instance),
            "{stem}: schema 必须把 schema_version 列为必填"
        );
        assert!(
            reserialize(stem, &instance).is_err(),
            "{stem}: 手写类型必须要求 schema_version"
        );
    }
}

#[test]
fn the_schema_version_constant_names_the_error_envelope() {
    assert_eq!(SCHEMA_VERSION, "xxt.error/v1");
    assert_eq!(SCHEMA_VERSION, SchemaVersion::Error.as_str());
    assert_eq!(SchemaVersion::ALL.len(), 11);
}
