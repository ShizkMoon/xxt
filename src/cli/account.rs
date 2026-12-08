//! 账号组命令的入口：login、whoami、doctor、status。

use std::io::BufRead;
use std::path::Path;

use anyhow::{bail, Context, Result};

use crate::app::{account as account_app, App};
use crate::cli::output::emit;
use crate::cli::Cli;
use crate::config::Paths;
use crate::contract::{OperationData, OperationResult, SchemaVersion};
use crate::doctor;
use xxt_proto::session::Profile;

pub async fn login(cli: &Cli, phone: &str, password_stdin: bool) -> Result<()> {
    if !password_stdin {
        bail!("请用 --password-stdin 从标准输入给密码：argv 会留在进程列表与命令历史里");
    }
    let password = read_stdin_line()?;
    let app = App::open(paths()?, cli.replay().map(Path::to_path_buf))?;
    let profile = account_app::login(&app, phone, &password).await?;
    if cli.json {
        print_json(&serde_json::json!({
            "phone": phone,
            "name": profile.name,
            "school": profile.school,
            "uid": profile.uid,
        }))?;
    } else {
        println!(
            "登录成功：{}（uid {}）",
            profile.name.as_deref().unwrap_or("?"),
            profile.uid
        );
    }
    Ok(())
}

pub async fn whoami(cli: &Cli) -> Result<()> {
    let app = App::open(paths()?, cli.replay().map(Path::to_path_buf))?;
    let profile = account_app::whoami(&app).await?;
    if cli.json {
        emit(&whoami_result(&profile))?;
    } else {
        println!("姓名  {}", profile.name.as_deref().unwrap_or("?"));
        println!("学校  {}", profile.school.as_deref().unwrap_or("?"));
        println!("uid   {}", profile.uid);
    }
    Ok(())
}

/// `whoami --json` 的载荷：`xxt.operation-result/v1`，`data.kind` 为 `account.profile`。
///
/// 键集固定为 `kind`、`name`、`school`、`uid`；不出 token、cookie 与带 query 的完整地址。
/// 公开是为了让测试拿同一份构造去核信封形状，不必造一个已登录的会话。
pub fn whoami_result(profile: &Profile) -> OperationResult {
    let data = OperationData::new("account.profile")
        .with("name", nullable(&profile.name))
        .with("school", nullable(&profile.school))
        .with("uid", serde_json::Value::String(profile.uid.clone()));
    OperationResult {
        schema_version: SchemaVersion::OperationResult,
        ok: true,
        action: "account.whoami".to_owned(),
        data: Some(data),
        count: None,
        notes: Vec::new(),
    }
}

fn nullable(value: &Option<String>) -> serde_json::Value {
    value
        .as_ref()
        .map_or(serde_json::Value::Null, |text| {
            serde_json::Value::String(text.clone())
        })
}

pub async fn doctor_command(cli: &Cli, online: bool) -> Result<()> {
    let report = doctor::run(&paths()?, online).await;
    if cli.json {
        print_json(&report)?;
    } else {
        for check in &report.checks {
            let mark = if check.ok { "ok  " } else { "FAIL" };
            println!("{:<18}{}", check.name, mark);
            if let Some(warning) = &check.warning {
                println!("{:<18}警告：{warning}", "");
            }
            if let Some(detail) = &check.detail {
                println!("{:<18}{detail}", "");
            }
        }
    }
    if report.all_ok() {
        Ok(())
    } else {
        bail!("doctor 有检查项未通过")
    }
}

pub async fn status(cli: &Cli, probe: bool) -> Result<()> {
    let paths = paths()?;
    let local = account_app::status(&paths)?;
    let mut value = serde_json::to_value(&local).context("序列化 status 失败")?;
    if probe {
        let app = App::open(paths, cli.replay().map(Path::to_path_buf))?;
        let (logged_in, name) = account_app::probe(&app).await?;
        value["login_ok"] = serde_json::Value::Bool(logged_in);
        if let Some(name) = name {
            value["name"] = serde_json::Value::String(name);
        }
    }
    if cli.json {
        print_json(&value)?;
    } else {
        println!("配置目录  {}", local.root);
        println!(
            "默认账号  {}",
            if local.config {
                "已配置"
            } else {
                "缺失（跑一次 xxt login）"
            }
        );
        match local.cookies_age_h {
            Some(age) => println!("会话      {age} 小时前写入"),
            None if local.cookies => println!("会话      有，但缺时间戳"),
            None => println!("会话      无（跑一次 xxt login）"),
        }
        if probe {
            println!("登录探测  {}", value["login_ok"].as_bool().unwrap_or(false));
        }
    }
    Ok(())
}

fn paths() -> Result<Paths> {
    Paths::resolve()
}

fn read_stdin_line() -> Result<String> {
    let mut line = String::new();
    std::io::stdin()
        .lock()
        .read_line(&mut line)
        .context("读标准输入失败")?;
    let password = line.trim_end_matches(['\r', '\n']).to_owned();
    if password.is_empty() {
        bail!("标准输入里没有密码");
    }
    Ok(password)
}

pub(crate) fn print_json(value: &impl serde::Serialize) -> Result<()> {
    let text = serde_json::to_string(value).context("序列化 JSON 失败")?;
    println!("{text}");
    Ok(())
}
