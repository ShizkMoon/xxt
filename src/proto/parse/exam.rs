//! 考试结果页（`exam-ans/exam/test/look`）解析。交卷后服务端只回结果页，

use super::{body_text, find, first_text, parse_html, selector, text};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::ExamLookPage;

pub fn parse_exam_look(html: &str) -> Result<ExamLookPage, ProtoError> {
    let doc = parse_html(html, endpoints::EXAM_LOOK.id)?;
    let status = first_text(doc.root_element(), "h2.fs32")
        .ok_or_else(|| ProtoError::drift(endpoints::EXAM_LOOK.id, "没有交卷状态标题 h2.fs32"))?;

    let mut page = ExamLookPage {
        status,
        answer_id: hidden(&doc, "answerId")?,
        exam_relation_id: hidden(&doc, "examRelationId")?,
        course_id: hidden(&doc, "courseId")?,
        class_id: hidden(&doc, "classId")?,
        cpi: hidden(&doc, "cpi")?,
        score: first_text(doc.root_element(), "h2.result_number")
            .map(|text| text.trim_end_matches('分').trim().to_owned())
            .filter(|text| !text.is_empty()),
        student_name: None,
        student_no: None,
        received_at: None,
        submitted_at: None,
        duration_min: None,
        submit_mode: None,
        viewable: !body_text(&doc).contains("不允许查看"),
    };

    for p in doc.select(selector("div.result_gray_div p")) {
        let raw = text(p);
        page.student_name = page.student_name.or_else(|| labelled(&raw, "姓名"));
        page.student_no = page.student_no.or_else(|| labelled(&raw, "学号"));
        page.received_at = page.received_at.or_else(|| labelled(&raw, "领取时间"));
        page.submitted_at = page.submitted_at.or_else(|| labelled(&raw, "提交时间"));
        page.duration_min = page
            .duration_min
            .or_else(|| labelled(&raw, "考试用时").and_then(|value| super::leading_u32(&value)));
        page.submit_mode = page.submit_mode.or_else(|| labelled(&raw, "提交方式"));
    }
    Ok(page)
}

fn hidden(doc: &scraper::Html, id: &'static str) -> Result<String, ProtoError> {
    let css = match id {
        "answerId" => "input#answerId",
        "examRelationId" => "input#examRelationId",
        "courseId" => "input#courseId",
        "classId" => "input#classId",
        "cpi" => "input#cpi",
        _ => return Err(ProtoError::drift(endpoints::EXAM_LOOK.id, "未登记隐藏域")),
    };
    find(doc, css)
        .and_then(|node| node.value().attr("value"))
        .map(str::to_owned)
        .ok_or_else(|| ProtoError::drift(endpoints::EXAM_LOOK.id, format!("缺少隐藏域 {id}")))
}

fn labelled(raw: &str, label: &str) -> Option<String> {
    let rest = raw.strip_prefix(label)?;
    let rest = rest
        .trim_start_matches(|c: char| c == '：' || c == ':' || c.is_whitespace())
        .trim();
    (!rest.is_empty()).then(|| rest.to_owned())
}
