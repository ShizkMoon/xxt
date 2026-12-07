//! 六个试点页面的解析快照 + fixture 清单对账（D18）。
//!
//! 快照不存整页正文，只存「能区分字段漂移」的部分：类型、关键标量、条数，以及逐题的
//! 序号/题型/选项数/题干前若干字。整页 dump 会在每次无关改版时全红，而给不出哪一项变了。

use serde_json::{json, Value};
use xxt_proto::fixtures::{PARSED_PAGES, REGISTERED_PAGES};
use xxt_proto::model::{DoworkPage, ExamLookPage, HwResultPage, Question};
use xxt_proto::parse::{dowork, exam, hw_result};

const STEM_HEAD_CHARS: usize = 24;

fn page(name: &str) -> &'static str {
    // include_str! 要字面量，所以逐个分支写；漏一个在这里就编译不过。
    match name {
        "biz-dowork.html" => include_str!("../../../tests/fixtures/pages/biz-dowork.html"),
        "biz-final-quiz.html" => include_str!("../../../tests/fixtures/pages/biz-final-quiz.html"),
        "biz-u6-result.html" => include_str!("../../../tests/fixtures/pages/biz-u6-result.html"),
        "exam-look.html" => include_str!("../../../tests/fixtures/pages/exam-look.html"),
        "hw_detail.html" => include_str!("../../../tests/fixtures/pages/hw_detail.html"),
        "oo-exp9.html" => include_str!("../../../tests/fixtures/pages/oo-exp9.html"),
        other => panic!("parser 测试没有登记 {other}"),
    }
}

fn head(text: &str) -> String {
    text.chars().take(STEM_HEAD_CHARS).collect()
}

fn question_digest(question: &Question) -> Value {
    json!({
        "number": question.number,
        "qid": question.qid,
        "kind": question.kind,
        "answer_type": question.answer_type,
        "stem_head": head(&question.stem),
        "options": question.options.len(),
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
            "stem_head": head(&question.stem),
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

#[test]
fn parse_biz_u6_result() {
    let parsed = hw_result::parse_hw_result(page("biz-u6-result.html"))
        .expect("biz-u6-result 应能解析成结果页");
    insta::assert_json_snapshot!("biz_u6_result", hw_result_digest(&parsed));
}

#[test]
fn parse_exam_look() {
    let parsed =
        exam::parse_exam_look(page("exam-look.html")).expect("exam-look 应能解析成考试结果页");
    insta::assert_json_snapshot!("exam_look", exam_look_digest(&parsed));
}

/// fixture 清单对账：目录里的页面与登记表逐名相等，已接 parser 的六页都在登记表内。
#[test]
fn fixture_manifest_matches_directory() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/pages");
    let mut on_disk: Vec<String> = std::fs::read_dir(&dir)
        .unwrap_or_else(|err| panic!("读不到 fixture 目录 {}：{err}", dir.display()))
        .map(|entry| {
            entry
                .expect("目录项可读")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.ends_with(".html"))
        .collect();
    on_disk.sort();
    assert_eq!(
        on_disk,
        REGISTERED_PAGES.to_vec(),
        "fixtures/pages 与 REGISTERED_PAGES 不一致"
    );
    assert_eq!(on_disk.len(), 20, "仓库根 15 页 + .tmp_pages 5 页");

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
    assert_eq!(PARSED_PAGES.len(), 6, "M0 的试点页固定六页");
}
