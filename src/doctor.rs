//! doctor：本机四项自检（architecture.md 的 M0 口径）。
//!
//! 每项只回答「这一层现在能不能用」，不修任何东西。`--online` 追加一次单请求探测，
//! 默认零网络——doctor 要能在断网、没配置、没库的机器上给出结论。

use anyhow::{Context, Result};
use rusqlite::Connection;
use serde::Serialize;

use crate::config::Paths;
use crate::creds::MasterKey;
use crate::store::schema;

#[derive(Debug, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl Check {
    fn pass(name: &'static str) -> Self {
        Self {
            name,
            ok: true,
            warning: None,
            detail: None,
        }
    }

    fn fail(name: &'static str, detail: impl Into<String>) -> Self {
        Self {
            name,
            ok: false,
            warning: None,
            detail: Some(detail.into()),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub checks: Vec<Check>,
}

impl Report {
    pub fn all_ok(&self) -> bool {
        self.checks.iter().all(|check| check.ok)
    }
}

/// 四项：keyring、config_dir、db_writable、cookie_encryption。
pub async fn run(paths: &Paths, online: bool) -> Report {
    let mut checks = vec![
        keyring_check(paths),
        config_dir_check(paths),
        db_writable_check(paths),
    ];
    checks.push(cookie_encryption_check(paths));
    if online {
        checks.push(online_check().await);
    }
    Report { checks }
}

/// keyring 本身能不能读写。降级到密钥文件时这项仍算 ok，但带 warning：
/// 「能用」与「按设计的方式在用」是两件事，doctor 两件都要说。
fn keyring_check(paths: &Paths) -> Check {
    match MasterKey::load_or_create(paths) {
        Ok(master) => match master.warning() {
            None => Check::pass("keyring"),
            Some(warning) => Check {
                name: "keyring",
                ok: true,
                warning: Some(warning.to_owned()),
                detail: None,
            },
        },
        Err(err) => Check::fail("keyring", format!("主密钥不可用：{err}")),
    }
}

fn config_dir_check(paths: &Paths) -> Check {
    if let Err(err) = paths.ensure_root() {
        return Check::fail("config_dir", format!("{err:#}"));
    }
    let probe = paths.root().join(".doctor-probe");
    if let Err(err) = std::fs::write(&probe, b"ok") {
        return Check::fail("config_dir", format!("目录不可写：{err}"));
    }
    let _ = std::fs::remove_file(&probe);
    Check::pass("config_dir")
}

/// 用一次 `BEGIN IMMEDIATE` 证明库能写：WAL 下这是真实取写锁的路径，
/// 比「能打开文件」更接近后面会发生的写入。
fn db_writable_check(paths: &Paths) -> Check {
    match writable_probe(paths) {
        Ok(()) => Check::pass("db_writable"),
        Err(err) => Check::fail("db_writable", format!("{err:#}")),
    }
}

fn writable_probe(paths: &Paths) -> Result<()> {
    paths.ensure_root()?;
    let conn = Connection::open(paths.db_file())
        .with_context(|| format!("打开数据库失败：{}", paths.db_file().display()))?;
    schema::initialize(&conn).context("初始化 schema 失败")?;
    conn.execute_batch("BEGIN IMMEDIATE; COMMIT;")
        .context("获取写事务失败")
}

/// 端到端验一次加解密：主密钥能生成/读出，AES-256-GCM 能往返。
fn cookie_encryption_check(paths: &Paths) -> Check {
    match MasterKey::load_or_create(paths) {
        Ok(master) => {
            let plaintext = b"xxt doctor probe";
            match master
                .encrypt(plaintext)
                .and_then(|blob| master.decrypt(&blob))
            {
                Ok(roundtrip) if roundtrip == plaintext => Check::pass("cookie_encryption"),
                Ok(_) => Check::fail("cookie_encryption", "往返结果与原值不一致"),
                Err(err) => Check::fail("cookie_encryption", format!("{err:#}")),
            }
        }
        Err(err) => Check::fail("cookie_encryption", format!("主密钥不可用：{err:#}")),
    }
}

/// 单请求探测：只打一个登录态端点，不发任何业务请求。
/// 必须借用调用方的运行时（main 已经建好了）；自己 block_on 会嵌套运行时直接 panic。
async fn online_check() -> Check {
    use crate::proto::transport::{HttpTransport, Method, Request, Transport};
    let transport = match HttpTransport::new() {
        Ok(transport) => transport,
        Err(err) => return Check::fail("online", format!("{err}")),
    };
    let request = Request {
        method: Method::Get,
        url: crate::proto::endpoints::BASE.url.to_owned(),
        query: Vec::new(),
        form: Vec::new(),
        referer: None,
        cookies: Vec::new(),
    };
    match transport.send(request).await {
        Ok(response) if response.status < 500 => {
            let mut check = Check::pass("online");
            check.detail = Some(format!(
                "GET {} → HTTP {}",
                crate::proto::endpoints::BASE.url,
                response.status
            ));
            check
        }
        Ok(response) => Check::fail("online", format!("HTTP {}", response.status)),
        Err(err) => Check::fail("online", format!("{err}")),
    }
}
