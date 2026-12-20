//! 资料下载的文件名处理。
//!
//! 名字来自 `Content-Disposition`，三形态：`filename*=UTF-8''%E5%AE%9E...`、
//! `filename="实验.doc"`（原始字节被当 latin-1 塞进头里）、以及完全没有头（此时
//! 退回 `<dataId>.bin`）。落盘前统一清洗：Windows 不允许 `\/:*?"<>|` 与控制字符，
//! 名字太长也会让部分文件系统报错。

/// 一次下载的结果。文件已由传输层写进调用方给的路径，这里只说名字与字节数。
#[derive(Clone, Debug, Default)]
pub struct Download {
    /// 服务端给的文件名；没给就是 None，调用方退回 `<dataId>.bin`。
    pub filename: Option<String>,
    /// 已落盘的字节数。
    pub bytes: u64,
}

const ILLEGAL: [char; 9] = ['\\', '/', ':', '*', '?', '"', '<', '>', '|'];

/// 关键字参数优先：`filename*` 带编码声明，比裸 `filename` 可信。
pub fn filename_from_disposition(header: &str) -> Option<String> {
    if let Some(raw) = starred_filename(header) {
        return Some(sanitize_filename(&raw));
    }
    let start = header.find("filename=")? + "filename=".len();
    let rest = header[start..].trim_start();
    let value = rest.trim_start_matches('"');
    let value = value.split(';').next()?.trim_end_matches('"');
    // 头部是非 ASCII 字节时 reqwest 给的是 latin-1 串，按 latin-1 还原成字节再按 UTF-8 解。
    let decoded = latin1_to_utf8(value).unwrap_or_else(|| value.to_owned());
    Some(sanitize_filename(&decoded))
}

fn starred_filename(header: &str) -> Option<String> {
    let start = header.find("filename*=")? + "filename*=".len();
    let value = header[start..].split(';').next()?.trim();
    // `UTF-8''实验.doc` / `utf-8''%E5%AE%9E%E9%AA%8C.doc`
    let (charset, rest) = value.split_once("''")?;
    if !charset.eq_ignore_ascii_case("utf-8") {
        return None;
    }
    let decoded = crate::proto::parse::percent_decode(rest);
    (!decoded.is_empty()).then_some(decoded)
}

fn latin1_to_utf8(value: &str) -> Option<String> {
    let bytes: Vec<u8> = value.chars().map(|c| c as u32 as u8).collect();
    String::from_utf8(bytes).ok()
}

/// 去掉路径分隔符与非法字符、折叠空白、限长 120（旧读侧同口径）。
pub fn sanitize_filename(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !ILLEGAL.contains(c) && !c.is_control())
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim().trim_matches('.');
    let limited: String = trimmed.chars().take(120).collect();
    if limited.is_empty() {
        "download.bin".to_owned()
    } else {
        limited
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filename_star_wins_over_plain_filename() {
        let header =
            "attachment; filename=\"fallback.doc\"; filename*=UTF-8''%E5%AE%9E%E9%AA%8C4.doc";
        assert_eq!(
            filename_from_disposition(header).as_deref(),
            Some("实验4.doc")
        );
        assert_eq!(
            filename_from_disposition("attachment; filename=\"report.pdf\"").as_deref(),
            Some("report.pdf")
        );
        assert_eq!(filename_from_disposition("attachment"), None);
    }

    #[test]
    fn illegal_characters_and_overlong_names_are_cleaned() {
        assert_eq!(sanitize_filename("a/b:c*d?.doc"), "abcd.doc");
        assert_eq!(sanitize_filename("  讲义   第一讲.pdf "), "讲义 第一讲.pdf");
        assert_eq!(sanitize_filename(""), "download.bin");
        assert_eq!(sanitize_filename(&"长".repeat(200)).chars().count(), 120);
    }
}
