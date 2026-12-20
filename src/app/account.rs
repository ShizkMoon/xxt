//! 账号用例：登录、登录态、本机状态。
//!
//! 一条规则贯穿全文件：没有会话就是 `ProtoError::Auth`，CLI 把它映射成退出码 2。
//! 「没配置账号」和「cookie 过期」对调用方是同一件事，都该去 `xxt login`。

use crate::proto::error::ProtoError;
use crate::proto::session::{LoginState, Profile, Session};
use anyhow::Result;

use crate::app::{open_transport, App, TransportChoice};
use crate::config::Paths;
use crate::store::Store;

/// 账号密码登录。成功后 cookie jar 加密入库，并记下默认账号。
pub async fn login(app: &App, phone: &str, password: &str) -> Result<Profile> {
    let mut session = Session::new(open_transport(app.replay.as_deref())?);
    session.login(phone, password).await?;
    let profile = expect_logged_in(&mut session).await?;
    persist_session(app, phone, &profile, &session)?;
    app.paths.set_default_phone(phone)?;
    Ok(profile)
}

/// 当前账号资料。顺带把探测过程中轮换的 cookie 写回库。
pub async fn whoami(app: &App) -> Result<Profile> {
    let (phone, mut session) = open_session(app)?;
    let profile = expect_logged_in(&mut session).await?;
    persist_session(app, &phone, &profile, &session)?;
    Ok(profile)
}

/// `status --probe` 的在线部分：一次探测，返回登录结论与姓名。
pub async fn probe(app: &App) -> Result<(bool, Option<String>)> {
    let (_, mut session) = open_session(app)?;
    match session.probe().await? {
        LoginState::LoggedIn(profile) => Ok((true, profile.name)),
        LoginState::LoggedOut => Ok((false, None)),
    }
}

/// 本机状态：零网络，库不存在也能答。键集与旧 `xxt status --json` 对齐
/// （`xuexitong_mcp/cli.py:236-262`），课表缓存相关的四个键等 M2 接上课表后追加。
#[derive(Debug, serde::Serialize)]
pub struct Status {
    pub root: String,
    pub config: bool,
    pub cookies: bool,
    /// 没有会话时是 null。旧实现对「没有 cookie 文件」干脆不出这个键，
    /// 新实现固定出键：脚本读字段不必先判键存在。
    pub cookies_age_h: Option<f64>,
}

pub fn status(paths: &Paths) -> Result<Status> {
    let store = Store::open_existing(paths)?;
    let cookies = match &store {
        Some(store) => store.has_cookies()?,
        None => false,
    };
    let cookies_age_h = if cookies {
        store
            .as_ref()
            .map(Store::cookie_age_hours)
            .transpose()?
            .flatten()
    } else {
        None
    };
    Ok(Status {
        root: paths.root().display().to_string(),
        config: paths.config_file().exists(),
        cookies,
        cookies_age_h,
    })
}

/// 建一个带库内 cookie 的会话。`phone` 与 session 一起返回，调用方写回时不必再读配置。
pub(crate) fn open_session(app: &App) -> Result<(String, Session<TransportChoice>)> {
    let phone = app.paths.default_phone()?.ok_or(ProtoError::Auth)?;
    let jar = match Store::open_existing(&app.paths)? {
        Some(store) => store.load_cookies(&app.master, &phone)?,
        None => None,
    };
    let transport = open_transport(app.replay.as_deref())?;
    let session = match jar {
        Some(jar) => Session::with_jar(transport, jar),
        None => Session::new(transport),
    };
    Ok((phone, session))
}

pub(crate) async fn expect_logged_in(session: &mut Session<TransportChoice>) -> Result<Profile> {
    match session.probe().await? {
        LoginState::LoggedIn(profile) => Ok(profile),
        LoginState::LoggedOut => Err(ProtoError::Auth.into()),
    }
}

pub(crate) fn persist_session(
    app: &App,
    phone: &str,
    profile: &Profile,
    session: &Session<TransportChoice>,
) -> Result<()> {
    let store = Store::open(&app.paths)?;
    store.save_session(
        &app.master,
        phone,
        &profile.uid,
        &profile.fid,
        profile.name.as_deref(),
        session.jar(),
    )
}
