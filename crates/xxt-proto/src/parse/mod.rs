//! HTML 解析：一页一个 parser，全部走 scraper（不切正则）。
//!
//! 字段缺失抛 `ParseDrift`，不再像旧实现 `models.py:125-129` 那样静默成空串——
//! 空串和「页面改版」在调用方看起来一样，是最贵的错误。

pub mod courses;
pub mod dowork;
pub mod exam;
pub mod hw_result;
pub mod profile;

use scraper::{ElementRef, Html, Selector};

use crate::error::ProtoError;

/// 选择器每次现解析。短选择器的解析是微秒级，比起用可变容器做缓存，直接解析
/// 少了锁、少了 key 字符串，也少了「缓存的 Selector 和传入 css 不同步」这种失败模式。
pub(crate) fn selector(css: &'static str) -> Selector {
    Selector::parse(css).expect("内置选择器必须是合法 CSS")
}

/// 元素的可见文本，空白折叠成单空格。
pub(crate) fn text(node: ElementRef<'_>) -> String {
    collapse(node.text().collect::<Vec<_>>().join(" "))
}

/// 首个命中元素的文本。
pub(crate) fn first_text(root: ElementRef<'_>, css: &'static str) -> Option<String> {
    root.select(&selector(css)).next().map(text)
}

pub(crate) fn collapse(raw: String) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 去掉题干开头的序号与题型括注：`1. (单选题) The internal …` → `The internal …`。
pub(crate) fn clean_stem(raw: &str) -> String {
    let mut s = raw.trim();
    // 序号：阿拉伯数字加点，或「一、」这类中文序号。
    if let Some(rest) = s.strip_prefix(|c: char| c.is_ascii_digit()) {
        let rest = rest.trim_start_matches(|c: char| c.is_ascii_digit());
        if let Some(rest) = rest.strip_prefix('.') {
            s = rest.trim_start();
        }
    }
    // 题型括注可能带分值：`(其它, 30分)`，按右括号切。
    if s.starts_with('(') {
        if let Some(end) = s.find(')') {
            s = s[end + 1..].trim_start();
        }
    }
    s.trim().to_owned()
}

/// 从 `题量: 20`、`满分: 100` 这类整段文本里取数字。
pub(crate) fn number_after(text: &str, label: &str) -> Option<u32> {
    let rest = text.split_once(label)?.1;
    let digits: String = rest
        .trim_start_matches(|c: char| c == ':' || c == '：' || c.is_whitespace())
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

/// 结果页分区标题 `一. 单选题（共23题，100分）` → (23, 100)。
pub(crate) fn section_numbers(title: &str) -> (Option<u32>, Option<u32>) {
    let count = title.split_once('共').and_then(|(_, rest)| {
        rest.chars()
            .take_while(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse()
            .ok()
    });
    let score = title
        .rsplit_once('，')
        .or_else(|| title.rsplit_once(','))
        .and_then(|(_, rest)| {
            rest.chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse()
                .ok()
        });
    (count, score)
}

/// 页面正文文本（用于「本试卷考后不允许查看」这类整页标记）。
pub(crate) fn body_text(doc: &Html) -> String {
    collapse(doc.root_element().text().collect::<Vec<_>>().join(" "))
}

pub(crate) fn parse_html(html: &str, endpoint: &'static str) -> Result<Html, ProtoError> {
    if html.trim().is_empty() {
        return Err(ProtoError::drift(endpoint, "空响应体"));
    }
    Ok(Html::parse_document(html))
}
