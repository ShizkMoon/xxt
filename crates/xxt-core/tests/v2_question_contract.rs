//! v2 题目 / 答案契约的合成 fixture 测试（不访问网络，不含真实账号数据）。

use serde_json::{json, Value};
use xxt_core::contract::v2::{
    answer_schema, canonical_json, composite_children_supported, is_enabled_raw_answer_type,
    normalize_response, question_set_digest, unsupported_summary, validate_answers,
    validate_plain_text, Answer, AnswerError, AnswerSet, AnswerSetVersion, AssetRole,
    ContentFormat, ErrorCode, PlainTextError, Question, QuestionAsset, QuestionOption,
    QuestionResponse, QuestionSet, QuestionSetVersion, TextMode, UnsupportedCandidate,
    UnsupportedSummary, ValidatedAnswer, ENABLED_RAW_ANSWER_TYPES, MAX_ANSWER_TEXT_CHARS,
    MAX_BLANK_SLOTS, MAX_UNSUPPORTED_QIDS,
};

const QSET_SCHEMA: &str = "xxt.question-set/v1";
const ASET_SCHEMA: &str = "xxt.answer-set/v1";

fn option(key: &str, label: &str, text: &str) -> QuestionOption {
    QuestionOption {
        key: key.to_owned(),
        label: label.to_owned(),
        text: text.to_owned(),
    }
}

fn make_question(
    qid: &str,
    number: u32,
    raw: i64,
    type_name: &str,
    options: &[QuestionOption],
    blanks: &[u32],
) -> Question {
    Question {
        qid: qid.to_owned(),
        number,
        raw_answer_type: raw,
        type_name: type_name.to_owned(),
        stem: format!("合成题干 {qid}"),
        response: normalize_response(raw, type_name, options, blanks),
        assets: Vec::new(),
        children: Vec::new(),
    }
}

fn qset(questions: Vec<Question>) -> QuestionSet {
    QuestionSet {
        schema_version: QuestionSetVersion,
        run_id: Some("run-synthetic-1".to_owned()),
        task_point_key: Some("tp-synthetic-1".to_owned()),
        content_format: ContentFormat::PlainTextAssetRefsV1,
        questions,
    }
}

fn all_types_set() -> QuestionSet {
    let choice_opts = [option("1", "A", "甲"), option("2", "B", "乙")];
    let multi_opts = [
        option("m1", "A", "甲"),
        option("m2", "B", "乙"),
        option("m3", "C", "丙"),
    ];
    qset(vec![
        make_question("q-choice", 1, 0, "单选题", &choice_opts, &[]),
        make_question("q-multi", 2, 1, "多选题", &multi_opts, &[]),
        make_question("q-fill", 3, 2, "填空题", &[], &[1, 2]),
        make_question("q-judge", 4, 3, "判断题", &[], &[]),
        make_question("q-text", 5, 4, "简答题", &[], &[]),
    ])
}

fn answer_value(answers: Vec<Value>) -> Value {
    json!({
        "schema_version": ASET_SCHEMA,
        "answers": answers
    })
}

fn parse_answer_set(answers: Vec<Value>) -> AnswerSet {
    serde_json::from_value(answer_value(answers)).expect("answer fixture must parse")
}

fn text_answer(qid: &str, text: &str) -> Value {
    json!({ "qid": qid, "text": { "text": text } })
}

fn choice_answer(qid: &str, keys: &[&str]) -> Value {
    json!({ "qid": qid, "choice": { "option_keys": keys } })
}

fn multi_answer(qid: &str, keys: &[&str]) -> Value {
    json!({ "qid": qid, "multi_choice": { "option_keys": keys } })
}

fn fill_answer(qid: &str, blanks: &[(u32, &str)]) -> Value {
    let blanks: Vec<Value> = blanks
        .iter()
        .map(|(index, text)| json!({ "index": index, "text": text }))
        .collect();
    json!({ "qid": qid, "fill_blank": { "blanks": blanks } })
}

fn judge_answer(qid: &str, value: bool) -> Value {
    json!({ "qid": qid, "judge": { "value": value } })
}

fn validate_value(set: &QuestionSet, value: &Value) -> Result<Vec<ValidatedAnswer>, AnswerError> {
    let answers: AnswerSet =
        serde_json::from_value(value.clone()).expect("fixture should deserialize into AnswerSet");
    validate_answers(set, &answers)
}

fn schema_validator(schema: &Value) -> jsonschema::Validator {
    jsonschema::validator_for(schema).unwrap_or_else(|err| panic!("schema invalid: {err}"))
}

// ---------------------------------------------------------------------------
// 题型归一
// ---------------------------------------------------------------------------

#[test]
fn raw_answer_type_normalization_locks_v1_whitelist() {
    assert_eq!(
        ENABLED_RAW_ANSWER_TYPES,
        [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 14, 15, 16, 18, 19]
    );
    for raw in -5_i64..=40 {
        assert_eq!(
            is_enabled_raw_answer_type(raw),
            matches!(raw, 0..=10 | 14 | 15 | 16 | 18 | 19),
            "raw={raw}"
        );
    }

    let opts = [option("k", "A", "甲")];
    let enabled = [
        (0, "choice"),
        (1, "multi_choice"),
        (2, "fill_blank"),
        (3, "judge"),
        (4, "text"),
        (5, "text"),
        (6, "text"),
        (7, "text"),
        (8, "text"),
        (9, "fill_blank"),
        (10, "fill_blank"),
        (14, "composite"),
        (15, "composite"),
        (16, "composite"),
        (18, "text"),
        (19, "composite"),
    ];
    for (raw, expected_kind) in enabled {
        let response = normalize_response(raw, "合成题型", &opts, &[1, 2]);
        assert_eq!(response.kind(), expected_kind, "raw={raw}");
        assert!(!matches!(response, QuestionResponse::Unsupported { .. }));
        let value = serde_json::to_value(&response).unwrap();
        assert_eq!(value["kind"], expected_kind);
    }
    for raw in [4, 5, 7, 8, 18] {
        let short = normalize_response(raw, "简答题", &[], &[]);
        assert_eq!(
            serde_json::to_value(short).unwrap()["mode"],
            Value::String("short".to_owned()),
            "raw={raw}"
        );
    }
    let long = normalize_response(6, "论述题", &[], &[]);
    assert_eq!(
        serde_json::to_value(long).unwrap()["mode"],
        Value::String("long".to_owned())
    );

    let expected_candidates: &[(i64, Option<UnsupportedCandidate>)] = &[
        (11, Some(UnsupportedCandidate::NativeJson)),
        (12, None),
        (13, Some(UnsupportedCandidate::Sorting)),
        (17, Some(UnsupportedCandidate::Program)),
        (20, Some(UnsupportedCandidate::NativeJson)),
        (21, Some(UnsupportedCandidate::MultiChoice)),
        (22, Some(UnsupportedCandidate::Attachment)),
        (23, None),
        (24, Some(UnsupportedCandidate::NativeJson)),
        (25, None),
        (26, Some(UnsupportedCandidate::Writing)),
        (27, None),
        (999, None),
        (-1, None),
    ];
    for &(raw, candidate) in expected_candidates {
        let response = normalize_response(raw, "合成题型名", &opts, &[1]);
        match response {
            QuestionResponse::Unsupported {
                raw_answer_type,
                type_name,
                candidate: got,
            } => {
                assert_eq!(raw_answer_type, raw);
                assert_eq!(type_name, "合成题型名");
                assert_eq!(got, candidate, "raw={raw}");
            }
            other => panic!("raw={raw} must be unsupported, got {other:?}"),
        }
        let value =
            serde_json::to_value(normalize_response(raw, "合成题型名", &opts, &[1])).unwrap();
        assert_eq!(value["kind"], "unsupported");
        assert_eq!(value["raw_answer_type"], raw);
    }
}

#[test]
fn text_mode_must_pair_with_raw_answer_type() {
    let short_questions: Vec<Question> = [4, 5, 7, 8, 18]
        .into_iter()
        .map(|raw| make_question(&format!("q-{raw}"), raw as u32, raw, "简答题", &[], &[]))
        .collect();
    for question in &short_questions {
        assert!(
            !question.is_unsupported(),
            "raw {} 必须配 short",
            question.raw_answer_type
        );
    }
    let long_question = make_question("q-6", 6, 6, "论述题", &[], &[]);
    assert!(!long_question.is_unsupported(), "raw 6 必须配 long");

    let mut questions = short_questions.clone();
    questions.push(long_question.clone());
    let valid_set = qset(questions);
    assert!(unsupported_summary(&valid_set).is_none());
    let mut valid_answers: Vec<Value> = short_questions
        .iter()
        .map(|question| text_answer(&question.qid, "简答"))
        .collect();
    valid_answers.push(text_answer("q-6", "论述"));
    validate_value(&valid_set, &answer_value(valid_answers)).expect("合法配对应通过");
    assert!(
        answer_schema(&valid_set).get("not").is_none(),
        "合法配对不应生成阻断 schema"
    );
    assert!(!question_set_digest(&valid_set).is_empty());

    for mut question in short_questions
        .into_iter()
        .chain(std::iter::once(long_question))
    {
        let qid = question.qid.clone();
        let wrong_mode = if question.raw_answer_type == 6 {
            TextMode::Short
        } else {
            TextMode::Long
        };
        question.response = QuestionResponse::Text { mode: wrong_mode };
        assert!(question.is_unsupported(), "raw/mode 错配必须判 unsupported");
        let set = qset(vec![question]);
        assert!(unsupported_summary(&set).is_some());
        let err = validate_value(&set, &answer_value(vec![text_answer(&qid, "内容")]))
            .expect_err("错配题集必须被拒");
        assert_eq!(err.code(), ErrorCode::Unsupported);
        assert_eq!(answer_schema(&set)["not"], json!({}));
    }
}

#[test]
fn composite_types_without_children_are_unsupported() {
    for raw in [14, 15, 16, 19] {
        let q = make_question(&format!("q-{raw}"), 1, raw, "组合题", &[], &[]);
        assert!(
            matches!(q.response, QuestionResponse::Composite {}),
            "raw={raw}"
        );
        assert!(q.is_unsupported(), "raw={raw}: 空子题必须 fail closed");
        let set = qset(vec![q]);
        let summary = unsupported_summary(&set).expect("空组合题必须阻断");
        assert_eq!(summary.unsupported_count, 1);
        assert_eq!(summary.raw_types.get(&raw.to_string()), Some(&1));
    }
}

// ---------------------------------------------------------------------------
// 选项 key / label 分离
// ---------------------------------------------------------------------------

#[test]
fn option_key_is_distinct_from_label_and_answers_use_key() {
    let opts = [option("D", "A", "甲"), option("E", "B", "乙")];
    let set = qset(vec![make_question("q1", 1, 0, "单选题", &opts, &[])]);
    let serialized = serde_json::to_value(&set).unwrap();
    let body = &serialized["questions"][0]["response"];
    assert_eq!(body["options"][0]["key"], "D");
    assert_eq!(body["options"][0]["label"], "A");
    assert_eq!(body["options"][1]["key"], "E");
    assert_eq!(body["options"][1]["label"], "B");

    let err = validate_value(&set, &answer_value(vec![choice_answer("q1", &["A"])]))
        .expect_err("label must not be accepted as key");
    assert!(matches!(err, AnswerError::InvalidAnswer { .. }));

    let validated = validate_value(&set, &answer_value(vec![choice_answer("q1", &["D"])]))
        .expect("key must be accepted");
    match &validated[0] {
        ValidatedAnswer::Choice { option_keys, .. } => {
            assert_eq!(option_keys, &vec!["D".to_owned()]);
        }
        other => panic!("unexpected validated answer: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 各启用题型校验
// ---------------------------------------------------------------------------

#[test]
fn choice_requires_exactly_one_existing_option_key() {
    let set = all_types_set();

    let ok =
        validate_value(&set, &valid_with_choice(&set, &["2"])).expect("one existing key is valid");
    assert_eq!(ok.len(), 5);
    match &ok[0] {
        ValidatedAnswer::Choice { option_keys, .. } => {
            assert_eq!(option_keys, &vec!["2".to_owned()]);
        }
        other => panic!("unexpected validated answer: {other:?}"),
    }

    for keys in [
        vec![],
        vec!["1", "2"],
        vec!["1", "1"],
        vec!["missing"],
        vec![""],
    ] {
        let result = validate_value(&set, &valid_with_choice(&set, &keys));
        assert!(result.is_err(), "choice keys {keys:?} must be rejected");
    }
}

fn valid_answer_for(question: &Question) -> Value {
    match &question.response {
        QuestionResponse::Composite {} => build_composite_answer(question),
        _ => valid_leaf_answer_for(question),
    }
}

fn build_composite_answer(question: &Question) -> Value {
    let mut answers = serde_json::Map::new();
    for child in &question.children {
        let value = match &child.response {
            QuestionResponse::Choice { options } => json!(options[0].key),
            QuestionResponse::MultiChoice { options } => json!([options[0].key]),
            QuestionResponse::Judge {} => json!(true),
            _ => panic!("invalid composite child in fixture: {}", child.qid),
        };
        answers.insert(child.qid.clone(), value);
    }
    json!({
        "qid": question.qid,
        "composite": { "answers": answers }
    })
}

fn valid_leaf_answer_for(question: &Question) -> Value {
    match &question.response {
        QuestionResponse::Choice { options } => {
            choice_answer(&question.qid, &[options[0].key.as_str()])
        }
        QuestionResponse::MultiChoice { options } => {
            multi_answer(&question.qid, &[options[0].key.as_str()])
        }
        QuestionResponse::FillBlank { blanks } => {
            let blanks: Vec<(u32, &str)> = blanks
                .iter()
                .enumerate()
                .map(|(i, slot)| (slot.index, if i == 0 { "甲" } else { "乙" }))
                .collect();
            fill_answer(&question.qid, &blanks)
        }
        QuestionResponse::Judge {} => judge_answer(&question.qid, true),
        QuestionResponse::Text { .. } => text_answer(&question.qid, "纯文本答案"),
        QuestionResponse::Composite {} | QuestionResponse::Unsupported { .. } => {
            panic!("not a leaf answer")
        }
    }
}

fn all_valid_answers(set: &QuestionSet) -> Vec<Value> {
    set.questions.iter().map(valid_answer_for).collect()
}

fn valid_with_choice(set: &QuestionSet, keys: &[&str]) -> Value {
    let answers: Vec<Value> = set
        .questions
        .iter()
        .map(|q| {
            if q.qid == "q-choice" {
                choice_answer("q-choice", keys)
            } else {
                valid_answer_for(q)
            }
        })
        .collect();
    answer_value(answers)
}

#[test]
fn multi_choice_requires_nonempty_unique_existing_keys() {
    let set = all_types_set();
    let with_multi = |keys: &[&str]| -> Value {
        let answers: Vec<Value> = set
            .questions
            .iter()
            .map(|q| {
                if q.qid == "q-multi" {
                    multi_answer("q-multi", keys)
                } else {
                    valid_answer_for(q)
                }
            })
            .collect();
        answer_value(answers)
    };

    let ok = validate_value(&set, &with_multi(&["m3", "m1"]))
        .expect("multiple distinct existing keys are valid");
    assert_eq!(ok[1].qid(), "q-multi");

    for keys in [
        vec![],
        vec!["m1", "m1"],
        vec!["m1", "missing"],
        vec!["m1", "m2", "m1"],
    ] {
        let err =
            validate_value(&set, &with_multi(&keys)).expect_err("invalid multi_choice must fail");
        assert!(
            matches!(err, AnswerError::InvalidAnswer { .. }),
            "keys={keys:?}"
        );
    }
}

#[test]
fn fill_blank_requires_exact_slots_in_order_and_plain_text() {
    let set = all_types_set();
    let with_fill = |blanks: Vec<(u32, &str)>| -> Value {
        let answers: Vec<Value> = set
            .questions
            .iter()
            .map(|q| {
                if q.qid == "q-fill" {
                    fill_answer("q-fill", &blanks)
                } else {
                    valid_answer_for(q)
                }
            })
            .collect();
        answer_value(answers)
    };

    let ok = validate_value(&set, &with_fill(vec![(1, "第一空"), (2, "第二空")]))
        .expect("matching slots in order are valid");
    match &ok[2] {
        ValidatedAnswer::FillBlank { blanks, .. } => {
            assert_eq!(blanks.len(), 2);
            assert_eq!(blanks[0].index, 1);
            assert_eq!(blanks[1].index, 2);
        }
        other => panic!("unexpected validated answer: {other:?}"),
    }

    let invalid_sets: Vec<Vec<(u32, &str)>> = vec![
        vec![],
        vec![(1, "只有一空")],
        vec![(1, "一"), (2, "二"), (3, "三")],
        vec![(2, "二"), (1, "一")],
        vec![(1, "一"), (3, "二")],
        vec![(1, "一"), (2, "")],
        vec![(1, "一"), (2, "  \n\t")],
        vec![(1, "一"), (2, "<b>脚本</b>")],
        vec![(1, "一"), (2, "含\0空")],
    ];
    for blanks in invalid_sets {
        let err = validate_value(&set, &with_fill(blanks.clone()))
            .expect_err("invalid fill_blank must fail");
        assert!(
            matches!(
                err,
                AnswerError::InvalidAnswer { .. } | AnswerError::InvalidQuestion { .. }
            ),
            "blanks={blanks:?} err={err:?}"
        );
    }
}

#[test]
fn fill_blank_slots_must_be_contiguous_from_one_within_limit() {
    for slots in [
        vec![],
        vec![0],
        vec![2],
        vec![2, 3],
        vec![1, 3],
        vec![1, 2, 2],
    ] {
        let question = make_question("q-bad", 1, 2, "填空题", &[], &slots);
        assert!(
            matches!(question.response, QuestionResponse::FillBlank { .. }),
            "slots={slots:?}"
        );
        assert!(
            question.is_unsupported(),
            "slots={slots:?} 必须 fail closed"
        );
    }

    let at_limit: Vec<u32> = (1..=MAX_BLANK_SLOTS).collect();
    let question = make_question("q-max", 1, 2, "填空题", &[], &at_limit);
    assert!(!question.is_unsupported());

    let over_limit: Vec<u32> = (1..=MAX_BLANK_SLOTS + 1).collect();
    let question = make_question("q-over", 1, 2, "填空题", &[], &over_limit);
    assert!(question.is_unsupported(), "超过上限必须 fail closed");
}

#[test]
fn composite_child_fill_blank_slots_must_be_contiguous() {
    for slots in [vec![], vec![2], vec![2, 3], vec![1, 3]] {
        let mut parent = make_question("q-comp", 1, 19, "听力题", &[], &[]);
        parent.children = vec![make_question("c1", 1, 2, "填空题", &[], &slots)];
        assert!(
            !composite_children_supported(&parent.children),
            "slots={slots:?}"
        );
        assert!(parent.is_unsupported(), "slots={slots:?}");
    }
    let mut parent = make_question("q-comp", 1, 19, "听力题", &[], &[]);
    parent.children = vec![make_question("c1", 1, 2, "填空题", &[], &[1, 2])];
    assert!(composite_children_supported(&parent.children));
    assert!(!parent.is_unsupported());
}

#[test]
fn judge_requires_strict_boolean() {
    let set = all_types_set();
    let with_judge = |value: bool| -> Value {
        let answers: Vec<Value> = set
            .questions
            .iter()
            .map(|q| {
                if q.qid == "q-judge" {
                    judge_answer("q-judge", value)
                } else {
                    valid_answer_for(q)
                }
            })
            .collect();
        answer_value(answers)
    };
    assert!(validate_value(&set, &with_judge(true)).is_ok());
    assert!(validate_value(&set, &with_judge(false)).is_ok());

    for bad_value in [json!("true"), json!(1), json!(0), json!(null), json!({})] {
        let value = json!({
            "qid": "q-judge",
            "judge": { "value": bad_value }
        });
        let parsed: Result<Answer, _> = serde_json::from_value(value);
        assert!(parsed.is_err(), "judge value {bad_value} must not parse");
    }
}

#[test]
fn text_short_validates_plain_text() {
    let set = all_types_set();
    let with_text = |text: &str| -> Value {
        let answers: Vec<Value> = set
            .questions
            .iter()
            .map(|q| {
                if q.qid == "q-text" {
                    text_answer("q-text", text)
                } else {
                    valid_answer_for(q)
                }
            })
            .collect();
        answer_value(answers)
    };

    for valid in [
        "简单说明\n第二行",
        "x < y",
        "3<5",
        "a <= b 且 f(x) < 0",
        "x < y && y > z",
        "含 & 和 < 但无标签",
        " 前导空格保留 ",
        "\t制表符\n换行",
        "&lt;script&gt; 是纯文本",
    ] {
        let result = validate_value(&set, &with_text(valid));
        assert!(
            result.is_ok(),
            "text {valid:?} should be accepted: {result:?}"
        );
    }

    let exactly_max = "a".repeat(MAX_ANSWER_TEXT_CHARS);
    assert!(validate_value(&set, &with_text(&exactly_max)).is_ok());
    let over_max = "a".repeat(MAX_ANSWER_TEXT_CHARS + 1);
    assert!(matches!(
        validate_value(&set, &with_text(&over_max)),
        Err(AnswerError::InvalidAnswer { reason, .. }) if reason == "text exceeds maximum length"
    ));

    for invalid in [
        "",
        "   \n\t ",
        "\u{feff}带 BOM",
        "中间\u{feff}BOM",
        "含\0空",
        "含\u{0007}响铃",
        "含\u{000b}垂直制表",
        "含\u{001f}分隔",
        "含\u{007f}删除",
        "含\u{0085} C1",
        "<b>加粗</b>",
        "<script>alert(1)</script>",
        "<img src=x onerror=1>",
        "<br/>",
        "<!-- 隐藏注释 -->",
        "<!DOCTYPE html>",
        "<?xml version=\"1.0\"?>",
        "</p>",
        "<a href=\"https://example.invalid\">链接</a>",
    ] {
        let result = validate_value(&set, &with_text(invalid));
        assert!(
            matches!(result, Err(AnswerError::InvalidAnswer { .. })),
            "text {invalid:?} should be rejected, got {result:?}"
        );
    }
}

#[test]
fn plain_text_function_matches_validation_reasons() {
    assert_eq!(validate_plain_text("x < y"), Ok(()));
    assert_eq!(validate_plain_text(""), Err(PlainTextError::Empty));
    assert_eq!(
        validate_plain_text("\u{feff}a"),
        Err(PlainTextError::ContainsBom)
    );
    assert_eq!(
        validate_plain_text("a\0b"),
        Err(PlainTextError::ContainsControl)
    );
    assert_eq!(
        validate_plain_text("<b>x</b>"),
        Err(PlainTextError::ContainsHtml)
    );
    assert_eq!(
        validate_plain_text(&"a".repeat(MAX_ANSWER_TEXT_CHARS + 1)),
        Err(PlainTextError::TooLong)
    );
    let long_mode: QuestionResponse =
        serde_json::from_value(json!({ "kind": "text", "mode": "long" }))
            .expect("论述题应为 long 模式");
    assert!(matches!(
        long_mode,
        QuestionResponse::Text {
            mode: TextMode::Long
        }
    ));
    let unknown_mode: Result<QuestionResponse, _> =
        serde_json::from_value(json!({ "kind": "text", "mode": "essay" }));
    assert!(unknown_mode.is_err(), "未知文本模式应被拒绝");
}

// ---------------------------------------------------------------------------
// qid 完整性、unsupported 阻止、摘要与脱敏
// ---------------------------------------------------------------------------

#[test]
fn qid_completeness_and_duplicates_are_explicit() {
    let set = all_types_set();
    let answers = all_valid_answers(&set);

    let missing_first = answers[1..].to_vec();
    let err =
        validate_value(&set, &answer_value(missing_first)).expect_err("missing qid must fail");
    assert_eq!(err.code(), ErrorCode::ValidationFailed);
    assert!(matches!(&err, AnswerError::MissingQid { qid } if qid == "q-choice"));

    let mut with_extra = all_valid_answers(&set);
    with_extra.push(choice_answer("q-extra", &["1"]));
    let err = validate_value(&set, &answer_value(with_extra)).expect_err("unknown qid must fail");
    assert!(matches!(err, AnswerError::UnknownQid { qid } if qid == "q-extra"));

    let mut duplicated = all_valid_answers(&set);
    duplicated.push(choice_answer("q-choice", &["2"]));
    let err = validate_value(&set, &answer_value(duplicated)).expect_err("duplicate qid must fail");
    assert!(matches!(err, AnswerError::DuplicateQid { qid } if qid == "q-choice"));

    let err = validate_value(&set, &answer_value(vec![])).expect_err("empty answers fail");
    assert!(matches!(err, AnswerError::MissingQid { qid } if qid == "q-choice"));
}

#[test]
fn unsupported_question_blocks_validation_with_summary() {
    let supported = make_question("q-ok", 1, 4, "简答题", &[], &[]);
    let unsupported_19 = make_question("q-19", 2, 19, "组合题", &[], &[]);
    let unsupported_17 = make_question("q-17", 3, 17, "其它题", &[], &[]);
    let set = qset(vec![supported, unsupported_19, unsupported_17]);

    let summary = unsupported_summary(&set).expect("unsupported summary expected");
    assert_eq!(summary.unsupported_count, 2);
    assert_eq!(summary.raw_types.get("19"), Some(&1));
    assert_eq!(summary.raw_types.get("17"), Some(&1));
    assert_eq!(summary.qids, vec!["q-19".to_owned(), "q-17".to_owned()]);
    assert!(!summary.truncated);

    // 即使答案只答了支持题，也必须被 unsupported 拦下。
    let answers = vec![text_answer("q-ok", "主答案文本")];
    let err = validate_value(&set, &answer_value(answers))
        .expect_err("unsupported question set must block");
    assert_eq!(err.code(), ErrorCode::Unsupported);
    assert!(matches!(err, AnswerError::QuestionUnsupported { .. }));
    let from_error = err.unsupported_summary().expect("summary on error");
    assert_eq!(
        from_error,
        UnsupportedSummary {
            unsupported_count: 2,
            raw_types: summary.raw_types.clone(),
            qids: vec!["q-19".to_owned(), "q-17".to_owned()],
            truncated: false,
        }
    );
    assert!(!format!("{err:?}").contains("主答案文本"));
    assert!(!err.to_string().contains("主答案文本"));
}

#[test]
fn unsupported_summary_truncates_qids_at_20_and_dedupes_raw_types() {
    let questions: Vec<Question> = (1..=25)
        .map(|index| {
            let raw = if index % 2 == 0 { 17 } else { 19 };
            make_question(&format!("q-{index}"), index, raw, "合成题型", &[], &[])
        })
        .collect();
    let set = qset(questions);
    let summary = unsupported_summary(&set).unwrap();
    assert_eq!(summary.unsupported_count, 25);
    assert_eq!(summary.raw_types.get("19"), Some(&13));
    assert_eq!(summary.raw_types.get("17"), Some(&12));
    assert_eq!(summary.qids.len(), MAX_UNSUPPORTED_QIDS);
    assert_eq!(summary.qids[0], "q-1");
    assert_eq!(summary.qids[19], "q-20");
    assert!(summary.truncated);

    assert!(unsupported_summary(&all_types_set()).is_none());
}

#[test]
fn errors_and_debug_redact_answer_values() {
    const SECRET: &str = "TOP_SECRET_ANSWER";
    let set = all_types_set();
    let answers = vec![
        choice_answer("q-choice", &["SECRET_OPTION_KEY"]),
        multi_answer("q-multi", &["m1", "SECRET_OPTION_KEY"]),
        fill_answer("q-fill", &[(1, SECRET), (2, SECRET)]),
        judge_answer("q-judge", true),
        text_answer("q-text", SECRET),
    ];
    let value = answer_value(answers.clone());
    let parsed: AnswerSet = serde_json::from_value(value).unwrap();
    let answer_debug = format!("{:?}", parsed.answers[4]);
    assert!(!answer_debug.contains(SECRET));
    assert!(!answer_debug.contains("SECRET_OPTION_KEY"));
    let set_debug = format!("{parsed:?}");
    assert!(!set_debug.contains(SECRET));
    assert!(!set_debug.contains("SECRET_OPTION_KEY"));

    let err =
        validate_value(&set, &answer_value(answers)).expect_err("invalid option key must fail");
    assert!(!format!("{err:?}").contains(SECRET));
    assert!(!format!("{err:?}").contains("SECRET_OPTION_KEY"));
    assert!(!err.to_string().contains(SECRET));
    assert!(!err.to_string().contains("SECRET_OPTION_KEY"));

    let validated_err = validate_value(
        &set,
        &answer_value(vec![text_answer(
            "q-text",
            "<script>TOP_SECRET_ANSWER</script>",
        )]),
    )
    .expect_err("missing qids should fail first");
    assert!(!format!("{validated_err:?}").contains(SECRET));
    assert!(!validated_err.to_string().contains(SECRET));

    let html_err = validate_value(&set, &{
        let mut all = all_valid_answers(&set);
        all[4] = text_answer("q-text", "<script>TOP_SECRET_ANSWER</script>");
        answer_value(all)
    })
    .expect_err("HTML must fail");
    assert!(!format!("{html_err:?}").contains(SECRET));
    assert!(!html_err.to_string().contains(SECRET));

    let secret_answers = answer_value(vec![
        choice_answer("q-choice", &["1"]),
        multi_answer("q-multi", &["m1"]),
        fill_answer("q-fill", &[(1, SECRET), (2, SECRET)]),
        judge_answer("q-judge", false),
        text_answer("q-text", SECRET),
    ]);
    let secret_set: AnswerSet = serde_json::from_value(secret_answers.clone()).unwrap();
    assert!(!format!("{secret_set:?}").contains(SECRET));
    let validated = validate_answers(&set, &secret_set).unwrap();
    let validated_debug = format!("{validated:?}");
    assert!(!validated_debug.contains(SECRET));
    assert!(!validated_debug.contains("纯文本答案"));
    assert!(!validated_debug.contains("第一空"));
}

#[test]
fn question_set_digest_is_canonical_and_order_independent() {
    let fixture = json!({
        "schema_version": QSET_SCHEMA,
        "run_id": "run-digest-1",
        "task_point_key": "tp-digest-1",
        "content_format": "plain_text_asset_refs_v1",
        "questions": [
            {
                "qid": "q-digest",
                "number": 1,
                "raw_answer_type": 0,
                "type_name": "单选题",
                "stem": "合成题干",
                "response": {
                    "kind": "choice",
                    "options": [
                        { "key": "1", "label": "A", "text": "甲" },
                        { "key": "2", "label": "B", "text": "乙" }
                    ]
                },
                "assets": []
            }
        ]
    });
    let canonical = canonical_json(&fixture).unwrap();
    assert!(canonical.starts_with(
        "{\"content_format\":\"plain_text_asset_refs_v1\",\"questions\":[{\"assets\":[]"
    ));
    assert!(!canonical.contains('\n'));

    let set: QuestionSet = serde_json::from_value(fixture.clone()).unwrap();
    let digest = question_set_digest(&set);
    assert_eq!(digest.len(), 64);
    assert!(digest.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(
        digest,
        "66625dbe56a4db6faa107f3dd3a859611839cf72ce6a7ca2b7a3d8451e781aa0"
    );

    // 同一内容用不同对象字段顺序的 JSON 文本输入，摘要必须不变。
    let reordered_text = r#"{
        "questions": [{
            "assets": [],
            "response": {
                "options": [
                    { "text": "甲", "label": "A", "key": "1" },
                    { "text": "乙", "label": "B", "key": "2" }
                ],
                "kind": "choice"
            },
            "stem": "合成题干",
            "type_name": "单选题",
            "raw_answer_type": 0,
            "number": 1,
            "qid": "q-digest"
        }],
        "content_format": "plain_text_asset_refs_v1",
        "task_point_key": "tp-digest-1",
        "run_id": "run-digest-1",
        "schema_version": "xxt.question-set/v1"
    }"#;
    let reordered: QuestionSet = serde_json::from_str(reordered_text).unwrap();
    assert_eq!(question_set_digest(&reordered), digest);

    let mut changed = set.clone();
    changed.questions[0].stem.push('!');
    assert_ne!(question_set_digest(&changed), digest);
}

// ---------------------------------------------------------------------------
// JSON Schema 与校验边界一致
// ---------------------------------------------------------------------------

#[test]
fn question_set_schema_is_parseable_and_contains_no_session_material() {
    let schema = serde_json::to_value(schemars::schema_for!(QuestionSet)).unwrap();
    let set = all_types_set();
    let serialized = serde_json::to_value(&set).unwrap();
    let validator = schema_validator(&schema);
    assert!(validator.is_valid(&serialized));

    fn collect_keys(value: &Value, keys: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                for (key, child) in map {
                    keys.push(key.clone());
                    collect_keys(child, keys);
                }
            }
            Value::Array(items) => {
                for item in items {
                    collect_keys(item, keys);
                }
            }
            _ => {}
        }
    }
    let mut keys = Vec::new();
    collect_keys(&serialized, &mut keys);
    for forbidden in [
        "cookie",
        "session",
        "token",
        "objectid",
        "url",
        "phone",
        "uid",
        "signature",
        "sign",
        "bytes",
        "sha256",
        "hidden",
    ] {
        assert!(
            !keys.iter().any(|key| key == forbidden),
            "sensitive key {forbidden} must not appear in question-set"
        );
    }

    let mut with_cookie = serialized.clone();
    with_cookie
        .as_object_mut()
        .unwrap()
        .insert("cookie".to_owned(), json!("secret"));
    assert!(!validator.is_valid(&with_cookie));
    assert!(serde_json::from_value::<QuestionSet>(with_cookie).is_err());
}

#[test]
fn question_assets_only_carry_locators() {
    let mut question = make_question("q-audio", 1, 0, "单选题", &[option("k1", "A", "甲")], &[]);
    question.assets = vec![
        QuestionAsset {
            id: "a1".to_owned(),
            role: AssetRole::Audio,
            qid: "q-audio".to_owned(),
            child_id: None,
            option_key: None,
        },
        QuestionAsset {
            id: "a2".to_owned(),
            role: AssetRole::OptionImage,
            qid: "q-audio".to_owned(),
            child_id: Some("child-1".to_owned()),
            option_key: Some("k1".to_owned()),
        },
        QuestionAsset {
            id: "a3".to_owned(),
            role: AssetRole::StemImage,
            qid: "q-audio".to_owned(),
            child_id: None,
            option_key: None,
        },
        QuestionAsset {
            id: "a4".to_owned(),
            role: AssetRole::Attachment,
            qid: "q-audio".to_owned(),
            child_id: None,
            option_key: None,
        },
    ];
    let set = qset(vec![question]);
    let value = serde_json::to_value(&set).unwrap();
    let asset = &value["questions"][0]["assets"][0];
    let mut keys: Vec<&str> = asset
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["id", "qid", "role"]);
    assert_eq!(asset["role"], "audio");
    assert!(value["questions"][0]["assets"][1]["option_key"] == "k1");
    assert!(value["questions"][0]["assets"][1]["child_id"] == "child-1");

    let mut invalid_asset = value.clone();
    invalid_asset["questions"][0]["assets"][0]
        .as_object_mut()
        .unwrap()
        .insert("url".to_owned(), json!("https://example.invalid"));
    assert!(serde_json::from_value::<QuestionSet>(invalid_asset).is_err());
    let schema = serde_json::to_value(schemars::schema_for!(QuestionSet)).unwrap();
    let schema_text = schema.to_string();
    assert!(!schema_text.contains("objectid"));
    assert!(!schema_text.contains("cookie"));
}

#[test]
fn answer_schema_accepts_all_valid_shapes_and_matches_validation() {
    let set = all_types_set();
    let schema = answer_schema(&set);
    assert_eq!(schema, answer_schema(&set));
    let validator = schema_validator(&schema);

    // 故意打乱答案顺序；按 qid 的数组顺序不应被 schema 或校验固定。
    let valid = answer_value(vec![
        text_answer("q-text", "x < y"),
        judge_answer("q-judge", false),
        fill_answer("q-fill", &[(1, "甲"), (2, "乙")]),
        multi_answer("q-multi", &["m2", "m1"]),
        choice_answer("q-choice", &["1"]),
    ]);
    assert!(
        validator.is_valid(&valid),
        "valid answer set must satisfy schema"
    );
    let validated = validate_value(&set, &valid).unwrap();
    assert_eq!(
        validated.iter().map(|a| a.qid()).collect::<Vec<_>>(),
        vec!["q-choice", "q-multi", "q-fill", "q-judge", "q-text"]
    );
    let parsed_valid: AnswerSet = serde_json::from_value(valid.clone()).unwrap();
    assert_eq!(serde_json::to_value(&parsed_valid).unwrap(), valid);

    // 缺失 / 重复 / 未知 qid。
    let missing = answer_value(valid_answers_without(&set, "q-text"));
    assert!(!validator.is_valid(&missing));
    assert!(validate_value(&set, &missing).is_err());

    let mut duplicated = all_valid_answers(&set);
    duplicated.push(choice_answer("q-choice", &["2"]));
    let duplicated = answer_value(duplicated);
    assert!(!validator.is_valid(&duplicated));
    assert!(validate_value(&set, &duplicated).is_err());

    let mut unknown = all_valid_answers(&set);
    unknown.push(choice_answer("q-unknown", &["1"]));
    let unknown = answer_value(unknown);
    assert!(!validator.is_valid(&unknown));
    assert!(validate_value(&set, &unknown).is_err());

    // choice：0 / 2 / 未知 key。
    for keys in [vec![], vec!["1", "2"], vec!["missing"]] {
        let value = valid_with_choice(&set, &keys);
        assert!(!validator.is_valid(&value), "choice keys {keys:?}");
        assert!(validate_value(&set, &value).is_err());
    }
    assert!(validator.is_valid(&valid_with_choice(&set, &["2"])));

    // multi_choice：空 / 重复 / 未知 key。
    for keys in [vec![], vec!["m1", "m1"], vec!["m1", "missing"]] {
        let value = valid_with_nth(&set, "q-multi", multi_answer("q-multi", &keys));
        assert!(!validator.is_valid(&value), "multi keys {keys:?}");
        assert!(validate_value(&set, &value).is_err());
    }

    // fill_blank：槽位顺序 / 数量 / 文本边界。
    for blanks in [
        vec![],
        vec![(1, "甲")],
        vec![(2, "乙"), (1, "甲")],
        vec![(1, "甲"), (2, "乙"), (3, "丙")],
        vec![(1, "甲"), (2, "<b>乙</b>")],
    ] {
        let value = valid_with_nth(&set, "q-fill", fill_answer("q-fill", &blanks));
        assert!(!validator.is_valid(&value), "fill blanks {blanks:?}");
        assert!(validate_value(&set, &value).is_err());
    }

    // judge：严格 bool。
    for bad in [json!("true"), json!(1), json!(null)] {
        let value = answer_value(vec![
            choice_answer("q-choice", &["1"]),
            multi_answer("q-multi", &["m1"]),
            fill_answer("q-fill", &[(1, "甲"), (2, "乙")]),
            json!({"qid": "q-judge", "judge": {"value": bad}}),
            text_answer("q-text", "文本"),
        ]);
        assert!(!validator.is_valid(&value), "judge bad value {bad}");
    }

    // text：纯文本、HTML、比较符、BOM、空白、上限。
    let text_cases: &[(&str, bool)] = &[
        ("普通文本", true),
        ("x < y 且 2<3", true),
        ("<script>alert(1)</script>", false),
        ("<b>标签</b>", false),
        ("\u{feff}BOM", false),
        ("   \n\t", false),
        ("a\0b", false),
    ];
    for &(text, expected_valid) in text_cases {
        let value = valid_with_nth(&set, "q-text", text_answer("q-text", text));
        assert_eq!(validator.is_valid(&value), expected_valid, "text {text:?}");
        assert_eq!(
            validate_value(&set, &value).is_ok(),
            expected_valid,
            "text {text:?}"
        );
    }
    let max_text = "a".repeat(MAX_ANSWER_TEXT_CHARS);
    assert!(validator.is_valid(&valid_with_nth(
        &set,
        "q-text",
        text_answer("q-text", &max_text)
    )));
    let over_text = "a".repeat(MAX_ANSWER_TEXT_CHARS + 1);
    assert!(!validator.is_valid(&valid_with_nth(
        &set,
        "q-text",
        text_answer("q-text", &over_text)
    )));

    // 额外字段 / 双回答分支必须被拒。
    let extra_field = {
        let mut answers = all_valid_answers(&set);
        answers[0]["extra"] = json!(true);
        answer_value(answers)
    };
    assert!(!validator.is_valid(&extra_field));
    assert!(serde_json::from_value::<AnswerSet>(extra_field).is_err());
    let both_kinds = {
        let mut answers = all_valid_answers(&set);
        answers[0]["text"] = json!({"text": "额外"});
        answer_value(answers)
    };
    assert!(!validator.is_valid(&both_kinds));
    assert!(serde_json::from_value::<AnswerSet>(both_kinds).is_err());
}

fn valid_answers_without(set: &QuestionSet, qid: &str) -> Vec<Value> {
    set.questions
        .iter()
        .filter(|q| q.qid != qid)
        .map(valid_answer_for)
        .collect()
}

fn valid_with_nth(set: &QuestionSet, qid: &str, replacement: Value) -> Value {
    let answers: Vec<Value> = set
        .questions
        .iter()
        .map(|q| {
            if q.qid == qid {
                replacement.clone()
            } else {
                valid_answer_for(q)
            }
        })
        .collect();
    answer_value(answers)
}

#[test]
fn answer_schema_rejects_all_answers_when_question_set_unsupported() {
    let set = qset(vec![
        make_question("q-ok", 1, 4, "简答题", &[], &[]),
        make_question("q-19", 2, 19, "组合题", &[], &[]),
    ]);
    let schema = answer_schema(&set);
    assert_eq!(schema["not"], json!({}));
    let validator = schema_validator(&schema);
    let valid_supported = answer_value(vec![text_answer("q-ok", "文本")]);
    assert!(!validator.is_valid(&valid_supported));
    assert!(!validator.is_valid(&answer_value(vec![])));
}

#[test]
fn empty_question_set_accepts_only_empty_answers() {
    let set = qset(vec![]);
    let validator = schema_validator(&answer_schema(&set));
    assert!(validator.is_valid(&answer_value(vec![])));
    assert!(!validator.is_valid(&answer_value(vec![text_answer("q", "文本")])));
    assert!(validate_answers(&set, &parse_answer_set(vec![]))
        .unwrap()
        .is_empty());
}

#[test]
fn wrong_answer_kind_is_rejected_before_text_validation() {
    let set = qset(vec![make_question("q-text", 1, 4, "简答题", &[], &[])]);
    let value = answer_value(vec![choice_answer("q-text", &["1"])]);
    let err = validate_value(&set, &value).unwrap_err();
    assert!(matches!(err, AnswerError::KindMismatch { .. }));
    assert!(!schema_validator(&answer_schema(&set)).is_valid(&value));
}

// ---------------------------------------------------------------------------
// 组合题 19：子题结构、答案 schema、校验与摘要
// ---------------------------------------------------------------------------

fn composite_set() -> QuestionSet {
    let child_choice = make_question(
        "c1",
        1,
        0,
        "单选题",
        &[option("X", "A", "甲"), option("Y", "B", "乙")],
        &[],
    );
    let child_multi = make_question(
        "c2",
        2,
        1,
        "多选题",
        &[
            option("1", "A", "甲"),
            option("2", "B", "乙"),
            option("3", "C", "丙"),
        ],
        &[],
    );
    let child_judge = make_question("c3", 3, 3, "判断题", &[], &[]);
    let mut parent = make_question("q-comp", 1, 19, "听力题", &[], &[]);
    parent.children = vec![child_choice, child_multi, child_judge];
    qset(vec![parent])
}

fn composite_answer(qid: &str, answers: Value) -> Value {
    json!({
        "qid": qid,
        "composite": { "answers": answers }
    })
}

#[test]
fn type_19_with_valid_children_is_composite_and_schema_matches_validation() {
    let set = composite_set();
    let parent = &set.questions[0];
    assert_eq!(parent.raw_answer_type, 19);
    assert!(matches!(parent.response, QuestionResponse::Composite {}));
    assert!(!parent.is_unsupported());
    assert!(unsupported_summary(&set).is_none());

    let valid = answer_value(vec![composite_answer(
        "q-comp",
        json!({"c1": "Y", "c2": ["3", "1"], "c3": true}),
    )]);
    let schema = answer_schema(&set);
    assert_ne!(schema["not"], json!({}));
    let validator = schema_validator(&schema);
    assert!(validator.is_valid(&valid));
    let validated = validate_value(&set, &valid).unwrap();
    assert_eq!(validated.len(), 1);
    match &validated[0] {
        ValidatedAnswer::Composite { qid, answers } => {
            assert_eq!(qid, "q-comp");
            assert_eq!(answers.len(), 3);
            assert_eq!(
                answers.get("c1"),
                Some(&xxt_core::contract::v2::CompositeChildAnswer::Choice(
                    "Y".to_owned()
                ))
            );
            assert!(matches!(
                answers.get("c3"),
                Some(xxt_core::contract::v2::CompositeChildAnswer::Judge(true))
            ));
        }
        other => panic!("unexpected validated answer: {other:?}"),
    }
    assert!(
        !format!("{:?}", validated[0]).contains("Y"),
        "ValidatedAnswer 的 Debug 不得回显子题答案"
    );
}

#[test]
fn type_19_invalid_children_fail_closed_without_partial_enablement() {
    let choice_opts = [option("A", "A", "甲")];
    let mut nested = make_question("nested", 1, 0, "单选题", &choice_opts, &[]);
    nested.children = vec![make_question(
        "grandchild",
        1,
        0,
        "单选题",
        &choice_opts,
        &[],
    )];
    let cases: Vec<(&str, Vec<Question>)> = vec![
        ("无子题", vec![]),
        (
            "子题 2 无空位",
            vec![make_question("c1", 1, 2, "填空题", &[], &[])],
        ),
        (
            "子题 5 不属于组合子题",
            vec![make_question("c1", 1, 5, "简答题", &[], &[])],
        ),
        (
            "未知子题 99",
            vec![make_question("c1", 1, 99, "其它题", &[], &[])],
        ),
        (
            "重复子题 qid",
            vec![
                make_question("dup", 1, 0, "单选题", &choice_opts, &[]),
                make_question("dup", 2, 1, "多选题", &choice_opts, &[]),
            ],
        ),
        (
            "空子题 qid",
            vec![
                make_question("", 1, 0, "单选题", &choice_opts, &[]),
                make_question("c2", 2, 1, "多选题", &choice_opts, &[]),
            ],
        ),
        (
            "空白子题 qid",
            vec![make_question("  ", 1, 0, "单选题", &choice_opts, &[])],
        ),
        ("嵌套子题", vec![nested]),
    ];
    for (name, children) in cases {
        let expected_children = if name == "无子题" {
            0
        } else {
            children.len()
        };
        let mut parent = make_question("q-comp", 1, 19, "听力题", &[], &[]);
        parent.children = children;
        let set = qset(vec![parent]);
        let question = &set.questions[0];
        assert_eq!(question.raw_answer_type, 19, "{name}: 父题原码保留");
        assert!(
            matches!(question.response, QuestionResponse::Composite {}),
            "{name}: 响应形态保留 composite，由题目级判据拦截"
        );
        assert!(question.is_unsupported(), "{name}: 必须 fail closed");
        assert_eq!(
            question.children.len(),
            expected_children,
            "{name}: 子题不得被静默丢弃"
        );
        let summary = unsupported_summary(&set).expect("必须产出 unsupported 摘要");
        assert_eq!(summary.unsupported_count, 1, "{name}: 只计父题一次");
        assert_eq!(summary.raw_types.get("19"), Some(&1), "{name}");
        assert_eq!(summary.qids, vec!["q-comp".to_owned()], "{name}");

        let schema = answer_schema(&set);
        assert_eq!(schema["not"], json!({}), "{name}: schema 必须阻断");
        let value = answer_value(vec![composite_answer("q-comp", json!({}))]);
        assert!(!schema_validator(&schema).is_valid(&value), "{name}");
        let err = validate_value(&set, &value).unwrap_err();
        assert!(
            matches!(err, AnswerError::QuestionUnsupported { .. }),
            "{name}: 先报 QuestionUnsupported，得到 {err:?}"
        );
        assert_eq!(err.code(), ErrorCode::Unsupported, "{name}");
    }
}

#[test]
fn type_19_schema_and_validation_reject_malformed_answers() {
    let set = composite_set();
    let schema = answer_schema(&set);
    let validator = schema_validator(&schema);
    let invalid_cases: Vec<(&str, Value)> = vec![
        (
            "缺一个子题",
            composite_answer("q-comp", json!({"c1": "X", "c2": ["1"]})),
        ),
        ("全缺", composite_answer("q-comp", json!({}))),
        (
            "多余未知 qid",
            composite_answer(
                "q-comp",
                json!({"c1": "X", "c2": ["1"], "c3": true, "extra": "x"}),
            ),
        ),
        (
            "单选给数组",
            composite_answer("q-comp", json!({"c1": ["X"], "c2": ["1"], "c3": true})),
        ),
        (
            "多选给字符串",
            composite_answer("q-comp", json!({"c1": "X", "c2": "1", "c3": true})),
        ),
        (
            "判断给字符串",
            composite_answer("q-comp", json!({"c1": "X", "c2": ["1"], "c3": "true"})),
        ),
        (
            "单选未知选项",
            composite_answer("q-comp", json!({"c1": "Z", "c2": ["1"], "c3": true})),
        ),
        (
            "多选未知选项",
            composite_answer("q-comp", json!({"c1": "X", "c2": ["1", "Z"], "c3": true})),
        ),
        (
            "多选空集合",
            composite_answer("q-comp", json!({"c1": "X", "c2": [], "c3": true})),
        ),
        (
            "多选重复键",
            composite_answer("q-comp", json!({"c1": "X", "c2": ["1", "1"], "c3": true})),
        ),
    ];
    for (name, answer) in invalid_cases {
        let value = answer_value(vec![answer]);
        assert!(!validator.is_valid(&value), "{name}: JSON Schema 必须拒绝");
        assert!(
            validate_value(&set, &value).is_err(),
            "{name}: 校验必须拒绝"
        );
    }

    let duplicate_child = format!(
        r#"{{"schema_version":"{ASET_SCHEMA}","answers":[{{"qid":"q-comp","composite":{{"answers":{{"c1":"X","c1":"Y","c2":["1"],"c3":true}}}}}}]}}"#
    );
    let err = serde_json::from_str::<AnswerSet>(&duplicate_child)
        .expect_err("原始 JSON 中重复子题 qid 必须被拒绝");
    assert!(err.to_string().contains("duplicate child qid"), "{err}");
    for raw in [
        r#"{"qid":"q-comp","composite":{"answers":[]}}"#,
        r#"{"qid":"q-comp","composite":{"answers":{},"extra":1}}"#,
        r#"{"qid":"q-comp","composite":"x"}"#,
    ] {
        assert!(
            serde_json::from_str::<AnswerSet>(&format!(
                r#"{{"schema_version":"{ASET_SCHEMA}","answers":[{raw}]}}"#
            ))
            .is_err(),
            "结构异常必须被拒绝：{raw}"
        );
    }

    let wrong_kind = answer_value(vec![choice_answer("q-comp", &["X"])]);
    assert!(!validator.is_valid(&wrong_kind));
    assert!(matches!(
        validate_value(&set, &wrong_kind).unwrap_err(),
        AnswerError::KindMismatch { .. }
    ));

    let secret = answer_value(vec![composite_answer(
        "q-comp",
        json!({"c1": "SECRET_OPTION_KEY", "c2": ["1"], "c3": true}),
    )]);
    let err = validate_value(&set, &secret).unwrap_err();
    assert!(!err.to_string().contains("SECRET_OPTION_KEY"));
    assert!(!format!("{err:?}").contains("SECRET_OPTION_KEY"));
}

#[test]
fn type_19_canonical_json_and_digest_are_order_independent() {
    let set = composite_set();
    let a = format!(
        r#"{{"schema_version":"{ASET_SCHEMA}","answers":[{{"qid":"q-comp","composite":{{"answers":{{"c1":"Y","c2":["3","1"],"c3":true}}}}}}]}}"#
    );
    let b = format!(
        r#"{{"schema_version":"{ASET_SCHEMA}","answers":[{{"qid":"q-comp","composite":{{"answers":{{"c3":true,"c2":["1","3"],"c1":"Y"}}}}}}]}}"#
    );
    let a: AnswerSet = serde_json::from_str(&a).unwrap();
    let b: AnswerSet = serde_json::from_str(&b).unwrap();
    assert_eq!(
        xxt_core::contract::v2::answer_set_digest(&a),
        xxt_core::contract::v2::answer_set_digest(&b)
    );
    let canonical_objects = canonical_json(&json!({"b": 1, "a": {"d": 2, "c": 3}})).unwrap();
    assert_eq!(canonical_objects, r#"{"a":{"c":3,"d":2},"b":1}"#);
    let canonical_a = canonical_json(&serde_json::to_value(&a).unwrap()).unwrap();
    assert_eq!(
        canonical_a,
        r#"{"answers":[{"composite":{"answers":{"c1":"Y","c2":["3","1"],"c3":true}},"qid":"q-comp"}],"schema_version":"xxt.answer-set/v1"}"#
    );
    let validated = validate_answers(&set, &a).unwrap();
    assert!(matches!(validated[0], ValidatedAnswer::Composite { .. }));
}

fn composite_all_types_set(raw: i64) -> QuestionSet {
    let child_choice = make_question(
        "c1",
        1,
        0,
        "单选题",
        &[option("X", "A", "甲"), option("Y", "B", "乙")],
        &[],
    );
    let child_multi = make_question(
        "c2",
        2,
        1,
        "多选题",
        &[
            option("1", "A", "甲"),
            option("2", "B", "乙"),
            option("3", "C", "丙"),
        ],
        &[],
    );
    let child_fill = make_question("c3", 3, 2, "填空题", &[], &[1, 2]);
    let child_judge = make_question("c4", 4, 3, "判断题", &[], &[]);
    let child_text = make_question("c5", 5, 4, "简答题", &[], &[]);
    let mut parent = make_question("q-comp", 1, raw, "组合题", &[], &[]);
    parent.children = vec![
        child_choice,
        child_multi,
        child_fill,
        child_judge,
        child_text,
    ];
    qset(vec![parent])
}

fn composite_all_types_answer() -> Value {
    answer_value(vec![composite_answer(
        "q-comp",
        json!({
            "c1": "Y",
            "c2": ["3", "1"],
            "c3": {"blanks": [
                {"index": 1, "text": "甲 & 乙"},
                {"index": 2, "text": "丙"}
            ]},
            "c4": true,
            "c5": {"text": "说明文字 <安全>"}
        }),
    )])
}

#[test]
fn composite_14_15_16_19_support_children_0_to_4_and_schema_matches_validation() {
    for raw in [14, 15, 16, 19] {
        let set = composite_all_types_set(raw);
        let question = &set.questions[0];
        assert_eq!(question.raw_answer_type, raw);
        assert!(matches!(question.response, QuestionResponse::Composite {}));
        assert!(!question.is_unsupported(), "raw={raw}");
        assert!(unsupported_summary(&set).is_none(), "raw={raw}");

        let valid = composite_all_types_answer();
        let schema = answer_schema(&set);
        assert_ne!(schema["not"], json!({}), "raw={raw}");
        assert!(
            schema_validator(&schema).is_valid(&valid),
            "raw={raw}: schema 必须接受全子题答案"
        );
        let validated = validate_value(&set, &valid).unwrap();
        match &validated[0] {
            ValidatedAnswer::Composite { answers, .. } => {
                assert_eq!(answers.len(), 5);
                assert!(matches!(
                    answers.get("c3"),
                    Some(xxt_core::contract::v2::CompositeChildAnswer::FillBlank(_))
                ));
                assert!(matches!(
                    answers.get("c5"),
                    Some(xxt_core::contract::v2::CompositeChildAnswer::Text(_))
                ));
            }
            other => panic!("raw={raw}: unexpected validated answer: {other:?}"),
        }
        let debug = format!("{:?}", validated[0]);
        for secret in ["甲 & 乙", "说明文字", "Y", "3"] {
            assert!(!debug.contains(secret), "raw={raw}: Debug 泄露 {secret}");
        }
    }
}

#[test]
fn composite_child_fill_and_text_answers_reject_malformed_values() {
    let set = composite_all_types_set(19);
    let schema = answer_schema(&set);
    let validator = schema_validator(&schema);
    let base = json!({
        "c1": "Y",
        "c2": ["1"],
        "c3": {"blanks": [{"index": 1, "text": "甲"}, {"index": 2, "text": "乙"}]},
        "c4": true,
        "c5": {"text": "文本"}
    });
    let invalid_cases: Vec<(&str, Value)> = vec![
        (
            "填空缺少一空",
            json!({
                "c1": "Y", "c2": ["1"],
                "c3": {"blanks": [{"index": 1, "text": "甲"}]},
                "c4": true, "c5": {"text": "文本"}
            }),
        ),
        (
            "填空索引错序",
            json!({
                "c1": "Y", "c2": ["1"],
                "c3": {"blanks": [{"index": 2, "text": "乙"}, {"index": 1, "text": "甲"}]},
                "c4": true, "c5": {"text": "文本"}
            }),
        ),
        (
            "填空文本为 HTML",
            json!({
                "c1": "Y", "c2": ["1"],
                "c3": {"blanks": [{"index": 1, "text": "<b>甲</b>"}, {"index": 2, "text": "乙"}]},
                "c4": true, "c5": {"text": "文本"}
            }),
        ),
        (
            "文本给字符串",
            json!({
                "c1": "Y", "c2": ["1"],
                "c3": {"blanks": [{"index": 1, "text": "甲"}, {"index": 2, "text": "乙"}]},
                "c4": true, "c5": "文本"
            }),
        ),
        (
            "文本为 HTML",
            json!({
                "c1": "Y", "c2": ["1"],
                "c3": {"blanks": [{"index": 1, "text": "甲"}, {"index": 2, "text": "乙"}]},
                "c4": true, "c5": {"text": "<i>文本</i>"}
            }),
        ),
        (
            "多一个未知字段",
            json!({
                "c1": "Y", "c2": ["1"],
                "c3": {"blanks": [{"index": 1, "text": "甲"}, {"index": 2, "text": "乙"}]},
                "c4": true, "c5": {"text": "文本", "extra": 1}
            }),
        ),
    ];
    for (name, child_answers) in invalid_cases {
        let value = answer_value(vec![composite_answer("q-comp", child_answers.clone())]);
        assert!(!validator.is_valid(&value), "{name}: schema 必须拒绝");
        match serde_json::from_value::<AnswerSet>(value.clone()) {
            Ok(answers) => {
                assert!(
                    validate_answers(&set, &answers).is_err(),
                    "{name}: 校验必须拒绝"
                );
            }
            Err(_) => assert!(
                name == "文本给字符串" || name == "多一个未知字段",
                "{name}: 不应因反序列化失败"
            ),
        }
    }

    let valid = answer_value(vec![composite_answer("q-comp", base.clone())]);
    assert!(validator.is_valid(&valid));
    assert!(validate_value(&set, &valid).is_ok());

    let reversed = answer_value(vec![composite_answer(
        "q-comp",
        json!({
            "c5": {"text": "文本"},
            "c4": true,
            "c3": {"blanks": [{"index": 2, "text": "乙"}, {"index": 1, "text": "甲"}]},
            "c2": ["1"],
            "c1": "Y"
        }),
    )]);
    let a: AnswerSet = serde_json::from_value(valid).unwrap();
    let b: AnswerSet = serde_json::from_value(reversed).unwrap();
    assert_eq!(
        xxt_core::contract::v2::answer_set_digest(&a),
        xxt_core::contract::v2::answer_set_digest(&b)
    );
}

// 防止未使用告警：确保 AnswerSetVersion 的常量值被测试覆盖。
#[test]
fn version_constants_are_stable() {
    assert_eq!(QuestionSetVersion::AS_STR, QSET_SCHEMA);
    assert_eq!(AnswerSetVersion::AS_STR, ASET_SCHEMA);
}
