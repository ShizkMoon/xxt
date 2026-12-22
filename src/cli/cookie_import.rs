//! 本机浏览器 cookie 导入（`xxt login --cookie-file`）。
//!
//! 只在本机解析 Netscape `cookies.txt`，经 `Platform::import_cookies` 探测并写入加密会话。
//! 不注册 Agent 命令，不走远程 HTTP；明文 cookie 不进日志、错误或临时文件。

use crate::chaoxing::cookies::{parse_netscape_cookies, MAX_COOKIE_FILE_BYTES};
use crate::chaoxing::{mask_phone, CookieImportInput};
use crate::cli::input::resolve_profile_id;
use crate::cli::local::{locations, services};
use crate::cli::Cli;
use crate::kernel::error::{ErrorCode, KernelError};
use crate::kernel::store::{Profile, Store};
use crate::kernel::unix_now;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use xxt_core::contract::v2::{CommandResult, ProfileSummary, ResultVersion, SessionSummary};
pub async fn import(
    cli: &Cli,
    path: &Path,
    phone: Option<&str>,
    replace: bool,
) -> Result<serde_json::Value, KernelError> {
    let bytes = read_cookie_file(path)?;
    let locations = locations(cli)?;
    let now = unix_now();
    let parsed = parse_netscape_cookies(&bytes, now)?;
    let counts = (
        parsed.imported,
        parsed.skipped_domain,
        parsed.skipped_expired,
    );
    let mut store = Store::open(locations.db_file()).map_err(KernelError::from)?;
    let (target_phone, requested_profile) = resolve_target(cli, &store, phone)?;
    let services = services(&locations)?;
    let outcome = services
        .platform
        .import_cookies(
            &mut store,
            CookieImportInput {
                phone: &target_phone,
                requested_profile,
                allow_create: true,
                replace,
            },
            parsed.jar,
            now,
        )
        .await?;
    build_result(
        &outcome.profile,
        outcome.created,
        outcome.cookie_updated,
        counts.0,
        counts.1,
        counts.2,
    )
}
fn build_result(
    profile: &Profile,
    created: bool,
    cookie_updated: bool,
    imported: usize,
    skipped_domain: usize,
    skipped_expired: usize,
) -> Result<serde_json::Value, KernelError> {
    let result = CommandResult {
        schema_version: ResultVersion,
        ok: true,
        command: "account.login".to_string(),
        profile: Some(ProfileSummary {
            id: profile.id,
            phone_masked: mask_phone(&profile.phone),
            name: profile.name.clone(),
            uid: profile.uid.clone(),
            fid: profile.fid.clone(),
            last_login_at: profile.last_login_at,
        }),
        session: Some(SessionSummary {
            logged_in: true,
            cookie_updated,
            created,
        }),
        data: Some(
            ojson! ( "imported": imported, "skipped_domain": skipped_domain, "skipped_expired": skipped_expired, ),
        ),
    };
    serde_json::to_value(result)
        .map_err(|err| KernelError::internal(format!("序列化导入结果失败：{err}")))
}
/// 解析目标 profile：`--profile` 必须唯一存在；否则 `--phone` 定位已有或本机新建。
fn resolve_target(
    cli: &Cli,
    store: &Store,
    phone: Option<&str>,
) -> Result<(String, Option<i64>), KernelError> {
    let given = phone.map(str::trim);
    if let Some(given) = given {
        if given.is_empty() {
            return Err(KernelError::invalid_args("手机号不能为空"));
        }
    }
    if let Some(raw) = cli.profile.as_deref() {
        let id = resolve_profile_id(store, raw)?;
        let profile = store
            .profile(id)
            .map_err(KernelError::from)?
            .ok_or_else(|| {
                KernelError::new(ErrorCode::NotFound, format!("找不到 profile：{id}"))
            })?;
        if let Some(given) = given {
            if given != profile.phone {
                fail! { KernelError::new(ErrorCode::Forbidden, "--phone 与 --profile 指向的账号不一致",) };
            }
        }
        return Ok((profile.phone, Some(profile.id)));
    }
    let Some(phone) = given else {
        fail! { KernelError::invalid_args("cookie 导入需要 --profile 或 --phone 指定目标账号",) };
    };
    let existing = store.profile_by_phone(phone).map_err(KernelError::from)?;
    Ok((phone.to_string(), existing.map(|profile| profile.id)))
}
fn read_cookie_file(path: &Path) -> Result<Vec<u8>, KernelError> {
    if path.as_os_str().is_empty() {
        return Err(KernelError::invalid_args("--cookie-file 路径不能为空"));
    }
    let limit = (MAX_COOKIE_FILE_BYTES as u64) + 1;
    let mut bytes = Vec::new();
    if path == Path::new("-") {
        std::io::stdin()
            .lock()
            .take(limit)
            .read_to_end(&mut bytes)
            .map_err(|err| {
                KernelError::new(
                    ErrorCode::InputMissing,
                    format!("读取 stdin cookie 失败：{err}"),
                )
            })?;
    } else {
        let meta = std::fs::symlink_metadata(path).map_err(|err| {
            KernelError::new(
                ErrorCode::InputMissing,
                format!("读取 cookie 文件失败：{}: {err}", path.display()),
            )
        })?;
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            fail! { KernelError::new(ErrorCode::InputMissing, format!("cookie 文件不能是符号链接：{}", path.display()),) };
        }
        if !file_type.is_file() {
            fail! { KernelError::new(ErrorCode::InputMissing, format!("cookie 文件必须是普通文件：{}", path.display()),) };
        }
        if meta.len() > MAX_COOKIE_FILE_BYTES as u64 {
            fail! { KernelError::new(ErrorCode::ValidationFailed, format! ("cookie 文件超过 {MAX_COOKIE_FILE_BYTES} 字节上限：{}", path.display()),) };
        }
        let file = File::open(path).map_err(|err| {
            KernelError::new(
                ErrorCode::InputMissing,
                format!("读取 cookie 文件失败：{}: {err}", path.display()),
            )
        })?;
        file.take(limit).read_to_end(&mut bytes).map_err(|err| {
            KernelError::new(
                ErrorCode::InputMissing,
                format!("读取 cookie 文件失败：{}: {err}", path.display()),
            )
        })?;
    }
    if bytes.len() > MAX_COOKIE_FILE_BYTES {
        fail! { KernelError::new(ErrorCode::ValidationFailed, format!("cookie 文件超过 {MAX_COOKIE_FILE_BYTES} 字节上限"),) };
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn build_result_emits_contract_shape_without_phone_or_cookie_blob() {
        let profile = Profile {
            id: 7,
            phone: "13800000000".to_string(),
            name: "张三".to_string(),
            uid: "12345".to_string(),
            fid: "678".to_string(),
            cookie_blob_enc: b"secret-ciphertext".to_vec(),
            created_at: 900,
            last_login_at: None,
        };
        let value = build_result(&profile, false, true, 2, 1, 1).unwrap();
        assert_eq!(value["schema_version"], "xxt.result/v1");
        assert_eq!(value["ok"], true);
        assert_eq!(value["command"], "account.login");
        assert_eq!(
            value["profile"],
            ojson! {"id": 7, "phone_masked": "138****0000", "name": "张三", "uid": "12345", "fid": "678"}
        );
        assert_eq!(
            value["session"],
            ojson! {"logged_in": true, "cookie_updated": true, "created": false}
        );
        assert_eq!(
            value["data"],
            ojson! {"imported": 2, "skipped_domain": 1, "skipped_expired": 1}
        );
        let text = value.to_string();
        assert!(!text.contains("13800000000"));
        assert!(!text.contains("secret-ciphertext"));
    }
    #[test]
    fn build_result_includes_last_login_at_when_present() {
        let profile = Profile {
            id: 8,
            phone: "13900000000".to_string(),
            name: String::new(),
            uid: String::new(),
            fid: String::new(),
            cookie_blob_enc: Vec::new(),
            created_at: 900,
            last_login_at: Some(1_234),
        };
        let value = build_result(&profile, true, true, 1, 0, 0).unwrap();
        assert_eq!(value["profile"]["last_login_at"], 1_234);
        assert_eq!(value["session"]["created"], true);
    }
}
