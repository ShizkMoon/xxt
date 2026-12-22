//! 章节与任务点（`mooc2-ans/mycourse/studentcourse`）解析。
//!
//! 页面里一级章与二级小节是平铺的 `div.chapter_item`：一级章自身在外壳里带
//! `div.catalog_num`（序号）和 `.catalog_name span[title]`（章名），二级小节带
//! `span.catalog_sbar`（`1.1` 这类小节号）与 `title` 属性。文档顺序就是展示顺序，
//! 所以只按 `div.chapter_item` 走一遍，边看边判，不需要再排序。
//!
//! 任务点状态三形态：`icon_yiwanc` 类（已完成）、`span.catalog_points_yi` 的数字
//! （N 个待完成）、正文「暂未开放」。正常页面三者互斥；多标记并存时未完成优先，
//! 无法归类的保持 `Unknown`，见 `parse_chapter_entries`。

use std::collections::HashMap;

use scraper::{ElementRef, Html};

use super::{body_text, first_text, parse_html, selector, text};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{ChapterCompletion, ChapterEntry, ChapterNode, ChapterTree, Progress};

/// 从章节目录页提取全部 `knowledgeid`，按页面顺序去重。
///
/// 与探针同一口径：只认 `onclick="toOld('...','<knowledgeid>','...',...)"`
/// 里第二个引号串，纯数字才收。
/// 这是媒体任务链的入口：`knowledge/cards` 需要 `knowledgeid`。
pub fn parse_knowledge_ids(html: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for knowledge in to_old_knowledge_ids(html) {
        if !ids.iter().any(|seen| seen == &knowledge) {
            ids.push(knowledge);
        }
    }
    ids
}

/// 解析章节目录条目并附带结构化完成状态；顺序与 `parse_knowledge_ids` 完全一致。
///
/// 只采信同一 `div.chapter_item` 内明确且无冲突的标记：
///
/// - `icon_yiwanc` 或文本精确为 `0` 的 `span.catalog_points_yi` 是已完成标记；
/// - 其余 `span.catalog_points_yi`（数字 1 以上或未知文本）与「暂未开放/待完成/未完成/
///   待学/未开始」是未完成标记；同一任务点/条目同时出现完成与未完成标记（含多个
///   `catalog_points_yi` 并存）时未完成优先，判 `Unfinished`；
/// - 缺少标记、一个条目含多个 knowledgeid，或同 id 合并后既非全部 Completed 也无法归入
///   Unfinished 的冲突判 `Unknown`。同 id 一方 Completed 一方 Unfinished 仍按未完成优先
///   判 `Unfinished`，两种结果都不跳过。
///
/// 2026-12 只读抽查 20 门课、535 条章节：`icon_yiwanc` 判 Completed 的 188 条真实无
/// 未完成项；`catalog_points_yi` 数字 1–9 的 147 条真实全部未完成；文本精确 `0` 的
/// 200 条真实无未完成项（此前保守判 Unfinished）。真实页面其他模板形态与 `toOld`
/// DOM 的全量对应关系仍未在所有账号验证，未识别/冲突形态保持 fail-closed。
///
/// 调用方只能跳过 `Completed`，其余保持全量扫描（fail-closed）。
pub fn parse_chapter_entries(html: &str) -> Vec<ChapterEntry> {
    let ids = parse_knowledge_ids(html);
    let doc = Html::parse_document(html);
    let mut states: HashMap<String, ChapterCompletion> = HashMap::new();
    for item in doc.select(&selector("div.chapter_item")) {
        let mut item_ids: Vec<String> = Vec::new();
        if let Some(onclick) = item.value().attr("onclick") {
            push_to_old_ids(onclick, &mut item_ids);
        }
        for node in item.select(&selector("[onclick]")) {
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
        .map(|knowledge_id| {
            let completion = states
                .get(&knowledge_id)
                .copied()
                .unwrap_or(ChapterCompletion::Unknown);
            ChapterEntry {
                knowledge_id,
                completion,
            }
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
        has_class(item, "icon_yiwanc") || item.select(&selector(".icon_yiwanc")).next().is_some();
    let mut unfinished = false;
    for points in item.select(&selector("span.catalog_points_yi")) {
        if super::collapse(text(points)) == "0" {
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

fn to_old_knowledge_ids(fragment: &str) -> Vec<String> {
    let mut ids = Vec::new();
    push_to_old_ids(fragment, &mut ids);
    ids
}

fn push_to_old_ids(fragment: &str, out: &mut Vec<String>) {
    for call in fragment.split("toOld('").skip(1) {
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

/// 页面正文明确声明课程暂无章节。只认显式文案，不凭 `div.chapter`、`input#courseId`
/// 等外壳元素降级：真实非空章节页同样带这些外壳，缺章节行时仍须由调用方 fail-closed。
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
