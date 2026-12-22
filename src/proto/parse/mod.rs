//! HTML 解析：一页一个 parser，全部走 scraper；字段缺失抛 `ParseDrift`。

pub mod cards;
pub mod chapters;
pub mod checkin;
pub mod course_page;
pub mod courses;
pub mod dowork;
pub mod exam;
pub mod exam_list;
pub mod homework_list;
pub mod hw_meta;
pub mod hw_result;
mod json;
pub mod materials;
pub mod notice;
pub mod pan;
pub mod profile;
pub mod schedule;
pub mod work_form;

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use scraper::selectable::Selectable;
use scraper::{ElementRef, Html, Selector};

use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::model::OptionItem;

pub(crate) fn selector(css: &'static str) -> &'static Selector {
    static CACHE: OnceLock<Mutex<HashMap<&'static str, &'static Selector>>> = OnceLock::new();
    let mut cache = CACHE
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(&selector) = cache.get(css) {
        return selector;
    }
    let selector: &'static Selector = Box::leak(Box::new(
        Selector::parse(css).expect("内置选择器必须是合法 CSS"),
    ));
    cache.insert(css, selector);
    selector
}

pub(crate) fn find<'a, S: Selectable<'a>>(root: S, css: &'static str) -> Option<ElementRef<'a>> {
    root.select(selector(css)).next()
}

pub(crate) fn text(node: ElementRef<'_>) -> String {
    collapse(node.text().collect::<Vec<_>>().join(" "))
}

pub(crate) fn inline_text(node: ElementRef<'_>) -> String {
    let mut raw = String::new();
    for descendant in node.descendants() {
        match descendant.value() {
            scraper::node::Node::Text(text) => raw.push_str(text),
            scraper::node::Node::Element(element) if is_block_element(element.name()) => {
                raw.push(' ');
            }
            _ => {}
        }
    }
    collapse(raw)
}

fn is_block_element(tag: &str) -> bool {
    matches!(
        tag,
        "address"
            | "article"
            | "aside"
            | "blockquote"
            | "br"
            | "dd"
            | "details"
            | "dialog"
            | "div"
            | "dl"
    ) || matches!(
        tag,
        "dt" | "fieldset" | "figcaption" | "figure" | "footer" | "form" | "h1" | "h2" | "h3" | "h4"
    ) || matches!(
        tag,
        "h5" | "h6" | "header" | "hgroup" | "hr" | "li" | "main" | "nav" | "ol" | "p"
    ) || matches!(
        tag,
        "pre" | "section" | "table" | "tbody" | "td" | "tfoot" | "th" | "thead" | "tr" | "ul"
    )
}

pub(crate) fn attr<'a>(node: ElementRef<'a>, name: &str) -> Option<&'a str> {
    let value = node.value().attr(name)?.trim();
    (!value.is_empty()).then_some(value)
}

pub(crate) fn attr_owned(node: ElementRef<'_>, name: &str) -> Option<String> {
    attr(node, name).map(str::to_owned)
}

pub(crate) fn attr_or_text(node: ElementRef<'_>, name: &str) -> String {
    attr_owned(node, name).unwrap_or_else(|| text(node))
}

pub(crate) fn has_class(node: ElementRef<'_>, class: &str) -> bool {
    let Some(classes) = node.value().attr("class") else {
        return false;
    };
    classes.split_whitespace().any(|token| token == class)
}

pub(crate) fn first_text(root: ElementRef<'_>, css: &'static str) -> Option<String> {
    find(root, css).map(text)
}

pub(crate) fn collapse(raw: String) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(crate) fn clean_stem(raw: &str) -> String {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix(|c: char| c.is_ascii_digit()) {
        let rest = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        if let Some(rest) = rest.strip_prefix('.') {
            s = rest.trim_start();
        }
    }
    if s.starts_with('(') {
        if let Some(end) = s.find(')') {
            s = s[end + 1..].trim_start();
        }
    }
    s.trim().to_owned()
}

pub(crate) fn split_option_letter(raw: &str) -> (Option<char>, &str) {
    let trimmed = raw.trim_start();
    let Some(first) = trimmed.chars().next() else {
        return (None, "");
    };
    if !first.is_ascii_uppercase() {
        return (None, trimmed);
    }
    let rest = &trimmed[first.len_utf8()..];
    if let Some(rest) = rest.strip_prefix(&['.', '、', '．'][..]) {
        return (Some(first), rest.trim_start());
    }
    (None, trimmed)
}

pub(crate) fn lettered_option(raw: &str) -> OptionItem {
    let (letter, text) = split_option_letter(raw);
    let label = letter.map(|letter| letter.to_string()).unwrap_or_default();
    OptionItem {
        key: label.clone(),
        label,
        text: text.trim().to_owned(),
    }
}

pub(crate) fn leading_digits(raw: &str) -> &str {
    let end = raw
        .bytes()
        .position(|byte| !byte.is_ascii_digit())
        .unwrap_or(raw.len());
    &raw[..end]
}

pub(crate) fn leading_u32(raw: &str) -> Option<u32> {
    leading_digits(raw.trim_start()).parse().ok()
}

fn take_numeric(text: &str, allow_dot: bool) -> &str {
    let end = text
        .bytes()
        .position(|byte| !byte.is_ascii_digit() && !(allow_dot && byte == b'.'))
        .unwrap_or(text.len());
    &text[..end]
}

pub(crate) fn number_after(text: &str, label: &str) -> Option<u32> {
    let rest = text.split_once(label)?.1;
    let rest = rest.trim_start_matches(|c: char| c == ':' || c == '：' || c.is_whitespace());
    take_numeric(rest, false).parse().ok()
}

pub(crate) fn section_numbers(title: &str) -> (Option<u32>, Option<String>) {
    let count = title
        .split_once('共')
        .and_then(|(_, rest)| leading_digits(rest).parse().ok());
    let score = title
        .rsplit_once('，')
        .or_else(|| title.rsplit_once(','))
        .and_then(|(_, rest)| normalize_decimal(take_numeric(rest.trim_start(), true)));
    (count, score)
}

pub(crate) fn decimal_after(text: &str, label: &str) -> Option<String> {
    let rest = text.split_once(label)?.1;
    let rest = rest.trim_start_matches(|c: char| c == ':' || c == '：' || c.is_whitespace());
    normalize_decimal(take_numeric(rest, true))
}

fn normalize_decimal(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty()
        || !raw.bytes().any(|b| b.is_ascii_digit())
        || !raw.bytes().all(|b| b.is_ascii_digit() || b == b'.')
    {
        return None;
    }
    let mut parts = raw.split('.');
    let int = parts.next().unwrap_or_default().trim_start_matches('0');
    let int = if int.is_empty() { "0" } else { int };
    let frac = parts.next();
    if parts.next().is_some() {
        return None;
    }
    let frac = frac
        .map(|f| f.trim_end_matches('0'))
        .filter(|f| !f.is_empty());
    Some(match frac {
        Some(frac) => format!("{int}.{frac}"),
        None => int.to_owned(),
    })
}

pub(crate) fn strip_score_suffix(raw: String) -> String {
    let raw = raw.trim();
    raw.strip_suffix('分').unwrap_or(raw).trim().to_owned()
}

pub(crate) fn body_text(doc: &Html) -> String {
    collapse(doc.root_element().text().collect::<Vec<_>>().join(" "))
}

pub(crate) fn parse_html(html: &str, endpoint: &'static str) -> Result<Html, ProtoError> {
    if html.trim().is_empty() {
        return Err(ProtoError::drift(endpoint, "空响应体"));
    }
    Ok(Html::parse_document(html))
}

pub(crate) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Some(byte) = std::str::from_utf8(&bytes[i + 1..i + 3])
                .ok()
                .and_then(|hex| u8::from_str_radix(hex, 16).ok())
            {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(crate) fn question_qid(node: ElementRef<'_>) -> Option<&str> {
    node.value().attr("id")?.strip_prefix("question")
}

pub(crate) fn longest_qid_prefix<'a>(rest: &'a str, qids: &[String]) -> Option<(usize, &'a str)> {
    qids.iter()
        .enumerate()
        .filter_map(|(index, qid)| {
            let tail = rest.strip_prefix(qid.as_str())?;
            (!tail.is_empty() && tail.bytes().all(|byte| byte.is_ascii_digit()))
                .then_some((index, tail))
        })
        .max_by_key(|(index, _)| qids[*index].len())
}

pub(crate) fn submit_form(doc: &Html) -> Result<ElementRef<'_>, ProtoError> {
    find(doc, "form#submitForm").ok_or_else(|| {
        ProtoError::drift(
            endpoints::DOWORK.id,
            "页面里没有 submitForm 表单（只读页或已截止）",
        )
    })
}

pub(crate) fn info_fields<T>(
    doc: &Html,
    parse_score: impl Fn(&str) -> Option<T>,
) -> (Option<u32>, Option<T>) {
    let mut count = None;
    let mut score = None;
    for span in doc.select(selector("div.infoHead span")) {
        let raw = text(span);
        count = count.or_else(|| number_after(&raw, "题量"));
        score = score.or_else(|| parse_score(&raw));
    }
    (count, score)
}

pub(crate) fn answer_window(doc: &Html) -> Option<String> {
    doc.select(selector("div.infoHead p"))
        .map(text)
        .find(|raw| raw.contains("作答"))
}
