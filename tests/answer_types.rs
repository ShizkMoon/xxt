//! `answer` 题型契约与解析的离线测试：raw 6 论述、文本 HTML 约束、多空与判断边界。

use serde_json::{json, Value};
use xxt::chaoxing::dowork::parse_dowork;
use xxt::packs::library::build_question_set;
use xxt::proto::model::Response;
use xxt::proto::parse::dowork as proto_dowork;
use xxt_core::contract::v2::{
    answer_schema, question_set_digest, validate_answers, AnswerError, AnswerSet, ErrorCode,
    QuestionResponse, QuestionSet, TextMode,
};

const SYNTHETIC: &str = r#"<!DOCTYPE html>
<html lang="zh">
<head><meta charset="utf-8"><title>合成页：题型与表单编码</title></head>
<body>
<!-- 合成页：覆盖 raw 6 论述、raw 2 多空（有/无 editor 字段）、raw 3 判断、
     raw 0/1 选项 data key 与显示字母不同。仅用于离线测试，不含真实账号数据。 -->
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

<div class="questionLi" id="question601" typeName="论述题">
  <h3 class="mark_name"><span class="colorShallow">(论述题)</span><p>论述题题干</p></h3>
</div>

<div class="questionLi" id="question602" typeName="填空题">
  <h3 class="mark_name"><span class="colorShallow">(填空题)</span><p>甲<input type="text" name="answerEditor6021" value="" />乙<input type="text" name="answerEditor6022" value="" />丙</p></h3>
</div>

<div class="questionLi" id="question603" typeName="填空题">
  <h3 class="mark_name"><span class="colorShallow">(填空题)</span><p>甲【1】乙【2】丙</p></h3>
</div>

<div class="questionLi" id="question604" typeName="判断题">
  <h3 class="mark_name"><span class="colorShallow">(判断题)</span><p>判断题</p></h3>
  <div class="answerBg workTextWrap">
    <span class="choice604 num_option" data="true">A</span>
    <div class="answer_p"><p>正确</p></div>
  </div>
  <div class="answerBg workTextWrap">
    <span class="choice604 num_option" data="false">B</span>
    <div class="answer_p"><p>错误</p></div>
  </div>
</div>

<div class="questionLi" id="question605" typeName="单选题">
  <h3 class="mark_name"><span class="colorShallow">(单选题)</span><p>选项 key 与 label 不同</p></h3>
  <div class="answerBg workTextWrap">
    <span class="choice605 num_option" data="K2">A</span>
    <div class="answer_p"><p>第一项</p></div>
  </div>
  <div class="answerBg workTextWrap">
    <span class="choice605 num_option" data="K1">B</span>
    <div class="answer_p"><p>第二项</p></div>
  </div>
</div>

<div class="questionLi" id="question606" typeName="多选题">
  <h3 class="mark_name"><span class="colorShallow">(多选题)</span><p>多选 data key</p></h3>
  <div class="answerBg workTextWrap">
    <span class="choice606 num_option_dx" data="M2">A</span>
    <div class="answer_p"><p>红</p></div>
  </div>
  <div class="answerBg workTextWrap">
    <span class="choice606 num_option_dx" data="M1">B</span>
    <div class="answer_p"><p>蓝</p></div>
  </div>
</div>

</form>
</body>
</html>"#;

fn question_set(html: &str) -> QuestionSet {
    let page = parse_dowork(html).expect("合成作答页应能解析");
    build_question_set(Some(&page)).expect("合成作答页应能构建题目集")
}

fn answers_set(answers: Value) -> AnswerSet {
    serde_json::from_value(json!({
        "schema_version": "xxt.answer-set/v1",
        "answers": answers
    }))
    .expect("答案 JSON 应能反序列化")
}

fn valid_answers() -> Value {
    json!([
        {"qid": "601", "text": {"text": "第一行 & < 3\n第二行"}},
        {"qid": "602", "fill_blank": {"blanks": [
            {"index": 1, "text": "main"},
            {"index": 2, "text": "argv"}
        ]}},
        {"qid": "603", "fill_blank": {"blanks": [
            {"index": 1, "text": "甲"},
            {"index": 2, "text": "乙"}
        ]}},
        {"qid": "604", "judge": {"value": false}},
        {"qid": "605", "choice": {"option_keys": ["K2"]}},
        {"qid": "606", "multi_choice": {"option_keys": ["M2", "M1"]}}
    ])
}

#[test]
fn raw_6_parses_as_long_text_and_other_shapes_keep_keys_and_blanks() {
    let set = question_set(SYNTHETIC);
    let by_qid = |qid: &str| {
        set.questions
            .iter()
            .find(|question| question.qid == qid)
            .unwrap_or_else(|| panic!("缺少题目 {qid}"))
    };

    let essay = by_qid("601");
    assert_eq!(essay.raw_answer_type, 6);
    assert_eq!(essay.type_name, "论述题");
    assert!(matches!(
        essay.response,
        QuestionResponse::Text {
            mode: TextMode::Long
        }
    ));
    assert!(!essay.is_unsupported());

    let with_editors = by_qid("602");
    assert!(matches!(
        with_editors.response,
        QuestionResponse::FillBlank { ref blanks }
            if blanks.iter().map(|slot| slot.index).collect::<Vec<_>>() == [1, 2]
    ));

    let markers_only = by_qid("603");
    assert!(matches!(
        markers_only.response,
        QuestionResponse::FillBlank { ref blanks }
            if blanks.iter().map(|slot| slot.index).collect::<Vec<_>>() == [1, 2]
    ));

    let judge = by_qid("604");
    assert!(matches!(judge.response, QuestionResponse::Judge {}));

    let choice = by_qid("605");
    let QuestionResponse::Choice { options } = &choice.response else {
        panic!("605 应为单选题");
    };
    assert_eq!(
        options
            .iter()
            .map(|option| (option.key.as_str(), option.label.as_str()))
            .collect::<Vec<_>>(),
        [("K2", "A"), ("K1", "B")]
    );

    let multi = by_qid("606");
    let QuestionResponse::MultiChoice { options } = &multi.response else {
        panic!("606 应为多选题");
    };
    assert_eq!(
        options
            .iter()
            .map(|option| option.key.as_str())
            .collect::<Vec<_>>(),
        ["M2", "M1"]
    );
}

#[test]
fn raw_6_validates_and_schema_accepts_plain_text_only() {
    let set = question_set(SYNTHETIC);
    let valid = answers_set(valid_answers());
    let validated = validate_answers(&set, &valid).expect("合法答案应通过");
    assert!(matches!(
        &validated[0],
        xxt_core::contract::v2::ValidatedAnswer::Text { text, .. }
            if text == "第一行 & < 3\n第二行"
    ));

    let schema = answer_schema(&set);
    let validator = jsonschema::validator_for(&schema).expect("answer schema 应是合法 JSON Schema");
    let valid_json: Value = serde_json::to_value(&valid).unwrap();
    assert!(validator.is_valid(&valid_json));

    for bad in ["<p>正文</p>", "<br>", "   ", "a\u{feff}b", "a\u{0007}b"] {
        let mut answers = valid_answers();
        answers[0]["text"]["text"] = Value::String(bad.to_owned());
        let invalid = answers_set(answers);
        let err = validate_answers(&set, &invalid).expect_err("非法文本应被拒绝");
        assert!(
            matches!(err, AnswerError::InvalidAnswer { .. }),
            "bad={bad:?} got {err:?}"
        );
        let invalid_json: Value = serde_json::to_value(&invalid).unwrap();
        assert!(!validator.is_valid(&invalid_json), "schema 应拒绝 {bad:?}");
    }
}

#[test]
fn raw_6_changes_question_set_digest_and_schema_mode_is_explicit() {
    let set = question_set(SYNTHETIC);
    let long_digest = question_set_digest(&set);

    let mut short_set = set.clone();
    short_set.questions[0].response = QuestionResponse::Text {
        mode: TextMode::Short,
    };
    assert_ne!(question_set_digest(&short_set), long_digest);

    let schema = answer_schema(&set);
    let items = schema["properties"]["answers"]["items"]["oneOf"]
        .as_array()
        .expect("answers 项应有 oneOf");
    let q601 = items
        .iter()
        .find(|item| item["properties"]["qid"]["const"] == "601")
        .expect("schema 应包含 qid 601");
    let text = &q601["properties"]["text"]["properties"]["text"];
    assert_eq!(text["maxLength"], json!(4096));
    assert!(text["allOf"]
        .as_array()
        .expect("纯文本约束应保留")
        .iter()
        .any(|rule| rule.get("not").is_some()));
}

#[test]
fn both_parsers_count_editor_blanks_outside_stem_and_accept_optionless_judge() {
    let html = r#"<!doctype html><html><body>
<h2 class="mark_title">协议解析边界</h2>
<input type="hidden" id="answertype11" value="2" />
<input type="hidden" id="answertype12" value="3" />
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" />
<input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<input type="hidden" id="answer11" name="answer11" value="" />
<input type="hidden" id="answer12" name="answer12" value="" />
<div class="questionLi" id="question11" typeName="填空题">
<h3 class="mark_name"><p>两个空</p></h3>
<input type="text" name="answerEditor111" value="" />
<input type="text" name="answerEditor112" value="" />
</div>
<div class="questionLi" id="question12" typeName="判断题">
<h3 class="mark_name"><p>没有选项行</p></h3>
</div>
</form></body></html>"#;
    let parsed = proto_dowork::parse_dowork(html).expect("合成页应能解析");
    assert!(
        matches!(
            parsed.questions[0].response,
            Response::FillBlank { blanks: Some(2) }
        ),
        "proto: 题干外 editor 空位应计入"
    );
    assert!(
        matches!(parsed.questions[1].response, Response::Judge),
        "proto: 判断题不应因缺选项行被判 drift"
    );
    let parsed = parse_dowork(html).expect("生产解析器应能解析");
    assert!(
        matches!(
            parsed.questions[0].response,
            Response::FillBlank { blanks: Some(2) }
        ),
        "production: 题干外 editor 空位应计入"
    );
    assert!(
        matches!(parsed.questions[1].response, Response::Judge),
        "production: 判断题不应因缺选项行被判 drift"
    );
}

#[test]
fn textarea_editor_blanks_outside_stem_count_and_validate() {
    let html = r#"<!doctype html><html><body>
<h2 class="mark_title">textarea 填空</h2>
<input type="hidden" id="answertype21" name="answertype21" value="2" />
<input type="hidden" id="answer21" name="answer21" value="" />
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" />
<input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<div class="questionLi" id="question21" typeName="填空题">
<h3 class="mark_name"><p>题干没有编号占位</p></h3>
<textarea name="answerEditor211"></textarea>
<textarea name="answerEditor212"></textarea>
</div>
</form></body></html>"#;
    let page = proto_dowork::parse_dowork(html).expect("textarea 合成页应能解析");
    let parsed = &page.questions[0];
    assert_eq!(parsed.stem, "题干没有编号占位");
    let Response::FillBlank {
        blanks: Some(count),
    } = parsed.response
    else {
        panic!("textarea 空位未计入：{:?}", parsed.response);
    };
    assert_eq!(count, 2);

    let set = question_set(html);
    let question = &set.questions[0];
    assert_eq!(question.stem, "题干没有编号占位");
    assert!(
        matches!(
            &question.response,
            QuestionResponse::FillBlank { blanks }
                if blanks.iter().map(|slot| slot.index).collect::<Vec<_>>() == [1, 2]
        ),
        "生产路径 response 不符：{:?}",
        question.response
    );
    let answers = answers_set(json!([
        {"qid": "21", "fill_blank": {"blanks": [
            {"index": 1, "text": "甲"},
            {"index": 2, "text": "乙"}
        ]}}
    ]));
    validate_answers(&set, &answers).expect("textarea 空位应可作答");
}

#[test]
fn unverified_raw_9_stays_unsupported_and_fails_closed() {
    let html = r#"<!doctype html><html><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="courseId" name="courseId" value="1" />
<input type="hidden" id="classId" name="classId" value="2" />
<input type="hidden" id="cpi" name="cpi" value="3" />
<input type="hidden" id="workId" name="workRelationId" value="4" />
<input type="hidden" id="answerId" name="workAnswerId" value="0" />
<input type="hidden" id="userId" value="1" />
<input type="hidden" id="uploadEnc" value="u" />
<input type="hidden" id="uploadTimeStamp" value="1" />
<input type="hidden" id="uploadtype" value="work" />
<input type="hidden" id="enc" value="e" />
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" />
<input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<h2 class="mark_title">未验证题型</h2>
<input type="hidden" id="answertype9" name="answertype9" value="9" />
<input type="hidden" id="answer9" name="answer9" value="" />
<div class="questionLi" id="question9" typeName="编程题">
<h3 class="mark_name"><p>未验证编程题</p></h3>
</div>
</form></body></html>"#;
    let set = question_set(html);
    assert_eq!(set.questions[0].raw_answer_type, 9);
    assert!(set.questions[0].is_unsupported());
    assert_eq!(answer_schema(&set)["not"], json!({}));

    let answers = answers_set(json!([{"qid": "9", "text": {"text": "正文"}}]));
    let err = validate_answers(&set, &answers).expect_err("未验证题型应 fail closed");
    assert_eq!(err.code(), ErrorCode::Unsupported);
}

#[test]
fn both_parsers_fail_closed_when_answer_type_hidden_input_is_missing() {
    let html = r#"<!doctype html><html><body>
<h2 class="mark_title">缺题型码</h2>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" />
<input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<div class="questionLi" id="question607" typeName="单选题">
<h3 class="mark_name"><p>没有 answertype 隐藏域</p></h3>
</div>
</form></body></html>"#;
    let proto_err = proto_dowork::parse_dowork(html).expect_err("proto 解析器缺题型码应报 drift");
    let prod_err = parse_dowork(html).expect_err("生产解析器缺题型码应报 drift");
    for err in [&proto_err, &prod_err] {
        assert!(
            matches!(err, xxt::proto::ProtoError::ParseDrift { .. }),
            "缺题型码必须报 ParseDrift：{err:?}"
        );
        let message = err.to_string();
        assert!(
            message.contains("607") && message.contains("answertype"),
            "错误信息缺少 qid 或 answertype：{message}"
        );
    }
}

#[test]
fn both_parsers_accept_present_empty_answer_type_hidden_input() {
    let html = r#"<!doctype html><html><body>
<h2 class="mark_title">空题型码</h2>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb" method="post">
<input type="hidden" id="workTimesEnc" name="workTimesEnc" value="" />
<input type="hidden" id="answerwqbid" name="answerwqbid" value="" />
<input type="hidden" id="answertype607" value="" />
<div class="questionLi" id="question607" typeName="单选题">
<h3 class="mark_name"><p>空 answertype</p></h3>
</div>
</form></body></html>"#;
    let proto_page = proto_dowork::parse_dowork(html).expect("proto 解析器应接受空题型码");
    let prod_page = parse_dowork(html).expect("生产解析器应接受空题型码");
    assert_eq!(proto_page.questions[0].answer_type, "");
    assert_eq!(prod_page.questions[0].answer_type, "");
}

#[test]
fn production_parser_infers_reading_answer_type_19_without_hidden_input() {
    let html = include_str!("fixtures/pages/synthetic-dowork-listening.html")
        .lines()
        .filter(|line| !line.contains("answertype99"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        !html.contains("answertype99"),
        "隐藏 answertype99 输入应全部移除"
    );
    let page = parse_dowork(&html).expect("生产解析器应能从 reading_answer 子题推断题型码");
    let listening = page
        .questions
        .iter()
        .find(|question| question.qid == "99")
        .expect("应解析出听力题 99");
    assert_eq!(listening.answer_type, "19");
}

#[test]
fn both_parsers_keep_empty_answer_type_when_reading_children_exist() {
    for blank in ["", "  "] {
        let html = include_str!("fixtures/pages/synthetic-dowork-listening.html").replace(
            r#"id="answertype99" value="19""#,
            &format!(r#"id="answertype99" value="{blank}""#),
        );
        let proto_page = proto_dowork::parse_dowork(&html)
            .expect("proto 解析器应接受值为空的 answertype 隐藏域");
        let prod_page = parse_dowork(&html).expect("生产解析器应接受值为空的 answertype 隐藏域");
        let proto_listening = proto_page
            .questions
            .iter()
            .find(|question| question.qid == "99")
            .expect("proto 解析器应解析出听力题 99");
        let prod_listening = prod_page
            .questions
            .iter()
            .find(|question| question.qid == "99")
            .expect("生产解析器应解析出听力题 99");
        assert_eq!(proto_listening.answer_type, "");
        assert_eq!(prod_listening.answer_type, "");

        let set = build_question_set(Some(&prod_page)).expect("空题型码的听力题应能构建题目集");
        let question = set
            .questions
            .iter()
            .find(|question| question.qid == "99")
            .expect("题目集应包含听力题 99");
        assert_eq!(
            question.raw_answer_type,
            xxt_core::contract::v2::RAW_ANSWER_TYPE_MISSING
        );
        assert!(question.is_unsupported());
    }
}
