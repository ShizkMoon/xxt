//! pack 共享的运行时服务：Gate、密钥、求解链与 Chaoxing Platform。
//!
//! 这些依赖由进程组合根构造一次，经 `Context::with_services` 注入。每个命令仍各自持有
//! 自己的 `Store` 连接（`Context.store`），共享对象只含线程安全的状态（Gate 的闸门表、
//! Secrets 的主密钥、Platform 的会话池）。

use std::sync::Arc;

use crate::chaoxing::Platform;
use crate::kernel::dispatcher::Context;
use crate::kernel::error::KernelError;
use crate::kernel::gate::Gate;
use crate::kernel::secrets::Secrets;
use crate::kernel::solver::SolverChain;

/// 能力包命令可用的共享服务。
pub struct RuntimeServices {
    pub gate: Arc<Gate>,
    pub secrets: Arc<Secrets>,
    pub solvers: Arc<SolverChain>,
    pub platform: Arc<Platform>,
}

impl RuntimeServices {
    pub fn new(
        gate: Arc<Gate>,
        secrets: Arc<Secrets>,
        solvers: Arc<SolverChain>,
        platform: Arc<Platform>,
    ) -> Self {
        Self {
            gate,
            secrets,
            solvers,
            platform,
        }
    }

    /// 生产装配：用真实 HTTP 传输构造 Platform。
    pub fn with_http(
        gate: Arc<Gate>,
        secrets: Arc<Secrets>,
        solvers: Arc<SolverChain>,
    ) -> Result<Self, KernelError> {
        let platform = Platform::http(Arc::clone(&gate), Arc::clone(&secrets))?;
        Ok(Self {
            gate,
            secrets,
            solvers,
            platform: Arc::new(platform),
        })
    }
}

/// 取出类型化的运行时服务；缺少注入或类型不符时返回稳定内部错误。
pub fn require_services(ctx: &Context) -> Result<Arc<RuntimeServices>, KernelError> {
    let handle = ctx.services_handle().ok_or_else(|| {
        KernelError::internal("该命令需要运行时服务：请通过 Context::with_services 注入")
    })?;
    handle
        .downcast::<RuntimeServices>()
        .map_err(|_| KernelError::internal("运行时服务类型不匹配"))
}
