//! 命令层异步化与 pack 注册集成测试。
//!
//! 验证自定义 async 命令可注册进内置注册表、manifest / schema 可见、输入校验先于 handler、
//! handler future 可 `tokio::spawn`（`Send + 'static`）、handler 可修改 `Context`，以及重复
//! 命令 id 在构造期被拒绝。

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Notify;
use xxt::kernel::command::{CommandMeta, TypedCommand};
use xxt::kernel::config::Config;
use xxt::kernel::dispatcher::{CommandRequest, Context, Dispatcher, InvocationSource};
use xxt::kernel::error::ErrorCode;
use xxt::kernel::registry::{Registry, RegistryError};
use xxt::kernel::store::Store;
use xxt::kernel::temp::TempRoot;
use xxt::kernel::FixedClock;
use xxt_core::contract::v2::manifest::{Effect, SchemaPart, Scope};

static NEXT: AtomicU32 = AtomicU32::new(0);

struct TestDir {
    dir: PathBuf,
}

impl TestDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "xxt-kernel-commands-test-{}-{}-{}",
            std::process::id(),
            tag,
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self { dir }
    }

    fn db_path(&self) -> PathBuf {
        self.dir.join("xxt.db")
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct PingArgs {
    #[schemars(length(min = 1))]
    message: String,
}

#[derive(Debug, Serialize, JsonSchema)]
struct PingOut {
    echo: String,
    now: i64,
}

fn ping_meta() -> CommandMeta {
    CommandMeta {
        id: "pack.ping",
        cli: &["pack", "ping"],
        summary: "packs 异步命令：等待放行后回显",
        scope: Scope::Act,
        requires_profile: false,
        effect: Effect::Read,
        idempotent: true,
        durable: false,
        pauses: &[],
    }
}

fn async_ping_command(
    started: Arc<Notify>,
    release: Arc<Notify>,
    calls: Arc<AtomicUsize>,
) -> Box<dyn xxt::kernel::command::Command> {
    Box::new(TypedCommand::new(
        ping_meta(),
        move |ctx, _registry, args: PingArgs| {
            let started = Arc::clone(&started);
            let release = Arc::clone(&release);
            let calls = Arc::clone(&calls);
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                let now = ctx.now();
                // handler 可以修改 Context；调用结束后调用方能看到新状态。
                ctx.clock = Arc::new(FixedClock::new(now + 1));
                started.notify_one();
                release.notified().await;
                Ok(PingOut {
                    echo: args.message,
                    now,
                })
            })
        },
    ))
}

fn noop_meta(id: &'static str, cli: &'static [&'static str]) -> CommandMeta {
    CommandMeta {
        id,
        cli,
        summary: "测试用空命令",
        scope: Scope::Read,
        requires_profile: false,
        effect: Effect::Read,
        idempotent: true,
        durable: false,
        pauses: &[],
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct NoopArgs {}

#[derive(Debug, Serialize, JsonSchema)]
struct NoopOut {
    ok: bool,
}

fn noop_command(meta: CommandMeta) -> Box<dyn xxt::kernel::command::Command> {
    Box::new(TypedCommand::new(
        meta,
        |_ctx, _registry, _args: NoopArgs| Box::pin(async { Ok(NoopOut { ok: true }) }),
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pack_async_command_runs_through_dispatcher_and_is_discoverable() {
    let dir = TestDir::new("async-pack");
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));

    let registry = Registry::builtin_with([async_ping_command(
        started.clone(),
        release.clone(),
        calls.clone(),
    )])
    .unwrap();

    let manifest = registry.manifest();
    let ids: Vec<&str> = manifest
        .commands
        .iter()
        .map(|command| command.id.as_str())
        .collect();
    assert_eq!(ids, vec!["manifest", "pack.ping", "schema"]);

    let row = manifest
        .commands
        .iter()
        .find(|command| command.id == "pack.ping")
        .expect("manifest 包含 pack.ping");
    assert_eq!(row.cli, vec!["pack", "ping"]);
    assert_eq!(row.scope, Scope::Act);
    assert_eq!(row.effect, Effect::Read);
    assert_eq!(row.args.command, "pack.ping");
    assert_eq!(row.args.part, SchemaPart::Args);
    assert_eq!(row.output.command, "pack.ping");
    assert_eq!(row.output.part, SchemaPart::Output);

    let doc = registry.schema("pack.ping").expect("schema 可取");
    assert_eq!(doc.id, "pack.ping");
    assert_eq!(doc.args["additionalProperties"], false);
    assert_eq!(doc.args["properties"]["message"]["minLength"], 1);
    assert_eq!(doc.output["properties"]["echo"]["type"], "string");
    assert_eq!(doc.output["properties"]["now"]["type"], "integer");

    let dispatcher = Dispatcher::new(registry);
    let mut ctx = Context::new(
        Store::open(dir.db_path()).unwrap(),
        TempRoot::new(),
        Arc::new(FixedClock::new(1_000)),
        Config::default(),
    );

    // schema 命令也能查到自定义命令。
    let schema = dispatcher
        .invoke(
            &mut ctx,
            CommandRequest::new(
                "schema",
                json!({ "id": "pack.ping" }),
                InvocationSource::Local,
            ),
        )
        .await
        .unwrap();
    assert_eq!(schema["id"], "pack.ping");
    assert_eq!(schema["args"]["properties"]["message"]["minLength"], 1);

    // 输入校验在 handler 之前生效：缺失、空串、未知字段、类型错误都不进入 handler。
    for invalid in [
        json!({}),
        json!({ "message": "" }),
        json!({ "message": "hi", "extra": true }),
        json!({ "message": 7 }),
    ] {
        let err = dispatcher
            .invoke(
                &mut ctx,
                CommandRequest::new("pack.ping", invalid, InvocationSource::Http),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgs);
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "校验失败的请求不得进入 handler"
    );

    // tokio::spawn 需要 future 为 Send + 'static；handler 在 await 点挂起时任务必须仍存活。
    let dispatcher = Arc::new(dispatcher);
    let task_dispatcher = Arc::clone(&dispatcher);
    let task = tokio::spawn(async move {
        let request = CommandRequest::new(
            "pack.ping",
            json!({ "message": "hello" }),
            InvocationSource::Http,
        );
        let output = task_dispatcher.invoke(&mut ctx, request).await;
        (output, ctx)
    });

    tokio::time::timeout(Duration::from_secs(5), started.notified())
        .await
        .expect("handler 应运行到 await 点");
    assert!(!task.is_finished(), "release 之前 handler 必须挂起在 await");
    release.notify_one();

    let (output, ctx) = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("handler 放行后应完成")
        .expect("任务不得 panic");
    assert_eq!(output.unwrap(), json!({ "echo": "hello", "now": 1000 }));
    assert_eq!(ctx.now(), 1001, "handler 对 Context 的修改应保留");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "只有校验通过的调用进入 handler"
    );
    drop(ctx);
}

#[test]
fn multiple_packs_merge_in_stable_manifest_order() {
    let pack_a = vec![noop_command(noop_meta("pack.alpha", &["pack", "alpha"]))];
    let pack_b = vec![
        noop_command(noop_meta("pack.zeta", &["pack", "zeta"])),
        noop_command(noop_meta("pack.beta", &["pack", "beta"])),
    ];

    let registry = Registry::builtin_with(pack_a.into_iter().chain(pack_b.into_iter())).unwrap();
    let manifest = registry.manifest();
    let ids: Vec<&str> = manifest
        .commands
        .iter()
        .map(|command| command.id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec!["manifest", "pack.alpha", "pack.beta", "pack.zeta", "schema"]
    );
    assert_eq!(registry.len(), 5);

    for id in ["manifest", "pack.alpha", "pack.beta", "pack.zeta", "schema"] {
        let doc = registry
            .schema(id)
            .unwrap_or_else(|| panic!("{id} schema 可取"));
        assert_eq!(doc.id, id);
    }
}

#[test]
fn duplicate_ids_across_builtin_and_packs_are_rejected() {
    let conflict_builtin = vec![noop_command(noop_meta("manifest", &["manifest"]))];
    let err = Registry::builtin_with(conflict_builtin)
        .err()
        .expect("与内置命令重复 id 必须报错");
    assert!(matches!(err, RegistryError::DuplicateId("manifest")));
    assert!(err.to_string().contains("manifest"));

    let pack_a = vec![noop_command(noop_meta("pack.dup", &["pack", "dup"]))];
    let pack_b = vec![noop_command(noop_meta("pack.dup", &["pack", "dup"]))];
    let err = Registry::builtin_with(pack_a.into_iter().chain(pack_b))
        .err()
        .expect("不同 pack 之间重复 id 必须报错");
    assert!(matches!(err, RegistryError::DuplicateId("pack.dup")));
}
