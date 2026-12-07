//! 十一个页面与三份 JSON 的解析快照 + fixture 清单对账（D18）。
//!
//! 快照不存整页正文，只存「能区分字段漂移」的部分：类型、关键标量、条数，以及逐题的
//! 序号/题型/选项数/题干前若干字。整页 dump 会在每次无关改版时全红，而给不出哪一项变了。

use serde_json::{json, Value};
use xxt_proto::fixtures::{PARSED_JSON, PARSED_PAGES, REGISTERED_JSON, REGISTERED_PAGES};
use xxt_proto::model::{DoworkPage, ExamLookPage, HwResultPage, Question};
use xxt_proto::parse::{
    chapters, course_page, dowork, exam, exam_list, homework_list, hw_result, materials, notice,
    pan, schedule,
};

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
        "mooc1-api_exam-ans_exam_test_examcode_examlist.html" => {
            include_str!(
                "../../../tests/fixtures/pages/mooc1-api_exam-ans_exam_test_examcode_examlist.html"
            )
        }
        "mooc1_mooc2_work_list.html" => {
            include_str!("../../../tests/fixtures/pages/mooc1_mooc2_work_list.html")
        }
        "mooc1_visit_stucoursemiddle.html" => {
            include_str!("../../../tests/fixtures/pages/mooc1_visit_stucoursemiddle.html")
        }
        "mooc2-ans_coursedata_stu-datalist.html" => {
            include_str!("../../../tests/fixtures/pages/mooc2-ans_coursedata_stu-datalist.html")
        }
        "mooc2-ans_mycourse_studentcourse.html" => {
            include_str!("../../../tests/fixtures/pages/mooc2-ans_mycourse_studentcourse.html")
        }
        other => panic!("parser 测试没有登记 {other}"),
    }
}

/// JSON 响应体与页面走同一个 `include_str!` 约定，只差扩展名。
fn json_page(name: &str) -> &'static str {
    match name {
        "kb_curriculum_getMyLessons.json" => {
            include_str!("../../../tests/fixtures/pages/kb_curriculum_getMyLessons.json")
        }
        "notice_pc_notice_getNoticeList.json" => {
            include_str!("../../../tests/fixtures/pages/notice_pc_notice_getNoticeList.json")
        }
        "pan-yz_cldisk_opt_listres.json" => {
            include_str!("../../../tests/fixtures/pages/pan-yz_cldisk_opt_listres.json")
        }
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

fn schedule_digest(schedule: &xxt_proto::model::Schedule) -> Value {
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
    assert_eq!(on_disk.len(), 28, "25 页 + 3 个 JSON 响应");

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
    assert_eq!(PARSED_PAGES.len(), 11, "六试点页 + M2 五页");
    assert_eq!(PARSED_JSON.len(), 3, "课表 / 通知 / 云盘");
}
