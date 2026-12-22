//! `i.chaoxing.com/base` 个人资料页解析：姓名、学校、uid、fid。

use super::{attr_or_text, find, leading_digits, parse_html, selector};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::session::Profile;

pub fn parse_profile(html: &str) -> Result<Profile, ProtoError> {
    let doc = parse_html(html, endpoints::BASE.id)?;
    let name = doc
        .select(selector("[aria-label]"))
        .filter_map(|node| node.value().attr("aria-label"))
        .find_map(|label| label.strip_prefix("账号："))
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let school = find(&doc, "#siteName")
        .map(|node| attr_or_text(node, "title"))
        .filter(|value| !value.is_empty());
    let uid = numeric_after(html, "var uid")
        .or_else(|| numeric_after(html, "\"uid\""))
        .ok_or_else(|| ProtoError::drift(endpoints::BASE.id, "页面里找不到 uid"))?;
    let fid = numeric_after(html, "\"fid\"")
        .or_else(|| numeric_after(html, "var fid"))
        .or_else(|| numeric_after(html, "fid="))
        .ok_or_else(|| ProtoError::drift(endpoints::BASE.id, "页面里找不到 fid"))?;
    Ok(Profile {
        name,
        school,
        uid,
        fid,
    })
}

fn numeric_after(html: &str, needle: &str) -> Option<String> {
    html.match_indices(needle)
        .find_map(|(pos, pattern)| digits_after(&html[pos + pattern.len()..]))
}

fn digits_after(rest: &str) -> Option<String> {
    let rest = rest.trim_start_matches(|c: char| {
        c == ':' || c == '=' || c == '"' || c == '\'' || c.is_whitespace()
    });
    let digits = leading_digits(rest);
    (!digits.is_empty()).then(|| digits.to_owned())
}
