//! 十一份 schema 与 `crates/xxt-core/src/contract` 的一致性（architecture.md §15.1）。
//!
//! 每条用例都成对跑：`jsonschema` 读 `schemas/*.json`，手写类型读同一份 golden。两者必须
//! 同时接受合法实例、同时拒收反例；只要一边松一边紧，就说明文档的字段表与代码分叉了。

use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

use xxt::contract::answer_set::{Answer, AnswerSet, ChildAnswer};
use xxt::contract::asset_manifest::AssetManifest;
use xxt::contract::captcha::{CaptchaAnswer, CaptchaChallenge, CaptchaResult};
use xxt::contract::error::ErrorEnvelope;
use xxt::contract::question_set::{AssetSource, ChildResponse, QuestionSet, Response};
use xxt::contract::write::{WritePreview, WriteResult};
use xxt::contract::{
    AnswerSetVersion, AssetManifestVersion, CaptchaAnswerVersion, CaptchaChallengeVersion,
    CaptchaResultVersion, ErrorVersion, JobStatus, JobStatusVersion, OperationResult,
    OperationResultVersion, QuestionSetVersion, SchemaVersion, WritePreviewVersion,
    WriteResultVersion, SCHEMA_VERSION,
};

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

/// 手写类型的往返：反序列化再序列化回一行 JSON。错误就是「这条反例被拒收」。
///
/// 返回字符串而不是 `Value`：`serde_json::Value` 的键按字母序存，拿它比字节会把字段顺序
/// 这件事抹掉，而「golden 就是 xxt 打印的那一行」正是要钉住顺序。
fn reserialize(stem: &str, value: &Value) -> Result<String, String> {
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

fn round<T>(value: &Value) -> Result<String, String>
where
    T: DeserializeOwned + Serialize,
{
    let typed: T = serde_json::from_value(value.clone()).map_err(|err| err.to_string())?;
    serde_json::to_string(&typed).map_err(|err| err.to_string())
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
fn every_golden_roundtrips_without_changing_its_fields() {
    for (stem, version) in CASES {
        let golden = read_json(&golden_path(stem));
        assert_eq!(
            golden["schema_version"],
            version.as_str(),
            "{stem}: golden 的 schema_version 与用例表不符"
        );

        // 值等价：字段集与取值一一对上，键序不算差异。
        let line = reserialize(stem, &golden).expect("golden 必须能被手写类型接受");
        let roundtripped: Value = serde_json::from_str(&line).expect("往返结果仍是 JSON");
        assert_eq!(roundtripped, golden, "{stem}: 往返后字段集变了");
    }
}

/// golden 就是 xxt 该打印的那一行：反序列化再序列化，必须与文件字节逐个相同。
///
/// 这比「序列化两遍互相比较」严格：字段顺序、`null` 与缺键的取舍、数值写法都被钉住，
/// 改动序列化顺序会让这条测试失败，而不是静默漂移。
#[test]
fn every_golden_serializes_back_to_its_own_bytes() {
    for (stem, _) in CASES {
        let path = golden_path(stem);
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("读 {} 失败：{err}", path.display()));
        // 去掉行尾换行（`core.autocrlf` 下可能是 CRLF）：正文逐字节比，换行本身的写法不比。
        let body = text.trim_end();
        assert!(
            !body.contains('\n'),
            "{stem}: golden 必须是一行 JSON，与 stdout 的写法一致"
        );

        let line = reserialize(stem, &read_json(&path)).expect("读 golden");
        assert_eq!(line, body, "{stem}: 序列化结果与 golden 的字节不同");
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

/// 同一份实例喂给 schema 与手写类型，两边都必须接受。
fn assert_both_accept(stem: &str, instance: &Value, what: &str) {
    let schema = read_json(&schema_path(stem));
    let errors: Vec<String> = validator(&schema)
        .iter_errors(instance)
        .map(|err| format!("{} at {}", err, err.instance_path()))
        .collect();
    assert!(errors.is_empty(), "{stem}: schema 拒收{what}：{errors:?}");
    assert!(
        reserialize(stem, instance).is_ok(),
        "{stem}: 手写类型拒收{what}：{:?}",
        reserialize(stem, instance).err()
    );
}

/// 同一份反例喂给 schema 与手写类型，两边都必须拒收。
fn assert_both_reject(stem: &str, instance: &Value, what: &str) {
    let schema = read_json(&schema_path(stem));
    assert!(
        !validator(&schema).is_valid(instance),
        "{stem}: schema 必须拒收{what}"
    );
    assert!(
        reserialize(stem, instance).is_err(),
        "{stem}: 手写类型必须拒收{what}"
    );
}

/// 删掉对象里的一层键，`pointer` 指向键本身，例如 `/target/work_id`。
fn remove_key(instance: &mut Value, pointer: &str) {
    let (parent, key) = pointer
        .rsplit_once('/')
        .unwrap_or_else(|| panic!("{pointer} 不是「父路径/键」形状"));
    let object = instance
        .pointer_mut(parent)
        .unwrap_or_else(|| panic!("{pointer} 的父路径不存在"))
        .as_object_mut()
        .unwrap_or_else(|| panic!("{pointer} 的父路径不是对象"));
    object
        .remove(key)
        .unwrap_or_else(|| panic!("{pointer} 的键不存在"));
}

#[test]
fn every_document_version_marker_names_its_own_schema() {
    let named = [
        QuestionSetVersion::SCHEMA,
        AssetManifestVersion::SCHEMA,
        AnswerSetVersion::SCHEMA,
        WritePreviewVersion::SCHEMA,
        WriteResultVersion::SCHEMA,
        CaptchaChallengeVersion::SCHEMA,
        CaptchaAnswerVersion::SCHEMA,
        CaptchaResultVersion::SCHEMA,
        JobStatusVersion::SCHEMA,
        OperationResultVersion::SCHEMA,
        ErrorVersion::SCHEMA,
    ];
    let mut named_sorted = named.to_vec();
    named_sorted.sort_unstable();
    let mut all_sorted = SchemaVersion::ALL.to_vec();
    all_sorted.sort_unstable();
    // 十一个单位类型逐个对上十一个版本号：既没有漏，也没有两个文档共用一个。
    assert_eq!(named_sorted, all_sorted);
}

#[test]
fn both_sides_reject_a_schema_version_from_another_document() {
    for (index, (stem, _)) in CASES.iter().enumerate() {
        let other = CASES[(index + 1) % CASES.len()].1;
        let mut instance = read_json(&golden_path(stem));
        instance["schema_version"] = Value::String(other.as_str().to_owned());
        assert_both_reject(
            stem,
            &instance,
            &format!("别的文档的 schema_version {}", other.as_str()),
        );
    }
}

#[test]
fn a_question_set_cannot_read_an_error_envelope() {
    // 这条是 P1-1 的原样复现：枚举当字段类型时，任何一份文档的版本号都能塞进任何一份文档。
    let envelope = read_json(&golden_path("error"));
    assert_eq!(envelope["schema_version"], "xxt.error/v1");
    let typed: Result<QuestionSet, _> = serde_json::from_value(envelope);
    assert!(typed.is_err(), "xxt.error/v1 不能读成 QuestionSet");
}

#[test]
fn both_sides_reject_an_unknown_field_inside_a_tagged_variant() {
    // 变体内部的未知键：`deny_unknown_fields` 必须落到变体上，而不是只落在顶层结构体。
    let cases = [
        ("answer-set", "/answers/0", "letters"),
        ("answer-set", "/answers/3/children/0", "letters"),
        ("question-set", "/questions/0/response", "key"),
        ("question-set", "/questions/1/response", "letters"),
        ("question-set", "/assets/0/source", "url"),
        ("asset-manifest", "/assets/0/source", "url"),
    ];
    for (stem, pointer, field) in cases {
        let mut instance = read_json(&golden_path(stem));
        let target = instance
            .pointer_mut(pointer)
            .unwrap_or_else(|| panic!("{stem}: {pointer} 不存在"));
        target
            .as_object_mut()
            .unwrap_or_else(|| panic!("{stem}: {pointer} 不是对象"))
            .insert(field.to_owned(), Value::String("x".to_owned()));
        assert_both_reject(stem, &instance, &format!("{pointer} 里的未知字段 {field}"));
    }
}

#[test]
fn tagged_variants_reject_unknown_fields_even_when_they_have_no_fields() {
    // 内部 tag 的单元变体是唯一需要写成空结构体的形状：`{"type":"choice","key":"K"}`。
    let cases: [(&str, Result<(), String>); 5] = [
        (
            "Answer",
            serde_json::from_str::<Answer>(r#"{"type":"choice","qid":"q1","choices":["A"],"letters":["B"]}"#)
                .map(|_| ())
                .map_err(|err| err.to_string()),
        ),
        (
            "ChildAnswer",
            serde_json::from_str::<ChildAnswer>(r#"{"type":"judge","id":"c1","value":true,"extra":1}"#)
                .map(|_| ())
                .map_err(|err| err.to_string()),
        ),
        (
            "Response",
            serde_json::from_str::<Response>(r#"{"type":"choice","key":"K"}"#)
                .map(|_| ())
                .map_err(|err| err.to_string()),
        ),
        (
            "ChildResponse",
            serde_json::from_str::<ChildResponse>(r#"{"type":"text","key":"K"}"#)
                .map(|_| ())
                .map_err(|err| err.to_string()),
        ),
        (
            "AssetSource",
            serde_json::from_str::<AssetSource>(r#"{"kind":"objectid","objectid":"0123456789abcdef0123456789abcdef","url":"https://x"}"#)
                .map(|_| ())
                .map_err(|err| err.to_string()),
        ),
    ];
    for (name, result) in cases {
        assert!(result.is_err(), "{name} 必须拒收变体里的未知字段");
    }
}

#[test]
fn both_sides_reject_a_missing_required_nullable_field() {
    // schema 把「必填」和「可为 null」分开说；`Option<T>` 的缺省会把缺键读成 null。
    let cases = [
        ("question-set", "/target/work_id"),
        ("question-set", "/questions/1/response/blanks"),
        ("answer-set", "/target/exam_id"),
        ("answer-set", "/answers/2/artifacts/0/mime"),
        ("asset-manifest", "/assets/0/path"),
        ("captcha-result", "/hint"),
        ("write-result", "/pending_id"),
        ("operation-result", "/data"),
        ("job-status", "/daemon"),
        ("job-status", "/jobs/0/paused_reason"),
    ];
    for (stem, pointer) in cases {
        let mut instance = read_json(&golden_path(stem));
        remove_key(&mut instance, pointer);
        assert_both_reject(stem, &instance, &format!("缺必填键 {pointer}"));
    }

    // write-preview 的 issue 在 golden 里是空数组，这里补一条再删它的 qid。
    let mut preview = read_json(&golden_path("write-preview"));
    preview["validation"]["issues"] = serde_json::json!([
        { "qid": null, "field": "answers[0]", "message": "缺答案" }
    ]);
    assert_both_accept("write-preview", &preview, "issues[0].qid 为 null");
    remove_key(&mut preview, "/validation/issues/0/qid");
    assert_both_reject("write-preview", &preview, "缺必填键 issues[0].qid");
}

#[test]
fn every_job_state_parses_through_both_sides() {
    let states = [
        "queued",
        "running",
        "paused",
        "unconfirmed",
        "done",
        "failed",
        "dead",
        "skipped",
    ];
    let mut expected: Vec<String> = states.iter().map(|state| (*state).to_owned()).collect();
    expected.sort();

    let schema = read_json(&schema_path("job-status"));
    let mut listed: Vec<String> = schema["$defs"]["job"]["properties"]["state"]["enum"]
        .as_array()
        .expect("state 是 enum")
        .iter()
        .map(|state| state.as_str().expect("state 是字符串").to_owned())
        .collect();
    listed.sort();
    assert_eq!(listed, expected, "schema 的 state 与 §9.3 的八态不同");

    for state in states {
        let mut instance = read_json(&golden_path("job-status"));
        instance["jobs"][0]["state"] = Value::String(state.to_owned());
        assert_both_accept("job-status", &instance, state);
    }
}

#[test]
fn both_sides_reject_values_outside_the_schema_bounds() {
    // 手写类型不能比 schema 松：这些取值生成侧不会产出，但回读侧要拒。
    let mut number_zero = read_json(&golden_path("question-set"));
    number_zero["questions"][0]["number"] = Value::from(0u32);
    assert_both_reject("question-set", &number_zero, "number 为 0");

    let mut negative_type = read_json(&golden_path("question-set"));
    negative_type["questions"][0]["answer_type"] = Value::from(-1);
    assert_both_reject("question-set", &negative_type, "answer_type 为负");

    let mut blank_index = read_json(&golden_path("answer-set"));
    blank_index["answers"][1]["blanks"][0]["index"] = Value::from(0u32);
    assert_both_reject("answer-set", &blank_index, "blank.index 为 0");

    let mut raw_type = read_json(&golden_path("question-set"));
    raw_type["questions"][1]["response"] =
        serde_json::json!({ "type": "unsupported", "raw_type": "2a" });
    assert_both_reject("question-set", &raw_type, "raw_type 不是纯数字");

    for text in ["123456789", "   "] {
        let mut answer = read_json(&golden_path("captcha-answer"));
        answer["text"] = Value::String(text.to_owned());
        assert_both_reject("captcha-answer", &answer, &format!("text 为 {text:?}"));
    }

    let mut code = read_json(&golden_path("error"));
    code["error"]["code"] = Value::from(11u8);
    assert_both_reject("error", &code, "code 为 11");
}
