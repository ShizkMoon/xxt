//! 章节与任务点（`mooc2-ans/mycourse/studentcourse`）解析。
//!
//! 页面里一级章与二级小节是平铺的 `div.chapter_item`：一级章自身在外壳里带
//! `div.catalog_num`（序号）和 `.catalog_name span[title]`（章名），二级小节带
//! `span.catalog_sbar`（`1.1` 这类小节号）与 `title` 属性。文档顺序就是展示顺序，
//! 所以只按 `div.chapter_item` 走一遍，边看边判，不需要再排序。
//!
//! 任务点状态三形态：`icon_yiwanc` 类（已完成）、`span.catalog_points_yi` 的数字
//! （N 个待完成）、正文「暂未开放」。都没有就是「无任务点」——三者互斥。

use scraper::ElementRef;

use super::{body_text, first_text, parse_html, selector, text};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{ChapterNode, ChapterTree, Progress};

/// 从章节目录页提取全部 `knowledgeid`，按页面顺序去重。
///
/// 与探针同一口径（`src/app/probe.rs`）：只认 `onclick="toOld('...','<knowledgeid>','...',...)"`
/// 里第二个引号串，纯数字才收。
/// 这是媒体任务链的入口：`knowledge/cards` 需要 `knowledgeid`。
pub fn parse_knowledge_ids(html: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for call in html.split("toOld('").skip(1) {
        let head = match call.find(')') {
            Some(end) => &call[..end],
            None => continue,
        };
        let tokens: Vec<&str> = head.split('\'').map(str::trim).collect();
        // tokens = [courseid, ", ", knowledgeid, ", ", clazzid, ",0"]
        let Some(knowledge) = tokens.get(2) else {
            continue;
        };
        if knowledge.is_empty() || !knowledge.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        if !ids.iter().any(|seen| seen == knowledge) {
            ids.push((*knowledge).to_owned());
        }
    }
    ids
}

pub fn parse_chapters(html: &str) -> Result<ChapterTree, ProtoError> {
    let doc = parse_html(html, endpoints::CHAPTER.id)?;
    let body = body_text(&doc);
    if body.contains("没有此页面访问权限") {
        return Err(ProtoError::drift(
            endpoints::CHAPTER.id,
            "签名失效：页面提示「没有此页面访问权限」",
        ));
    }
    let progress = progress(&body);
    let mut nodes: Vec<ChapterNode> = Vec::new();
    for item in doc.select(&selector("div.chapter_item")) {
        if let Some(number) = first_text(item, "div.catalog_num em") {
            nodes.push(ChapterNode {
                level: 0,
                text: format!("{number}. {}", chapter_title(item)),
            });
            continue;
        }
        let Some(number) = first_text(item, "span.catalog_sbar") else {
            continue;
        };
        let title = item
            .value()
            .attr("title")
            .map(|t| super::collapse(t.to_owned()))
            .unwrap_or_default();
        nodes.push(ChapterNode {
            level: 1,
            text: format!("   {number} {title} | {}", status(item, &body)),
        });
    }
    if nodes.is_empty() && progress.is_none() {
        return Err(ProtoError::drift(
            endpoints::CHAPTER.id,
            "既没有章节行也没有「已完成任务点」",
        ));
    }
    Ok(ChapterTree { progress, nodes })
}

fn chapter_title(item: ElementRef<'_>) -> String {
    item.select(&selector(".catalog_name span[title]"))
        .next()
        .and_then(|span| span.value().attr("title").map(str::to_owned))
        .map(super::collapse)
        .unwrap_or_default()
}

fn status(item: ElementRef<'_>, body: &str) -> String {
    if has_class(item, "icon_yiwanc") {
        return "已完成".to_owned();
    }
    if let Some(points) = item.select(&selector("span.catalog_points_yi")).next() {
        let count: String = text(points)
            .chars()
            .take_while(|c| c.is_ascii_digit())
            .collect();
        if !count.is_empty() {
            return format!("{count}个待完成");
        }
    }
    let own = text(item);
    if own.contains("暂未开放") || body.contains("暂未开放") {
        return "未开放".to_owned();
    }
    "无任务点".to_owned()
}

fn has_class(node: ElementRef<'_>, class: &str) -> bool {
    node.value()
        .attr("class")
        .map(|classes| classes.split_whitespace().any(|name| name == class))
        .unwrap_or(false)
}

/// `已完成任务点: <span>12</span>/34`。正文已折叠成单空格，
/// 所以总任务数从「已完成任务点」之后第一个 `/` 的右侧取数字。
fn progress(body: &str) -> Option<Progress> {
    let rest = body.split_once("已完成任务点")?.1;
    let done: u32 = rest
        .trim_start_matches(|c: char| !c.is_ascii_digit())
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .ok()?;
    let after_slash = rest.split_once('/')?.1;
    let total: u32 = after_slash
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .parse()
        .ok()?;
    Some(Progress::new(done, total))
}
