//! 章节与任务点（`mooc2-ans/mycourse/studentcourse`）解析。

use std::collections::HashMap;

use scraper::{ElementRef, Html};

use super::{body_text, first_text, has_class, leading_digits, parse_html, selector, text};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{ChapterCompletion, ChapterEntry, ChapterNode, ChapterTree, Progress};

pub fn parse_knowledge_ids(html: &str) -> Vec<String> {
    let mut found = Vec::new();
    push_to_old_ids(html, &mut found);
    let mut ids: Vec<String> = Vec::new();
    for knowledge in found {
        if !ids.contains(&knowledge) {
            ids.push(knowledge);
        }
    }
    ids
}

pub fn parse_chapter_entries(html: &str) -> Vec<ChapterEntry> {
    let ids = parse_knowledge_ids(html);
    let doc = Html::parse_document(html);
    let mut states: HashMap<String, ChapterCompletion> = HashMap::new();
    for item in doc.select(selector("div.chapter_item")) {
        let mut item_ids: Vec<String> = Vec::new();
        if let Some(onclick) = item.value().attr("onclick") {
            push_to_old_ids(onclick, &mut item_ids);
        }
        for node in item.select(selector("[onclick]")) {
            if let Some(onclick) = node.value().attr("onclick") {
                push_to_old_ids(onclick, &mut item_ids);
            }
        }
        item_ids.sort();
        item_ids.dedup();
        if item_ids.len() != 1 {
            for id in item_ids {
                merge_completion(&mut states, &id, ChapterCompletion::Unknown);
            }
            continue;
        }
        let completion = item_completion(item);
        merge_completion(&mut states, &item_ids[0], completion);
    }
    ids.into_iter()
        .map(|knowledge_id| ChapterEntry {
            completion: states
                .get(&knowledge_id)
                .copied()
                .unwrap_or(ChapterCompletion::Unknown),
            knowledge_id,
        })
        .collect()
}

fn merge_completion(
    states: &mut HashMap<String, ChapterCompletion>,
    id: &str,
    next: ChapterCompletion,
) {
    states
        .entry(id.to_owned())
        .and_modify(|current| {
            *current = match (*current, next) {
                (ChapterCompletion::Unfinished, _) | (_, ChapterCompletion::Unfinished) => {
                    ChapterCompletion::Unfinished
                }
                (ChapterCompletion::Completed, ChapterCompletion::Completed) => {
                    ChapterCompletion::Completed
                }
                _ => ChapterCompletion::Unknown,
            };
        })
        .or_insert(next);
}

fn item_completion(item: ElementRef<'_>) -> ChapterCompletion {
    let mut completed =
        has_class(item, "icon_yiwanc") || item.select(selector(".icon_yiwanc")).next().is_some();
    let mut unfinished = false;
    for points in item.select(selector("span.catalog_points_yi")) {
        if text(points) == "0" {
            completed = true;
        } else {
            unfinished = true;
        }
    }
    let own = text(item);
    if ["暂未开放", "待完成", "未完成", "待学", "未开始"]
        .iter()
        .any(|marker| own.contains(marker))
    {
        unfinished = true;
    }
    if unfinished {
        ChapterCompletion::Unfinished
    } else if completed {
        ChapterCompletion::Completed
    } else {
        ChapterCompletion::Unknown
    }
}

fn push_to_old_ids(fragment: &str, out: &mut Vec<String>) {
    for call in fragment.split("toOld('").skip(1) {
        let head = match call.find(')') {
            Some(end) => &call[..end],
            None => continue,
        };
        let tokens: Vec<&str> = head.split('\'').map(str::trim).collect();
        let Some(knowledge) = tokens.get(2) else {
            continue;
        };
        if knowledge.is_empty() || !knowledge.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        out.push((*knowledge).to_owned());
    }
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
    for item in doc.select(selector("div.chapter_item")) {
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
            .map(|title| super::collapse(title.to_owned()))
            .unwrap_or_default();
        nodes.push(ChapterNode {
            level: 1,
            text: format!("   {number} {title} | {}", status(item, &body)),
        });
    }
    if nodes.is_empty() && progress.is_none() {
        if declares_empty_course(&body) {
            return Ok(ChapterTree {
                progress: Some(Progress::new(0, 0)),
                nodes,
            });
        }
        return Err(ProtoError::drift(
            endpoints::CHAPTER.id,
            "既没有章节行也没有「已完成任务点」",
        ));
    }
    Ok(ChapterTree { progress, nodes })
}

fn declares_empty_course(body: &str) -> bool {
    const EMPTY_COURSE_MARKERS: [&str; 9] = [
        "暂无章节",
        "没有章节",
        "无章节",
        "尚无章节",
        "未发布章节",
        "暂未发布章节",
        "教师未发布章节",
        "章节为空",
        "未添加章节",
    ];
    EMPTY_COURSE_MARKERS
        .iter()
        .any(|marker| body.contains(marker))
}

fn chapter_title(item: ElementRef<'_>) -> String {
    super::find(item, ".catalog_name span[title]")
        .and_then(|span| span.value().attr("title"))
        .map(str::to_owned)
        .map(super::collapse)
        .unwrap_or_default()
}

fn status(item: ElementRef<'_>, body: &str) -> String {
    if has_class(item, "icon_yiwanc") {
        return "已完成".to_owned();
    }
    if let Some(points) = super::find(item, "span.catalog_points_yi") {
        let raw = text(points);
        let count = leading_digits(&raw);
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

fn progress(body: &str) -> Option<Progress> {
    let rest = body.split_once("已完成任务点")?.1;
    let start = rest.find(|c: char| c.is_ascii_digit())?;
    let done: u32 = leading_digits(&rest[start..]).parse().ok()?;
    let after_slash = rest.split_once('/')?.1;
    let total: u32 = leading_digits(after_slash.trim_start()).parse().ok()?;
    Some(Progress::new(done, total))
}
