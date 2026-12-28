//! 配置字段范围、URL、密钥来源与 argv 校验。

use super::*;

pub(super) fn check_range(
    fields: &mut Vec<FieldError>,
    path: impl Into<String>,
    value: u64,
    min: u64,
    max: u64,
) {
    if value < min || value > max {
        fail! { fields, path, "必须在 {min}–{max} 之间，收到 {value}" };
    }
}

pub(super) fn check_f64_range(
    fields: &mut Vec<FieldError>,
    path: impl Into<String>,
    value: f64,
    min: f64,
    max: f64,
) {
    if !value.is_finite() || value < min || value > max {
        fail! { fields, path, "必须在 {min}–{max} 之间，收到 {value}" };
    }
}

pub(super) fn validate_argv(fields: &mut Vec<FieldError>, path: &str, argv: &[String]) {
    if argv.is_empty() {
        push_error! { fields, path, "argv 不能为空" };
        return;
    }
    if argv[0].is_empty() {
        push_error! { fields, path, "argv[0]（程序路径）不能为空" };
    }
}

pub(super) fn validate_secret_source(
    fields: &mut Vec<FieldError>,
    path: &str,
    secret_file: Option<&Path>,
    secret_env: Option<&str>,
    required: bool,
) {
    match (secret_file, secret_env) {
        (Some(_), Some(_)) => {
            push_error! { fields, path, "secret_file 与 secret_env 只能配置一个" }
        }
        (None, None) if required => {
            push_error! { fields, path, "必须配置 secret_file 或 secret_env" }
        }
        (None, None) => {}
        (Some(file), None) if file.as_os_str().is_empty() => {
            push_error! { fields, format!("{path}.secret_file"), "不能为空" }
        }
        (Some(_), None) => {}
        (None, Some(name)) if !valid_env_name(name) => {
            fail! { fields, format!("{path}.secret_env"), "不是合法的环境变量名：{name:?}" }
        }
        (None, Some(_)) => {}
    }
}

pub(super) fn validate_url(path: &str, raw: &str, fields: &mut Vec<FieldError>) {
    let url = match Url::parse(raw) {
        Ok(url) => url,
        Err(err) => {
            fail! { fields, path, "不是合法 URL：{err}" };
            return;
        }
    };
    if !matches!(url.scheme(), "http" | "https") {
        fail! { fields, path, "只支持 http / https，收到 {:?}", url.scheme() };
        return;
    }
    let Some(host) = url.host() else {
        push_error! { fields, path, "缺少主机名" };
        return;
    };
    if url.scheme() == "http" && !is_loopback(host) {
        push_error! { fields, path, "非回环地址必须使用 https" };
    }
}

pub(super) fn is_loopback(host: Host<&str>) -> bool {
    match host {
        Host::Domain(domain) => domain.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    }
}

/// 策略 / 通道名：`A-Za-z0-9` 开头，只含 `A-Za-z0-9_-`，≤64 字节。
pub(super) fn valid_name(raw: &str) -> bool {
    if raw.is_empty() || raw.len() > 64 {
        return false;
    }
    let mut bytes = raw.bytes();
    match bytes.next() {
        Some(first) if first.is_ascii_alphanumeric() => {}
        _ => return false,
    }
    bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// 环境变量名：首字符字母或 `_`，其余 `A-Za-z0-9_`。
pub(super) fn valid_env_name(raw: &str) -> bool {
    let mut chars = raw.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}
