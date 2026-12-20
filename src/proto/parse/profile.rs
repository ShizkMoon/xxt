//! `i.chaoxing.com/base` 个人资料页解析：姓名、学校、uid、fid。
//!
//! `uid`/`fid` 由页面内联脚本给出（旧读侧 `client.py::fetch_profile` 同样是抓 JS 变量，
//! DOM 里没有），所以这两个字段走文本扫描而不是选择器。

use super::{parse_html, selector, text};
use crate::proto::endpoints;
use crate::proto::error::ProtoError;
use crate::proto::session::Profile;

pub fn parse_profile(html: &str) -> Result<Profile, ProtoError> {
    let doc = parse_html(html, endpoints::BASE.id)?;
    let name = doc
        .select(&selector("[aria-label]"))
        .filter_map(|node| node.value().attr("aria-label"))
        .find_map(|label| label.strip_prefix("账号："))
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let school = doc
        .select(&selector("#siteName"))
        .next()
        .map(|node| {
            node.value()
                .attr("title")
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| text(node))
        })
        .filter(|v| !v.is_empty());
    let uid = numeric_after(html, "var uid")
        .or_else(|| numeric_after(html, "\"uid\""))
        .ok_or_else(|| ProtoError::drift(endpoints::BASE.id, "页面里找不到 uid"))?;
    let fid = numeric_after(html, "\"fid\"")
        .or_else(|| numeric_after(html, "var fid"))
        // 实测资料页里 fid 只以查询串形式出现六次（`fid=1880`），没有 JS 变量。
        .or_else(|| numeric_after(html, "fid="))
        .ok_or_else(|| ProtoError::drift(endpoints::BASE.id, "页面里找不到 fid"))?;
    Ok(Profile {
        name,
        school,
        uid,
        fid,
    })
}

/// `var uid = '12345'` / `"fid":427` → `12345` / `427`。
fn numeric_after(html: &str, needle: &str) -> Option<String> {
    // 按出现顺序找第一个「后面真跟着数字」的位置：`fid=` 这类短针头一次出现未必带值。
    html.match_indices(needle)
        .find_map(|(pos, pattern)| digits_after(&html[pos + pattern.len()..]))
}

fn digits_after(rest: &str) -> Option<String> {
    let rest = rest.trim_start_matches(|c: char| {
        c == ':' || c == '=' || c == '"' || c == '\'' || c.is_whitespace()
    });
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    (!digits.is_empty()).then_some(digits)
}
