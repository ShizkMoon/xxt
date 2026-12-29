//! 作业页解析：把平台 HTML 转成作业题目与作答页模型。

use scraper::Html;
use serde::Serialize;

use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{AssetRef, Question};
use crate::proto::parse::dowork::parse_dowork_document;
use crate::proto::parse::parse_html;

pub use crate::proto::parse::dowork::SkippedQuestion;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DoworkPage {
    pub title: String,
    pub action_url: String,
    pub declared_count: Option<u32>,
    pub full_score: Option<u32>,
    pub window: Option<String>,
    pub form_fields: usize,
    pub questions: Vec<Question>,
    pub assets: Vec<AssetRef>,
    pub skipped: Vec<SkippedQuestion>,
}

pub fn parse_dowork(html: &str) -> Result<DoworkPage, ProtoError> {
    let doc = parse_html(html, endpoints::DOWORK.id)?;
    parse_dowork_doc(&doc)
}

pub(crate) fn parse_dowork_doc(doc: &Html) -> Result<DoworkPage, ProtoError> {
    let parsed = parse_dowork_document(doc, true)?;
    let page = parsed.page;
    Ok(DoworkPage {
        title: page.title,
        action_url: page.action_url,
        declared_count: page.declared_count,
        full_score: page.full_score,
        window: page.window,
        form_fields: page.form_fields,
        questions: page.questions,
        assets: page.assets,
        skipped: parsed.skipped,
    })
}
