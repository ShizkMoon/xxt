//! Cookie 文件解析、格式校验与浏览器导入边界。

use std::collections::BTreeMap;
use std::fmt;

use crate::kernel::error::{ErrorCode, KernelError};
use crate::proto::session::CookieJar;

pub const MAX_COOKIE_FILE_BYTES: usize = 1024 * 1024;
pub const MAX_COOKIE_LINES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CookieFileError {
    pub line: Option<usize>,
    pub reason: String,
}

impl CookieFileError {
    fn at(line: usize, reason: impl Into<String>) -> Self {
        Self {
            line: Some(line),
            reason: reason.into(),
        }
    }

    fn whole(reason: impl Into<String>) -> Self {
        Self {
            line: None,
            reason: reason.into(),
        }
    }
}

impl fmt::Display for CookieFileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(line) => write!(f, "cookies.txt 第 {line} 行：{}", self.reason),
            None => write!(f, "cookies.txt：{}", self.reason),
        }
    }
}

impl std::error::Error for CookieFileError {}

impl From<CookieFileError> for KernelError {
    fn from(err: CookieFileError) -> Self {
        KernelError::new(ErrorCode::ValidationFailed, err.to_string())
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ParsedCookieFile {
    pub jar: CookieJar,
    pub imported: usize,
    pub skipped_domain: usize,
    pub skipped_expired: usize,
}

impl fmt::Debug for ParsedCookieFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedCookieFile")
            .field("jar", &"<redacted>")
            .field("imported", &self.imported)
            .field("skipped_domain", &self.skipped_domain)
            .field("skipped_expired", &self.skipped_expired)
            .finish()
    }
}

pub fn parse_netscape_cookies(bytes: &[u8], now: i64) -> Result<ParsedCookieFile, CookieFileError> {
    if bytes.len() > MAX_COOKIE_FILE_BYTES {
        return Err(CookieFileError::whole(format!(
            "文件超过 {MAX_COOKIE_FILE_BYTES} 字节上限"
        )));
    }
    let text = std::str::from_utf8(bytes)
        .map_err(|_| CookieFileError::whole("文件不是有效的 UTF-8 文本"))?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);

    let mut cookies: BTreeMap<String, String> = BTreeMap::new();
    let mut skipped_domain = 0usize;
    let mut skipped_expired = 0usize;
    let mut data_lines = 0usize;

    for (index, raw_line) in text.split('\n').enumerate() {
        let line_no = index + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() || (line.starts_with('#') && !line.starts_with("#HttpOnly_")) {
            continue;
        }
        data_lines += 1;
        if data_lines > MAX_COOKIE_LINES {
            return Err(CookieFileError::at(
                line_no,
                format!("数据行数超过 {MAX_COOKIE_LINES} 行上限"),
            ));
        }
        let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        let first_field = line.split('\t').next().unwrap_or("");
        let candidate_domain = first_field.trim_start_matches('.').to_ascii_lowercase();
        if !is_chaoxing_domain(&candidate_domain) {
            skipped_domain += 1;
            continue;
        }
        let at = |reason: String| CookieFileError::at(line_no, reason);
        let fields: Vec<&str> = line.split('\t').collect();
        if fields.len() != 7 {
            return Err(at(format!(
                "应为 7 个制表符分隔字段，实际为 {}",
                fields.len()
            )));
        }
        if fields
            .iter()
            .any(|field| field.chars().any(|ch| (ch as u32) < 0x20 || ch == '\u{7f}'))
        {
            return Err(at("包含非法控制字符".to_string()));
        }
        let [domain, flag, path, secure, expiration, name, value] = fields.as_slice() else {
            unreachable!("上方已确认恰好 7 个字段");
        };

        let domain = domain.trim_start_matches('.').to_ascii_lowercase();
        validate_domain(&domain).map_err(at)?;
        validate_bool(flag, "flag").map_err(at)?;
        if path.is_empty() || !path.starts_with('/') {
            return Err(at("path 必须以 / 开头".to_string()));
        }
        validate_bool(secure, "secure").map_err(at)?;
        let expires_at = expiration
            .parse::<i64>()
            .map_err(|_| CookieFileError::at(line_no, "expiration 必须是 Unix 秒数"))?;
        validate_cookie_name(name).map_err(at)?;
        validate_cookie_value(value).map_err(at)?;

        if expires_at != 0 && expires_at <= now {
            skipped_expired += 1;
            continue;
        }

        match cookies.get(*name) {
            Some(existing) if existing == value => {}
            Some(_) => {
                return Err(CookieFileError::at(
                    line_no,
                    format!("cookie 名称 {name} 出现冲突值，仅导出目标账号的 chaoxing cookie"),
                ));
            }
            None => {
                cookies.insert((*name).to_string(), (*value).to_string());
            }
        }
    }

    if cookies.is_empty() {
        return Err(CookieFileError::whole(format!(
            "没有可导入的 chaoxing cookie（跳过非 chaoxing 域 {skipped_domain} 个，过期 {skipped_expired} 个）"
        )));
    }

    let imported = cookies.len();
    Ok(ParsedCookieFile {
        jar: CookieJar::from_map(cookies),
        imported,
        skipped_domain,
        skipped_expired,
    })
}

fn validate_domain(domain: &str) -> Result<(), String> {
    if domain.is_empty() {
        return Err("domain 为空".to_string());
    }
    if !domain
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
    {
        return Err("domain 含非法字符".to_string());
    }
    Ok(())
}

fn validate_bool(raw: &str, field: &str) -> Result<(), String> {
    if raw.eq_ignore_ascii_case("TRUE")
        || raw.eq_ignore_ascii_case("FALSE")
        || raw == "0"
        || raw == "1"
    {
        Ok(())
    } else {
        Err(format!("{field} 必须是 TRUE/FALSE"))
    }
}

fn validate_cookie_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("cookie 名称为空".to_string());
    }
    if !name.bytes().all(is_token_byte) {
        return Err("cookie 名称含非法字符".to_string());
    }
    Ok(())
}

fn validate_cookie_value(value: &str) -> Result<(), String> {
    if value
        .chars()
        .any(|ch| ch == ';' || (ch as u32) < 0x20 || ch == '\u{7f}')
    {
        return Err("cookie 值含非法字符".to_string());
    }
    Ok(())
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

fn is_chaoxing_domain(domain: &str) -> bool {
    domain == "chaoxing.com" || domain.ends_with(".chaoxing.com")
}

#[cfg(test)]
mod tests {
    use super::*;
    fn line(fields: &[&str]) -> String {
        fields.join("\t")
    }
    fn standard(domain: &str, name: &str, value: &str) -> String {
        line(&[domain, "TRUE", "/", "FALSE", "0", name, value])
    }
    #[test]
    fn filters_domains_expired_keeps_session_and_rejects_all_filtered_without_values() {
        let content = [
            standard("example.com", "tracker", "1"),
            standard("notchaoxing.com", "tracker2", "2"),
            line(&[".chaoxing.com", "TRUE", "/", "FALSE", "999", "expired", "3"]),
            line(&[
                "mooc1.chaoxing.com",
                "TRUE",
                "/",
                "FALSE",
                "999",
                "expired2",
                "4",
            ]),
            line(&[
                "mooc1.chaoxing.com",
                "TRUE",
                "/",
                "FALSE",
                "1001",
                "fresh",
                "5",
            ]),
            line(&["chaoxing.com", "FALSE", "/", "TRUE", "0", "session", "6"]),
        ]
        .join("\n");
        let parsed = parse_netscape_cookies(content.as_bytes(), 1_000).unwrap();
        assert_eq!(
            (
                parsed.imported,
                parsed.skipped_domain,
                parsed.skipped_expired
            ),
            (2, 2, 2)
        );
        assert_eq!(parsed.jar.get("fresh"), Some("5"));
        assert_eq!(parsed.jar.get("session"), Some("6"));
        let content = format!(
            "{}\n{}",
            standard("example.com", "sid", "SECRET-VALUE"),
            line(&[
                "chaoxing.com",
                "TRUE",
                "/",
                "FALSE",
                "10",
                "old",
                "OLD-VALUE"
            ]),
        );
        let err = parse_netscape_cookies(content.as_bytes(), 1_000).unwrap_err();
        assert_eq!(err.line, None);
        assert!(err.reason.contains("没有可导入的 chaoxing cookie"));
        assert!(err.reason.contains("跳过非 chaoxing 域 1 个"));
        assert!(err.reason.contains("过期 1 个"));
        assert!(
            !err.to_string().contains("SECRET-VALUE") && !err.to_string().contains("OLD-VALUE")
        );
    }
    #[test]
    fn rejects_bad_field_count_expiration_and_flag_with_line_number() {
        let cases = [
            ("chaoxing.com\tTRUE\t/\tFALSE\t0\tname", "7 个"),
            (
                "chaoxing.com\tTRUE\t/\tFALSE\tnot-a-number\tname\tvalue",
                "expiration",
            ),
            ("chaoxing.com\tmaybe\t/\tFALSE\t0\tname\tvalue", "flag"),
            (
                "chaoxing.com\tTRUE\tno-slash\tFALSE\t0\tname\tvalue",
                "path",
            ),
        ];
        for (raw, needle) in cases {
            let content = format!("{}\n{}", standard("chaoxing.com", "ok", "1"), raw);
            let err = parse_netscape_cookies(content.as_bytes(), 1_000).unwrap_err();
            assert_eq!(err.line, Some(2), "{needle}");
            assert!(err.reason.contains(needle), "{needle}: {}", err.reason);
            assert!(!err.to_string().contains("value") && !err.to_string().contains("ok\t"));
        }
    }
    #[test]
    fn rejects_injection_and_control_characters_without_echoing_value() {
        let bad_values = [
            "chaoxing.com\tTRUE\t/\tFALSE\t0\tname\tbad;value",
            "chaoxing.com\tTRUE\t/\tFALSE\t0\tname\tbad\u{7f}value",
            "chaoxing.com\tTRUE\t/\tFALSE\t0\tname\tbad\0value",
            "chaoxing.com\tTRUE\t/\tFALSE\t0\tbad name\tvalue",
            "chaoxing.com\tTRUE\t/\tFALSE\t0\t\tvalue",
        ];
        for raw in bad_values {
            let err = parse_netscape_cookies(raw.as_bytes(), 1_000).unwrap_err();
            assert_eq!(err.line, Some(1));
            let text = err.to_string();
            assert!(
                !text.contains("bad;value")
                    && !text.contains("bad\u{7f}value")
                    && !text.contains("bad\0value")
                    && !text.contains("value")
            );
        }
    }
    #[test]
    fn merges_duplicate_names_with_same_value_and_rejects_conflicts() {
        let same = format!(
            "{}\n{}",
            standard(".chaoxing.com", "_uid", "abc"),
            standard("i.chaoxing.com", "_uid", "abc")
        );
        let parsed = parse_netscape_cookies(same.as_bytes(), 1_000).unwrap();
        assert_eq!((parsed.imported, parsed.jar.get("_uid")), (1, Some("abc")));
        let conflict = format!(
            "{}\n{}",
            standard("chaoxing.com", "_uid", "FIRST-SECRET"),
            standard("i.chaoxing.com", "_uid", "SECOND-SECRET")
        );
        let err = parse_netscape_cookies(conflict.as_bytes(), 1_000).unwrap_err();
        assert_eq!(err.line, Some(2));
        assert!(err.reason.contains("_uid"));
        assert!(
            !err.to_string().contains("FIRST-SECRET") && !err.to_string().contains("SECOND-SECRET")
        );
    }
    #[test]
    fn rejects_empty_oversized_and_too_many_lines() {
        for content in [&b""[..], b"# only comments\n\n"] {
            assert!(
                parse_netscape_cookies(content, 1_000)
                    .unwrap_err()
                    .reason
                    .contains("没有可导入的 chaoxing cookie")
            );
        }
        let oversized = vec![b'a'; MAX_COOKIE_FILE_BYTES + 1];
        let err = parse_netscape_cookies(&oversized, 1_000).unwrap_err();
        assert!(err.reason.contains("上限") && !err.to_string().contains("aaaa"));
        let many = "x\n".repeat(MAX_COOKIE_LINES + 1);
        let err = parse_netscape_cookies(many.as_bytes(), 1_000).unwrap_err();
        assert_eq!(err.line, Some(MAX_COOKIE_LINES + 1));
        assert!(err.reason.contains("行数"));
        let comments_and_blanks = format!(
            "{}{}",
            "# comment\n\n".repeat(MAX_COOKIE_LINES),
            standard(".chaoxing.com", "_uid", "ok")
        );
        assert_eq!(
            parse_netscape_cookies(comments_and_blanks.as_bytes(), 1_000)
                .unwrap()
                .jar
                .get("_uid"),
            Some("ok")
        );
    }
    #[test]
    fn skips_malformed_foreign_rows_before_strict_validation() {
        let content = format!(
            "{}\n{}\n{}\n{}",
            standard("example.com", "sid", "1"),
            "example.com\tTRUE\t/\tFALSE\tnot-a-number\tbad name\tbad;value",
            "other.invalid\tbroken",
            standard(".chaoxing.com", "_uid", "ok"),
        );
        let parsed = parse_netscape_cookies(content.as_bytes(), 1_000).unwrap();
        assert_eq!(
            (
                parsed.imported,
                parsed.skipped_domain,
                parsed.jar.get("_uid")
            ),
            (1, 3, Some("ok"))
        );
    }
    #[test]
    fn debug_redacts_cookie_values() {
        let parsed = parse_netscape_cookies(
            standard("chaoxing.com", "_uid", "SECRET-COOKIE-VALUE").as_bytes(),
            1_000,
        )
        .unwrap();
        let debug = format!("{parsed:?}");
        assert!(!debug.contains("SECRET-COOKIE-VALUE"));
        assert!(debug.contains("<redacted>"));
    }
    #[test]
    fn header_only_http_only_line_is_not_treated_as_comment() {
        let raw = "#HttpOnly_chaoxing.com\tTRUE\t/\tTRUE\t0\t_uid\tv1";
        let parsed = parse_netscape_cookies(raw.as_bytes(), 1_000).unwrap();
        assert_eq!(parsed.jar.get("_uid"), Some("v1"));
        let bad = "#HttpOnly_chaoxing.com\tTRUE\t/\tTRUE";
        assert_eq!(
            parse_netscape_cookies(bad.as_bytes(), 1_000)
                .unwrap_err()
                .line,
            Some(1)
        );
    }
}
