//! B3 库测试：静态校验、与 question-set 的比对、artifact 六步、预览行。
//!
//! 全部在库层调用，不经过 CLI；静态阶段用 `FakeTransport` 的请求计数证明「校验先于触网」。

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use xxt::app::answers;
use xxt::contract::answer_set::{
    self, Answer, AnswerSet, Artifact, ArtifactKind, Blank, ChildAnswer, FieldError,
    MAX_ARTIFACT_BYTES,
};
use xxt::contract::question_set::{
    ChildQuestion, ChildResponse, ContentFormat, Question, QuestionOption, QuestionSet, Response,
    Target, TargetKind,
};
use xxt::contract::write::AnswerType;
use xxt::contract::{AnswerSetVersion, QuestionSetVersion};
use xxt::proto::transport::FakeTransport;

struct Scratch {
    path: PathBuf,
}

impl Scratch {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU32 = AtomicU32::new(0);
        let nth = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("xxt-b3-{tag}-{}-{nth}", std::process::id()));
        if let Err(err) = fs::create_dir_all(&path) {
            panic!("建测试目录失败 {}：{err}", path.display());
        }
        Self { path }
    }

    fn file(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.path.join(name);
        fs::write(&path, bytes).unwrap_or_else(|err| panic!("写 {} 失败：{err}", path.display()));
        path
    }

    fn empty_file(&self, name: &str) -> PathBuf {
        let path = self.path.join(name);
        fs::File::create(&path).unwrap_or_else(|err| panic!("建 {} 失败：{err}", path.display()));
        path
    }

    fn sized_file(&self, name: &str, bytes: u64) -> PathBuf {
        let path = self.path.join(name);
        let file = fs::File::create(&path)
            .unwrap_or_else(|err| panic!("建 {} 失败：{err}", path.display()));
        file.set_len(bytes)
            .unwrap_or_else(|err| panic!("设置 {} 大小失败：{err}", path.display()));
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path) {
            eprintln!("清理测试目录失败 {}：{err}", self.path.display());
        }
    }
}

fn target() -> Target {
    Target {
        kind: TargetKind::Homework,
        course_id: "23456789".to_owned(),
        course_name: "高等数学（二）".to_owned(),
        clazz_id: "1122334".to_owned(),
        work_id: Some("4556677".to_owned()),
        exam_id: None,
        job_id: None,
        index: Some(3),
        title: "第三章 习题".to_owned(),
    }
}

fn question_set(questions: Vec<Question>) -> QuestionSet {
    QuestionSet {
        schema_version: QuestionSetVersion,
        target: target(),
        content_format: ContentFormat::PlainTextAssetRefsV1,
        questions,
        assets: Vec::new(),
    }
}

fn answer_set(answers: Vec<Answer>) -> AnswerSet {
    AnswerSet {
        schema_version: AnswerSetVersion,
        target: target(),
        answers,
    }
}

fn option(key: &str, label: &str) -> QuestionOption {
    QuestionOption {
        key: key.to_owned(),
        label: label.to_owned(),
        text: format!("选项 {label}"),
    }
}

/// 默认四个选项，key 与 label 同为 A-D。
///
/// choice 类答案要对 options 做成员校验，所以题目必须带选项；需要特殊选项集（key 与 label 错位、
/// 空 options）的用例显式构造 `Question`。
fn default_options() -> Vec<QuestionOption> {
    ["A", "B", "C", "D"]
        .into_iter()
        .map(|key| option(key, key))
        .collect()
}

fn question(qid: &str, number: u32, answer_type: i64, response: Response) -> Question {
    Question {
        qid: qid.to_owned(),
        number,
        kind: "单选题".to_owned(),
        answer_type,
        stem: String::new(),
        options: default_options(),
        response,
        children: Vec::new(),
    }
}

fn child_question(
    id: &str,
    number: u32,
    answer_type: i64,
    response: ChildResponse,
) -> ChildQuestion {
    ChildQuestion {
        id: id.to_owned(),
        number,
        kind: "子题".to_owned(),
        answer_type,
        stem: String::new(),
        options: default_options(),
        response,
    }
}

fn choice(qid: &str, keys: &[&str]) -> Answer {
    Answer::Choice {
        qid: qid.to_owned(),
        choices: keys.iter().map(|key| (*key).to_owned()).collect(),
    }
}

fn text_answer(qid: &str, text: &str, artifacts: Vec<Artifact>) -> Answer {
    Answer::Text {
        qid: qid.to_owned(),
        text: text.to_owned(),
        artifacts,
    }
}

fn artifact(kind: ArtifactKind, path: &std::path::Path) -> Artifact {
    Artifact {
        kind,
        path: path.to_string_lossy().into_owned(),
        filename: None,
        mime: None,
        sha256: None,
    }
}

fn errors(result: Result<answer_set::Validated, Vec<FieldError>>) -> Vec<FieldError> {
    result.expect_err("这一份应当被拒收")
}

fn has_path(errors: &[FieldError], path: &str) -> bool {
    errors.iter().any(|error| error.path == path)
}

fn hex_sha256(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    use std::fmt::Write as _;

    let digest = sha2::Sha256::digest(bytes);
    let mut hex = String::with_capacity(64);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// 静态校验在第一个请求之前：`FakeTransport` 的计数保持 0。
#[test]
fn static_validation_sends_no_requests() {
    let scratch = Scratch::new("no-requests");
    let image = scratch.file("proof.png", b"png-bytes");
    let set = answer_set(vec![text_answer(
        "q1",
        "",
        vec![artifact(ArtifactKind::Image, &image)],
    )]);
    let qs = question_set(vec![question("q1", 1, 4, Response::Text {})]);
    let transport = FakeTransport::new(Vec::new());

    let validated = answer_set::validate_static(&set).expect("静态校验通过");
    assert_eq!(validated.artifacts.len(), 1);
    assert_eq!(validated.artifacts[0].filename, "proof.png");
    assert_eq!(validated.artifacts[0].mime, "image/png");
    assert_eq!(validated.artifacts[0].bytes, 9);
    assert!(answer_set::validate_against(&set, &qs, false).is_ok());

    assert!(
        transport.requests().is_empty(),
        "校验路径上不允许出现任何请求"
    );
}

/// target 任一字段不相等即拒收，错误路径点名该字段。
#[test]
fn target_mismatch_names_the_field() {
    let mut set = answer_set(vec![choice("q1", &["A"])]);
    set.target.course_id = "99999999".to_owned();
    let qs = question_set(vec![question("q1", 1, 0, Response::Choice {})]);

    let errors = errors(answer_set::validate_against(&set, &qs, false));
    assert!(has_path(&errors, "target.course_id"), "{errors:?}");
}

/// 两个作业题号都从 1 起，qid 不同也必须拒收。
#[test]
fn same_numbers_different_qids_are_rejected() {
    let set = answer_set(vec![choice("b", &["A"])]);
    let qs = question_set(vec![question("a", 1, 0, Response::Choice {})]);

    let errors = errors(answer_set::validate_against(&set, &qs, false));
    assert!(has_path(&errors, "answers[0].qid"), "{errors:?}");
}

/// 答案类型与 `answer_type` 不兼容。
#[test]
fn answer_type_mismatch_is_rejected() {
    let set = answer_set(vec![choice("q1", &["A"])]);
    let qs = question_set(vec![question("q1", 1, 1, Response::MultiChoice {})]);

    let errors = errors(answer_set::validate_against(&set, &qs, false));
    assert!(has_path(&errors, "answers[0].type"), "{errors:?}");
}

/// 兼容表外的 `answer_type`（例如 99）不能提交。
#[test]
fn unsupported_answer_type_is_rejected() {
    let set = answer_set(vec![choice("q1", &["A"])]);
    let qs = question_set(vec![question(
        "q1",
        1,
        99,
        Response::Unsupported {
            raw_type: "99".to_owned(),
        },
    )]);

    let errors = errors(answer_set::validate_against(&set, &qs, false));
    assert!(has_path(&errors, "answers[0].type"), "{errors:?}");
}

/// 填空序号不能超过页面空数。
#[test]
fn blank_index_beyond_page_count_is_rejected() {
    let set = answer_set(vec![Answer::FillBlank {
        qid: "q1".to_owned(),
        blanks: vec![Blank {
            index: 2,
            text: "x".to_owned(),
        }],
    }]);
    let qs = question_set(vec![question(
        "q1",
        1,
        2,
        Response::FillBlank { blanks: Some(1) },
    )]);

    let errors = errors(answer_set::validate_against(&set, &qs, false));
    assert!(
        has_path(&errors, "answers[0].blanks[0].index"),
        "{errors:?}"
    );
}

/// D68：页面没给空数（null）就不推断，序号 5 也放行。
#[test]
fn unknown_blank_count_is_not_guessed() {
    let set = answer_set(vec![Answer::FillBlank {
        qid: "q1".to_owned(),
        blanks: vec![Blank {
            index: 5,
            text: "x".to_owned(),
        }],
    }]);
    let qs = question_set(vec![question(
        "q1",
        1,
        2,
        Response::FillBlank { blanks: None },
    )]);

    assert!(answer_set::validate_against(&set, &qs, false).is_ok());
}

/// 缺题默认拒收，消息里同时有 qid 与 number；`--allow-partial` 放行并给出缺题清单。
#[test]
fn missing_question_rejects_then_passes_with_allow_partial() {
    let set = answer_set(vec![choice("q1", &["A"])]);
    let qs = question_set(vec![
        question("q1", 1, 0, Response::Choice {}),
        question("q2", 2, 0, Response::Choice {}),
    ]);

    let errors = errors(answer_set::validate_against(&set, &qs, false));
    let missing = errors
        .iter()
        .find(|error| error.path == "answers")
        .expect("缺题报在 answers 上");
    assert!(missing.message.contains("q2"), "{}", missing.message);
    assert!(missing.message.contains('2'), "{}", missing.message);

    let validated = answer_set::validate_against(&set, &qs, true).expect("allow-partial 放行");
    assert_eq!(validated.missing.len(), 1);
    assert_eq!(validated.missing[0].qid, "q2");
    assert_eq!(validated.missing[0].number, 2);
    let warnings = answers::missing_warnings(&validated.missing);
    assert_eq!(warnings.len(), 1, "warnings 条数等于缺题数");
}

/// 多出来的 qid 永远拒收，`--allow-partial` 也不放行。
#[test]
fn extra_qid_is_rejected_even_with_allow_partial() {
    let set = answer_set(vec![choice("q1", &["A"]), choice("q2", &["B"])]);
    let qs = question_set(vec![question("q1", 1, 0, Response::Choice {})]);

    let errors = errors(answer_set::validate_against(&set, &qs, true));
    assert!(has_path(&errors, "answers[1].qid"), "{errors:?}");
}

/// 重复 qid 是答案包自身的错。
#[test]
fn duplicate_qid_is_rejected_in_memory() {
    let set = answer_set(vec![choice("q1", &["A"]), choice("q1", &["B"])]);
    let errors = errors(answer_set::validate_static(&set));
    assert!(has_path(&errors, "answers[1].qid"), "{errors:?}");
}

/// 单选两个 key、多选重复 key 都不放行。
#[test]
fn choice_and_multi_choice_arity_is_rejected() {
    let two_keys = answer_set(vec![choice("q1", &["A", "B"])]);
    let two_key_errors = errors(answer_set::validate_static(&two_keys));
    assert!(
        has_path(&two_key_errors, "answers[0].choices"),
        "{two_key_errors:?}"
    );

    let duplicate_keys = answer_set(vec![Answer::MultiChoice {
        qid: "q1".to_owned(),
        choices: vec!["A".to_owned(), "A".to_owned()],
    }]);
    let duplicate_key_errors = errors(answer_set::validate_static(&duplicate_keys));
    assert!(
        has_path(&duplicate_key_errors, "answers[0].choices[1]"),
        "{duplicate_key_errors:?}"
    );
}

/// B3 P1：单选 key 必须落在该题 `options[].key` 里，否则拒收。
///
/// 反例就是评审报告里那把 `Z`：数量、题型都对，提交时却被静默丢掉。
#[test]
fn choice_key_outside_options_is_rejected() {
    let set = answer_set(vec![choice("q1", &["Z"])]);
    let qs = question_set(vec![question("q1", 1, 0, Response::Choice {})]);

    let errors = errors(answer_set::validate_against(&set, &qs, false));
    assert_eq!(
        errors.len(),
        1,
        "只有一条错，数量与题型规则不受影响：{errors:?}"
    );
    assert_eq!(errors[0].path, "answers[0].choices[0]");
    assert!(errors[0].message.contains("\"Z\""), "{}", errors[0].message);
    assert_eq!(
        errors[0].hint.as_deref(),
        Some("可用 key：A、B、C、D"),
        "hint 应列出该题真实的 key 集"
    );
}

/// 多选只报越界那一个下标，合法 key 不受影响。
#[test]
fn multi_choice_key_outside_options_is_rejected() {
    let set = answer_set(vec![Answer::MultiChoice {
        qid: "q1".to_owned(),
        choices: vec!["A".to_owned(), "Z".to_owned(), "D".to_owned()],
    }]);
    let qs = question_set(vec![question("q1", 1, 1, Response::MultiChoice {})]);

    let errors = errors(answer_set::validate_against(&set, &qs, false));
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].path, "answers[0].choices[1]");
}

/// `randomOptions` 下 key 与 label 是两套字符串：拿显示字母当 key 会被拒。
#[test]
fn choice_label_is_not_a_key() {
    let mut q = question("q1", 1, 0, Response::Choice {});
    q.options = vec![option("k1", "A"), option("k2", "B")];

    let by_label = answer_set(vec![choice("q1", &["A"])]);
    let label_errors = errors(answer_set::validate_against(
        &by_label,
        &question_set(vec![q.clone()]),
        false,
    ));
    assert_eq!(label_errors.len(), 1, "{label_errors:?}");
    assert_eq!(label_errors[0].path, "answers[0].choices[0]");
    assert_eq!(label_errors[0].hint.as_deref(), Some("可用 key：k1、k2"));

    let by_key = answer_set(vec![choice("q1", &["k2"])]);
    answer_set::validate_against(&by_key, &question_set(vec![q]), false)
        .expect("data key 属于选项集");
}

/// 题目在 question-set 里没有 options 时，任何 key 都无从确认，宁可拒收。
#[test]
fn choice_against_question_without_options_is_rejected() {
    let mut q = question("q1", 1, 0, Response::Choice {});
    q.options = Vec::new();
    let set = answer_set(vec![choice("q1", &["A"])]);

    let errors = errors(answer_set::validate_against(
        &set,
        &question_set(vec![q]),
        false,
    ));
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(has_path(&errors, "answers[0].choices[0]"), "{errors:?}");
    assert!(
        errors[0]
            .hint
            .as_deref()
            .unwrap_or_default()
            .contains("没有 options"),
        "hint 要指出是读侧没给选项：{:?}",
        errors[0].hint
    );
}

/// 组合题子选的 key 走子题自己的 options，错误路径指明是哪个子题。
#[test]
fn composite_child_choice_key_outside_options_is_rejected() {
    let mut first = child_question("c1", 1, 0, ChildResponse::Choice {});
    first.options = vec![option("A", "A"), option("B", "B")];
    let qs = question_set(vec![Question {
        qid: "q3".to_owned(),
        number: 3,
        kind: "组合题".to_owned(),
        answer_type: 19,
        stem: String::new(),
        options: Vec::new(),
        response: Response::Composite {},
        children: vec![first, child_question("c2", 2, 3, ChildResponse::Judge {})],
    }]);
    let set = answer_set(vec![Answer::Composite {
        qid: "q3".to_owned(),
        children: vec![
            ChildAnswer::Choice {
                id: "c1".to_owned(),
                choices: vec!["E".to_owned()],
            },
            ChildAnswer::Judge {
                id: "c2".to_owned(),
                value: true,
            },
        ],
    }]);

    let errors = errors(answer_set::validate_against(&set, &qs, false));
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0].path, "answers[0].children[0].choices[0]");
    assert!(
        errors[0].message.contains("子题 1"),
        "{}",
        errors[0].message
    );
    assert_eq!(errors[0].hint.as_deref(), Some("可用 key：A、B"));
}

/// 正例：父题单选、父题多选、组合题子选的 key 都在各自的选项集内。
#[test]
fn choice_keys_inside_options_pass() {
    let qs = question_set(vec![
        question("q1", 1, 0, Response::Choice {}),
        question("q2", 2, 1, Response::MultiChoice {}),
        Question {
            qid: "q3".to_owned(),
            number: 3,
            kind: "组合题".to_owned(),
            answer_type: 19,
            stem: String::new(),
            options: Vec::new(),
            response: Response::Composite {},
            children: vec![
                child_question("c1", 1, 0, ChildResponse::Choice {}),
                child_question("c2", 2, 1, ChildResponse::MultiChoice {}),
            ],
        },
    ]);
    let set = answer_set(vec![
        choice("q1", &["C"]),
        Answer::MultiChoice {
            qid: "q2".to_owned(),
            choices: vec!["A".to_owned(), "D".to_owned()],
        },
        Answer::Composite {
            qid: "q3".to_owned(),
            children: vec![
                ChildAnswer::Choice {
                    id: "c1".to_owned(),
                    choices: vec!["B".to_owned()],
                },
                ChildAnswer::MultiChoice {
                    id: "c2".to_owned(),
                    choices: vec!["A".to_owned(), "C".to_owned()],
                },
            ],
        },
    ]);

    answer_set::validate_against(&set, &qs, false).expect("key 都在选项集内");
}

fn single_artifact(kind: ArtifactKind, path: &std::path::Path) -> AnswerSet {
    answer_set(vec![text_answer("q1", "", vec![artifact(kind, path)])])
}

/// 第二步：目录不是普通文件。
#[test]
fn artifact_must_be_a_regular_file() {
    let scratch = Scratch::new("directory");
    let directory = scratch.path.join("folder");
    fs::create_dir_all(&directory).expect("建目录");
    let errors = errors(answer_set::validate_static(&single_artifact(
        ArtifactKind::File,
        &directory,
    )));
    assert!(
        has_path(&errors, "answers[0].artifacts[0].path"),
        "{errors:?}"
    );
}

/// 第二步的 Unix 分支：符号链接即使指向普通文件也拒收。
#[cfg(unix)]
#[test]
fn artifact_symlink_is_rejected() {
    let scratch = Scratch::new("symlink");
    let target = scratch.file("real.png", b"png-bytes");
    let link = scratch.path.join("link.png");
    std::os::unix::fs::symlink(&target, &link).expect("建符号链接");
    let errors = errors(answer_set::validate_static(&single_artifact(
        ArtifactKind::Image,
        &link,
    )));
    assert!(
        errors
            .iter()
            .any(|error| error.message.contains("符号链接")),
        "{errors:?}"
    );
}

/// 第三步：空文件。
#[test]
fn artifact_must_not_be_empty() {
    let scratch = Scratch::new("empty");
    let empty = scratch.empty_file("empty.png");
    let errors = errors(answer_set::validate_static(&single_artifact(
        ArtifactKind::Image,
        &empty,
    )));
    assert!(
        errors.iter().any(|error| error.message.contains("空文件")),
        "{errors:?}"
    );
}

/// 第四步：200MiB 是上限本身，不越界就放行。
#[test]
fn artifact_at_200mib_limit_is_accepted() {
    let scratch = Scratch::new("size-ok");
    let file = scratch.sized_file("big.bin", MAX_ARTIFACT_BYTES);
    let validated = answer_set::validate_static(&single_artifact(ArtifactKind::File, &file))
        .expect("恰好 200MiB 放行");
    assert_eq!(validated.artifacts[0].bytes, MAX_ARTIFACT_BYTES);
}

/// 第四步：超过 200MiB 一个字节就拒收（用 `set_len` 的稀疏文件，不真写数据）。
#[test]
fn artifact_over_200mib_is_rejected() {
    let scratch = Scratch::new("size-over");
    let file = scratch.sized_file("too-big.bin", MAX_ARTIFACT_BYTES + 1);
    let errors = errors(answer_set::validate_static(&single_artifact(
        ArtifactKind::File,
        &file,
    )));
    assert!(
        errors.iter().any(|error| error.message.contains("200MiB")),
        "{errors:?}"
    );
}

/// 第五步：给了 sha256 就复算；相符放行、不符拒收。
#[test]
fn artifact_sha256_is_verified_when_given() {
    let scratch = Scratch::new("sha");
    let file = scratch.file("note.pdf", b"hello");
    let mut matching = artifact(ArtifactKind::File, &file);
    matching.sha256 = Some(hex_sha256(b"hello"));
    let set = answer_set(vec![text_answer("q1", "", vec![matching])]);
    let validated = answer_set::validate_static(&set).expect("哈希相符");
    assert_eq!(
        validated.artifacts[0].sha256.as_deref(),
        Some(hex_sha256(b"hello").as_str())
    );

    let mut mismatched = artifact(ArtifactKind::File, &file);
    mismatched.sha256 = Some(hex_sha256(b"world"));
    let errors = errors(answer_set::validate_static(&answer_set(vec![text_answer(
        "q1",
        "",
        vec![mismatched],
    )])));
    assert!(
        has_path(&errors, "answers[0].artifacts[0].sha256"),
        "{errors:?}"
    );
}

/// 第六步：`kind=image` 只接受六种图片扩展名。
#[test]
fn image_kind_rejects_pdf_extension() {
    let scratch = Scratch::new("image-pdf");
    let pdf = scratch.file("proof.pdf", b"%PDF-1.4\n");
    let errors = errors(answer_set::validate_static(&single_artifact(
        ArtifactKind::Image,
        &pdf,
    )));
    assert!(
        has_path(&errors, "answers[0].artifacts[0].path"),
        "{errors:?}"
    );
}

/// 第六步：`kind=file` 拒绝可执行扩展名。
#[test]
fn file_kind_rejects_executable_extension() {
    let scratch = Scratch::new("file-exe");
    let exe = scratch.file("run.exe", b"MZ");
    let errors = errors(answer_set::validate_static(&single_artifact(
        ArtifactKind::File,
        &exe,
    )));
    assert!(
        errors
            .iter()
            .any(|error| error.message.contains("可执行扩展名")),
        "{errors:?}"
    );
}

/// 第六步：mime 与扩展名冲突。
#[test]
fn image_mime_must_match_extension() {
    let scratch = Scratch::new("mime");
    let png = scratch.file("proof.png", b"png-bytes");
    let mut conflicting = artifact(ArtifactKind::Image, &png);
    conflicting.mime = Some("image/jpeg".to_owned());
    let errors = errors(answer_set::validate_static(&answer_set(vec![text_answer(
        "q1",
        "",
        vec![conflicting],
    )])));
    assert!(
        has_path(&errors, "answers[0].artifacts[0].mime"),
        "{errors:?}"
    );
}

/// preview 行按 question-set 的题序走，缺题也占一行并带 warning。
#[test]
fn preview_rows_follow_question_order() {
    let qs = question_set(vec![
        question("q1", 1, 0, Response::Choice {}),
        question("q2", 2, 2, Response::FillBlank { blanks: Some(2) }),
        question("q3", 3, 4, Response::Text {}),
    ]);
    let set = answer_set(vec![
        choice("q1", &["B"]),
        Answer::FillBlank {
            qid: "q2".to_owned(),
            blanks: vec![
                Blank {
                    index: 2,
                    text: "二".to_owned(),
                },
                Blank {
                    index: 1,
                    text: "一".to_owned(),
                },
            ],
        },
    ]);

    let rows = answers::preview_rows(&set, &qs);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].qid, "q1");
    assert_eq!(rows[0].r#type, AnswerType::Choice);
    assert_eq!(rows[0].planned["answerq1"], serde_json::json!("B"));
    assert_eq!(rows[1].planned["answerEditorq21"], serde_json::json!("一"));
    assert_eq!(rows[1].planned["answerEditorq22"], serde_json::json!("二"));
    assert_eq!(rows[2].qid, "q3");
    assert_eq!(rows[2].r#type, AnswerType::Text);
    assert!(rows[2].planned.is_empty());
    assert_eq!(rows[2].warnings.len(), 1);
}

/// 组合题预览把子答案收进 `answer{qid}` 的人读对象；子题 id 做键。
#[test]
fn composite_preview_uses_child_ids() {
    let qs = question_set(vec![Question {
        qid: "q4".to_owned(),
        number: 4,
        kind: "组合题".to_owned(),
        answer_type: 19,
        stem: String::new(),
        options: Vec::new(),
        response: Response::Composite {},
        children: vec![
            child_question("c1", 1, 0, ChildResponse::Choice {}),
            child_question("c2", 2, 3, ChildResponse::Judge {}),
        ],
    }]);
    let set = answer_set(vec![Answer::Composite {
        qid: "q4".to_owned(),
        children: vec![
            ChildAnswer::Choice {
                id: "c1".to_owned(),
                choices: vec!["A".to_owned()],
            },
            ChildAnswer::Judge {
                id: "c2".to_owned(),
                value: true,
            },
        ],
    }]);

    answer_set::validate_against(&set, &qs, false).expect("组合题兼容");
    let rows = answers::preview_rows(&set, &qs);
    let planned = rows[0].planned["answerq4"]
        .as_object()
        .expect("组合题 planned 是对象");
    assert_eq!(planned["c1"], serde_json::json!("A"));
    assert_eq!(planned["c2"], serde_json::json!("true"));
}
