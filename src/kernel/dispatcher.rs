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

pub struct Context {
    pub store: Store,
    pub temp: TempRoot,
    pub clock: Arc<dyn Clock>,
    pub config: Config,
    pub services: Option<Arc<RuntimeServices>>,
    profile_id: Option<i64>,
    source: InvocationSource,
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

    pub fn with_services(mut self, services: Arc<RuntimeServices>) -> Self {
        self.services = Some(services);
        self
    }

    pub fn with_waiter(mut self, waiter: Arc<dyn Waiter>) -> Self {
        self.waiter = Some(waiter);
        self
    }

    pub fn waiter(&self) -> Arc<dyn Waiter> {
        self.waiter.clone().unwrap_or_else(|| Arc::new(TokioWaiter))
    }

    pub fn now(&self) -> i64 {
        self.clock.now_unix()
    }

    pub fn profile_id(&self) -> Option<i64> {
        self.profile_id
    }

    pub fn source(&self) -> InvocationSource {
        self.source
    }

    pub fn require_services(&self) -> Result<Arc<RuntimeServices>, KernelError> {
        self.services.clone().ok_or_else(|| {
            KernelError::internal("该命令需要运行时服务：请通过 Context::with_services 注入")
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InvocationSource {
    Local,
    Http,
    Agent,
}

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

pub struct Dispatcher {
    registry: Registry,
}

impl Dispatcher {
    pub fn new(registry: Registry) -> Self {
        Self { registry }
    }

    pub fn builtin() -> Result<Self, RegistryError> {
        Registry::builtin().map(Self::new)
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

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
    use super::*;
    use crate::kernel::command::{BoxFuture, CommandMeta, Handler, TypedCommand};
    use crate::kernel::error::{ErrorCode, NextStep};
    use crate::kernel::FixedClock;
    use schemars::JsonSchema;
    use serde::{Deserialize, Serialize};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
    use std::sync::Arc;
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
                "xxt-dispatch-{}-{tag}-{}",
                std::process::id(),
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
        async fn call(
            &mut self,
            dispatcher: &Dispatcher,
            command: &str,
            args: Value,
            source: InvocationSource,
        ) -> Result<Value, KernelError> {
            dispatcher
                .invoke(&mut self.ctx, CommandRequest::new(command, args, source))
                .await
        }
    }
    impl Drop for TestEnv {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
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
    fn echo_dispatcher(handler: Handler<RangeArgs, EchoOut>) -> Dispatcher {
        let meta = CommandMeta {
            id: "echo",
            cli: &["echo"],
            summary: "测试命令",
            scope: Scope::Act,
            requires_profile: false,
            effect: Effect::Write,
            idempotent: false,
            durable: false,
            pauses: &[],
        };
        Dispatcher::new(
            Registry::from_commands(vec![Box::new(TypedCommand::from_handler(meta, handler))])
                .unwrap(),
        )
    }
    #[tokio::test]
    async fn validation_rejects_before_handler_and_redacts_values() {
        RANGE_CALLS.store(0, Ordering::SeqCst);
        fn counting<'a>(
            _: &'a mut Context,
            _: &'a Registry,
            args: RangeArgs,
        ) -> BoxFuture<'a, Result<EchoOut, KernelError>> {
            RANGE_CALLS.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move { Ok(EchoOut { n: args.n }) })
        }
        let dispatcher = echo_dispatcher(Arc::new(counting));
        let mut env = TestEnv::new("validation");
        let ok = env
            .call(
                &dispatcher,
                "echo",
                json!({ "n": 7 }),
                InvocationSource::Agent,
            )
            .await
            .unwrap();
        assert_eq!(ok, json!({ "n": 7 }));
        let too_large = env
            .call(
                &dispatcher,
                "echo",
                json!({ "n": 11 }),
                InvocationSource::Local,
            )
            .await
            .unwrap_err();
        assert_eq!(too_large.code(), ErrorCode::InvalidArgs);
        assert_eq!(too_large.details().unwrap()[0]["path"], "/n");
        for bad in [json!({ "n": "7" }), json!({ "n": 7, "x": true })] {
            assert_eq!(
                env.call(&dispatcher, "echo", bad, InvocationSource::Local)
                    .await
                    .unwrap_err()
                    .code(),
                ErrorCode::InvalidArgs
            );
        }
        assert_eq!(
            RANGE_CALLS.load(Ordering::SeqCst),
            1,
            "校验失败的请求不得进入 handler"
        );
        let builtin = Dispatcher::builtin().unwrap();
        let err = env
            .call(
                &builtin,
                "manifest",
                json!({ "bogus": 1 }),
                InvocationSource::Local,
            )
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.exit_code(), err.http_status()),
            (ErrorCode::InvalidArgs, 2, 400)
        );
        assert_eq!(err.details().unwrap()[0]["path"], "");
        let err = env
            .call(
                &builtin,
                "schema",
                json!({ "id": "manifest", "password": "hunter2" }),
                InvocationSource::Local,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgs);
        assert!(
            !serde_json::to_string(&err.envelope())
                .unwrap()
                .contains("hunter2"),
            "错误不得回显参数值"
        );
        let err = env
            .call(&builtin, "nope", json!({}), InvocationSource::Local)
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.exit_code(), err.http_status()),
            (ErrorCode::UnknownCommand, 2, 404)
        );
        assert!(matches!(err.next(), Some(NextStep::Fix { .. })));
        let err = env
            .call(&builtin, "schema", json!({}), InvocationSource::Agent)
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::InvalidArgs);
        let err = env
            .call(
                &builtin,
                "schema",
                json!({ "id": "nope" }),
                InvocationSource::Agent,
            )
            .await
            .unwrap_err();
        assert_eq!(err.code(), ErrorCode::UnknownCommand);
        assert!(err.message().contains("nope"));
    }
}
