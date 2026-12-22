//! 十一个页面与三份 JSON 的解析快照 + fixture 清单对账（D18）。
//!
//! 快照不存整页正文，只存「能区分字段漂移」的部分：类型、关键标量、条数，以及逐题的
//! 序号/题型/选项数/题干前若干字。整页 dump 会在每次无关改版时全红，而给不出哪一项变了。

use serde_json::{json, Value};
use xxt::proto::fixtures::{PARSED_JSON, PARSED_PAGES, REGISTERED_JSON, REGISTERED_PAGES};
use xxt::proto::model::{
    AssetRole, AssetSource, DoworkPage, ExamLookPage, HwResultPage, OptionItem, Question, Response,
};
use xxt::proto::parse::{
    chapters, course_page, dowork, exam, exam_list, homework_list, hw_result, materials, notice,
    pan, schedule,
};

const STEM_HEAD_CHARS: usize = 24;
/// 作答页的题干头部：A4 之后题干里带 `[asset:aN]` / `【n】`，24 字看不出占位对不对。
const DOWORK_STEM_CHARS: usize = 80;

fn page(name: &str) -> &'static str {
    // include_str! 要字面量，所以逐个分支写；漏一个在这里就编译不过。
    match name {
        "biz-dowork.html" => include_str!("fixtures/pages/biz-dowork.html"),
        "biz-final-quiz.html" => include_str!("fixtures/pages/biz-final-quiz.html"),
        "biz-u6-result.html" => include_str!("fixtures/pages/biz-u6-result.html"),
        "biz2.html" => include_str!("fixtures/pages/biz2.html"),
        "db1.html" => include_str!("fixtures/pages/db1.html"),
        "evalview-3394078.html" => include_str!("fixtures/pages/evalview-3394078.html"),
        "hp1.html" => include_str!("fixtures/pages/hp1.html"),
        "exam-look.html" => include_str!("fixtures/pages/exam-look.html"),
        "hw_detail.html" => include_str!("fixtures/pages/hw_detail.html"),
        "oo-exp9.html" => include_str!("fixtures/pages/oo-exp9.html"),
        "synthetic-dowork-listening.html" => {
            include_str!("fixtures/pages/synthetic-dowork-listening.html")
        }
        "mooc1-api_exam-ans_exam_test_examcode_examlist.html" => {
            include_str!("fixtures/pages/mooc1-api_exam-ans_exam_test_examcode_examlist.html")
        }
        "mooc1_mooc2_work_list.html" => {
            include_str!("fixtures/pages/mooc1_mooc2_work_list.html")
        }
        "mooc1_visit_stucoursemiddle.html" => {
            include_str!("fixtures/pages/mooc1_visit_stucoursemiddle.html")
        }
        "mooc2-ans_coursedata_stu-datalist.html" => {
            include_str!("fixtures/pages/mooc2-ans_coursedata_stu-datalist.html")
        }
        "mooc2-ans_mycourse_studentcourse.html" => {
            include_str!("fixtures/pages/mooc2-ans_mycourse_studentcourse.html")
        }
        other => panic!("parser 测试没有登记 {other}"),
    }
}

/// JSON 响应体与页面走同一个 `include_str!` 约定，只差扩展名。
fn json_page(name: &str) -> &'static str {
    match name {
        "kb_curriculum_getMyLessons.json" => {
            include_str!("fixtures/pages/kb_curriculum_getMyLessons.json")
        }
        "notice_pc_notice_getNoticeList.json" => {
            include_str!("fixtures/pages/notice_pc_notice_getNoticeList.json")
        }
        "pan-yz_cldisk_opt_listres.json" => {
            include_str!("fixtures/pages/pan-yz_cldisk_opt_listres.json")
        }
        other => panic!("parser 测试没有登记 {other}"),
    }
}

fn head(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

fn option_digest(option: &OptionItem) -> Value {
    json!({
        "key": option.key,
        "label": option.label,
        "text": option.text,
    })
}

fn question_digest(question: &Question) -> Value {
    json!({
        "number": question.number,
        "qid": question.qid,
        "kind": question.kind,
        "answer_type": question.answer_type,
        "stem_head": head(&question.stem, DOWORK_STEM_CHARS),
        "options": question.options.iter().map(option_digest).collect::<Vec<_>>(),
        "response": question.response,
        "children": question.children.iter().map(|child| json!({
            "id": child.qid,
            "number": child.number,
            "kind": child.kind,
            "answer_type": child.answer_type,
            "stem_head": head(&child.stem, DOWORK_STEM_CHARS),
            "options": child.options.iter().map(option_digest).collect::<Vec<_>>(),
            "response": child.response,
        })).collect::<Vec<_>>(),
        "attachment": question.attachment.as_ref().map(|a| a.filename.clone()),
    })
}

fn dowork_digest(page: &DoworkPage) -> Value {
    json!({
        "type": "DoworkPage",
        "title": page.title,
        "action_url": page.action_url,
        "declared_count": page.declared_count,
        "full_score": page.full_score,
        "window": page.window,
        "form_fields": page.form_fields,
        "question_count": page.questions.len(),
        "questions": page.questions.iter().map(question_digest).collect::<Vec<_>>(),
        "assets": page.assets.iter().map(|asset| json!({
            "id": asset.id,
            "qid": asset.qid,
            "child_id": asset.child_id,
            "role": asset.role,
            "option_key": asset.option_key,
            "source": asset.source,
            "filename": asset.filename,
        })).collect::<Vec<_>>(),
    })
}

fn hw_result_digest(page: &HwResultPage) -> Value {
    json!({
        "type": "HwResultPage",
        "title": page.title,
        "declared_count": page.declared_count,
        "full_score": page.full_score,
        "window": page.window,
        "score": page.score,
        "sections": page.sections.iter().map(|section| json!({
            "title": section.title,
            "count": section.count,
            "full_score": section.full_score,
        })).collect::<Vec<_>>(),
        "question_count": page.questions.len(),
        "questions": page.questions.iter().map(|question| json!({
            "number": question.number,
            "qid": question.qid,
            "kind": question.kind,
            "stem_head": head(&question.stem, STEM_HEAD_CHARS),
            "options": question.options.len(),
            "my_answer": question.my_answer,
            "correct_answer": question.correct_answer,
            "score": question.score,
        })).collect::<Vec<_>>(),
    })
}

fn exam_look_digest(page: &ExamLookPage) -> Value {
    json!({
        "type": "ExamLookPage",
        "status": page.status,
        "answer_id": page.answer_id,
        "exam_relation_id": page.exam_relation_id,
        "course_id": page.course_id,
        "class_id": page.class_id,
        "cpi": page.cpi,
        "score": page.score,
        "student_name": page.student_name,
        "student_no": page.student_no,
        "received_at": page.received_at,
        "submitted_at": page.submitted_at,
        "duration_min": page.duration_min,
        "submit_mode": page.submit_mode,
        "viewable": page.viewable,
    })
}

#[test]
fn parse_biz_dowork() {
    let parsed =
        dowork::parse_dowork(page("biz-dowork.html")).expect("biz-dowork 应能解析成作答页");
    insta::assert_json_snapshot!("biz_dowork", dowork_digest(&parsed));
}

#[test]
fn parse_biz_final_quiz() {
    let parsed =
        dowork::parse_dowork(page("biz-final-quiz.html")).expect("biz-final-quiz 应能解析成作答页");
    insta::assert_json_snapshot!("biz_final_quiz", dowork_digest(&parsed));
}

#[test]
fn parse_hw_detail() {
    let parsed = dowork::parse_dowork(page("hw_detail.html")).expect("hw_detail 应能解析成作答页");
    insta::assert_json_snapshot!("hw_detail", dowork_digest(&parsed));
}

#[test]
fn parse_oo_exp9() {
    let parsed = dowork::parse_dowork(page("oo-exp9.html")).expect("oo-exp9 应能解析成作答页");
    insta::assert_json_snapshot!("oo_exp9", dowork_digest(&parsed));
}

/// 合成页的快照：组合题、两套选项布局与朗读音频只在这一页上有样本。
#[test]
fn parse_synthetic_dowork_listening() {
    let parsed = dowork::parse_dowork(page("synthetic-dowork-listening.html"))
        .expect("合成听力页应能解析成作答页");
    insta::assert_json_snapshot!("dowork_listening_synthetic", dowork_digest(&parsed));
}

fn dowork_pages() -> Vec<(&'static str, DoworkPage)> {
    [
        "biz-dowork.html",
        "biz-final-quiz.html",
        "hw_detail.html",
        "oo-exp9.html",
        "synthetic-dowork-listening.html",
    ]
    .into_iter()
    .map(|name| {
        let parsed = dowork::parse_dowork(page(name)).unwrap_or_else(|err| panic!("{name}: {err}"));
        (name, parsed)
    })
    .collect()
}

/// A4 的核心：提交 key 与显示字母分开给。`biz-final-quiz.html:735-747` 的四个选项
/// `data` 是 C,D,A,B，显示却是 A,B,C,D。
#[test]
fn final_quiz_option_key_differs_from_visible_label() {
    let parsed =
        dowork::parse_dowork(page("biz-final-quiz.html")).expect("biz-final-quiz 应能解析成作答页");
    let question = parsed
        .questions
        .iter()
        .find(|question| question.qid == "406606706")
        .expect("应有 qid 406606706");
    let keys: Vec<&str> = question
        .options
        .iter()
        .map(|option| option.key.as_str())
        .collect();
    let labels: Vec<&str> = question
        .options
        .iter()
        .map(|option| option.label.as_str())
        .collect();
    assert_eq!(keys, ["C", "D", "A", "B"]);
    assert_eq!(labels, ["A", "B", "C", "D"]);
    assert_eq!(question.options[0].text, "result in");
    assert_ne!(question.options[0].key, question.options[0].label);
}

/// 组合题的 children：`id` 是页面 `itemId`（uuid），不是数字 qid。
#[test]
fn composite_question_has_children() {
    let parsed = dowork::parse_dowork(page("synthetic-dowork-listening.html"))
        .expect("合成听力页应能解析成作答页");
    let parent = parsed
        .questions
        .iter()
        .find(|question| question.answer_type == "19")
        .expect("合成页应有 answer_type = 19 的题");
    assert_eq!(parent.response, Response::Composite);
    assert!(
        parent.children.len() >= 2,
        "子题数 {}",
        parent.children.len()
    );
    let ids: Vec<&str> = parent
        .children
        .iter()
        .map(|child| child.qid.as_str())
        .collect();
    assert_eq!(
        ids,
        [
            "11111111-1111-4111-8111-111111111111",
            "22222222-2222-4222-8222-222222222222"
        ]
    );
    for (index, child) in parent.children.iter().enumerate() {
        assert!(!child.qid.is_empty());
        assert_ne!(child.qid, parent.qid);
        assert_eq!(child.number, index as u32 + 1);
    }
    let first = &parent.children[0];
    assert_eq!(first.answer_type, "0");
    assert_eq!(first.response, Response::Choice);
    assert_eq!(first.kind, "单选题");
    assert_eq!(
        first
            .options
            .iter()
            .map(|option| (option.key.as_str(), option.text.as_str()))
            .collect::<Vec<_>>(),
        [("A", "alpha\n\nnext line"), ("B", "beta")]
    );
    assert_eq!(first.stem, "First & question?\n\nNested title line");
    assert!(!first.stem.contains("[asset:"));

    let second = &parent.children[1];
    assert_eq!(second.answer_type, "1");
    assert_eq!(second.response, Response::MultiChoice);
    assert_eq!(second.kind, "多选题");
    assert_eq!(
        second
            .options
            .iter()
            .map(|option| option.text.as_str())
            .collect::<Vec<_>>(),
        ["red", "blue"]
    );

    // 父题自己不收子题的选项；朗读音频挂在父题上。
    assert!(parent.options.is_empty());
    assert_eq!(
        parent.stem,
        "Listen to the recording, then answer the two questions below.\n[asset:a1]"
    );
    assert_eq!(parsed.assets.len(), 1);
    assert_eq!(parsed.assets[0].role, AssetRole::Audio);
    assert_eq!(parsed.assets[0].qid, parent.qid);
    assert_eq!(parsed.assets[0].child_id, None);
    assert_eq!(parsed.assets[0].filename.as_deref(), Some("../sample.mp3"));
}

/// 父题缺少隐藏题型码时，明确存在的 `div.reading_answer` 子题结构可判定 raw 19。
#[test]
fn missing_hidden_answer_type_with_reading_answer_children_is_inferred_as_19() {
    let html = page("synthetic-dowork-listening.html").replace(
        r#"<input type="hidden" id="answertype99" value="19" />"#,
        "",
    );
    assert!(!html.contains("id=\"answertype99\""));
    let parsed = dowork::parse_dowork(&html).expect("结构可判定的 raw 19 应可解析");
    let parent = parsed
        .questions
        .iter()
        .find(|question| question.qid == "99")
        .expect("应有 qid 99 父题");
    assert_eq!(parent.answer_type, "19");
    assert_eq!(parent.response, Response::Composite);
    assert_eq!(parent.children.len(), 2);
    assert!(parent.options.is_empty());
    assert!(!parent.stem.contains("alpha") && !parent.stem.contains("red"));
    let audio = parsed
        .assets
        .iter()
        .find(|asset| asset.role == AssetRole::Audio)
        .expect("父题音频应归属父题");
    assert_eq!(audio.qid, "99");
    assert_eq!(audio.child_id, None);
}

/// 没有 `div.reading_answer` 子题结构时，即使题型名像听力题也不把缺码猜成 19。
#[test]
fn missing_hidden_answer_type_without_children_is_not_guessed_as_19() {
    let html = r#"<html><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb">
<h2 class="mark_title">合成页：听力题名但无子题</h2>
<div class="questionLi" id="question604" typeName="听力题">
<h3 class="mark_name">没有 answertype 隐藏域</h3>
<iframe class="ans-insertaudio-module audio" data="cccccccccccccccccccccccccccccccc" filename="no-guess.mp3"></iframe>
</div>
</form></body></html>"#;
    let err = dowork::parse_dowork(html).expect_err("无子题结构时不得猜成 raw 19");
    let message = err.to_string();
    assert!(
        message.contains("604") && message.contains("answertype"),
        "{message}"
    );
}

/// `div.reading_answer` 缺 itemId 时子题无法识别，必须报错而不是把子题内容漏进父题。
#[test]
fn reading_answer_without_item_id_fails_instead_of_leaking_into_parent() {
    let html = r#"<html><body>
<input type="hidden" id="answertype99" value="19" />
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb">
<h2 class="mark_title">合成页：缺 itemId</h2>
<div class="questionLi" id="question99" typeName="听力题">
<h3 class="mark_name">父题题干</h3>
<div class="reading_answer" qtype="0">
<div class="answer"><span class="num_option">A</span><div class="answer_p"><p>不应泄漏的选项</p></div></div>
</div>
</div>
</form></body></html>"#;
    let err = dowork::parse_dowork(html).expect_err("缺 itemId 的子题容器必须失败");
    let message = err.to_string();
    assert!(message.contains("itemId"), "{message}");
}

/// 非组合题的 children 必须是空数组，不是 null 也不是塞了一层的自己。
#[test]
fn non_composite_questions_have_no_children() {
    let mut seen = 0;
    for (name, page) in dowork_pages() {
        for question in &page.questions {
            if question.answer_type == "19" {
                continue;
            }
            assert!(
                question.children.is_empty(),
                "{name} 的 {} 不是组合题却有子题",
                question.qid
            );
            seen += 1;
        }
    }
    assert!(seen > 20, "只看了 {seen} 道非组合题");
}

#[test]
fn answer_type_maps_to_response_shapes() {
    assert_eq!(Response::from_answer_type("0"), Response::Choice);
    assert_eq!(Response::from_answer_type("1"), Response::MultiChoice);
    assert_eq!(
        Response::from_answer_type("2"),
        Response::FillBlank { blanks: None }
    );
    assert_eq!(Response::from_answer_type("3"), Response::Judge);
    for raw in ["2", "9", "10"] {
        assert_eq!(
            Response::from_answer_type(raw),
            Response::FillBlank { blanks: None },
            "码 {raw}"
        );
    }
    for raw in ["4", "5", "6", "7", "8", "18"] {
        assert_eq!(Response::from_answer_type(raw), Response::Text, "码 {raw}");
    }
    for raw in ["14", "15", "16", "19"] {
        assert_eq!(
            Response::from_answer_type(raw),
            Response::Composite,
            "码 {raw}"
        );
    }
    for raw in ["11", "12", "13", "17", "20", "21", "22", "24", "26"] {
        assert_eq!(
            Response::from_answer_type(raw),
            Response::Unsupported {
                raw_type: raw.to_owned()
            },
            "码 {raw} 不许压成 text"
        );
    }
}

fn scan_placeholders(text: &str) -> Vec<String> {
    text.split("[asset:")
        .skip(1)
        .filter_map(|rest| rest.split_once(']').map(|(id, _)| id.to_owned()))
        .collect()
}

fn collect_placeholders(question: &Question, out: &mut Vec<String>) {
    out.extend(scan_placeholders(&question.stem));
    for option in &question.options {
        out.extend(scan_placeholders(&option.text));
    }
    for child in &question.children {
        collect_placeholders(child, out);
    }
}

/// `assets[]` 与正文占位一一对应，role 只取四值。
#[test]
fn assets_match_placeholders_one_to_one() {
    for (name, page) in dowork_pages() {
        let mut placeholders = Vec::new();
        for question in &page.questions {
            collect_placeholders(question, &mut placeholders);
        }
        assert_eq!(
            placeholders.len(),
            page.assets.len(),
            "{name}: 占位 {} 个，assets {} 条",
            placeholders.len(),
            page.assets.len()
        );
        for asset in &page.assets {
            assert_eq!(
                placeholders
                    .iter()
                    .filter(|id| id.as_str() == asset.id.as_str())
                    .count(),
                1,
                "{name}: {} 在正文里的占位不是一个",
                asset.id
            );
            assert!(!asset.qid.is_empty(), "{name}: {} 没有 qid", asset.id);
            let role = serde_json::to_value(asset.role).expect("role 可序列化");
            assert!(
                ["stem_image", "option_image", "audio", "attachment"]
                    .contains(&role.as_str().unwrap_or_default()),
                "{name}: {} 的 role 是 {role}",
                asset.id
            );
            match &asset.source {
                AssetSource::ObjectId { objectid } => assert_eq!(
                    objectid.len(),
                    32,
                    "{name}: {} 的 objectid 不是 32 位",
                    asset.id
                ),
                AssetSource::DirectUrl { url } => assert!(
                    url.starts_with("http") || url.starts_with("//"),
                    "{name}: {} 的 url 是 {url}",
                    asset.id
                ),
            }
        }
    }
}

/// 四种 role 都能被认出来：题干图、选项图、音频、附件。行内 HTML 是合成页。
#[test]
fn media_roles_and_sources() {
    let html = r#"<html><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb">
<input type="hidden" id="answertype601" value="0" />
<h2 class="mark_title">合成页：媒体占位</h2>
<div class="questionLi" id="question601" typeName="单选题">
<h3 class="mark_name">看图 <img src="https://p.ananas.chaoxing.com/star3/origin/bb579f578445378a3d000df5dedcc551.png" title="图片2.png" /></h3>
<iframe class="ans-insertaudio-module audio" data="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" filename="../sample.mp3"></iframe>
<div class="answerBg"><span data="C" class="num_option">A</span>
<div class="answer_p"><p>选项图 <img src="https://example.com/opt.png" /></p></div></div>
<div class="answerBg"><span data="D" class="num_option">B</span>
<div class="answer_p"><p>纯文本</p></div></div>
</div>
</form></body></html>"#;
    let parsed = dowork::parse_dowork(html).expect("合成页应能解析");
    // 编号按文档序：题干图 → 音频 → 选项图。
    assert_eq!(parsed.assets.len(), 3);
    assert_eq!(parsed.assets[0].role, AssetRole::StemImage);
    assert_eq!(parsed.assets[0].filename.as_deref(), Some("图片2.png"));
    assert_eq!(
        parsed.assets[0].source,
        AssetSource::DirectUrl {
            url: "https://p.ananas.chaoxing.com/star3/origin/bb579f578445378a3d000df5dedcc551.png"
                .to_owned()
        }
    );
    assert_eq!(parsed.assets[1].role, AssetRole::Audio);
    assert_eq!(parsed.assets[1].filename.as_deref(), Some("../sample.mp3"));
    assert_eq!(
        parsed.assets[1].source,
        AssetSource::ObjectId {
            objectid: "a".repeat(32)
        }
    );
    assert_eq!(parsed.assets[2].role, AssetRole::OptionImage);
    assert_eq!(parsed.assets[2].option_key.as_deref(), Some("C"));
    let question = &parsed.questions[0];
    assert_eq!(question.options[0].key, "C");
    assert_eq!(question.options[0].label, "A");
    assert_eq!(question.options[0].text, "选项图 [asset:a3]");
    assert_eq!(question.stem, "看图 [asset:a1]\n[asset:a2]");
}

/// 多选模板的字母节点是 `span.num_option_dx`（`biz-dowork.html:1687`）；
/// 只认 `num_option` 会把整道题解析成 0 个选项。
#[test]
fn multi_choice_reads_num_option_dx_letters() {
    let html = r#"<html><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb">
<input type="hidden" id="answertype602" value="1" />
<h2 class="mark_title">合成页：多选</h2>
<div class="questionLi" id="question602" typeName="多选题">
<h3 class="mark_name">下列哪些是水果？</h3>
<div class="answerBg"><span data="B" class="num_option_dx check_answer_dx">A</span>
<div class="answer_p"><p>苹果</p></div></div>
<div class="answerBg"><span data="A" class="num_option_dx">B</span>
<div class="answer_p"><p>萝卜</p></div></div>
</div>
</form></body></html>"#;
    let parsed = dowork::parse_dowork(html).expect("合成页应能解析");
    let question = &parsed.questions[0];
    assert_eq!(question.response, Response::MultiChoice);
    assert_eq!(
        question
            .options
            .iter()
            .map(|option| (
                option.key.as_str(),
                option.label.as_str(),
                option.text.as_str()
            ))
            .collect::<Vec<_>>(),
        [("B", "A", "苹果"), ("A", "B", "萝卜")]
    );
}

/// 选择题一个选项都没解析到：报 ParseDrift，不能静默成 `options=[]`。
#[test]
fn choice_question_without_options_is_drift() {
    let html = r#"<html><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb">
<input type="hidden" id="answertype603" value="0" />
<h2 class="mark_title">合成页：选项行改版</h2>
<div class="questionLi" id="question603" typeName="单选题">
<h3 class="mark_name">改了模板的单选题</h3>
<div class="answerBg"><div class="answer_p"><p>没有字母节点</p></div></div>
</div>
</form></body></html>"#;
    let err = dowork::parse_dowork(html).expect_err("没有选项的单选题应当报 drift");
    let message = err.to_string();
    assert!(message.contains("603"), "错误信息里没有 qid：{message}");
    assert!(message.contains("选项"), "错误信息里没有选项：{message}");
}

/// 缺 `answertype{qid}` 隐藏域：报 drift，不静默成 `unsupported{raw_type:""}`。
#[test]
fn question_without_answer_type_is_drift() {
    let html = r#"<html><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb">
<h2 class="mark_title">合成页：缺题型码</h2>
<div class="questionLi" id="question604" typeName="单选题">
<h3 class="mark_name">没有 answertype 隐藏域</h3>
</div>
</form></body></html>"#;
    let err = dowork::parse_dowork(html).expect_err("缺题型码应当报 drift");
    let message = err.to_string();
    assert!(message.contains("604"), "错误信息里没有 qid：{message}");
    assert!(
        message.contains("answertype"),
        "错误信息里没有 answertype：{message}"
    );
}

/// 真实附件：`hw_detail.html:711-713` 的 `iframe.attach-iframe`。
#[test]
fn attachment_iframe_becomes_an_asset() {
    let parsed = dowork::parse_dowork(page("hw_detail.html")).expect("hw_detail 应能解析成作答页");
    let question = &parsed.questions[0];
    assert_eq!(
        question.attachment.as_ref().map(|a| a.filename.as_str()),
        Some("数字绘画大作业.docx")
    );
    let asset = parsed
        .assets
        .iter()
        .find(|asset| asset.role == AssetRole::Attachment)
        .expect("附件应进 assets");
    assert_eq!(asset.qid, question.qid);
    assert_eq!(asset.filename.as_deref(), Some("数字绘画大作业.docx"));
    assert_eq!(
        asset.source,
        AssetSource::ObjectId {
            objectid: "4d0e8c926e494117db8a63ad732257de".to_owned()
        }
    );
    assert!(
        question.stem.contains(&format!("[asset:{}]", asset.id)),
        "题干里没有 {} 的占位：{}",
        asset.id,
        question.stem
    );
}

/// 正文规范化：行内空白压成一个空格，段落之间留空行，`<br>` 变单个换行，
/// 填空位置写成 `【n】`（架构 §5.5）。
#[test]
fn stem_normalization_keeps_paragraph_breaks_and_numbers_blanks() {
    let html = r#"<html><body>
<form id="submitForm" action="/mooc-ans/work/addStudentWorkNewWeb">
<input type="hidden" id="answertype501" value="4" />
<input type="hidden" id="answertype502" value="2" />
<input type="hidden" id="answertype503" value="4" />
<input type="hidden" id="answertype504" value="4" />
<input type="hidden" id="answertype505" value="4" />
<h2 class="mark_title">合成页：正文规范化</h2>
<div class="questionLi" id="question501" typeName="简答题">
<h3 class="mark_name">1. (简答题)<p>甲&nbsp;&nbsp;乙</p></h3>
</div>
<div class="questionLi" id="question502" typeName="填空题">
<h3 class="mark_name">2. (填空题)<p>甲<input type="text" name="answerEditor5021" />乙<input type="text" name="answerEditor5022" />丙<input type="text" name="answerEditor5023" />丁</p></h3>
</div>
<div class="questionLi" id="question503" typeName="简答题">
<h3 class="mark_name">3. (简答题)<p>Question 18: what does the speaker suggest<br>about the schedule?</p></h3>
</div>
<div class="questionLi" id="question504" typeName="简答题">
<h3 class="mark_name">4. (简答题)<p>Question 23: 第一段</p><p>第二段</p></h3>
</div>
<div class="questionLi" id="question505" typeName="简答题">
<h3 class="mark_name">5. (简答题)<p>行内换行
      不该保留</p></h3>
</div>
</form></body></html>"#;
    let parsed = dowork::parse_dowork(html).expect("合成页应能解析");
    assert_eq!(parsed.questions[0].stem, "甲 乙");
    assert_eq!(parsed.questions[1].stem, "甲【1】乙【2】丙【3】丁");
    assert_eq!(
        parsed.questions[1].response,
        Response::FillBlank { blanks: Some(3) }
    );
    // 同一段里的 `<br>` 是单个换行，不能合成一行。
    assert_eq!(
        parsed.questions[2].stem,
        "Question 18: what does the speaker suggest\nabout the schedule?"
    );
    // 两个 `<p>` 之间是空行，不是空格也不是三个换行。
    assert_eq!(parsed.questions[3].stem, "Question 23: 第一段\n\n第二段");
    // 文本节点自带的换行是行内空白，不能变成硬换行。
    assert_eq!(parsed.questions[4].stem, "行内换行 不该保留");
}

/// 真实页（`oo-exp9.html:811-813`）的题干是三段编号要求，快照之外再硬断言
/// 段落结构没有被折成一行。
#[test]
fn real_page_stem_keeps_paragraph_breaks() {
    let parsed = dowork::parse_dowork(page("oo-exp9.html")).expect("oo-exp9 应能解析成作答页");
    let question = parsed
        .questions
        .iter()
        .find(|question| question.qid == "406450638")
        .expect("应有 qid 406450638");
    assert_eq!(
        question.stem,
        "[asset:a2]\n\n// 提交两张清晰可见的照片\n\n1. `PlayerInputActions` 中 `Move`、`StepUp` 的绑定配置完的界面照片\n\n2. 实验2的代码屏幕照片"
    );
}

#[test]
fn parse_biz_u6_result() {
    let parsed = hw_result::parse_hw_result(page("biz-u6-result.html"))
        .expect("biz-u6-result 应能解析成结果页")
        .expect("biz-u6-result 是已批阅页");
    insta::assert_json_snapshot!("biz_u6_result", hw_result_digest(&parsed));
}

/// 待批阅（`evalview`）与只读题目页（`biz2`）有标题和题目块，但没有批阅标记，
/// 必须返回 `None` 而不是 0 分、全空答案的成功结果。
#[test]
fn ungraded_pages_have_no_result() {
    for name in ["evalview-3394078.html", "biz2.html"] {
        let parsed = hw_result::parse_hw_result(page(name))
            .unwrap_or_else(|err| panic!("{name} 不应报解析漂移：{err}"));
        assert!(parsed.is_none(), "{name} 尚未批阅，不能输出成功结果");
    }
}

/// 待批阅页已有学生作答（`.stuAnswerContent`），但没有逐题得分或正确答案标记。
const SYNTHETIC_PENDING_WITH_STUDENT_ANSWER: &str = r#"<html><body>
<h2 class="mark_title">待批阅合成页</h2>
<div class="infoHead"><span>题量: 1</span><span>满分: 100.5</span>
<p>作答时间: 10-01 08:00 至 10-08 23:59</p></div>
<h2 class="type_tit">一. 单选题（共1题，100.5分）</h2>
<div class="questionLi" id="question950001">
  <h3 class="mark_name">1. <span class="colorShallow">(单选题)</span><p>题干</p></h3>
  <ul class="mark_letter"><li>A. 甲</li><li>B. 乙</li></ul>
  <span class="stuAnswerContent">A</span>
</div>
</body></html>"#;

#[test]
fn pending_page_with_only_student_answer_has_no_result() {
    let parsed = hw_result::parse_hw_result(SYNTHETIC_PENDING_WITH_STUDENT_ANSWER)
        .expect("待批阅页不应报解析漂移");
    assert!(parsed.is_none(), "学生答案不是批阅标记，不能输出成功结果");
}

/// 顶层满分取 `div.infoHead` 的 `满分` 字段，与分区一样保留小数。
const SYNTHETIC_DECIMAL_FULL_SCORE: &str = r#"<html><body>
<h2 class="mark_title">小数满分合成页</h2>
<div class="infoHead"><span>题量: 1</span><span>满分：87.50</span>
<p>作答时间: 10-01 08:00 至 10-08 23:59</p></div>
<span class="resultNum"><i>80</i>分</span>
<h2 class="type_tit">一. 单选题（共1题，87.50分）</h2>
<div class="questionLi" id="question950101">
  <h3 class="mark_name">1. <span class="colorShallow">(单选题)</span><p>题干</p></h3>
  <ul class="mark_letter"><li>A. 甲</li><li>B. 乙</li></ul>
  <span class="stuAnswerContent">A</span>
  <span class="rightAnswerContent workTextWrap">A</span>
  <div class="totalScore fr"><i>80</i>分</div>
</div>
</body></html>"#;

#[test]
fn top_level_full_score_keeps_decimal() {
    let parsed = hw_result::parse_hw_result(SYNTHETIC_DECIMAL_FULL_SCORE)
        .expect("小数满分页应能解析")
        .expect("有批阅标记，属于已批阅页");
    assert_eq!(parsed.full_score.as_deref(), Some("87.5"));
    assert_eq!(parsed.sections[0].full_score.as_deref(), Some("87.5"));
}

#[test]
fn parse_db1_result_keeps_decimal_section_scores() {
    let parsed = hw_result::parse_hw_result(page("db1.html"))
        .expect("db1 应能解析")
        .expect("db1 是已批阅页");
    assert_eq!(parsed.sections.len(), 2);
    assert_eq!(parsed.sections[0].count, Some(7));
    assert_eq!(parsed.sections[0].full_score.as_deref(), Some("87.5"));
    assert_eq!(parsed.sections[1].count, Some(1));
    assert_eq!(parsed.sections[1].full_score.as_deref(), Some("12.5"));
}

#[test]
fn parse_hp1_collects_multi_blank_answers_and_inline_code_text() {
    let parsed = hw_result::parse_hw_result(page("hp1.html"))
        .expect("hp1 应能解析")
        .expect("hp1 是已批阅页");
    assert_eq!(parsed.score.as_deref(), Some("83.8"));
    let first = parsed
        .questions
        .iter()
        .find(|question| question.qid == "405242412")
        .expect("应有 qid 405242412");
    assert_eq!(first.kind, "填空题");
    assert_eq!(first.score.as_deref(), Some("6.6"));
    assert_eq!(
        first.my_answer.as_deref(),
        Some("(1) implements\n(2) ActionEvent\n(3) extendsFrame\n(4) quit\n(5) newMonitor()")
    );
    assert_eq!(
        first.correct_answer.as_deref(),
        Some("(1) implements\n(2) ActionEvent\n(3) extends Frame\n(4) quit\n(5) new Monitor()")
    );
    assert!(
        first.stem.contains("import java.awt.event.*;"),
        "行内标签不应被插入空格：{}",
        first.stem
    );
    assert!(
        first.stem.contains("class Monitor"),
        "行内标签不应被插入空格：{}",
        first.stem
    );
    assert!(!first.stem.contains("java.awt. event."), "{}", first.stem);
    assert!(!first.stem.contains("M onitor"), "{}", first.stem);
}

/// 参考 hp1 真实结构：多空之间有空位时按行保留，不被合并。
const SYNTHETIC_MULTI_BLANK: &str = r#"<html><body>
<h2 class="mark_title">多空合成页</h2>
<div class="infoHead"><span>题量: 1</span><span>满分: 10</span>
<p>作答时间: 10-01 08:00 至 10-08 23:59</p></div>
<span class="resultNum"><i>3</i>分</span>
<h2 class="type_tit">一. 填空题（共1题，10分）</h2>
<div class="questionLi" id="question900101">
  <h3 class="mark_name">1. <span class="colorShallow">(填空题)</span><p>补全代码</p></h3>
  <dl class="mark_fill colorDeep"><dt>我的答案：</dt>
    <dd><span class="stuAnswerContent">(1) <p>A</p></span></dd>
    <dd><span class="stuAnswerContent"></span></dd>
    <dd><span class="stuAnswerContent">(3) <p>C</p></span></dd>
  </dl>
  <dl class="mark_fill colorGreen"><dt>正确答案：</dt>
    <dd class="rightAnswerContent workTextWrap">(1) <p>A</p></dd>
    <dd class="rightAnswerContent workTextWrap">(2) <p>B</p></dd>
    <dd class="rightAnswerContent workTextWrap">(3) <p>C</p></dd>
  </dl>
  <div class="totalScore fr"><i>3</i>分</div>
</div>
</body></html>"#;

#[test]
fn multi_blank_answers_keep_empty_slots() {
    let parsed = hw_result::parse_hw_result(SYNTHETIC_MULTI_BLANK)
        .expect("合成多空页应能解析")
        .expect("有逐题得分，属于已批阅页");
    let question = &parsed.questions[0];
    assert_eq!(question.my_answer.as_deref(), Some("(1) A\n\n(3) C"));
    assert_eq!(
        question.correct_answer.as_deref(),
        Some("(1) A\n(2) B\n(3) C")
    );
    assert_eq!(question.score.as_deref(), Some("3"));
}

/// 参考 evalview 真实结构：简答题答案在 `dl.mark_fill dd`，没有 `.stuAnswerContent` /
/// `.rightAnswerContent` class；已批阅时靠逐题得分判定，学生答案与正确答案都要取到。
const SYNTHETIC_GRADED_ESSAY: &str = r#"<html><body>
<h2 class="mark_title">简答合成页</h2>
<div class="infoHead"><span>题量: 1</span><span>满分: 100</span>
<p>作答时间: 10-01 08:00 至 10-08 23:59</p></div>
<span class="resultNum"><i>40</i>分</span>
<h2 class="type_tit">一. 简答题（共1题，40分）</h2>
<div class="questionLi" id="question900201">
  <h3 class="mark_name">1. <span class="colorShallow">(简答题)</span><p>说明 <span>import java.awt.</span><span>event.</span><span>*;</span> 的作用</p></h3>
  <div class="mark_answer_key pad0">
    <dl class="mark_fill colorDeep prohibitdl" id="markAttach900201">
      <dt class="positionStyle"><i class="fontWeight custom-style">***的答案：</i></dt>
      <dd><p>第一段</p><p>第二段</p></dd>
    </dl>
    <dl class="mark_fill colorGreen">
      <dt><i class="fontWeight custom-style">正确答案：</i></dt>
      <dd><p>标准答案</p></dd>
    </dl>
  </div>
  <div class="totalScore fr"><i>40</i>分</div>
</div>
</body></html>"#;

#[test]
fn graded_essay_reads_mark_fill_dd_answers() {
    let parsed = hw_result::parse_hw_result(SYNTHETIC_GRADED_ESSAY)
        .expect("合成简答页应能解析")
        .expect("有逐题得分，属于已批阅页");
    let question = &parsed.questions[0];
    assert_eq!(question.kind, "简答题");
    assert_eq!(question.my_answer.as_deref(), Some("第一段 第二段"));
    assert_eq!(question.correct_answer.as_deref(), Some("标准答案"));
    assert_eq!(question.score.as_deref(), Some("40"));
    assert!(
        question.stem.contains("import java.awt.event.*;"),
        "{}",
        question.stem
    );
    assert!(
        question.stem.contains("说明 import") && question.stem.contains("*; 的作用"),
        "块级边界仍要补空格：{}",
        question.stem
    );
}

/// 参考 db1/hp1 的选项结构：行内 span 直接相连，块级 p 之间补空格。
const SYNTHETIC_CODE_OPTIONS: &str = r#"<html><body>
<h2 class="mark_title">代码选项合成页</h2>
<div class="infoHead"><span>题量: 1</span><span>满分: 5</span>
<p>作答时间: 10-01 08:00 至 10-08 23:59</p></div>
<span class="resultNum"><i>5</i>分</span>
<h2 class="type_tit">一. 单选题（共1题，5分）</h2>
<div class="questionLi" id="question900301">
  <h3 class="mark_name">1. <span class="colorShallow">(单选题)</span><p><span>import java.awt.</span><span>event.</span><span>*;</span></p><p>class <span>M</span><span>onitor</span> {}</p></h3>
  <ul class="mark_letter colorDeep qtDetail">
    <li>A. <p><span>new</span><span>Monitor</span>()</p></li>
    <li>B. <p>new Monitor()</p></li>
  </ul>
  <span class="stuAnswerContent">A</span>
  <span class="rightAnswerContent workTextWrap">A</span>
  <div class="totalScore fr"><i>5</i>分</div>
</div>
</body></html>"#;

#[test]
fn inline_code_text_is_not_split_by_tag_boundaries() {
    let parsed = hw_result::parse_hw_result(SYNTHETIC_CODE_OPTIONS)
        .expect("合成代码页应能解析")
        .expect("已批阅页");
    let question = &parsed.questions[0];
    assert!(
        question
            .stem
            .contains("import java.awt.event.*; class Monitor {}"),
        "{}",
        question.stem
    );
    assert_eq!(question.options.len(), 2);
    assert_eq!(question.options[0].key, "A");
    assert_eq!(question.options[0].text, "newMonitor()");
    assert_eq!(question.options[1].text, "new Monitor()");
}

#[test]
fn parse_exam_look() {
    let parsed =
        exam::parse_exam_look(page("exam-look.html")).expect("exam-look 应能解析成考试结果页");
    insta::assert_json_snapshot!("exam_look", exam_look_digest(&parsed));
}

fn schedule_digest(schedule: &xxt::proto::model::Schedule) -> Value {
    json!({
        "type": "Schedule",
        "first_monday": schedule.first_monday().map(|day| day.iso()),
        "max_week": schedule.curriculum.max_week,
        "current_week": schedule.curriculum.current_week,
        "sections": schedule.curriculum.sections.iter()
            .map(|s| format!("{:02}:{:02}-{:02}:{:02}", s.start / 60, s.start % 60, s.end / 60, s.end % 60))
            .collect::<Vec<_>>(),
        "lesson_count": schedule.lessons.len(),
        "lessons": schedule.lessons.iter().map(|lesson| json!({
            "id": lesson.lesson_id,
            "name": lesson.name,
            "teacher": lesson.teacher,
            "location": lesson.location,
            "day": lesson.day_of_week,
            "begin": lesson.begin_number,
            "length": lesson.length,
            "weeks": lesson.weeks,
        })).collect::<Vec<_>>(),
        // 第 12 周的展开结果顺带把「周次+节次 → 具体时刻」这套换算锁进快照。
        "week12": schedule.occurrences(12).iter().map(|slot| json!({
            "name": slot.lesson.name,
            "start": slot.start.iso_minute(),
            "end": slot.end.iso_minute(),
        })).collect::<Vec<_>>(),
    })
}

#[test]
fn parse_schedule_response() {
    let parsed = schedule::parse_schedule(json_page("kb_curriculum_getMyLessons.json"))
        .expect("课表响应应能解析");
    insta::assert_json_snapshot!("get_my_lessons", schedule_digest(&parsed));
}

#[test]
fn parse_notice_response() {
    let parsed = notice::parse_notice_page(json_page("notice_pc_notice_getNoticeList.json"))
        .expect("通知响应应能解析");
    let digest = json!({
        "type": "NoticePage",
        "last_id": parsed.last_id,
        "last_page": parsed.last_page,
        "count": parsed.notices.len(),
        "notices": parsed.notices.iter().map(|item| json!({
            "title": item.title,
            "sender": item.sender,
            "time": item.time,
            "unread": item.unread,
            "content": item.content,
        })).collect::<Vec<_>>(),
    });
    insta::assert_json_snapshot!("get_notice_list", digest);
}

#[test]
fn parse_materials_page() {
    let items = materials::parse_materials(page("mooc2-ans_coursedata_stu-datalist.html"))
        .expect("资料页应能解析");
    let digest = json!({
        "type": "MaterialList",
        "count": items.len(),
        "items": items.iter().map(|item| json!({
            "type": item.kind,
            "name": item.name,
            "data_id": item.data_id,
            "enc": item.enc,
        })).collect::<Vec<_>>(),
    });
    insta::assert_json_snapshot!("stu_datalist", digest);
}

#[test]
fn parse_pan_response() {
    let listing = pan::parse_pan_listing(json_page("pan-yz_cldisk_opt_listres.json"), None)
        .expect("云盘响应应能解析");
    insta::assert_json_snapshot!("opt_listres", listing);
}

#[test]
fn parse_work_list_page() {
    let list = homework_list::parse_homework_list(page("mooc1_mooc2_work_list.html"))
        .expect("作业列表页应能解析");
    let digest = json!({
        "type": "HomeworkList",
        "progress": list.progress.map(|p| json!({"done": p.done, "total": p.total})),
        "items": list.items.iter().map(|item| json!({
            "index": item.index,
            "title": item.title,
            "status": item.status,
            "work_id": item.work_id,
            "course_id": item.course_id,
            "class_id": item.class_id,
            "url": item.url,
        })).collect::<Vec<_>>(),
    });
    insta::assert_json_snapshot!("work_list", digest);
}

#[test]
fn parse_chapter_page() {
    let tree = chapters::parse_chapters(page("mooc2-ans_mycourse_studentcourse.html"))
        .expect("章节页应能解析");
    let digest = json!({
        "type": "ChapterTree",
        "progress": tree.progress.map(|p| json!({"done": p.done, "total": p.total})),
        "nodes": tree.nodes.iter().map(|node| json!({"level": node.level, "text": node.text})).collect::<Vec<_>>(),
    });
    insta::assert_json_snapshot!("studentcourse", digest);
}

#[test]
fn parse_exam_list_page() {
    let rows =
        exam_list::parse_exam_list(page("mooc1-api_exam-ans_exam_test_examcode_examlist.html"))
            .expect("考试列表页应能解析");
    insta::assert_json_snapshot!("examlist", rows);
}

#[test]
fn parse_course_page_fixture() {
    // 不存快照：里面是签名值，真页采集换进来后快照会把 live 签名写进 git。
    let keys = course_page::parse_course_page(page("mooc1_visit_stucoursemiddle.html"))
        .expect("课程页应能解析");
    assert_eq!(keys.work_enc, "we-8f3a91c2");
    assert_eq!(keys.openc, "107");
    assert_eq!(keys.page_enc, "pe-5b7c0d11");
}

/// fixture 清单对账：目录里的文件与两张登记表逐名相等，已接 parser 的页都在表内。
#[test]
fn fixture_manifest_matches_directory() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pages");
    let mut on_disk: Vec<String> = std::fs::read_dir(&dir)
        .unwrap_or_else(|err| panic!("读不到 fixture 目录 {}：{err}", dir.display()))
        .map(|entry| {
            entry
                .expect("目录项可读")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.ends_with(".html") || name.ends_with(".json"))
        .collect();
    on_disk.sort();

    let mut registered: Vec<String> = REGISTERED_PAGES
        .iter()
        .chain(REGISTERED_JSON.iter())
        .map(|name| (*name).to_owned())
        .collect();
    registered.sort();
    assert_eq!(
        on_disk, registered,
        "fixtures/pages 与登记表不一致（新增页面要同时进 REGISTERED_PAGES/REGISTERED_JSON）"
    );
    assert_eq!(on_disk.len(), 29, "25 页 + A4 合成听力页 + 3 个 JSON 响应");

    for parsed in PARSED_PAGES {
        assert!(
            REGISTERED_PAGES.contains(&parsed),
            "{parsed} 已接 parser 但没登记进 REGISTERED_PAGES"
        );
        assert!(
            on_disk.iter().any(|name| name == parsed),
            "{parsed} 已接 parser 但目录里没有"
        );
    }
    for parsed in PARSED_JSON {
        assert!(
            REGISTERED_JSON.contains(&parsed),
            "{parsed} 已接 parser 但没登记进 REGISTERED_JSON"
        );
    }
    assert_eq!(PARSED_PAGES.len(), 12, "六试点页 + M2 五页 + A4 合成听力页");
    assert_eq!(PARSED_JSON.len(), 3, "课表 / 通知 / 云盘");
}

#[test]
fn knowledge_cards_parse_tolerates_old_shape_and_fails_closed_when_unopened() {
    let html = r#"<html><script>mArg = ""; try { mArg = {"attachments":[
        {"type":"video","objectId":"obj-v","jobid":"v1","otherInfo":"nodeId_1-cpi_x-rt_d&courseId=1","playTime":3000,"attDuration":60,"attDurationEnc":"e","videoFaceCaptureEnc":"f","property":{"module":"insertvideo","duration":60}},
        {"type":"workid","property":{"_jobid":"work-9","workid":"9"}}
    ]}; } catch(e) {}</script></html>"#;
    let cards =
        xxt::proto::parse::cards::parse_knowledge_cards(html).expect("旧形态任务卡应能解析");
    assert_eq!(cards.len(), 2);
    assert_eq!(cards[0].play_time_ms, Some(3000));
    assert_eq!(cards[0].rt.as_deref(), Some("0.9"));
    assert_eq!(cards[0].att_duration.as_deref(), Some("60"));
    assert_eq!(cards[0].att_duration_enc.as_deref(), Some("e"));
    assert_eq!(cards[0].video_face_capture_enc.as_deref(), Some("f"));
    assert_eq!(cards[1].jobid.as_deref(), Some("work-9"));

    let err =
        xxt::proto::parse::cards::parse_knowledge_cards("<html><body>该章节未开放</body></html>")
            .expect_err("章节未开放必须 fail-closed");
    assert!(
        matches!(err, xxt::proto::ProtoError::ParseDrift { ref detail, .. } if detail.contains("章节未开放")),
        "实际 {err:?}"
    );
}
