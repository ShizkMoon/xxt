//! account pack：登录、账户状态与自检（设计 §6）。
//!
//! `account.login` 把密码限制在内存：不写库、日志、事件与错误；`account.status` 默认零网络；
//! `account.doctor` 默认只做 DB / 临时目录 / 主密钥本地自检，`probe: true` 才经 Platform 出网。

use std::fmt;
use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;
use xxt_core::contract::v2::manifest::{Effect, Scope};
use xxt_core::contract::v2::{
    AccountGateStatus, AccountLoginOutput, AccountProbeStatus, AccountProfileStatus,
    AccountRunStatus, AccountStatus, AccountStatusVersion, CommandResult, Diagnostic,
    DiagnosticCheck, DiagnosticVersion, ErrorCode, NextStep, ProfileSummary, ResultVersion,
    SessionSummary,
};

use crate::chaoxing::{LoginInput, mask_phone};
use crate::kernel::command::{BoxFuture, Command, CommandMeta, TypedCommand};
use crate::kernel::dispatcher::{Context, InvocationSource};
use crate::kernel::error::KernelError;
use crate::kernel::registry::Registry;
use crate::kernel::store::{Profile, Run};
use crate::services::RuntimeServices;

/// `account.login` 的输入。`password` 只在内存里借用，Debug 打码，Schema 标 `sensitive`。
#[derive(Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LoginArgs {
    #[schemars(length(min = 1))]
    pub phone: String,
    #[schemars(length(min = 1), extend("sensitive" = true))]
    pub password: String,
}

impl fmt::Debug for LoginArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginArgs")
            .field("phone", &mask_phone(&self.phone))
            .field("password", &"<redacted>")
            .finish()
    }
}

/// `account.status` 的输入。`probe: true` 才出网探测。
#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct StatusArgs {
    #[serde(default)]
    pub probe: bool,
}

/// `account.doctor` 的输入。`probe: true` 才追加一次登录态探测。
#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DoctorArgs {
    #[serde(default)]
    pub probe: bool,
}

/// account pack 的命令集合，供 CLI / HTTP 注册到 `Registry::builtin_with`。
pub fn commands() -> Vec<Box<dyn Command>> {
    vec![
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "account.login",
                cli: &["login"],
                summary: "手机号与密码登录并保存加密会话（xxt.result/v1）",
                scope: Scope::Act,
                requires_profile: false,
                effect: Effect::Write,
                idempotent: false,
                durable: false,
                pauses: &[],
            },
            login_handler,
        )),
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "account.status",
                cli: &["account", "status"],
                summary: "查看 profile 列表、登录态、gates 与活跃 run（xxt.account-status/v1）",
                scope: Scope::Read,
                requires_profile: false,
                effect: Effect::Read,
                idempotent: true,
                durable: false,
                pauses: &[],
            },
            status_handler,
        )),
        Box::new(TypedCommand::new(
            CommandMeta {
                id: "account.doctor",
                cli: &["doctor"],
                summary: "自检数据库、临时目录、主密钥与可选登录探测（xxt.diagnostic/v1）",
                scope: Scope::Read,
                requires_profile: false,
                effect: Effect::Read,
                idempotent: true,
                durable: false,
                pauses: &[],
            },
            doctor_handler,
        )),
    ]
}

fn login_handler<'a>(
    ctx: &'a mut Context,
    registry: &'a Registry,
    args: LoginArgs,
) -> BoxFuture<'a, Result<AccountLoginOutput, KernelError>> {
    Box::pin(async move { login_async(ctx, registry, args).await })
}

async fn login_async(
    ctx: &mut Context,
    _registry: &Registry,
    args: LoginArgs,
) -> Result<AccountLoginOutput, KernelError> {
    let services = crate::services::require_services(ctx)?;
    let phone = args.phone.trim().to_string();
    if phone.is_empty() {
        return Err(KernelError::invalid_args("手机号不能为空"));
    }
    if args.password.is_empty() {
        return Err(KernelError::invalid_args("密码不能为空"));
    }
    let allow_create = ctx.source() == InvocationSource::Local;
    let requested_profile = ctx.profile_id();
    let now = ctx.now();
    let platform = Arc::clone(&services.platform);
    let result = platform
        .login(
            &mut ctx.store,
            LoginInput {
                phone: &phone,
                password: &args.password,
                allow_create,
                requested_profile,
            },
            now,
        )
        .await?;
    let profile = result.profile;
    Ok(AccountLoginOutput::Result(CommandResult {
        schema_version: ResultVersion,
        ok: true,
        command: "account.login".to_string(),
        profile: Some(ProfileSummary {
            id: profile.id,
            phone_masked: mask_phone(&profile.phone),
            name: profile.name,
            uid: profile.uid,
            fid: profile.fid,
            last_login_at: profile.last_login_at,
        }),
        session: Some(SessionSummary {
            logged_in: true,
            cookie_updated: result.cookie_updated,
            created: result.created,
        }),
        data: None,
    }))
}

fn status_handler<'a>(
    ctx: &'a mut Context,
    registry: &'a Registry,
    args: StatusArgs,
) -> BoxFuture<'a, Result<AccountStatus, KernelError>> {
    Box::pin(async move { status_async(ctx, registry, args).await })
}

async fn status_async(
    ctx: &mut Context,
    _registry: &Registry,
    args: StatusArgs,
) -> Result<AccountStatus, KernelError> {
    let services = crate::services::require_services(ctx)?;
    let requested = ctx.profile_id();
    let profiles: Vec<Profile> = match requested {
        Some(id) => {
            let profile = ctx.store.profile(id)?.ok_or_else(|| {
                KernelError::new(ErrorCode::NotFound, format!("找不到 profile：{id}"))
            })?;
            vec![profile]
        }
        None => {
            if ctx.source() != InvocationSource::Local {
                return Err(KernelError::profile_required("account.status"));
            }
            ctx.store.list_profiles()?
        }
    };

    let platform = Arc::clone(&services.platform);
    let mut statuses = Vec::with_capacity(profiles.len());
    for mut profile in profiles {
        let probe = if args.probe {
            let outcome = platform.probe(&mut ctx.store, &profile).await?;
            if outcome.cookie_updated {
                profile = ctx.store.profile(profile.id)?.ok_or_else(|| {
                    KernelError::new(
                        ErrorCode::NotFound,
                        format!("找不到 profile：{}", profile.id),
                    )
                })?;
            }
            Some(AccountProbeStatus {
                logged_in: outcome.logged_in,
                name: outcome.name,
                cookie_updated: outcome.cookie_updated,
            })
        } else {
            None
        };
        let gates = services
            .gate
            .list_gates(profile.id)
            .map_err(KernelError::from)?
            .into_iter()
            .map(|gate| AccountGateStatus {
                scope: gate.scope,
                class: gate.class.as_str().to_string(),
                next_at_ms: gate.next_at,
                backoff_until_ms: gate.backoff_until,
                strikes: gate.strikes,
            })
            .collect();
        let runs = ctx.store.list_runs(profile.id, None)?;
        let active_runs = runs
            .into_iter()
            .filter(|run| run.state.is_active())
            .map(account_run_status)
            .collect();
        statuses.push(AccountProfileStatus {
            profile_id: profile.id,
            phone_masked: mask_phone(&profile.phone),
            name: profile.name,
            uid: profile.uid,
            fid: profile.fid,
            session_present: !profile.cookie_blob_enc.is_empty(),
            last_login_at: profile.last_login_at,
            probe,
            gates,
            active_runs,
        });
    }

    Ok(AccountStatus {
        schema_version: AccountStatusVersion,
        selected_profile: requested,
        profiles: statuses,
    })
}

fn account_run_status(run: Run) -> AccountRunStatus {
    AccountRunStatus {
        id: run.id,
        kind: run.kind.as_str().to_string(),
        state: run.state.as_str().to_string(),
        waiting_reason: run.waiting_reason.map(|reason| reason.as_str().to_string()),
        not_before: run.not_before,
        updated_at: run.updated_at,
    }
}

fn doctor_handler<'a>(
    ctx: &'a mut Context,
    registry: &'a Registry,
    args: DoctorArgs,
) -> BoxFuture<'a, Result<Diagnostic, KernelError>> {
    Box::pin(async move { doctor_async(ctx, registry, args).await })
}

async fn doctor_async(
    ctx: &mut Context,
    _registry: &Registry,
    args: DoctorArgs,
) -> Result<Diagnostic, KernelError> {
    let services = crate::services::require_services(ctx)?;
    let now = ctx.now();
    let mut checks = Vec::with_capacity(4);

    checks.push(match ctx.store.check_health() {
        Ok(()) => ok_check("db", "SQLite 可读，schema 版本与程序一致".to_string()),
        Err(err) => {
            let kernel: KernelError = err.into();
            failed_check(
                "db",
                kernel,
                NextStep::Fix {
                    hint: "检查数据目录权限与磁盘空间；schema 过新时升级 xxt".to_string(),
                },
            )
        }
    });

    checks.push(temp_check(ctx, now));
    checks.push(key_check(&services));

    if args.probe {
        checks.push(doctor_probe_check(ctx, &services).await);
    }

    let ok = checks.iter().all(|check| check.ok);
    Ok(Diagnostic {
        schema_version: DiagnosticVersion,
        ok,
        checks,
    })
}

fn ok_check(name: &str, message: String) -> DiagnosticCheck {
    DiagnosticCheck {
        name: name.to_string(),
        ok: true,
        message,
        code: None,
        next: None,
    }
}

fn failed_check(name: &str, err: KernelError, default_next: NextStep) -> DiagnosticCheck {
    let next = err.next().cloned().unwrap_or(default_next);
    DiagnosticCheck {
        name: name.to_string(),
        ok: false,
        message: err.message().to_string(),
        code: Some(err.code()),
        next: Some(next),
    }
}

fn temp_check(ctx: &Context, now: i64) -> DiagnosticCheck {
    let result = (|| -> Result<String, KernelError> {
        ctx.temp
            .ensure()
            .map_err(|err| KernelError::internal(format!("临时目录不可用：{err}")))?;
        let root = ctx.temp.root();
        let suffix = crate::kernel::random_hex(6);
        let path = root.join(format!(".doctor-{}-{now}-{suffix}.tmp", std::process::id()));
        let written = std::fs::write(&path, b"xxt-doctor").and_then(|_| std::fs::read(&path));
        let _ = std::fs::remove_file(&path);
        let bytes =
            written.map_err(|err| KernelError::internal(format!("临时目录读写失败：{err}")))?;
        if bytes != b"xxt-doctor" {
            return Err(KernelError::internal("临时目录读写校验不一致"));
        }
        Ok(format!("临时目录可读写：{}", root.display()))
    })();
    match result {
        Ok(message) => ok_check("temp", message),
        Err(err) => failed_check(
            "temp",
            err,
            NextStep::Fix {
                hint: "检查系统临时目录权限与磁盘空间，或设置可写的 TMPDIR 后重试".to_string(),
            },
        ),
    }
}

fn key_check(services: &RuntimeServices) -> DiagnosticCheck {
    let result = (|| -> Result<String, KernelError> {
        let context = b"xxt.doctor/v1";
        let ciphertext = services
            .secrets
            .encrypt(b"xxt-key-probe", context)
            .map_err(|err| KernelError::internal(format!("主密钥加密自检失败：{err}")))?;
        let plaintext = services
            .secrets
            .decrypt(&ciphertext, context)
            .map_err(|err| KernelError::internal(format!("主密钥解密自检失败：{err}")))?;
        if plaintext != b"xxt-key-probe" {
            return Err(KernelError::internal("主密钥自检明文不一致"));
        }
        Ok("主密钥加解密自检通过".to_string())
    })();
    match result {
        Ok(message) => ok_check("key", message),
        Err(err) => failed_check(
            "key",
            err,
            NextStep::Fix {
                hint: "检查主密钥文件权限与完整性；恢复原主密钥后再重试".to_string(),
            },
        ),
    }
}

async fn doctor_probe_check(ctx: &mut Context, services: &RuntimeServices) -> DiagnosticCheck {
    let requested = ctx.profile_id();
    let target: Result<Profile, KernelError> = match requested {
        Some(id) => match ctx.store.profile(id) {
            Ok(Some(profile)) => Ok(profile),
            Ok(None) => Err(KernelError::new(
                ErrorCode::NotFound,
                format!("找不到 profile：{id}"),
            )),
            Err(err) => Err(err.into()),
        },
        None => {
            if ctx.source() != InvocationSource::Local {
                Err(KernelError::profile_required("account.doctor"))
            } else {
                match ctx.store.list_profiles() {
                    Ok(profiles) if profiles.is_empty() => Err(KernelError::new(
                        ErrorCode::NotFound,
                        "尚未登录任何 profile",
                    )),
                    Ok(mut profiles) if profiles.len() == 1 => Ok(profiles.remove(0)),
                    Ok(_) => Err(KernelError::new(
                        ErrorCode::AmbiguousTarget,
                        "本机有多个 profile，无法确定探测目标",
                    )),
                    Err(err) => Err(err.into()),
                }
            }
        }
    };
    let profile = match target {
        Ok(profile) => profile,
        Err(err) => {
            return failed_check(
                "probe",
                err,
                NextStep::Fix {
                    hint:
                        "运行 xxt login --phone <手机号> 登录，或用 --profile 指定要探测的 profile"
                            .to_string(),
                },
            );
        }
    };
    match services.platform.probe(&mut ctx.store, &profile).await {
        Ok(outcome) if outcome.logged_in => {
            let message = match outcome.name {
                Some(name) => format!("登录态有效（{name}）"),
                None => "登录态有效".to_string(),
            };
            ok_check("probe", message)
        }
        Ok(_) => {
            let err = KernelError::new(ErrorCode::Auth, "登录态已失效，需要重新登录").with_next(
                NextStep::Fix {
                    hint: "运行 xxt login --phone <手机号> 更新会话".to_string(),
                },
            );
            failed_check(
                "probe",
                err,
                NextStep::Fix {
                    hint: "运行 xxt login --phone <手机号> 更新会话".to_string(),
                },
            )
        }
        Err(err) => failed_check(
            "probe",
            err,
            NextStep::Fix {
                hint: "检查网络与平台状态后重新运行 xxt doctor --probe".to_string(),
            },
        ),
    }
}
