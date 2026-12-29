//! `answer` 题型契约与解析的离线测试：raw 6 论述、文本 HTML 约束、多空与判断边界。
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use xxt::chaoxing::dowork::parse_dowork;
use xxt::kernel::artifact::{recheck_validated_artifact, validate_answers};
use xxt::packs::library::build_question_set;
use xxt::proto::model::Response;
use xxt::proto::parse::dowork as proto_dowork;
use xxt_core::contract::v2::{
    AnswerError, AnswerSet, ErrorCode, QuestionResponse, QuestionSet, TextMode, ValidatedAnswer,
    answer_schema, answer_set_digest, question_set_digest,
};

const SYNTHETIC: &str = r#"<!DOCTYPE html>
<html lang="zh">
<head><meta charset="utf-8"><title>合成页：题型与表单编码</title></head>
<body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="courseId" name="courseId" value="23456789" />
<input type="hidden" id="classId" name="classId" value="1122334" />
<input type="hidden" id="cpi" name="cpi" value="99" />
<input type="hidden" id="workId" name="workRelationId" value="301" />
<input type="hidden" id="answerId" name="workAnswerId" value="0" />
<input type="hidden" id="userId" value="1" />
<input type="hidden" id="uploadEnc" value="u" />
<input type="hidden" id="uploadTimeStamp" value="1" />
<input type="hidden" id="uploadtype" value="work" />
<input type="hidden" id="enc" value="e" />
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" />
<input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<input type="hidden" id="answertype601" name="answertype601" value="6" />
<input type="hidden" id="answer601" name="answer601" value="" />
<input type="hidden" id="answertype602" name="answertype602" value="2" />
<input type="hidden" id="answer602" name="answer602" value="" />
<input type="hidden" id="answertype603" name="answertype603" value="2" />
<input type="hidden" id="answer603" name="answer603" value="" />
<input type="hidden" id="answertype604" name="answertype604" value="3" />
<input type="hidden" id="answer604" name="answer604" value="" />
<input type="hidden" id="answertype605" name="answertype605" value="0" />
<input type="hidden" id="answer605" name="answer605" value="" />
<input type="hidden" id="answertype606" name="answertype606" value="1" />
<input type="hidden" id="answer606" name="answer606" value="" />
<h2 class="mark_title">合成题型作业</h2>
<div class="questionLi" id="question601" typeName="论述题"><h3 class="mark_name"><span class="colorShallow">(论述题)</span><p>论述题题干</p></h3></div>
<div class="questionLi" id="question602" typeName="填空题"><h3 class="mark_name"><span class="colorShallow">(填空题)</span><p>甲<input type="text" name="answerEditor6021" value="" />乙<input type="text" name="answerEditor6022" value="" />丙</p></h3></div>
<div class="questionLi" id="question603" typeName="填空题"><h3 class="mark_name"><span class="colorShallow">(填空题)</span><p>甲【1】乙【2】丙</p></h3></div>
<div class="questionLi" id="question604" typeName="判断题"><h3 class="mark_name"><span class="colorShallow">(判断题)</span><p>判断题</p></h3>
<div class="answerBg workTextWrap"><span class="choice604 num_option" data="true">A</span><div class="answer_p"><p>正确</p></div></div>
<div class="answerBg workTextWrap"><span class="choice604 num_option" data="false">B</span><div class="answer_p"><p>错误</p></div></div></div>
<div class="questionLi" id="question605" typeName="单选题"><h3 class="mark_name"><span class="colorShallow">(单选题)</span><p>选项 key 与 label 不同</p></h3>
<div class="answerBg workTextWrap"><span class="choice605 num_option" data="K2">A</span><div class="answer_p"><p>第一项</p></div></div>
<div class="answerBg workTextWrap"><span class="choice605 num_option" data="K1">B</span><div class="answer_p"><p>第二项</p></div></div></div>
<div class="questionLi" id="question606" typeName="多选题"><h3 class="mark_name"><span class="colorShallow">(多选题)</span><p>多选 data key</p></h3>
<div class="answerBg workTextWrap"><span class="choice606 num_option_dx" data="M2">A</span><div class="answer_p"><p>红</p></div></div>
<div class="answerBg workTextWrap"><span class="choice606 num_option_dx" data="M1">B</span><div class="answer_p"><p>蓝</p></div></div></div>
</form></body></html>"#;

macro_rules! tb { ($($t:tt)*) => { $($t)* }; }
tb! {
fn question_set(html: &str) -> QuestionSet {
    let page = parse_dowork(html).expect("合成作答页应能解析");
    build_question_set(Some(&page)).expect("合成作答页应能构建题目集")
}
fn answers_set(answers: Value) -> AnswerSet {
    serde_json::from_value(json!({ "schema_version": "xxt.answer-set/v1", "answers": answers })).expect("答案 JSON 应能反序列化")
}
fn valid_answers() -> Value {
    json!([
        {"qid": "601", "text": {"text": "第一行 & < 3\n第二行"}},
        {"qid": "602", "fill_blank": {"blanks": [{"index": 1, "text": "main"}, {"index": 2, "text": "argv"}]}},
        {"qid": "603", "fill_blank": {"blanks": [{"index": 1, "text": "甲"}, {"index": 2, "text": "乙"}]}},
        {"qid": "604", "judge": {"value": false}},
        {"qid": "605", "choice": {"option_keys": ["K2"]}},
        {"qid": "606", "multi_choice": {"option_keys": ["M2", "M1"]}}
    ])
}
fn base_page(extra_fields: &str, questions: &str) -> String {
    format!(r#"<!doctype html><html><body>
<h2 class="mark_title">合成题型页</h2>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" />
<input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
{extra_fields}
{questions}
</form></body></html>"#)
}
fn composite_page(raw: &str, children: &str) -> String {
    base_page(&format!(r#"
<input type="hidden" id="answertype141" name="answertype141" value="{raw}" />
<input type="hidden" id="answer141" name="answer141" value="" />"#),
        &format!(r#"
<div class="questionLi" id="question141" typeName="听力题">
<h3 class="mark_name"><p>组合题材料</p></h3>
{children}
</div>"#))
}
fn fill_indices(response: &QuestionResponse) -> Option<Vec<u32>> {
    match response { QuestionResponse::FillBlank { blanks } => Some(blanks.iter().map(|s| s.index).collect()), _ => None }
}

#[test]
fn raw_6_parses_as_long_text_and_other_shapes_keep_keys_and_blanks() {
    let set = question_set(SYNTHETIC);
    let by_qid = |qid: &str| set.questions.iter().find(|q| q.qid == qid).unwrap_or_else(|| panic!("缺少题目 {qid}"));
    let essay = by_qid("601");
    assert_eq!((essay.raw_answer_type, essay.type_name.as_str()), (6, "论述题"));
    assert!(matches!(essay.response, QuestionResponse::Text { mode: TextMode::Long }));
    assert!(!essay.is_unsupported());
    assert_eq!(fill_indices(&by_qid("602").response), Some(vec![1, 2]));
    assert_eq!(fill_indices(&by_qid("603").response), Some(vec![1, 2]));
    assert!(matches!(by_qid("604").response, QuestionResponse::Judge {}));
    let QuestionResponse::Choice { options } = &by_qid("605").response else { panic!("605 应为单选题") };
    assert_eq!(options.iter().map(|o| (o.key.as_str(), o.label.as_str())).collect::<Vec<_>>(), [("K2", "A"), ("K1", "B")]);
    let QuestionResponse::MultiChoice { options } = &by_qid("606").response else { panic!("606 应为多选题") };
    assert_eq!(options.iter().map(|o| o.key.as_str()).collect::<Vec<_>>(), ["M2", "M1"]);
}

#[test]
fn raw_6_validates_and_schema_accepts_plain_text_only() {
    let set = question_set(SYNTHETIC);
    let valid = answers_set(valid_answers());
    let validated = validate_answers(&set, &valid).expect("合法答案应通过");
    assert!(matches!(&validated[0], ValidatedAnswer::Text { text, .. } if text == "第一行 & < 3\n第二行"));
    let validator = jsonschema::validator_for(&answer_schema(&set)).expect("answer schema 应是合法 JSON Schema");
    assert!(validator.is_valid(&serde_json::to_value(&valid).unwrap()));
    for bad in ["<p>正文</p>", "<br>", "   ", "a\u{feff}b", "a\u{0007}b"] {
        let mut answers = valid_answers(); answers[0]["text"]["text"] = Value::String(bad.to_owned());
        let invalid = answers_set(answers);
        let err = validate_answers(&set, &invalid).expect_err("非法文本应被拒绝");
        assert!(matches!(err, AnswerError::InvalidAnswer { .. }), "bad={bad:?} got {err:?}");
        assert!(!validator.is_valid(&serde_json::to_value(&invalid).unwrap()), "schema 应拒绝 {bad:?}");
    }
}

#[test]
fn text_artifacts_are_serialized_schema_checked_and_validated_without_echoing_paths() {
    let set = question_set(SYNTHETIC);
    let mut answers = valid_answers();
    let missing = if cfg!(windows) { "C:/definitely-missing-artifact.png" } else { "/definitely-missing-artifact.png" };
    answers[0]["text"]["artifacts"] = json!([{"kind": "image", "path": missing, "filename": "图.png", "mime": "image/png"}]);
    let answer_set = answers_set(answers);
    let validator = jsonschema::validator_for(&answer_schema(&set)).expect("answer schema 应是合法 JSON Schema");
    let valid_json = serde_json::to_value(&answer_set).unwrap();
    assert!(validator.is_valid(&valid_json), "schema 应接受 artifact 声明");
    let err = validate_answers(&set, &answer_set).expect_err("不存在的附件必须拒绝");
    assert_eq!(err.code(), ErrorCode::ValidationFailed);
    assert!(!err.to_string().contains(missing), "错误不得回显本地路径");
    assert!(matches!(err, AnswerError::InvalidAnswer { field: "artifact.path", .. }));
    let mut bad_kind = valid_json; bad_kind["answers"][0]["text"]["artifacts"][0]["kind"] = json!("video");
    assert!(!validator.is_valid(&bad_kind), "schema 应拒绝未知 kind");
}

#[test]
fn raw_6_changes_question_set_digest_and_schema_mode_is_explicit() {
    let set = question_set(SYNTHETIC);
    let long_digest = question_set_digest(&set);
    let mut short_set = set.clone(); short_set.questions[0].response = QuestionResponse::Text { mode: TextMode::Short };
    assert_ne!(question_set_digest(&short_set), long_digest);
    let schema = answer_schema(&set);
    let items = schema["properties"]["answers"]["items"]["oneOf"].as_array().expect("answers 项应有 oneOf");
    let q601 = items.iter().find(|item| item["properties"]["qid"]["const"] == "601").expect("schema 应包含 qid 601");
    let text = &q601["properties"]["text"]["properties"]["text"];
    assert_eq!(text["maxLength"], json!(4096));
    assert!(text["allOf"].as_array().expect("纯文本约束应保留").iter().any(|rule| rule.get("not").is_some()));
}

#[test]
fn both_parsers_count_editor_blanks_outside_stem_and_accept_optionless_judge() {
    let html = r#"<!doctype html><html><body><h2 class="mark_title">协议解析边界</h2>
<input type="hidden" id="answertype11" value="2" /><input type="hidden" id="answertype12" value="3" />
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" /><input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<input type="hidden" id="answer11" name="answer11" value="" /><input type="hidden" id="answer12" name="answer12" value="" />
<div class="questionLi" id="question11" typeName="填空题"><h3 class="mark_name"><p>两个空</p></h3>
<input type="text" name="answerEditor111" value="" /><input type="text" name="answerEditor112" value="" /></div>
<div class="questionLi" id="question12" typeName="判断题"><h3 class="mark_name"><p>没有选项行</p></h3></div>
</form></body></html>"#;
    let proto = proto_dowork::parse_dowork(html).expect("合成页应能解析");
    assert!(matches!(proto.questions[0].response, Response::FillBlank { blanks: Some(2) }), "proto: 题干外 editor 空位应计入");
    assert!(matches!(proto.questions[1].response, Response::Judge), "proto: 判断题不应因缺选项行被判 drift");
    let prod = parse_dowork(html).expect("生产解析器应能解析");
    assert!(matches!(prod.questions[0].response, Response::FillBlank { blanks: Some(2) }), "production: 题干外 editor 空位应计入");
    assert!(matches!(prod.questions[1].response, Response::Judge), "production: 判断题不应因缺选项行被判 drift");
}

#[test]
fn textarea_editor_blanks_outside_stem_count_and_validate() {
    let html = r#"<!doctype html><html><body><h2 class="mark_title">textarea 填空</h2>
<input type="hidden" id="answertype21" name="answertype21" value="2" /><input type="hidden" id="answer21" name="answer21" value="" />
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" /><input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<div class="questionLi" id="question21" typeName="填空题"><h3 class="mark_name"><p>题干没有编号占位</p></h3>
<textarea name="answerEditor211"></textarea><textarea name="answerEditor212"></textarea></div>
</form></body></html>"#;
    let page = proto_dowork::parse_dowork(html).expect("textarea 合成页应能解析");
    assert_eq!(page.questions[0].stem, "题干没有编号占位");
    let Response::FillBlank { blanks: Some(count) } = page.questions[0].response else { panic!("textarea 空位未计入") };
    assert_eq!(count, 2);
    let set = question_set(html);
    assert_eq!(set.questions[0].stem, "题干没有编号占位");
    assert_eq!(fill_indices(&set.questions[0].response), Some(vec![1, 2]));
    let answers = answers_set(json!([{"qid": "21", "fill_blank": {"blanks": [{"index": 1, "text": "甲"}, {"index": 2, "text": "乙"}]}}]));
    validate_answers(&set, &answers).expect("textarea 空位应可作答");
}

#[test]
fn unverified_raw_17_stays_unsupported_and_fails_closed() {
    let html = r#"<!doctype html><html><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="courseId" name="courseId" value="1" /><input type="hidden" id="classId" name="classId" value="2" />
<input type="hidden" id="cpi" name="cpi" value="3" /><input type="hidden" id="workId" name="workRelationId" value="4" />
<input type="hidden" id="answerId" name="workAnswerId" value="0" /><input type="hidden" id="userId" value="1" />
<input type="hidden" id="uploadEnc" value="u" /><input type="hidden" id="uploadTimeStamp" value="1" />
<input type="hidden" id="uploadtype" value="work" /><input type="hidden" id="enc" value="e" />
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" /><input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<h2 class="mark_title">未验证题型</h2>
<input type="hidden" id="answertype17" name="answertype17" value="17" /><input type="hidden" id="answer17" name="answer17" value="" />
<div class="questionLi" id="question17" typeName="编程题"><h3 class="mark_name"><p>未验证编程题</p></h3></div>
</form></body></html>"#;
    let set = question_set(html);
    assert_eq!(set.questions[0].raw_answer_type, 17);
    assert!(set.questions[0].is_unsupported());
    assert_eq!(answer_schema(&set)["not"], json!({}));
    let err = validate_answers(&set, &answers_set(json!([{"qid": "17", "text": {"text": "正文"}}]))).expect_err("未验证题型应 fail closed");
    assert_eq!(err.code(), ErrorCode::Unsupported);
}

#[test]
fn raw_9_and_10_parse_multi_blanks_consistently_and_encode_per_editor() {
    let html = base_page(r#"
<input type="hidden" id="answertype91" name="answertype91" value="9" /><input type="hidden" id="answer91" name="answer91" value="" />
<input type="hidden" id="tiankongsize91" name="tiankongsize91" value="2" />
<input type="hidden" id="answertype92" name="answertype92" value="10" /><input type="hidden" id="answer92" name="answer92" value="" />
<input type="hidden" id="tiankongsize92" name="tiankongsize92" value="2" />"#, r#"
<div class="questionLi" id="question91" typeName="编程题"><h3 class="mark_name"><p>甲<input type="text" name="answerEditor911" value="" />乙<input type="text" name="answerEditor912" value="" />丙</p></h3></div>
<div class="questionLi" id="question92" typeName="其它题"><h3 class="mark_name"><p>第一空与第二空</p></h3>
<textarea name="answerEditor921"></textarea><textarea name="answerEditor922"></textarea></div>"#);
    let proto_page = proto_dowork::parse_dowork(&html).expect("proto 应解析 9/10");
    let prod_page = parse_dowork(&html).expect("生产解析器应解析 9/10");
    for page in [&proto_page.questions, &prod_page.questions] {
        assert_eq!(page.len(), 2);
        for (q, expected) in page.iter().zip(["91", "92"]) {
            assert_eq!(q.qid, expected);
            assert!(matches!(q.response, Response::FillBlank { blanks: Some(2) }), "{} 应为 2 空", q.qid);
        }
    }
    let set = build_question_set(Some(&prod_page)).expect("应构建题目集");
    for q in &set.questions {
        assert!(matches!(q.raw_answer_type, 9 | 10));
        assert_eq!(fill_indices(&q.response), Some(vec![1, 2]), "{} 空位不符", q.qid);
        assert!(!q.is_unsupported());
    }
    let answers = answers_set(json!([
        {"qid": "91", "fill_blank": {"blanks": [{"index": 1, "text": "甲 & <一>"}, {"index": 2, "text": "乙"}]}},
        {"qid": "92", "fill_blank": {"blanks": [{"index": 1, "text": "丙"}, {"index": 2, "text": "丁"}]}}
    ]));
    validate_answers(&set, &answers).expect("9/10 多空答案应通过");
    let validator = jsonschema::validator_for(&answer_schema(&set)).expect("schema 应合法");
    assert!(validator.is_valid(&serde_json::to_value(&answers).unwrap()));
    let short = base_page(r#"
<input type="hidden" id="answertype91" name="answertype91" value="9" /><input type="hidden" id="answer91" name="answer91" value="" />
<input type="hidden" id="tiankongsize91" name="tiankongsize91" value="2" />"#, r#"
<div class="questionLi" id="question91" typeName="编程题"><h3 class="mark_name"><p>只有一空</p></h3><input type="text" name="answerEditor911" value="" /></div>"#);
    let proto_bad = proto_dowork::parse_dowork(&short).expect("畸形空位不应拖垮整页");
    let prod_bad = parse_dowork(&short).expect("畸形空位不应拖垮整页");
    assert!(matches!(proto_bad.questions[0].response, Response::Unsupported { .. }));
    assert!(matches!(prod_bad.questions[0].response, Response::Unsupported { .. }));
    let bad_set = build_question_set(Some(&prod_bad)).expect("畸形题应构建为 unsupported");
    assert!(bad_set.questions[0].is_unsupported());
    assert_eq!(answer_schema(&bad_set)["not"], json!({}));
    let bad_answers = answers_set(json!([{"qid": "91", "fill_blank": {"blanks": [{"index": 1, "text": "甲"}, {"index": 2, "text": "乙"}]}}]));
    assert_eq!(validate_answers(&bad_set, &bad_answers).expect_err("畸形多空必须 fail closed").code(), ErrorCode::Unsupported);
    for (declared, editors) in [
        ("x", r#"<input type="text" name="answerEditor931" value="" /><input type="text" name="answerEditor932" value="" />"#),
        ("0", r#"<input type="text" name="answerEditor931" value="" />"#),
        ("2", r#"<input type="text" name="answerEditor931" value="" /><input type="text" name="answerEditor933" value="" />"#),
    ] {
        let html = base_page(&format!(r#"
<input type="hidden" id="answertype93" name="answertype93" value="10" /><input type="hidden" id="answer93" name="answer93" value="" />
<input type="hidden" id="tiankongsize93" name="tiankongsize93" value="{declared}" />"#), &format!(r#"
<div class="questionLi" id="question93" typeName="其它题"><h3 class="mark_name"><p>畸形多空</p></h3>{editors}</div>"#));
        let proto = proto_dowork::parse_dowork(&html).expect("畸形多空应保留为 unsupported 题");
        let prod = parse_dowork(&html).expect("畸形多空应保留为 unsupported 题");
        assert!(matches!(proto.questions[0].response, Response::Unsupported { .. }));
        assert!(matches!(prod.questions[0].response, Response::Unsupported { .. }));
        assert!(build_question_set(Some(&prod)).unwrap().questions[0].is_unsupported());
    }
}

#[test]
fn raw_5_7_8_18_are_short_text_in_both_parsers_and_contract() {
    let raws = ["5", "7", "8", "18"];
    let fields: String = raws.iter().map(|raw| format!(r#"<input type="hidden" id="answertype7{raw}" name="answertype7{raw}" value="{raw}" /><input type="hidden" id="answer7{raw}" name="answer7{raw}" value="" />"#)).collect::<Vec<_>>().join("\n");
    let questions: String = raws.iter().map(|raw| format!(r#"<div class="questionLi" id="question7{raw}" typeName="简答题"><h3 class="mark_name"><p>文本题 {raw}</p></h3></div>"#)).collect::<Vec<_>>().join("\n");
    let html = base_page(&fields, &questions);
    let proto = proto_dowork::parse_dowork(&html).expect("proto 应解析 5/7/8/18");
    let prod = parse_dowork(&html).expect("生产解析器应解析 5/7/8/18");
    for q in proto.questions.iter().chain(prod.questions.iter()) { assert!(matches!(q.response, Response::Text), "{} 应为 Text", q.qid); }
    let set = build_question_set(Some(&prod)).unwrap();
    for (index, q) in set.questions.iter().enumerate() {
        assert_eq!(q.raw_answer_type, [5, 7, 8, 18][index]);
        assert!(matches!(q.response, QuestionResponse::Text { mode: TextMode::Short }));
        assert!(!q.is_unsupported());
    }
    let answers = answers_set(json!([{"qid": "75", "text": {"text": "五"}}, {"qid": "77", "text": {"text": "七"}}, {"qid": "78", "text": {"text": "八"}}, {"qid": "718", "text": {"text": "十八"}}]));
    validate_answers(&set, &answers).expect("文本答案应通过");
    assert!(jsonschema::validator_for(&answer_schema(&set)).expect("schema 应合法").is_valid(&serde_json::to_value(&answers).unwrap()));
}

#[test]
fn composite_14_15_16_parse_children_0_to_4_and_malformed_nested_fail_closed() {
    let (c0, c1, c2, c3, c4) = ("11111111-1111-4111-8111-111111111111", "22222222-2222-4222-8222-222222222222", "33333333-3333-4333-8333-333333333333", "44444444-4444-4444-8444-444444444444", "55555555-5555-4555-8555-555555555555");
    let children = format!(r#"
<div class="reading_answer" itemId="{c0}" qtype="0"><div class="reader_answer_tit"><p>单选子题</p></div>
<div class="answer"><span class="num_option" data="A">A</span><div class="answer_p"><p>甲</p></div></div>
<div class="answer"><span class="num_option" data="B">B</span><div class="answer_p"><p>乙</p></div></div></div>
<div class="reading_answer" itemId="{c1}" qtype="1"><div class="reader_answer_tit"><p>多选子题</p></div>
<ul class="mark_letter"><li>A. <p>甲</p></li><li>B. <p>乙</p></li></ul></div>
<div class="reading_answer" itemId="{c2}" qtype="2"><div class="reader_answer_tit"><p>填空子题</p></div>
<input type="hidden" id="blankNum{c2}" value="2" /><input type="text" name="answerEditor{c2}1" value="" /><input type="text" name="answerEditor{c2}2" value="" /></div>
<div class="reading_answer" itemId="{c3}" qtype="3"><div class="reader_answer_tit"><p>判断子题</p></div></div>
<div class="reading_answer" itemId="{c4}" qtype="4"><div class="reader_answer_tit"><p>文本子题</p></div></div>"#);
    for raw in ["14", "15", "16"] {
        let html = composite_page(raw, &children);
        let proto = proto_dowork::parse_dowork(&html).expect("proto 应解析组合题");
        let prod = parse_dowork(&html).expect("生产解析器应解析组合题");
        let check_page = |questions: &[xxt::proto::model::Question]| {
            let parent = &questions[0];
            assert!(matches!(parent.response, Response::Composite));
            assert_eq!(parent.children.len(), 5, "raw={raw}");
            assert!(matches!(parent.children[0].response, Response::Choice));
            assert!(matches!(parent.children[1].response, Response::MultiChoice));
            assert!(matches!(parent.children[2].response, Response::FillBlank { blanks: Some(2) }));
            assert!(matches!(parent.children[3].response, Response::Judge));
            assert!(matches!(parent.children[4].response, Response::Text));
        };
        check_page(&proto.questions); check_page(&prod.questions);
        let set = build_question_set(Some(&prod)).unwrap();
        let parent = &set.questions[0];
        assert_eq!(parent.raw_answer_type, raw.parse::<i64>().unwrap());
        assert!(matches!(parent.response, QuestionResponse::Composite {}));
        assert_eq!(parent.children.len(), 5);
        assert!(!parent.is_unsupported(), "raw={raw}");
        assert_eq!(fill_indices(&parent.children[2].response), Some(vec![1, 2]));
        let answers = answers_set(json!([{"qid": "141", "composite": {"answers": {
            c0: "B", c1: ["B", "A"], c2: {"blanks": [{"index": 1, "text": "子一"}, {"index": 2, "text": "子二"}]}, c3: false, c4: {"text": "子题说明"}
        }}}]));
        validate_answers(&set, &answers).expect("组合 0..4 答案应通过");
        assert!(jsonschema::validator_for(&answer_schema(&set)).expect("schema 应合法").is_valid(&serde_json::to_value(&answers).unwrap()));
    }
    let nested = format!(r#"
<div class="reading_answer" itemId="{c0}" qtype="0"><div class="reader_answer_tit"><p>外层</p></div>
<div class="answer"><span class="num_option" data="A">A</span><div class="answer_p"><p>甲</p></div></div>
<div class="reading_answer" itemId="{c1}" qtype="3"><div class="reader_answer_tit"><p>内层</p></div></div></div>"#);
    let html = composite_page("19", &nested);
    let proto = proto_dowork::parse_dowork(&html).expect("嵌套应标记 unsupported");
    let prod = parse_dowork(&html).expect("嵌套应标记 unsupported");
    assert!(matches!(proto.questions[0].response, Response::Unsupported { .. }));
    assert!(matches!(prod.questions[0].response, Response::Unsupported { .. }));
    assert!(build_question_set(Some(&prod)).unwrap().questions[0].is_unsupported());
    let bad_child = format!(r#"
<div class="reading_answer" itemId="{c2}" qtype="2"><div class="reader_answer_tit"><p>缺少空位元数据</p></div></div>"#);
    let html = composite_page("14", &bad_child);
    let proto = proto_dowork::parse_dowork(&html).expect("畸形子题应保留为 unsupported");
    let prod = parse_dowork(&html).expect("畸形子题应保留为 unsupported");
    assert!(matches!(proto.questions[0].children[0].response, Response::Unsupported { .. }));
    assert!(matches!(prod.questions[0].children[0].response, Response::Unsupported { .. }));
    assert!(build_question_set(Some(&prod)).unwrap().questions[0].is_unsupported());
}

#[test]
fn both_parsers_fail_closed_when_answer_type_hidden_input_is_missing() {
    let html = r#"<!doctype html><html><body><h2 class="mark_title">缺题型码</h2>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" /><input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<div class="questionLi" id="question607" typeName="单选题"><h3 class="mark_name"><p>没有 answertype 隐藏域</p></h3></div>
</form></body></html>"#;
    let proto_err = proto_dowork::parse_dowork(html).expect_err("proto 解析器缺题型码应报 drift");
    let prod_err = parse_dowork(html).expect_err("生产解析器缺题型码应报 drift");
    for err in [&proto_err, &prod_err] {
        assert!(matches!(err, xxt::proto::ProtoError::ParseDrift { .. }), "缺题型码必须报 ParseDrift：{err:?}");
        let message = err.to_string();
        assert!(message.contains("607") && message.contains("answertype"), "错误信息缺少 qid 或 answertype：{message}");
    }
}

#[test]
fn both_parsers_accept_present_empty_answer_type_hidden_input() {
    let html = r#"<!doctype html><html><body><h2 class="mark_title">空题型码</h2>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" /><input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<input type="hidden" id="answertype607" value="" />
<div class="questionLi" id="question607" typeName="单选题"><h3 class="mark_name"><p>空 answertype</p></h3></div>
</form></body></html>"#;
    let proto_page = proto_dowork::parse_dowork(html).expect("proto 解析器应接受空题型码");
    let prod_page = parse_dowork(html).expect("生产解析器应接受空题型码");
    assert_eq!((proto_page.questions[0].answer_type.as_str(), prod_page.questions[0].answer_type.as_str()), ("", ""));
}

#[test]
fn production_parser_infers_reading_answer_type_19_without_hidden_input() {
    let html = include_str!("fixtures/pages/synthetic-dowork-listening.html").lines().filter(|line| !line.contains("answertype99")).collect::<Vec<_>>().join("\n");
    assert!(!html.contains("answertype99"), "隐藏 answertype99 输入应全部移除");
    let page = parse_dowork(&html).expect("生产解析器应能从 reading_answer 子题推断题型码");
    let listening = page.questions.iter().find(|q| q.qid == "99").expect("应解析出听力题 99");
    assert_eq!(listening.answer_type, "19");
}

#[test]
fn both_parsers_keep_empty_answer_type_when_reading_children_exist() {
    for blank in ["", "  "] {
        let html = include_str!("fixtures/pages/synthetic-dowork-listening.html").replace(r#"id="answertype99" value="19""#, &format!(r#"id="answertype99" value="{blank}""#));
        let proto_page = proto_dowork::parse_dowork(&html).expect("proto 解析器应接受值为空的 answertype 隐藏域");
        let prod_page = parse_dowork(&html).expect("生产解析器应接受值为空的 answertype 隐藏域");
        let proto_listening = proto_page.questions.iter().find(|q| q.qid == "99").expect("proto 解析器应解析出听力题 99");
        let prod_listening = prod_page.questions.iter().find(|q| q.qid == "99").expect("生产解析器应解析出听力题 99");
        assert_eq!((proto_listening.answer_type.as_str(), prod_listening.answer_type.as_str()), ("", ""));
        let set = build_question_set(Some(&prod_page)).expect("空题型码的听力题应能构建题目集");
        let question = set.questions.iter().find(|q| q.qid == "99").expect("题目集应包含听力题 99");
        assert_eq!(question.raw_answer_type, xxt_core::contract::v2::RAW_ANSWER_TYPE_MISSING);
        assert!(question.is_unsupported());
    }
}

#[test]
fn oversized_fill_blank_counts_and_markers_are_rejected_without_allocation() {
    let html = base_page(r#"
<input type="hidden" id="answertype91" name="answertype91" value="9" /><input type="hidden" id="tiankongsize91" name="tiankongsize91" value="4294967295" /><input type="text" name="answerEditor911" value="" />
<input type="hidden" id="answertype92" name="answertype92" value="2" /><input type="hidden" id="tiankongsize92" name="tiankongsize92" value="4294967295" /><input type="text" name="answerEditor921" value="" />
<input type="hidden" id="answertype93" name="answertype93" value="10" /><input type="hidden" id="tiankongsize93" name="tiankongsize93" value="4294967295" />
<input type="hidden" id="answertype94" name="answertype94" value="2" />"#, r#"
<div class="questionLi" id="question91" typeName="编程题"><h3 class="mark_name"><p>超大九</p></h3></div>
<div class="questionLi" id="question92" typeName="填空题"><h3 class="mark_name"><p>超大二</p></h3></div>
<div class="questionLi" id="question93" typeName="其它题"><h3 class="mark_name"><p>超大三</p></h3></div>
<div class="questionLi" id="question94" typeName="填空题"><h3 class="mark_name"><p>占位【4294967295】</p></h3></div>"#);
    let proto = proto_dowork::parse_dowork(&html).expect("超大空位应降级为 unsupported 题");
    let prod = parse_dowork(&html).expect("超大空位应降级为 unsupported 题");
    assert_eq!(proto.questions.len(), 4);
    for q in proto.questions.iter().chain(prod.questions.iter()) {
        assert!(matches!(q.response, Response::Unsupported { .. }), "{} 应 unsupported", q.qid);
    }
    let set = build_question_set(Some(&prod)).expect("超限题集应可构建为 unsupported");
    assert!(set.questions.iter().all(|q| q.is_unsupported()));
}

#[test]
fn raw_2_tiankongsize_requires_exact_editors_and_raw_9_10_require_editors() {
    let html = base_page(r#"
<input type="hidden" id="answertype601" name="answertype601" value="2" /><input type="hidden" id="tiankongsize601" name="tiankongsize601" value="2" /><input type="text" name="answerEditor6011" value="" />
<input type="hidden" id="answertype602" name="answertype602" value="2" /><input type="hidden" id="tiankongsize602" name="tiankongsize602" value="2" />
<input type="hidden" id="answertype603" name="answertype603" value="2" /><input type="hidden" id="tiankongsize603" name="tiankongsize603" value="3" /><input type="text" name="answerEditor6031" value="" /><input type="text" name="answerEditor6032" value="" />
<input type="hidden" id="answertype604" name="answertype604" value="2" /><input type="hidden" id="tiankongsize604" name="tiankongsize604" value="2" /><input type="text" name="answerEditor6041" value="" /><input type="text" name="answerEditor6042" value="" />
<input type="hidden" id="answertype605" name="answertype605" value="9" /><input type="hidden" id="tiankongsize605" name="tiankongsize605" value="2" />
<input type="hidden" id="answertype606" name="answertype606" value="10" /><input type="hidden" id="tiankongsize606" name="tiankongsize606" value="2" />"#, r#"
<div class="questionLi" id="question601" typeName="填空题"><h3 class="mark_name"><p>缺第二空 editor</p></h3></div>
<div class="questionLi" id="question602" typeName="填空题"><h3 class="mark_name"><p>缺 editor</p></h3></div>
<div class="questionLi" id="question603" typeName="填空题"><h3 class="mark_name"><p>editor 少于声明</p></h3></div>
<div class="questionLi" id="question604" typeName="填空题"><h3 class="mark_name"><p>甲<input type="text" name="answerEditor6041" />乙<input type="text" name="answerEditor6042" /></p></h3></div>
<div class="questionLi" id="question605" typeName="编程题"><h3 class="mark_name"><p>九无 editor</p></h3></div>
<div class="questionLi" id="question606" typeName="其它题"><h3 class="mark_name"><p>十无 editor</p></h3></div>"#);
    let proto = proto_dowork::parse_dowork(&html).expect("畸形空位应保留为 unsupported 题");
    let prod = parse_dowork(&html).expect("畸形空位应保留为 unsupported 题");
    for questions in [&proto.questions, &prod.questions] {
        for q in questions.iter().filter(|q| q.qid != "604") {
            assert!(matches!(q.response, Response::Unsupported { .. }), "{} 应 unsupported", q.qid);
        }
        let valid = questions.iter().find(|q| q.qid == "604").expect("应有 604");
        assert!(matches!(valid.response, Response::FillBlank { blanks: Some(2) }), "604 有效空位应通过");
    }
    let set = build_question_set(Some(&prod)).expect("应能构建题目集");
    for q in set.questions.iter().filter(|q| q.qid != "604") { assert!(q.is_unsupported(), "{} 应 unsupported", q.qid); }
    let fill = set.questions.iter().find(|q| q.qid == "604").expect("题目集应含 604");
    assert_eq!(fill_indices(&fill.response), Some(vec![1, 2]));
    let valid_html = base_page(r#"
<input type="hidden" id="answertype604" name="answertype604" value="2" /><input type="hidden" id="tiankongsize604" name="tiankongsize604" value="2" />
<input type="text" name="answerEditor6041" value="" /><input type="text" name="answerEditor6042" value="" />"#, r#"
<div class="questionLi" id="question604" typeName="填空题"><h3 class="mark_name"><p>甲<input type="text" name="answerEditor6041" />乙<input type="text" name="answerEditor6042" /></p></h3></div>"#);
    let valid_set = question_set(&valid_html);
    assert!(!valid_set.questions[0].is_unsupported());
    let answers = answers_set(json!([{"qid": "604", "fill_blank": {"blanks": [{"index": 1, "text": "甲"}, {"index": 2, "text": "乙"}]}}]));
    validate_answers(&valid_set, &answers).expect("raw 2 有效答案应通过");
}

#[test]
fn composite_child_fill_blank_rejects_non_contiguous_or_oversized_blank_num() {
    let c2 = "33333333-3333-4333-8333-333333333333";
    for (blank_num, editors) in [
        ("4294967295", format!(r#"<input type="text" name="answerEditor{c2}1" />"#)),
        ("3", format!(r#"<input type="text" name="answerEditor{c2}2" /><input type="text" name="answerEditor{c2}3" />"#)),
    ] {
        let children = format!(r#"
<div class="reading_answer" itemId="{c2}" qtype="2"><div class="reader_answer_tit"><p>畸形空位</p></div>
<input type="hidden" id="blankNum{c2}" value="{blank_num}" />{editors}</div>"#);
        let html = composite_page("14", &children);
        let proto = proto_dowork::parse_dowork(&html).expect("畸形子题应降级 unsupported");
        let prod = parse_dowork(&html).expect("畸形子题应降级 unsupported");
        for questions in [&proto.questions, &prod.questions] {
            assert!(matches!(questions[0].children[0].response, Response::Unsupported { .. }), "blankNum={blank_num}");
        }
        let set = build_question_set(Some(&prod)).expect("应能构建题目集");
        assert!(set.questions[0].is_unsupported());
    }
}

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);
struct TestDir(PathBuf);
impl TestDir {
    fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("xxt-answer-types-{}-{tag}-{}", std::process::id(), TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("应能创建临时目录");
        Self(root)
    }
    fn path(&self) -> &Path { &self.0 }
}
impl Drop for TestDir { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }
fn write_artifact_file(dir: &TestDir, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, bytes).expect("应能写入附件");
    path
}
#[cfg(unix)]
fn create_file_symlink(original: &Path, link: &Path) -> bool { std::os::unix::fs::symlink(original, link).is_ok() }
#[cfg(windows)]
fn create_file_symlink(original: &Path, link: &Path) -> bool { std::os::windows::fs::symlink_file(original, link).is_ok() }
#[cfg(unix)]
fn create_dir_symlink(original: &Path, link: &Path) -> bool { std::os::unix::fs::symlink(original, link).is_ok() }
#[cfg(windows)]
fn create_dir_symlink(original: &Path, link: &Path) -> bool { std::os::windows::fs::symlink_dir(original, link).is_ok() }
fn answers_with_single_artifact(path: &Path, filename: Value, sha256: Value) -> Value {
    let mut answers = valid_answers();
    answers[0]["text"]["artifacts"] = json!([{"kind": "image", "path": path.to_string_lossy().into_owned(), "filename": filename, "mime": "image/png", "sha256": sha256}]);
    answers
}

#[test]
fn empty_artifacts_are_digest_equivalent_to_omitted_for_text_and_child() {
    let mut omitted = valid_answers();
    omitted[0] = json!({"qid": "601", "text": {"text": "第一行 & < 3\n第二行"}});
    let omitted_set = answers_set(omitted.clone());
    let explicit_empty_set = answers_set({ let mut answers = omitted; answers[0]["text"]["artifacts"] = json!([]); answers });
    assert_eq!(answer_set_digest(&omitted_set), answer_set_digest(&explicit_empty_set), "TextAnswer artifacts 省略与 [] 必须产生相同摘要");
    assert_eq!(serde_json::to_value(&omitted_set).unwrap(), serde_json::to_value(&explicit_empty_set).unwrap(), "TextAnswer artifacts 省略与 [] 必须序列化成同一形态");
    let reparsed: AnswerSet = serde_json::from_value(serde_json::to_value(&omitted_set).unwrap()).unwrap();
    assert_eq!(answer_set_digest(&omitted_set), answer_set_digest(&reparsed));
    let (c0, c1, c2, c3, c4) = ("11111111-1111-4111-8111-111111111111", "22222222-2222-4222-8222-222222222222", "33333333-3333-4333-8333-333333333333", "44444444-4444-4444-8444-444444444444", "55555555-5555-4555-8555-555555555555");
    let children = format!(r#"
<div class="reading_answer" itemId="{c0}" qtype="0"><div class="reader_answer_tit"><p>单选子题</p></div>
<div class="answer"><span class="num_option" data="A">A</span><div class="answer_p"><p>甲</p></div></div>
<div class="answer"><span class="num_option" data="B">B</span><div class="answer_p"><p>乙</p></div></div></div>
<div class="reading_answer" itemId="{c1}" qtype="1"><div class="reader_answer_tit"><p>多选子题</p></div><ul class="mark_letter"><li>A. <p>甲</p></li><li>B. <p>乙</p></li></ul></div>
<div class="reading_answer" itemId="{c2}" qtype="2"><div class="reader_answer_tit"><p>填空子题</p></div>
<input type="hidden" id="blankNum{c2}" value="2" /><input type="text" name="answerEditor{c2}1" value="" /><input type="text" name="answerEditor{c2}2" value="" /></div>
<div class="reading_answer" itemId="{c3}" qtype="3"><div class="reader_answer_tit"><p>判断子题</p></div></div>
<div class="reading_answer" itemId="{c4}" qtype="4"><div class="reader_answer_tit"><p>文本子题</p></div></div>"#);
    let set = question_set(&composite_page("14", &children));
    let make_child_answers = |with_empty: bool| answers_set(json!([{"qid": "141", "composite": {"answers": {
        c0: "B", c1: ["B", "A"], c2: {"blanks": [{"index": 1, "text": "子一"}, {"index": 2, "text": "子二"}]}, c3: false,
        c4: if with_empty { json!({"text": "子题说明", "artifacts": []}) } else { json!({"text": "子题说明"}) }
    }}}]));
    let omitted_child = make_child_answers(false);
    let empty_child = make_child_answers(true);
    assert_eq!(answer_set_digest(&omitted_child), answer_set_digest(&empty_child), "CompositeChildAnswer::Text 的 artifacts 省略与 [] 必须摘要一致");
    assert_eq!(serde_json::to_value(&omitted_child).unwrap(), serde_json::to_value(&empty_child).unwrap(), "CompositeChildAnswer::Text 的 artifacts 省略与 [] 必须序列化一致");
    validate_answers(&set, &omitted_child).expect("组合题文本子题省略 artifacts 应通过");
    validate_answers(&set, &empty_child).expect("组合题文本子题空 artifacts 应通过");
}

#[test]
fn artifact_schema_accepts_null_optional_fields_and_rejects_invalid_values() {
    let set = question_set(SYNTHETIC);
    let validator = jsonschema::validator_for(&answer_schema(&set)).expect("schema 应合法");
    let raw_with = |filename: Value, sha256: Value| {
        let mut answers = valid_answers();
        answers[0]["text"]["artifacts"] = json!([{"kind": "image", "path": "/tmp/artifact.png", "filename": filename, "mime": "image/png", "sha256": sha256}]);
        json!({"schema_version": "xxt.answer-set/v1", "answers": answers})
    };
    assert!(validator.is_valid(&raw_with(Value::Null, Value::Null)), "schema 应接受可选 filename/sha256 为 null，与 Rust Option 一致");
    assert!(validator.is_valid(&raw_with(json!("图.png"), json!("a".repeat(64)))));
    for bad_sha in [json!("xyz"), json!("0".repeat(63)), json!("g".repeat(64))] {
        assert!(!validator.is_valid(&raw_with(json!("ok.png"), bad_sha.clone())), "schema 应拒绝非法 sha256 {bad_sha}");
    }
    for bad_name in [json!(""), json!("   "), json!("."), json!(".."), json!("a/b.png"), json!("a\\b.png"), json!("a\nb.png"), json!("a\u{FEFF}b.png")] {
        assert!(!validator.is_valid(&raw_with(bad_name.clone(), Value::Null)), "schema 应拒绝非法 filename {bad_name}");
    }
    assert!(!validator.is_valid(&raw_with(json!(format!("{}.png", "a".repeat(253))), Value::Null)));
}

#[test]
fn runtime_artifact_filename_rules_match_schema_and_null_fields_fall_back() {
    let dir = TestDir::new("filename");
    let path = write_artifact_file(&dir, "ok.png", b"image-bytes");
    let set = question_set(SYNTHETIC);
    for bad_name in ["   ", ".", "..", "a/b.png", "a\\b.png", "a\nb.png", "a\u{FEFF}b.png"] {
        let answers = answers_set(answers_with_single_artifact(&path, json!(bad_name), Value::Null));
        let err = validate_answers(&set, &answers).expect_err("非法 filename 应被拒绝");
        assert!(matches!(err, AnswerError::InvalidAnswer { field: "artifact.filename", .. }), "非法 filename {bad_name:?} 的错误字段不对");
    }
    let answers = answers_set(answers_with_single_artifact(&path, Value::Null, Value::Null));
    let validated = validate_answers(&set, &answers).expect("null 可选字段应通过校验");
    let ValidatedAnswer::Text { qid, artifacts, .. } = &validated[0] else { panic!("首题应为文本题") };
    assert_eq!((qid.as_str(), artifacts[0].filename.as_str()), ("601", "ok.png"));
    recheck_validated_artifact("601", &artifacts[0]).expect("未改动文件复核应通过");
    std::fs::write(&path, b"changed-bytes").unwrap();
    let err = recheck_validated_artifact("601", &artifacts[0]).expect_err("校验后改动文件必须被拒绝");
    assert!(matches!(err, AnswerError::InvalidAnswer { field: "artifact.path", .. }));
    assert!(!err.to_string().contains(&path.to_string_lossy().into_owned()));
}

#[test]
fn symlink_file_and_symlink_parent_are_rejected() {
    let dir = TestDir::new("symlink");
    let real = write_artifact_file(&dir, "real.png", b"real-image");
    let set = question_set(SYNTHETIC);
    let link = dir.path().join("link.png");
    if create_file_symlink(&real, &link) {
        let answers = answers_set(answers_with_single_artifact(&link, Value::Null, Value::Null));
        let err = validate_answers(&set, &answers).expect_err("symlink 文件必须被拒绝");
        assert!(matches!(err, AnswerError::InvalidAnswer { field: "artifact.path", .. }));
    }
    let real_dir = dir.path().join("real-dir");
    std::fs::create_dir_all(&real_dir).unwrap();
    std::fs::write(real_dir.join("inside.png"), b"inside-image").unwrap();
    let link_dir = dir.path().join("link-dir");
    if create_dir_symlink(&real_dir, &link_dir) {
        let answers = answers_set(answers_with_single_artifact(&link_dir.join("inside.png"), Value::Null, Value::Null));
        let err = validate_answers(&set, &answers).expect_err("父目录为 symlink 时必须被拒绝");
        assert!(matches!(err, AnswerError::InvalidAnswer { field: "artifact.path", .. }));
    }
}
}
