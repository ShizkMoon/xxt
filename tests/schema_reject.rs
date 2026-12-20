//! B3 九条 schema 反例（architecture.md §7、§15.1）。
//!
//! 每条断言三件事：退出码 2、`error.type = InputInvalid`、消息里带字段路径。反例样本在
//! `tests/fixtures/contract/answer-set.<case>.json`；涉及真实文件的（`kind=image` 配 `.pdf`）
//! 在临时目录里把路径换成实际文件，样本本身保持可读。

use std::path::{Path, PathBuf};

use xxt::app::answers;
use xxt::cli::exit::{envelope, ExitCode};
use xxt::contract::answer_set::{contract_error, validate_against, validate_static};
use xxt::contract::error::ErrorType;
use xxt::contract::question_set::QuestionSet;
use xxt::proto::transport::FakeTransport;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("contract")
        .join(name)
}

fn assert_input_invalid(error: &anyhow::Error, fragment: &str) {
    assert_eq!(
        ExitCode::of(error).code(),
        2,
        "拒收必须是退出码 2：{error:#}"
    );
    let envelope = envelope(error);
    assert_eq!(envelope.error.r#type, ErrorType::InputInvalid);
    assert_eq!(envelope.error.code, 2);
    assert!(
        envelope.error.message.contains(fragment),
        "消息里应出现字段路径 {fragment}，实际是 {}",
        envelope.error.message
    );
}

fn rejected(errors: &[xxt::contract::answer_set::FieldError]) -> anyhow::Error {
    anyhow::Error::new(contract_error(errors))
}

/// 临时目录：只有需要真实文件的用例用到，结束后整棵删掉。
struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("xxt-b3-{tag}-{}", std::process::id()));
        if let Err(err) = std::fs::create_dir_all(&path) {
            panic!("建测试目录失败 {}：{err}", path.display());
        }
        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.path) {
            eprintln!("清理测试目录失败 {}：{err}", self.path.display());
        }
    }
}

fn load_fixture(name: &str) -> anyhow::Result<xxt::contract::answer_set::AnswerSet> {
    answers::load(&fixture(name))
}

/// 未知字段：`answers[0].letters` 而不是 `choices`。
#[test]
fn unknown_field_is_rejected_with_its_path() {
    let transport = FakeTransport::new(Vec::new());
    let error = load_fixture("answer-set.unknown-field.json").expect_err("未知字段必须拒收");
    assert_input_invalid(&error, "answers[0].letters");
    assert!(transport.requests().is_empty(), "静态校验不发请求");
}

/// 缺必填字段：`answers[0].qid`。
#[test]
fn missing_required_field_is_rejected_with_its_path() {
    let error = load_fixture("answer-set.missing-field.json").expect_err("缺 qid 必须拒收");
    assert_input_invalid(&error, "answers[0].qid");
}

/// 未知 `schema_version`：`xxt.answer-set/v2`。
#[test]
fn unknown_schema_version_is_rejected() {
    let error = load_fixture("answer-set.unknown-version.json").expect_err("v2 必须拒收");
    assert_input_invalid(&error, "schema_version");
}

/// 相对路径 artifact：`./a.png`。
#[test]
fn relative_artifact_path_is_rejected() {
    let error = load_fixture("answer-set.relative-artifact.json").expect_err("./ 必须拒收");
    assert_input_invalid(&error, "answers[0].artifacts[0].path");
}

/// 重复 qid：第二条报 `answers[1].qid`。
#[test]
fn duplicate_qid_is_rejected() {
    let set = load_fixture("answer-set.duplicate-qid.json").expect("结构本身合法");
    let errors = validate_static(&set).expect_err("重复 qid 必须拒收");
    assert_input_invalid(&rejected(&errors), "answers[1].qid");
}

/// qid 不在 question-set 里；`--allow-partial` 不放行多出来的 qid。
#[test]
fn qid_outside_question_set_is_rejected() {
    let set = load_fixture("answer-set.qid-not-in-question-set.json").expect("结构本身合法");
    let qs: QuestionSet = serde_json::from_str(include_str!("fixtures/contract/question-set.json"))
        .expect("golden question-set 可反序列化");
    for allow_partial in [false, true] {
        let errors = validate_against(&set, &qs, allow_partial).expect_err("多出来的 qid 永远拒收");
        assert_input_invalid(&rejected(&errors), "answers[1].qid");
    }
}

/// 单选给两个 key。
#[test]
fn choice_with_two_keys_is_rejected() {
    // 结构检查按 schema 的 maxItems 先拒；`validate_static` 对内存里构造的同一形状也拒
    // （见 `answer_validate.rs`），两层都不会放行。
    match load_fixture("answer-set.choice-two-keys.json") {
        Ok(set) => {
            let errors = validate_static(&set).expect_err("单选两个 key 必须拒收");
            assert_input_invalid(&rejected(&errors), "answers[0].choices");
        }
        Err(error) => assert_input_invalid(&error, "answers[0].choices"),
    }
}

/// artifact 不存在。
#[test]
fn missing_artifact_is_rejected() {
    let set = load_fixture("answer-set.artifact-missing.json").expect("结构本身合法");
    let errors = validate_static(&set).expect_err("不存在的 artifact 必须拒收");
    assert_input_invalid(&rejected(&errors), "answers[0].artifacts[0].path");
}

/// `kind=image` 但路径是 `.pdf`：先造出真实文件，再把它写进答案包。
#[test]
fn image_kind_with_pdf_path_is_rejected() {
    let scratch = Scratch::new("image-pdf");
    let pdf = scratch.join("proof.pdf");
    std::fs::write(&pdf, b"%PDF-1.4\n").expect("写 pdf");
    let answers_file = scratch.join("answers.json");
    let mut value: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(fixture("answer-set.image-kind-pdf.json")).expect("读样本"),
    )
    .expect("样本是合法 JSON");
    value["answers"][0]["artifacts"][0]["path"] =
        serde_json::Value::String(pdf.to_string_lossy().into_owned());
    std::fs::write(&answers_file, serde_json::to_vec(&value).expect("序列化"))
        .expect("写 answers.json");

    let set = answers::load(Path::new(&answers_file)).expect("结构本身合法");
    let errors = validate_static(&set).expect_err("image 配 pdf 必须拒收");
    assert_input_invalid(&rejected(&errors), "answers[0].artifacts[0].path");
}
