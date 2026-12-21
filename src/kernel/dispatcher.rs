//! 命令分发：CLI、HTTP、Agent 共用的唯一调用入口（设计 §4.2 规则 6、§5.6）。
//!
//! `Dispatcher::invoke` 接收 `CommandRequest`（profile、命令 id、JSON 参数、调用来源），
//! 按注册表做输入 schema 校验（类型 / 必填 / 未知字段 / 范围），再调用已注册的类型化
//! handler，输出 JSON `Value`。失败统一为 [`KernelError`]（稳定错误码 + 类别 + HTTP / 退出码
//! 映射）。所有依赖由 [`Context`] 显式持有，不使用全局可变状态。

use std::sync::Arc;

use serde_json::{json, Value};

use crate::kernel::config::Config;
use crate::kernel::error::KernelError;
use crate::kernel::registry::{Registry, RegistryError};
use crate::kernel::services::RuntimeServices;
use crate::kernel::store::Store;
use crate::kernel::temp::TempRoot;
use crate::kernel::waiter::{TokioWaiter, Waiter};
use crate::kernel::Clock;

/// 一次调用可用的显式依赖。每个请求 / 线程各自持有一份（`Store` 是单连接），共享的只读
/// 状态（`Config`、`Clock`）按引用计数共享。
pub struct Context {
    pub store: Store,
    pub temp: TempRoot,
    pub clock: Arc<dyn Clock>,
    pub config: Config,
    /// 共享运行时服务；内置命令不需要，能力包命令通过 [`Context::require_services`] 取用。
    pub services: Option<Arc<RuntimeServices>>,
    /// 本次调用的已解析 profile（由 dispatcher 从 `CommandRequest` 写入）。
    profile_id: Option<i64>,
    /// 本次调用来源（由 dispatcher 从 `CommandRequest` 写入；默认 `Local`）。
    source: InvocationSource,
    /// 可选的等待器注入（`events wait` 长轮询等）；未注入时用真 sleep。
    waiter: Option<Arc<dyn Waiter>>,
}

impl Context {
    pub fn new(store: Store, temp: TempRoot, clock: Arc<dyn Clock>, config: Config) -> Self {
        Self {
            store,
            temp,
            clock,
            config,
            services: None,
            profile_id: None,
            source: InvocationSource::Local,
            waiter: None,
        }
    }

    /// 注入共享服务（组合根调用）。
    pub fn with_services(mut self, services: Arc<RuntimeServices>) -> Self {
        self.services = Some(services);
        self
    }

    /// 注入等待器（测试用假时钟等）。
    pub fn with_waiter(mut self, waiter: Arc<dyn Waiter>) -> Self {
        self.waiter = Some(waiter);
        self
    }

    /// 取本次调用的等待器；未注入时返回真实 sleep 实现。
    pub fn waiter(&self) -> Arc<dyn Waiter> {
        self.waiter.clone().unwrap_or_else(|| Arc::new(TokioWaiter))
    }

    /// 当前 Unix 整秒（经注入的 `Clock`）。
    pub fn now(&self) -> i64 {
        self.clock.now_unix()
    }

    /// 本次调用的已解析 profile id。
    pub fn profile_id(&self) -> Option<i64> {
        self.profile_id
    }

    /// 本次调用来源。
    pub fn source(&self) -> InvocationSource {
        self.source
    }

    /// 取共享服务；未注入时返回内部错误（组合根漏装配）。
    pub fn require_services(&self) -> Result<Arc<RuntimeServices>, KernelError> {
        self.services.clone().ok_or_else(|| {
            KernelError::internal("该命令需要运行时服务：请通过 Context::with_services 注入")
        })
    }
}

/// 调用来源：本机 CLI、HTTP `/v1` 或 Agent runner。来源只用于后续审计 / 限流，不改变命令语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InvocationSource {
    Local,
    Http,
    Agent,
}

/// 一次命令调用请求。`profile_id` 是已解析的 profile id（§5.6：解析结果写入调用上下文）；
/// 需要 profile 的命令缺它为 `ProfileRequired`。
#[derive(Debug, Clone, PartialEq)]
pub struct CommandRequest {
    pub profile_id: Option<i64>,
    pub command: String,
    pub args: Value,
    pub source: InvocationSource,
}

impl CommandRequest {
    pub fn new(command: impl Into<String>, args: Value, source: InvocationSource) -> Self {
        Self {
            profile_id: None,
            command: command.into(),
            args,
            source,
        }
    }

    pub fn with_profile(mut self, profile_id: i64) -> Self {
        self.profile_id = Some(profile_id);
        self
    }
}

/// 分发器：持有只读命令注册表。
pub struct Dispatcher {
    registry: Registry,
}

impl Dispatcher {
    pub fn new(registry: Registry) -> Self {
        Self { registry }
    }

    /// 只含内置命令的分发器。
    pub fn builtin() -> Result<Self, RegistryError> {
        Registry::builtin().map(Self::new)
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// 校验并异步执行一条命令。返回的 future 是 `Send`，可直接交给 `tokio::spawn` 或 HTTP 服务。
    pub async fn invoke(
        &self,
        ctx: &mut Context,
        request: CommandRequest,
    ) -> Result<Value, KernelError> {
        let entry = self
            .registry
            .entry(&request.command)
            .ok_or_else(|| KernelError::unknown_command(&request.command))?;
        let spec = entry.command.spec();

        if let Some(profile_id) = request.profile_id {
            if profile_id <= 0 {
                return Err(KernelError::invalid_args(format!(
                    "profile_id 必须为正整数：{profile_id}"
                )));
            }
        }
        if spec.meta().requires_profile && request.profile_id.is_none() {
            return Err(KernelError::profile_required(spec.id()));
        }

        let errors: Vec<_> = entry.args_validator.iter_errors(&request.args).collect();
        if let Some(first) = errors.first() {
            // masked() 用占位符替换失败处的实参值：参数里即使带密码 / 令牌也不会进错误文本。
            let message = format!("参数不符合 {} 的输入 schema：{}", spec.id(), first.masked());
            let details: Vec<Value> = errors
                .iter()
                .map(|err| {
                    json!({
                        "path": err.instance_path().to_string(),
                        "message": err.masked().to_string(),
                    })
                })
                .collect();
            return Err(KernelError::invalid_args(message).with_details(Value::Array(details)));
        }

        let previous_profile = ctx.profile_id;
        let previous_source = ctx.source;
        ctx.profile_id = request.profile_id;
        ctx.source = request.source;
        let outcome = entry
            .command
            .invoke(ctx, &self.registry, request.args)
            .await;
        ctx.profile_id = previous_profile;
        ctx.source = previous_source;
        outcome
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

    use schemars::JsonSchema;
    use serde::{Deserialize, Serialize};

    use super::*;
    use crate::kernel::command::{CommandMeta, TypedCommand};
    use crate::kernel::error::ErrorCode;
    use crate::kernel::error::NextStep;
    use crate::kernel::FixedClock;
    use xxt_core::contract::v2::manifest::{Effect, Scope};

    static NEXT: AtomicU32 = AtomicU32::new(0);
    static RANGE_CALLS: AtomicUsize = AtomicUsize::new(0);

    struct TestEnv {
        ctx: Context,
        dir: PathBuf,
    }

    impl TestEnv {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "xxt-kernel-dispatcher-{}-{}-{}",
                std::process::id(),
                tag,
                NEXT.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let store = Store::open(dir.join("xxt.db")).unwrap();
            let ctx = Context::new(
                store,
                TempRoot::new(),
                Arc::new(FixedClock::new(1_000)),
                Config::default(),
            );
            Self { ctx, dir }
        }
    }

    impl Drop for TestEnv {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn builtin() -> (Dispatcher, TestEnv) {
        (Dispatcher::builtin().unwrap(), TestEnv::new("builtin"))
    }

    #[tokio::test]
    async fn manifest_and_schema_commands_work_end_to_end() {
        let (dispatcher, mut env) = builtin();

        let manifest = dispatcher
            .invoke(
                &mut env.ctx,
                CommandRequest::new("manifest", json!({}), InvocationSource::Local),
            )
            .await
            .unwrap();
        assert_eq!(manifest["schema_version"], "xxt.manifest/v1");
        let commands = manifest["commands"].as_array().unwrap();
        let ids: Vec<&str> = commands
            .iter()
            .map(|row| row["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["manifest", "schema"]);

        let row = &commands[1];
        assert_eq!(row["cli"], json!(["schema"]));
        assert_eq!(row["scope"], "read");
        assert_eq!(row["effect"], "read");
        assert_eq!(row["requires_profile"], false);
        assert_eq!(row["idempotent"], true);
        assert_eq!(row["durable"], false);
        assert_eq!(row["pauses"], json!([]));
        assert_eq!(row["args"], json!({ "command": "schema", "part": "args" }));
        assert_eq!(
            row["output"],
            json!({ "command": "schema", "part": "output" })
        );

        let doc = dispatcher
            .invoke(
                &mut env.ctx,
                CommandRequest::new("schema", json!({ "id": "schema" }), InvocationSource::Http),
            )
            .await
            .unwrap();
        assert_eq!(doc["schema_version"], "xxt.schema/v1");
        assert_eq!(doc["id"], "schema");
        assert_eq!(doc["args"]["type"], "object");
        assert_eq!(
            doc["output"]["properties"]["schema_version"]["const"],
            "xxt.schema/v1"
        );
    }

    #[tokio::test]
    async fn unknown_command_and_unknown_schema_id_return_stable_errors() {
        let (dispatcher, mut env) = builtin();

        let err = dispatcher
            .invoke(
                &mut env.ctx,
                CommandRequest::new("nope", json!({}), InvocationSource::Local),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::UnknownCommand);
        assert_eq!(err.exit_code(), 2);
        assert_eq!(err.http_status(), 404);
        assert!(matches!(err.next(), Some(NextStep::Fix { .. })));

        let err = dispatcher
            .invoke(
                &mut env.ctx,
                CommandRequest::new("schema", json!({ "id": "nope" }), InvocationSource::Agent),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::UnknownCommand);
        assert_eq!(err.http_status(), 404);
        assert!(err.message().contains("nope"));
    }

    #[tokio::test]
    async fn invalid_arguments_are_rejected_before_the_handler_without_echoing_values() {
        let (dispatcher, mut env) = builtin();

        // manifest 不接受任何参数。
        let err = dispatcher
            .invoke(
                &mut env.ctx,
                CommandRequest::new("manifest", json!({ "bogus": 1 }), InvocationSource::Local),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgs);
        assert_eq!(err.exit_code(), 2);
        assert_eq!(err.http_status(), 400);
        let details = err.details().unwrap();
        assert_eq!(details[0]["path"], "");

        // id 为空被 minLength 拒收；未知字段被 deny_unknown_fields 拒收。
        let err = dispatcher
            .invoke(
                &mut env.ctx,
                CommandRequest::new("schema", json!({ "id": "" }), InvocationSource::Local),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgs);

        let err = dispatcher
            .invoke(
                &mut env.ctx,
                CommandRequest::new(
                    "schema",
                    json!({ "id": "manifest", "password": "hunter2" }),
                    InvocationSource::Local,
                ),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgs);
        let rendered = serde_json::to_string(&err.envelope()).unwrap();
        assert!(
            !rendered.contains("hunter2"),
            "错误不得回显参数值：{rendered}"
        );
    }

    #[derive(Debug, Deserialize, JsonSchema)]
    #[serde(deny_unknown_fields)]
    struct RangeArgs {
        #[schemars(range(min = 1, max = 10))]
        n: u32,
    }

    #[derive(Debug, Serialize, JsonSchema)]
    struct EchoOut {
        n: u32,
    }

    async fn echo_handler_async(
        _ctx: &mut Context,
        _registry: &Registry,
        args: RangeArgs,
    ) -> Result<EchoOut, KernelError> {
        Ok(EchoOut { n: args.n })
    }

    fn echo_handler<'a>(
        ctx: &'a mut Context,
        registry: &'a Registry,
        args: RangeArgs,
    ) -> crate::kernel::command::BoxFuture<'a, Result<EchoOut, KernelError>> {
        Box::pin(echo_handler_async(ctx, registry, args))
    }

    async fn counting_echo_handler_async(
        _ctx: &mut Context,
        _registry: &Registry,
        args: RangeArgs,
    ) -> Result<EchoOut, KernelError> {
        RANGE_CALLS.fetch_add(1, Ordering::SeqCst);
        Ok(EchoOut { n: args.n })
    }

    fn counting_echo_handler<'a>(
        ctx: &'a mut Context,
        registry: &'a Registry,
        args: RangeArgs,
    ) -> crate::kernel::command::BoxFuture<'a, Result<EchoOut, KernelError>> {
        Box::pin(counting_echo_handler_async(ctx, registry, args))
    }

    fn echo_dispatcher(requires_profile: bool) -> Dispatcher {
        echo_dispatcher_with(requires_profile, Arc::new(echo_handler))
    }

    fn echo_dispatcher_with(
        requires_profile: bool,
        handler: crate::kernel::command::Handler<RangeArgs, EchoOut>,
    ) -> Dispatcher {
        let meta = CommandMeta {
            id: "echo",
            cli: &["echo"],
            summary: "测试命令",
            scope: Scope::Act,
            requires_profile,
            effect: Effect::Write,
            idempotent: false,
            durable: false,
            pauses: &[],
        };
        let registry =
            Registry::from_commands(vec![Box::new(TypedCommand::from_handler(meta, handler))])
                .unwrap();
        Dispatcher::new(registry)
    }

    #[tokio::test]
    async fn schema_validation_enforces_types_ranges_and_unknown_fields_before_handler() {
        RANGE_CALLS.store(0, Ordering::SeqCst);
        let dispatcher = echo_dispatcher_with(false, Arc::new(counting_echo_handler));
        let mut env = TestEnv::new("range");

        let ok = dispatcher
            .invoke(
                &mut env.ctx,
                CommandRequest::new("echo", json!({ "n": 7 }), InvocationSource::Agent),
            )
            .await
            .unwrap();
        assert_eq!(ok, json!({ "n": 7 }));

        let too_large = dispatcher
            .invoke(
                &mut env.ctx,
                CommandRequest::new("echo", json!({ "n": 11 }), InvocationSource::Local),
            )
            .await
            .unwrap_err();
        assert_eq!(too_large.code(), ErrorCode::InvalidArgs);
        assert_eq!(too_large.details().unwrap()[0]["path"], "/n");

        let wrong_type = dispatcher
            .invoke(
                &mut env.ctx,
                CommandRequest::new("echo", json!({ "n": "7" }), InvocationSource::Local),
            )
            .await
            .unwrap_err();
        assert_eq!(wrong_type.code(), ErrorCode::InvalidArgs);

        let unknown = dispatcher
            .invoke(
                &mut env.ctx,
                CommandRequest::new(
                    "echo",
                    json!({ "n": 7, "x": true }),
                    InvocationSource::Local,
                ),
            )
            .await
            .unwrap_err();
        assert_eq!(unknown.code(), ErrorCode::InvalidArgs);

        assert_eq!(
            RANGE_CALLS.load(Ordering::SeqCst),
            1,
            "校验失败的请求不得进入 handler"
        );
    }

    #[tokio::test]
    async fn profile_requirement_is_enforced_for_all_sources() {
        let dispatcher = echo_dispatcher(true);
        let mut env = TestEnv::new("profile");

        for source in [
            InvocationSource::Local,
            InvocationSource::Http,
            InvocationSource::Agent,
        ] {
            let err = dispatcher
                .invoke(
                    &mut env.ctx,
                    CommandRequest::new("echo", json!({ "n": 1 }), source),
                )
                .await
                .unwrap_err();
            assert_eq!(err.code(), ErrorCode::ProfileRequired);
            assert_eq!(err.http_status(), 400);
            assert_eq!(err.exit_code(), 2);
        }

        let bad_profile = dispatcher
            .invoke(
                &mut env.ctx,
                CommandRequest::new("echo", json!({ "n": 1 }), InvocationSource::Http)
                    .with_profile(0),
            )
            .await
            .unwrap_err();
        assert_eq!(bad_profile.code(), ErrorCode::InvalidArgs);

        for source in [
            InvocationSource::Local,
            InvocationSource::Http,
            InvocationSource::Agent,
        ] {
            let ok = dispatcher
                .invoke(
                    &mut env.ctx,
                    CommandRequest::new("echo", json!({ "n": 2 }), source).with_profile(5),
                )
                .await
                .unwrap();
            assert_eq!(ok, json!({ "n": 2 }));
        }
        assert_eq!(env.ctx.now(), 1_000);
    }
}
