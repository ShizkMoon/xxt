//! 作答页（`mooc-ans/work/dowork`）解析。作业、章节测验、实验提交页共用这一个 parser。
//!
//! 选项有三套 DOM：`div.answerBg`（当前作答页）、`ul.mark_letter > li`（老页与组合题
//! 子题）、`div.answer`（组合题子题）。三套都输出同一个形状：`key` 是提交值
//! （`span.num_option` / `span.num_option_dx` 的 `data`），`label` 是页面显示的字母，
//! 两者可以不同。
//!
//! 题干与选项里的图片、音频、附件换成 `[asset:aN]`，出处进 `DoworkPage::assets`；
//! 填空位置写成 `【n】`；块级标签的换行保留（段落之间 `\n\n`，`<br>` 是 `\n`）。
//! 调用方拿到的正文是纯文本，不必回读 HTML。

use std::collections::HashMap;

use scraper::{ElementRef, Html};

use serde::Serialize;

use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{
    kind_name, AssetRef, AssetRole, AssetSource, Attachment, OptionItem, Question, Response,
};
use crate::proto::parse::dowork::{
    blank_controls, has_nested_child_block, is_composite_answer_type, BlankControls,
};
use crate::proto::parse::{
    clean_stem, collapse, first_text, number_after, parse_html, selector, split_option_letter, text,
};

/// 结构化题目解析失败、但整页仍可继续时留下一道 unsupported 占位题。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkippedQuestion {
    pub number: u32,
    pub qid: String,
    pub answer_type: String,
    pub detail: String,
}

/// 作答页解析结果：字段与 `proto::model::DoworkPage` 对齐，并保留跳过题。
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
    let form = doc
        .select(&selector("form#submitForm"))
        .next()
        .ok_or_else(|| {
            ProtoError::drift(
                endpoints::DOWORK.id,
                "页面里没有 submitForm 表单（只读页或已截止）",
            )
        })?;
    let action = form
        .value()
        .attr("action")
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, "submitForm 没有 action"))?;
    let title = first_text(doc.root_element(), "h2.mark_title")
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, "没有 h2.mark_title 标题"))?;

    let answer_types = answer_type_hidden_inputs(&doc);
    let blank_controls = blank_controls(&doc);
    let mut media = Media::default();
    let blocks: Vec<ElementRef<'_>> = doc.select(&selector("div.questionLi")).collect();
    if blocks.is_empty() {
        return Err(ProtoError::drift(
            endpoints::DOWORK.id,
            "没有 div.questionLi 题目块",
        ));
    }
    let mut questions: Vec<Question> = Vec::new();
    let mut skipped: Vec<SkippedQuestion> = Vec::new();
    for (index, node) in blocks.iter().enumerate() {
        let number = index as u32 + 1;
        let mark = media.mark();
        match question(*node, number, &answer_types, &blank_controls, &mut media) {
            Ok(parsed) => questions.push(parsed),
            Err(error) => {
                let qid = node
                    .value()
                    .attr("id")
                    .and_then(|id| id.strip_prefix("question"))
                    .unwrap_or_default()
                    .to_owned();
                if qid.is_empty() {
                    return Err(error);
                }
                // 缺 answertype 隐藏域且无子题结构：拼不出合法对象，整页按 drift 报
                // （architecture.md §11 码 4），与 proto 解析器一致。
                let Ok(answer_type) = answer_type_for(*node, &qid, &answer_types) else {
                    return Err(error);
                };
                // 题干或选项解不出来：这题进 `skipped`，它压进去的媒体位置一起回滚，
                // 否则 `[asset:aN]` 会指着一道不在 questions 里的题。
                media.rollback(mark);
                skipped.push(SkippedQuestion {
                    number,
                    qid,
                    answer_type,
                    detail: drift_detail(&error),
                });
            }
        }
    }

    let (declared_count, full_score) = info_numbers(&doc);
    Ok(DoworkPage {
        title,
        action_url: action.to_owned(),
        declared_count,
        full_score,
        window: answer_window(&doc),
        form_fields: form.select(&selector("input[name]")).count(),
        questions,
        assets: media.assets,
        skipped,
    })
}

/// 单题失败的原因。只有 `ParseDrift` 带 detail；其它类型原样转成字符串，不编原因。
fn drift_detail(error: &ProtoError) -> String {
    match error {
        ProtoError::ParseDrift { detail, .. } => detail.clone(),
        other => other.to_string(),
    }
}

/// 题块归属：媒体要记住自己属于哪道题、哪个子题。
#[derive(Clone, Copy)]
struct Owner<'a> {
    qid: &'a str,
    child_id: Option<&'a str>,
}

/// 媒体在正文里的落点。决定 `role`：题干里的图片与选项里的图片同名不同义。
#[derive(Clone, Copy)]
enum Scope<'a> {
    Stem,
    Option(&'a str),
}

#[derive(Clone, Copy)]
enum AssetKind {
    Image,
    Audio,
    Attachment,
}

/// 整页的占位计数器。`[asset:aN]` 与 `assets[N-1].id` 一一对应。
#[derive(Default)]
struct Media {
    assets: Vec<AssetRef>,
    count: u32,
}

/// `Media` 的检查点：一道题解析失败时回滚到它，已发出的 `[asset:aN]` 随题一起作废。
#[derive(Clone, Copy)]
struct MediaMark {
    assets: usize,
    count: u32,
}

impl Media {
    fn mark(&self) -> MediaMark {
        MediaMark {
            assets: self.assets.len(),
            count: self.count,
        }
    }

    fn rollback(&mut self, mark: MediaMark) {
        self.assets.truncate(mark.assets);
        self.count = mark.count;
    }

    fn push(
        &mut self,
        owner: Owner<'_>,
        scope: Scope<'_>,
        kind: AssetKind,
        source: AssetSource,
        filename: Option<String>,
    ) -> String {
        self.count += 1;
        let id = format!("a{}", self.count);
        let role = match (kind, scope) {
            (AssetKind::Audio, _) => AssetRole::Audio,
            (AssetKind::Attachment, _) => AssetRole::Attachment,
            (AssetKind::Image, Scope::Option(_)) => AssetRole::OptionImage,
            (AssetKind::Image, Scope::Stem) => AssetRole::StemImage,
        };
        let option_key = match scope {
            Scope::Option(key) => Some(key.to_owned()),
            Scope::Stem => None,
        };
        self.assets.push(AssetRef {
            id: id.clone(),
            qid: owner.qid.to_owned(),
            child_id: owner.child_id.map(str::to_owned),
            role,
            option_key,
            source,
            filename,
        });
        format!("[asset:{id}]")
    }
}

fn question(
    node: ElementRef<'_>,
    number: u32,
    answer_types: &HashMap<String, String>,
    controls: &BlankControls,
    media: &mut Media,
) -> Result<Question, ProtoError> {
    let qid = node
        .value()
        .attr("id")
        .and_then(|id| id.strip_prefix("question"))
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, "题目块没有 id=questionNNN"))?
        .to_owned();
    let h3 = node
        .select(&selector("h3.mark_name"))
        .next()
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, format!("题目 {qid} 没有题干")))?;
    // 属性名在 HTML 解析后统一小写，所以查 `typename`。
    let answer_type = answer_type_for(node, &qid, answer_types)?;
    let kind = kind_label(node, &answer_type);
    let composite = is_composite_answer_type(&answer_type);
    let owner = Owner {
        qid: &qid,
        child_id: None,
    };

    // 子题先切出来：它们的题干与选项不属于父题，父题的布局不能再收一遍。
    let child_nodes: Vec<ElementRef<'_>> = if composite {
        node.select(&selector("div.reading_answer, [itemid]"))
            .filter(|child| !inside_child(*child, node))
            .collect()
    } else {
        Vec::new()
    };

    // 选项行先切出来：媒体按文档序编号，编号前要先知道它属于哪个选项。
    let rows = option_rows(node, composite);
    let plan = plan_media(node, &rows, composite, owner, media);

    let (mut stem, stem_blanks) = normalized(h3, &plan, owner, Scope::Stem, media);
    let options: Vec<OptionItem> = rows
        .iter()
        .map(|row| row_option(row, &plan, owner, media))
        .collect();
    // 题干外的媒体（朗读音频、附件入口）没有正文位置，占位接到题干末尾；
    // 编号已经按文档序取过，这里只负责让占位落在正文里。
    let tail = tail_placeholders(&plan, node, Some(h3), &rows);
    if !tail.is_empty() {
        if !stem.is_empty() && !stem.ends_with('\n') {
            stem.push('\n');
        }
        stem.push_str(&tail);
    }
    let stem = clean_stem(&stem);

    let nested_children = composite
        && child_nodes
            .iter()
            .any(|child| has_nested_child_block(*child));
    let mut children = Vec::new();
    for (index, child) in child_nodes.iter().enumerate() {
        children.push(child_question(
            *child,
            index as u32 + 1,
            &qid,
            controls,
            media,
        )?);
    }

    let mut response = Response::from_answer_type(&answer_type);
    let mut malformed = nested_children;
    if matches!(answer_type.as_str(), "2" | "9" | "10") {
        let count = if answer_type == "2" {
            controls.fill_blank_count(&qid, stem_blanks, &stem)
        } else {
            controls.top_level_count(&qid)
        };
        match (count, &mut response) {
            (Some(count), Response::FillBlank { blanks: slots }) => *slots = Some(count),
            _ => malformed = true,
        }
    }
    if malformed {
        response = Response::Unsupported {
            raw_type: answer_type.clone(),
        };
    }
    require_options(&response, &options, &qid)?;

    Ok(Question {
        number,
        qid,
        kind,
        answer_type,
        stem,
        options,
        response,
        children,
        attachment: attachment(node, composite),
    })
}

/// 组合题子题：`itemId` 是它的身份（uuid），`qtype` 是题型码。
fn child_question(
    node: ElementRef<'_>,
    number: u32,
    parent_qid: &str,
    controls: &BlankControls,
    media: &mut Media,
) -> Result<Question, ProtoError> {
    let item_id = node
        .value()
        .attr("itemid")
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| {
            ProtoError::drift(
                endpoints::DOWORK.id,
                format!("组合题 {parent_qid} 的子题没有 itemId"),
            )
        })?
        .to_owned();
    let owner = Owner {
        qid: parent_qid,
        child_id: Some(&item_id),
    };
    let answer_type = node
        .value()
        .attr("qtype")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            ProtoError::drift(
                endpoints::DOWORK.id,
                format!("组合题 {parent_qid} 的子题 {item_id} 没有 qtype"),
            )
        })?
        .to_owned();
    let kind = kind_label(node, &answer_type);

    let title = node.select(&selector("div.reader_answer_tit")).next();
    let rows = option_rows(node, false);
    let plan = plan_media(node, &rows, false, owner, media);
    let (mut stem, blanks) = match title {
        Some(title) => normalized(title, &plan, owner, Scope::Stem, media),
        None => (String::new(), 0),
    };
    let options: Vec<OptionItem> = rows
        .iter()
        .map(|row| row_option(row, &plan, owner, media))
        .collect();
    let tail = tail_placeholders(&plan, node, title, &rows);
    if !tail.is_empty() {
        if !stem.is_empty() && !stem.ends_with('\n') {
            stem.push('\n');
        }
        stem.push_str(&tail);
    }
    let stem = clean_stem(&stem);

    let field_id = node
        .value()
        .attr("data")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(item_id.as_str());
    let mut response = Response::from_answer_type(&answer_type);
    let mut malformed = false;
    if let Response::FillBlank { blanks: slots } = &mut response {
        match controls.composite_fill_count(field_id, blanks, &stem) {
            Some(count) => *slots = Some(count),
            None => malformed = true,
        }
    }
    if malformed {
        response = Response::Unsupported {
            raw_type: answer_type.clone(),
        };
    }
    require_options(&response, &options, &item_id)?;

    // 子题的 children 不展开：页面上没有出现过嵌套组合题，遇到时宁可空数组也不猜。
    // 嵌套由父题解析时的 `has_nested_child_block` 检出并让父题 fail closed。
    Ok(Question {
        number,
        qid: item_id,
        kind,
        answer_type,
        stem,
        options,
        response,
        children: Vec::new(),
        attachment: attachment(node, false),
    })
}

/// `input#answertype{qid}` 的 value，按 qid 建表。页面用隐藏域给题型代码，
/// 比题干里的题型名可靠（题型名有「其它, 30分」这类带分值的变体）。
fn answer_type_hidden_inputs(doc: &Html) -> HashMap<String, String> {
    doc.select(&selector("input[id^=answertype]"))
        .filter_map(|input| {
            let id = input.value().attr("id")?;
            let qid = id.strip_prefix("answertype")?;
            Some((qid.to_owned(), input.value().attr("value")?.to_owned()))
        })
        .collect()
}

/// 隐藏 `answertype{qid}` 的题型码；键存在但值为空（仅空白同）一律走空码，
/// 即使题块带 `div.reading_answer` 子题结构也不推 19；只有键完全缺失且带子题结构
/// 才判为 raw 19；键完全缺失且无子题结构按 drift 失败关闭，不靠题型名猜。
/// 与 `proto::parse::dowork` 同一语义。
fn answer_type_for(
    node: ElementRef<'_>,
    qid: &str,
    answer_types: &HashMap<String, String>,
) -> Result<String, ProtoError> {
    let declared = answer_types
        .get(qid)
        .map(|value| value.trim())
        .filter(|value| !value.is_empty());
    match declared {
        Some(value) => Ok(value.to_owned()),
        None if answer_types.contains_key(qid) => Ok(String::new()),
        None if has_reading_answer_children(node) => Ok("19".to_owned()),
        None => Err(ProtoError::drift(
            endpoints::DOWORK.id,
            format!("题目 {qid} 没有 answertype 隐藏域"),
        )),
    }
}

/// 一行选项：`element` 决定媒体归属，`key`/`label` 是提交值与显示字母，
/// `body` 是正文所在子树（`div.answer_p`，没有就是整行）。
struct OptionRow<'a> {
    element: ElementRef<'a>,
    key: String,
    label: String,
    body: ElementRef<'a>,
    /// `ul.mark_letter > li`：字母在行首文本里，正文要按 `A. ` 切开。
    lettered: bool,
}

/// 选项两套布局。返回行元素：它们既产出选项，也决定「哪些媒体已经被正文收下」。
///
/// 字母节点的类名有两套：单选/判断是 `num_option`，多选是 `num_option_dx`
/// （`biz-dowork.html:1687`），两套都要认。
fn option_rows<'a>(node: ElementRef<'a>, composite: bool) -> Vec<OptionRow<'a>> {
    if let Some(ul) = node
        .select(&selector("ul.mark_letter"))
        .find(|ul| !(composite && inside_child(*ul, node)))
    {
        return ul
            .select(&selector("li"))
            .map(|li| {
                let label = split_option_letter(&text(li))
                    .0
                    .map(|letter| letter.to_string())
                    .unwrap_or_default();
                OptionRow {
                    element: li,
                    key: label.clone(),
                    label,
                    body: li,
                    lettered: true,
                }
            })
            .collect();
    }

    let scoped = |css: &'static str| -> Vec<ElementRef<'a>> {
        node.select(&selector(css))
            .filter(|row| !(composite && inside_child(*row, node)))
            .collect()
    };
    let mut rows = scoped("div.answerBg");
    if rows.is_empty() {
        rows = scoped("div.answer");
    }
    let mut found = Vec::new();
    for row in rows {
        // 只有带字母节点的行才是选项：组合题的容器 div 也叫 answer。
        let Some(span) = letter_span(row) else {
            continue;
        };
        let label = option_letter(&text(span));
        let key = span
            .value()
            .attr("data")
            .map(str::trim)
            .filter(|data| !data.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| label.clone());
        let body = row.select(&selector("div.answer_p")).next().unwrap_or(row);
        found.push(OptionRow {
            element: row,
            key,
            label,
            body,
            lettered: false,
        });
    }
    found
}

fn letter_span(row: ElementRef<'_>) -> Option<ElementRef<'_>> {
    row.select(&selector("span.num_option, span.num_option_dx"))
        .next()
}

/// 一行选项的正文：`span` 里的字母不进正文（`label` 已经单独给了）。
fn row_option(
    row: &OptionRow<'_>,
    plan: &MediaPlan<'_>,
    owner: Owner<'_>,
    media: &mut Media,
) -> OptionItem {
    let (body, _) = normalized(row.body, plan, owner, Scope::Option(&row.key), media);
    let text = if row.lettered {
        split_option_letter(&body).1.to_owned()
    } else {
        body
    };
    OptionItem {
        key: row.key.clone(),
        label: row.label.clone(),
        text,
    }
}

/// `A.` / `A、` / `A` → `A`。判断题这类没有字母的选项留空串。
fn option_letter(raw: &str) -> String {
    raw.trim()
        .trim_end_matches(['.', '、', '．'])
        .trim()
        .to_owned()
}

/// 本题媒体占位表：按文档序编号，正文渲染时按元素取回占位字符串。
///
/// 编号跟页面顺序走，不跟「先题干、再选项、最后尾巴」的渲染顺序走；
/// 这样 `assets[]` 的 `aN` 就是页面里从上往下数的第 N 处媒体。
struct MediaPlan<'a> {
    items: Vec<(ElementRef<'a>, String)>,
}

impl<'a> MediaPlan<'a> {
    fn placeholder(&self, element: ElementRef<'a>) -> Option<&str> {
        self.items
            .iter()
            .find(|(planned, _)| std::ptr::eq(planned.value(), element.value()))
            .map(|(_, placeholder)| placeholder.as_str())
    }
}

fn plan_media<'a>(
    node: ElementRef<'a>,
    rows: &[OptionRow<'a>],
    composite: bool,
    owner: Owner<'_>,
    media: &mut Media,
) -> MediaPlan<'a> {
    let mut items = Vec::new();
    for element in node.descendent_elements() {
        if composite && inside_child(element, node) {
            continue;
        }
        let Some((kind, source, filename)) = media_source(&element) else {
            continue;
        };
        let scope = match rows
            .iter()
            .find(|row| within(element, node, |ancestor| ancestor == row.element))
        {
            Some(row) => Scope::Option(&row.key),
            None => Scope::Stem,
        };
        let placeholder = media.push(owner, scope, kind, source, filename);
        items.push((element, placeholder));
    }
    MediaPlan { items }
}

/// 题干与选项之外的媒体（朗读音频、附件入口）接在题干末尾。
fn tail_placeholders(
    plan: &MediaPlan<'_>,
    node: ElementRef<'_>,
    stem: Option<ElementRef<'_>>,
    rows: &[OptionRow<'_>],
) -> String {
    let mut tail = String::new();
    for (element, placeholder) in &plan.items {
        let in_stem = stem.is_some_and(|stem| within(*element, node, |ancestor| ancestor == stem));
        let in_row = rows
            .iter()
            .any(|row| within(*element, node, |ancestor| ancestor == row.element));
        if in_stem || in_row {
            continue;
        }
        if !tail.is_empty() {
            tail.push('\n');
        }
        tail.push_str(placeholder);
    }
    tail
}

/// 题型名：页面 `typeName` 属性优先，其次题干里的 `span.colorShallow`，
/// 最后从题型码反查。组合题子题只带 `qtype`，没有 `typeName`。
fn kind_label(node: ElementRef<'_>, answer_type: &str) -> String {
    node.value()
        .attr("typename")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            first_text(node, "span.colorShallow")
                .map(|text| text.trim_matches(['(', ')', '（', '）']).trim().to_owned())
                .filter(|text| !text.is_empty())
        })
        .or_else(|| kind_name(answer_type).map(str::to_owned))
        .unwrap_or_default()
}

/// 选择题一个选项都没解析到，说明模板变了。宁可报 drift，也不给调用方
/// 一道 `response=choice` 但 `options=[]` 的题。判断题不依赖页面选项。
fn require_options(
    response: &Response,
    options: &[OptionItem],
    qid: &str,
) -> Result<(), ProtoError> {
    let needs_options = matches!(response, Response::Choice | Response::MultiChoice);
    if needs_options && options.is_empty() {
        return Err(ProtoError::drift(
            endpoints::DOWORK.id,
            format!("题目 {qid} 是选择题型但没有解析到选项"),
        ));
    }
    Ok(())
}

/// 正文缓冲里的块边界。文本节点自带的换行是行内空白（要压成空格），
/// 与块级换行不是一回事；NUL 不会出现在文本里（html5ever 会把它换成 U+FFFD），
/// 所以用它做分隔符，最后再统一换成 `\n`。
const BLOCK_BREAK: char = '\u{0}';

/// 正文规范化（架构 §5.5）：行内空白压成一个空格，块级换行保留，连续空行最多一个。
fn normalize_blocks(raw: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for line in raw.split(BLOCK_BREAK) {
        let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if line.is_empty() {
            if lines.last().is_some_and(|prev| !prev.is_empty()) {
                lines.push(String::new());
            }
            continue;
        }
        lines.push(line);
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

/// 正文规范化：文本节点原样收，块级标签前后补换行（`<br>` 单个换行），
/// `img`/`iframe` 换成 `[asset:aN]`，非隐藏 `input` 换成 `【n】`。
fn normalized<'a>(
    node: ElementRef<'a>,
    plan: &MediaPlan<'a>,
    owner: Owner<'_>,
    scope: Scope<'_>,
    media: &mut Media,
) -> (String, u32) {
    let mut out = String::new();
    let mut blanks = 0;
    walk(node, plan, owner, scope, media, &mut out, &mut blanks);
    (normalize_blocks(&out), blanks)
}

fn walk<'a>(
    node: ElementRef<'a>,
    plan: &MediaPlan<'a>,
    owner: Owner<'_>,
    scope: Scope<'_>,
    media: &mut Media,
    out: &mut String,
    blanks: &mut u32,
) {
    for child in node.children() {
        let Some(element) = ElementRef::wrap(child) else {
            if let Some(text) = child.value().as_text() {
                out.push_str(text);
            }
            continue;
        };
        let name = element.value().name();
        // 字母单独存在：正文里不要它，label 已经单独给了。单选是 `num_option`，
        // 多选是 `num_option_dx`。
        if name == "span"
            && (has_class(&element, "num_option") || has_class(&element, "num_option_dx"))
        {
            continue;
        }
        if name == "input" {
            if element.value().attr("type") == Some("hidden") {
                continue;
            }
            *blanks += 1;
            let slot = *blanks;
            out.push_str(&format!("【{slot}】"));
            continue;
        }
        if let Some((kind, source, filename)) = media_source(&element) {
            let placeholder = plan
                .placeholder(element)
                .map(str::to_owned)
                .unwrap_or_else(|| media.push(owner, scope, kind, source, filename));
            out.push_str(&placeholder);
            continue;
        }
        // `<br>` 是一个换行，块级标签前后各一个换行（段落之间因此是 `\n\n`）。
        if name == "br" {
            out.push(BLOCK_BREAK);
            continue;
        }
        if is_block(name) {
            out.push(BLOCK_BREAK);
            walk(element, plan, owner, scope, media, out, blanks);
            out.push(BLOCK_BREAK);
            continue;
        }
        walk(element, plan, owner, scope, media, out, blanks);
    }
}

/// 元素是不是题目内容媒体：`img`、`iframe.attach-iframe`、`iframe.ans-insertaudio-module`。
/// 文件名取页面写的名字：图片在 `title`/`alt`，iframe 在 `filename`。
fn media_source(element: &ElementRef<'_>) -> Option<(AssetKind, AssetSource, Option<String>)> {
    let attr = element.value();
    match attr.name() {
        "img" => {
            let src = attr.attr("src")?;
            let filename = filename_of(attr.attr("title").or_else(|| attr.attr("alt")));
            Some((AssetKind::Image, source_of(src)?, filename))
        }
        "iframe" => {
            if has_class(element, "attach-iframe") {
                let objectid = attr.attr("objectid").or_else(|| attr.attr("data"))?;
                Some((
                    AssetKind::Attachment,
                    source_of(objectid)?,
                    filename_of(attr.attr("filename")),
                ))
            } else if has_class(element, "ans-insertaudio-module") {
                Some((
                    AssetKind::Audio,
                    source_of(attr.attr("data")?)?,
                    filename_of(attr.attr("filename")),
                ))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn filename_of(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// 属性里的出处：32 位十六进制是对象 id，`http(s)://` 或协议相对地址是直链。
/// 其余（相对路径、`javascript:`）不是题目内容，丢掉。
fn source_of(raw: &str) -> Option<AssetSource> {
    let value = raw.trim();
    if value.len() == 32 && value.chars().all(|c| c.is_ascii_hexdigit()) {
        return Some(AssetSource::ObjectId {
            objectid: value.to_ascii_lowercase(),
        });
    }
    if value.starts_with("http://") || value.starts_with("https://") || value.starts_with("//") {
        return Some(AssetSource::DirectUrl {
            url: value.to_owned(),
        });
    }
    None
}

fn has_class(element: &ElementRef<'_>, class: &str) -> bool {
    element
        .value()
        .attr("class")
        .is_some_and(|value| value.split_whitespace().any(|token| token == class))
}

/// `element` 的某个祖先（一直走到 `boundary`，不含它自己）满足 `pred`。
fn within(
    element: ElementRef<'_>,
    boundary: ElementRef<'_>,
    pred: impl Fn(ElementRef<'_>) -> bool,
) -> bool {
    element
        .ancestors()
        .filter_map(ElementRef::wrap)
        .take_while(|ancestor| *ancestor != boundary)
        .any(pred)
}

/// 元素落在组合题子题块里（祖先带 `itemId` 或 `reading_answer` 类）。
/// 子题块自身的容器不算「在里面」；缺 `itemId` 的 `div.reading_answer` 也不往父题泄漏。
fn inside_child(element: ElementRef<'_>, question: ElementRef<'_>) -> bool {
    within(element, question, is_child_block)
}

fn is_child_block(element: ElementRef<'_>) -> bool {
    has_class(&element, "reading_answer") || element.value().attr("itemid").is_some()
}

/// 题块里是否存在 `div.reading_answer` 子题容器；用于缺隐藏 answertype 时判定 raw 19。
fn has_reading_answer_children(node: ElementRef<'_>) -> bool {
    node.select(&selector("div.reading_answer"))
        .any(|child| !inside_child(child, node))
}

fn is_block(name: &str) -> bool {
    matches!(
        name,
        "p" | "div"
            | "li"
            | "ul"
            | "ol"
            | "table"
            | "tr"
            | "td"
            | "th"
            | "section"
            | "h1"
            | "h2"
            | "h3"
            | "h4"
            | "h5"
            | "h6"
    )
}

fn attachment(node: ElementRef<'_>, composite: bool) -> Option<Attachment> {
    node.select(&selector("iframe.attach-iframe"))
        .filter(|iframe| !(composite && inside_child(*iframe, node)))
        .find_map(|iframe| {
            let attr = iframe.value();
            let objectid = attr.attr("objectid").or_else(|| attr.attr("data"))?.trim();
            if objectid.is_empty() {
                return None;
            }
            Some(Attachment {
                objectid: objectid.to_owned(),
                filename: attr.attr("filename").unwrap_or_default().trim().to_owned(),
            })
        })
}

fn info_numbers(doc: &Html) -> (Option<u32>, Option<u32>) {
    let mut count = None;
    let mut score = None;
    for span in doc.select(&selector("div.infoHead span")) {
        let t = text(span);
        count = count.or_else(|| number_after(&t, "题量"));
        score = score.or_else(|| number_after(&t, "满分"));
    }
    (count, score)
}

/// 作答时间窗。页面有两种写法：`作答时间: … 至 …`（限时作业）与
/// `作答开始时间: …`（不限时）。
fn answer_window(doc: &Html) -> Option<String> {
    doc.select(&selector("div.infoHead p"))
        .map(|p| collapse(text(p)))
        .find(|t| t.contains("作答"))
}
