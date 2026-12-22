//! 作答页（`mooc-ans/work/dowork`）解析：作业、章节测验、实验提交页共用。

use std::collections::{BTreeSet, HashMap};

use scraper::{ElementRef, Html};
use serde::Serialize;

use super::{
    attr, attr_owned, clean_stem, collapse, find, first_text, has_class, info_fields, number_after,
    parse_html, question_qid, selector, submit_form, text,
};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::{
    kind_name, AssetRef, AssetRole, AssetSource, Attachment, DoworkPage, OptionItem, Question,
    Response,
};
use xxt_core::contract::v2::{max_blank_marker, MAX_BLANK_SLOTS};

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkippedQuestion {
    pub number: u32,
    pub qid: String,
    pub answer_type: String,
    pub detail: String,
}

pub(crate) struct ParsedDowork {
    pub(crate) page: DoworkPage,
    pub(crate) skipped: Vec<SkippedQuestion>,
}

pub fn parse_dowork(html: &str) -> Result<DoworkPage, ProtoError> {
    let doc = parse_html(html, endpoints::DOWORK.id)?;
    parse_dowork_document(&doc, false).map(|parsed| parsed.page)
}

pub(crate) fn parse_dowork_document(
    doc: &Html,
    skip_invalid: bool,
) -> Result<ParsedDowork, ProtoError> {
    let form = submit_form(doc)?;
    let action = form
        .value()
        .attr("action")
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, "submitForm 没有 action"))?;
    let title = first_text(doc.root_element(), "h2.mark_title")
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, "没有 h2.mark_title 标题"))?;

    let answer_types = answer_type_hidden_inputs(doc);
    let controls = blank_controls(doc);
    let mut media = Media::default();
    let blocks: Vec<ElementRef<'_>> = doc.select(selector("div.questionLi")).collect();
    if blocks.is_empty() {
        return Err(ProtoError::drift(
            endpoints::DOWORK.id,
            "没有 div.questionLi 题目块",
        ));
    }
    let mut questions = Vec::new();
    let mut skipped = Vec::new();
    for (index, node) in blocks.iter().enumerate() {
        let number = index as u32 + 1;
        let mark = media.mark();
        match question(*node, number, &answer_types, &controls, &mut media) {
            Ok(parsed) => questions.push(parsed),
            Err(error) if skip_invalid => {
                let qid = question_qid(*node).unwrap_or_default().to_owned();
                if qid.is_empty() {
                    return Err(error);
                }
                let Ok(answer_type) = answer_type_for(*node, &qid, &answer_types) else {
                    return Err(error);
                };
                media.rollback(mark);
                skipped.push(SkippedQuestion {
                    number,
                    qid,
                    answer_type,
                    detail: drift_detail(&error),
                });
            }
            Err(error) => return Err(error),
        }
    }

    let (declared_count, full_score) = info_fields(doc, |raw| number_after(raw, "满分"));
    Ok(ParsedDowork {
        page: DoworkPage {
            title,
            action_url: action.to_owned(),
            declared_count,
            full_score,
            window: super::answer_window(doc),
            form_fields: form.select(selector("input[name]")).count(),
            questions,
            assets: media.assets,
        },
        skipped,
    })
}

fn drift_detail(error: &ProtoError) -> String {
    if let ProtoError::ParseDrift { detail, .. } = error {
        return detail.clone();
    }
    error.to_string()
}

#[derive(Clone, Copy)]
struct Owner<'a> {
    qid: &'a str,
    child_id: Option<&'a str>,
}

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

#[derive(Default)]
struct Media {
    assets: Vec<AssetRef>,
    count: u32,
}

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

fn question_content<'a>(
    node: ElementRef<'a>,
    title: Option<ElementRef<'a>>,
    composite: bool,
    owner: Owner<'_>,
    media: &mut Media,
) -> (String, u32, Vec<OptionItem>) {
    let rows = option_rows(node, composite);
    let plan = plan_media(node, &rows, composite, owner, media);
    let (mut stem, blanks) = match title {
        Some(title) => normalized(title, &plan, owner, Scope::Stem, media),
        None => (String::new(), 0),
    };
    let options = rows
        .iter()
        .map(|row| row_option(row, &plan, owner, media))
        .collect();
    let tail = tail_placeholders(&plan, node, title, &rows);
    append_tail(&mut stem, &tail);
    (clean_stem(&stem), blanks, options)
}

fn append_tail(stem: &mut String, tail: &str) {
    if tail.is_empty() {
        return;
    }
    if !stem.is_empty() && !stem.ends_with('\n') {
        stem.push('\n');
    }
    stem.push_str(tail);
}

fn question(
    node: ElementRef<'_>,
    number: u32,
    answer_types: &HashMap<String, String>,
    controls: &BlankControls,
    media: &mut Media,
) -> Result<Question, ProtoError> {
    let qid = question_qid(node)
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, "题目块没有 id=questionNNN"))?
        .to_owned();
    let h3 = find(node, "h3.mark_name")
        .ok_or_else(|| ProtoError::drift(endpoints::DOWORK.id, format!("题目 {qid} 没有题干")))?;
    let answer_type = answer_type_for(node, &qid, answer_types)?;
    let kind = kind_label(node, &answer_type);
    let composite = is_composite_answer_type(&answer_type);
    let owner = Owner {
        qid: &qid,
        child_id: None,
    };

    let child_nodes: Vec<ElementRef<'_>> = if composite {
        node.select(selector("div.reading_answer, [itemid]"))
            .filter(|child| !inside_child(*child, node))
            .collect()
    } else {
        Vec::new()
    };
    let (stem, stem_blanks, options) = question_content(node, Some(h3), composite, owner, media);

    let nested_children = composite
        && child_nodes
            .iter()
            .any(|child| has_nested_child_block(*child));
    let children = child_nodes
        .iter()
        .enumerate()
        .map(|(index, child)| child_question(*child, index as u32 + 1, &qid, controls, media))
        .collect::<Result<Vec<_>, _>>()?;

    let response = response_for(
        &answer_type,
        || {
            if answer_type == "2" {
                controls.fill_blank_count(&qid, stem_blanks, &stem)
            } else {
                controls.top_level_count(&qid)
            }
        },
        nested_children,
        &qid,
        &options,
    )?;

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

fn response_for(
    answer_type: &str,
    fill: impl FnOnce() -> Option<u32>,
    mut malformed: bool,
    qid: &str,
    options: &[OptionItem],
) -> Result<Response, ProtoError> {
    let mut response = Response::from_answer_type(answer_type);
    if let Some(count) = matches!(answer_type, "2" | "9" | "10").then(fill) {
        match (count, &mut response) {
            (Some(count), Response::FillBlank { blanks }) => *blanks = Some(count),
            _ => malformed = true,
        }
    }
    if malformed {
        response = Response::Unsupported {
            raw_type: answer_type.to_owned(),
        };
    }
    require_options(&response, options, qid)?;
    Ok(response)
}

fn child_question(
    node: ElementRef<'_>,
    number: u32,
    parent_qid: &str,
    controls: &BlankControls,
    media: &mut Media,
) -> Result<Question, ProtoError> {
    let item_id = attr_owned(node, "itemid").ok_or_else(|| {
        ProtoError::drift(
            endpoints::DOWORK.id,
            format!("组合题 {parent_qid} 的子题没有 itemId"),
        )
    })?;
    let owner = Owner {
        qid: parent_qid,
        child_id: Some(&item_id),
    };
    let answer_type = attr_owned(node, "qtype").ok_or_else(|| {
        ProtoError::drift(
            endpoints::DOWORK.id,
            format!("组合题 {parent_qid} 的子题 {item_id} 没有 qtype"),
        )
    })?;
    let kind = kind_label(node, &answer_type);
    let title = find(node, "div.reader_answer_tit");
    let (stem, blanks, options) = question_content(node, title, false, owner, media);

    let field_id = attr(node, "data").unwrap_or(item_id.as_str());
    let response = response_for(
        &answer_type,
        || controls.composite_fill_count(field_id, blanks, &stem),
        false,
        &item_id,
        &options,
    )?;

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

fn answer_type_hidden_inputs(doc: &Html) -> HashMap<String, String> {
    doc.select(selector("input[id^=answertype]"))
        .filter_map(|input| {
            let element = input.value();
            let qid = element.attr("id")?.strip_prefix("answertype")?;
            Some((qid.to_owned(), element.attr("value")?.to_owned()))
        })
        .collect()
}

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

fn is_composite_answer_type(answer_type: &str) -> bool {
    matches!(answer_type, "14" | "15" | "16" | "19")
}

#[derive(Default)]
pub(crate) struct BlankControls {
    tiankong_sizes: HashMap<String, String>,
    blank_nums: HashMap<String, String>,
    editor_indices: HashMap<String, BTreeSet<u32>>,
}

fn fits(count: u32, stem_blanks: u32, marker: u32) -> Option<u32> {
    (stem_blanks <= count && marker <= count).then_some(count)
}

fn fallback_count(stem_blanks: u32, marker: u32) -> Option<u32> {
    let count = stem_blanks.max(marker);
    (count > 0 && count <= MAX_BLANK_SLOTS).then_some(count)
}

impl BlankControls {
    pub(crate) fn top_level_count(&self, qid: &str) -> Option<u32> {
        let declared = parse_positive_count(self.tiankong_sizes.get(qid)?)?;
        let count = exact_editor_count(self.editor_indices.get(qid)?)?;
        (count == declared).then_some(declared)
    }

    pub(crate) fn fill_blank_count(&self, qid: &str, stem_blanks: u32, stem: &str) -> Option<u32> {
        let marker = max_blank_marker(stem)?;
        if let Some(raw) = self.tiankong_sizes.get(qid) {
            let declared = parse_positive_count(raw)?;
            let count = exact_editor_count(self.editor_indices.get(qid)?)?;
            return (count == declared).then(|| fits(declared, stem_blanks, marker))?;
        }
        if let Some(indices) = self.editor_indices.get(qid) {
            return fits(exact_editor_count(indices)?, stem_blanks, marker);
        }
        fallback_count(stem_blanks, marker)
    }

    pub(crate) fn composite_fill_count(
        &self,
        field_id: &str,
        stem_blanks: u32,
        stem: &str,
    ) -> Option<u32> {
        let marker = max_blank_marker(stem)?;
        let declared = match self.blank_nums.get(field_id) {
            Some(raw) => Some(parse_positive_count(raw)?),
            None => None,
        };
        match (declared, self.editor_indices.get(field_id)) {
            (Some(declared), Some(indices)) => {
                if exact_editor_count(indices) != Some(declared) {
                    return None;
                }
                fits(declared, stem_blanks, marker)
            }
            (Some(declared), None) => fits(declared, stem_blanks, marker),
            (None, Some(indices)) => fits(exact_editor_count(indices)?, stem_blanks, marker),
            (None, None) => fallback_count(stem_blanks, marker),
        }
    }
}

pub(crate) fn blank_controls(doc: &Html) -> BlankControls {
    let qids = known_qids(doc);
    let mut controls = BlankControls::default();
    for control in doc.select(selector(
        "input[name], textarea[name], input[id], textarea[id]",
    )) {
        let element = control.value();
        let is_input = element.name() == "input";
        let is_hidden = element
            .attr("type")
            .is_some_and(|kind| kind.eq_ignore_ascii_case("hidden"));
        let value = element.attr("value").unwrap_or_default();
        for attr in ["name", "id"] {
            let Some(raw) = element.attr(attr) else {
                continue;
            };
            for (prefix, map, input_only) in [
                ("tiankongsize", &mut controls.tiankong_sizes, true),
                ("blankNum", &mut controls.blank_nums, false),
            ] {
                if input_only && !is_input {
                    continue;
                }
                if let Some(qid) = raw.strip_prefix(prefix).filter(|qid| !qid.is_empty()) {
                    map.entry(qid.to_owned())
                        .or_insert_with(|| value.to_owned());
                }
            }
            if is_input && is_hidden {
                continue;
            }
            let Some(rest) = raw.strip_prefix("answerEditor") else {
                continue;
            };
            let Some((qid, index)) = editor_owner(rest, &qids) else {
                continue;
            };
            controls
                .editor_indices
                .entry(qid.to_owned())
                .or_default()
                .insert(index);
        }
    }
    controls
}

fn insert_qid(qids: &mut BTreeSet<String>, raw: Option<&str>) {
    if let Some(qid) = raw.map(str::trim).filter(|qid| !qid.is_empty()) {
        qids.insert(qid.to_owned());
    }
}

fn known_qids(doc: &Html) -> Vec<String> {
    let mut qids = BTreeSet::new();
    for node in doc.select(selector("div.questionLi")) {
        if let Some(qid) = question_qid(node).filter(|qid| !qid.is_empty()) {
            qids.insert(qid.to_owned());
        }
    }
    for node in doc.select(selector("[itemid], div.reading_answer[data]")) {
        let attr = node.value();
        insert_qid(&mut qids, attr.attr("itemid"));
        insert_qid(&mut qids, attr.attr("data"));
    }
    qids.into_iter().collect()
}

fn editor_owner<'a>(rest: &str, qids: &'a [String]) -> Option<(&'a str, u32)> {
    qids.iter()
        .filter_map(|qid| {
            let tail = rest.strip_prefix(qid.as_str())?;
            if tail.is_empty() || !tail.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let index = tail.parse::<u32>().ok()?;
            (index > 0).then_some((qid.as_str(), index))
        })
        .max_by_key(|(qid, _)| qid.len())
}

fn exact_editor_count(indices: &BTreeSet<u32>) -> Option<u32> {
    let count = *indices.last()?;
    if count == 0 || count > MAX_BLANK_SLOTS {
        return None;
    }
    (indices.len() == count as usize && indices.iter().copied().eq(1..=count)).then_some(count)
}

fn parse_positive_count(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let count = trimmed.parse::<u32>().ok()?;
    (count > 0 && count <= MAX_BLANK_SLOTS).then_some(count)
}

pub(crate) fn has_nested_child_block(node: ElementRef<'_>) -> bool {
    node.descendants()
        .filter_map(ElementRef::wrap)
        .any(|element| element != node && is_child_block(element))
}

struct OptionRow<'a> {
    element: ElementRef<'a>,
    key: String,
    label: String,
    body: ElementRef<'a>,
    lettered: bool,
}

fn option_rows<'a>(node: ElementRef<'a>, composite: bool) -> Vec<OptionRow<'a>> {
    if let Some(ul) = node
        .select(selector("ul.mark_letter"))
        .find(|ul| !(composite && inside_child(*ul, node)))
    {
        return ul
            .select(selector("li"))
            .map(|li| {
                let label = super::split_option_letter(&text(li))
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
        node.select(selector(css))
            .filter(|row| !(composite && inside_child(*row, node)))
            .collect()
    };
    let mut rows = scoped("div.answerBg");
    if rows.is_empty() {
        rows = scoped("div.answer");
    }
    let mut found = Vec::new();
    for row in rows {
        let Some(span) = letter_span(row) else {
            continue;
        };
        let label = option_letter(&text(span));
        let key = attr_owned(span, "data").unwrap_or_else(|| label.clone());
        let body = find(row, "div.answer_p").unwrap_or(row);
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
    find(row, "span.num_option, span.num_option_dx")
}

fn row_option(
    row: &OptionRow<'_>,
    plan: &MediaPlan<'_>,
    owner: Owner<'_>,
    media: &mut Media,
) -> OptionItem {
    let (body, _) = normalized(row.body, plan, owner, Scope::Option(&row.key), media);
    let text = if row.lettered {
        super::split_option_letter(&body).1.to_owned()
    } else {
        body
    };
    OptionItem {
        key: row.key.clone(),
        label: row.label.clone(),
        text,
    }
}

fn option_letter(raw: &str) -> String {
    raw.trim()
        .trim_end_matches(['.', '、', '．'])
        .trim()
        .to_owned()
}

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
        let Some((kind, source, filename)) = media_source(element) else {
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

fn kind_label(node: ElementRef<'_>, answer_type: &str) -> String {
    attr_owned(node, "typename")
        .or_else(|| {
            first_text(node, "span.colorShallow")
                .map(|raw| raw.trim_matches(['(', ')', '（', '）']).trim().to_owned())
                .filter(|raw| !raw.is_empty())
        })
        .or_else(|| kind_name(answer_type).map(str::to_owned))
        .unwrap_or_default()
}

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

const BLOCK_BREAK: char = '\u{0}';

fn normalize_blocks(raw: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for part in raw.split(BLOCK_BREAK) {
        let line = collapse(part.to_owned());
        if !line.is_empty() || lines.last().is_some_and(|prev| !prev.is_empty()) {
            lines.push(line);
        }
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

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
        if name == "span"
            && (has_class(element, "num_option") || has_class(element, "num_option_dx"))
        {
            continue;
        }
        if name == "input" {
            if element.value().attr("type") == Some("hidden") {
                continue;
            }
            *blanks += 1;
            out.push_str(&format!("【{}】", *blanks));
            continue;
        }
        if let Some((kind, source, filename)) = media_source(element) {
            let placeholder = plan
                .placeholder(element)
                .map(str::to_owned)
                .unwrap_or_else(|| media.push(owner, scope, kind, source, filename));
            out.push_str(&placeholder);
            continue;
        }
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

fn media_source(element: ElementRef<'_>) -> Option<(AssetKind, AssetSource, Option<String>)> {
    let attr = element.value();
    match attr.name() {
        "img" => {
            let src = attr.attr("src")?;
            let filename = filename_of(attr.attr("title").or_else(|| attr.attr("alt")));
            Some((AssetKind::Image, source_of(src)?, filename))
        }
        "iframe" => {
            let (kind, raw) = if has_class(element, "attach-iframe") {
                let raw = attr.attr("objectid").or_else(|| attr.attr("data"))?;
                (AssetKind::Attachment, raw)
            } else if has_class(element, "ans-insertaudio-module") {
                (AssetKind::Audio, attr.attr("data")?)
            } else {
                return None;
            };
            Some((kind, source_of(raw)?, filename_of(attr.attr("filename"))))
        }
        _ => None,
    }
}

fn filename_of(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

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

fn inside_child(element: ElementRef<'_>, question: ElementRef<'_>) -> bool {
    within(element, question, is_child_block)
}

fn is_child_block(element: ElementRef<'_>) -> bool {
    has_class(element, "reading_answer") || element.value().attr("itemid").is_some()
}

fn has_reading_answer_children(node: ElementRef<'_>) -> bool {
    node.select(selector("div.reading_answer"))
        .any(|child| !inside_child(child, node))
}

const BLOCK_TAGS: &[&str] = &[
    "div", "h1", "h2", "h3", "h4", "h5", "h6", "li", "ol", "p", "section", "table", "td", "th",
    "tr", "ul",
];

fn is_block(name: &str) -> bool {
    BLOCK_TAGS.binary_search(&name).is_ok()
}

fn attachment(node: ElementRef<'_>, composite: bool) -> Option<Attachment> {
    node.select(selector("iframe.attach-iframe"))
        .filter(|iframe| !(composite && inside_child(*iframe, node)))
        .find_map(|iframe| {
            let objectid = attr(iframe, "objectid").or_else(|| attr(iframe, "data"))?;
            Some(Attachment {
                objectid: objectid.to_owned(),
                filename: attr(iframe, "filename").unwrap_or_default().to_owned(),
            })
        })
}
