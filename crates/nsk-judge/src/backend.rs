//! 执行后端抽象。
//!
//! 服务层不直接依赖 `nsk-runtime`，而是依赖本 trait。这样做的原因：
//!
//! 1. 接入真实内核之前，整个服务层可以独立编译、独立测试（`mock::MockBackend`）；
//! 2. 内核 API 演进时，只需要改一个 backend 实现，不动协议层与编排层；
//! 3. 强制把“服务层不得绕过 `nsk-policy` 的能力匹配与 fail-closed”这条约束
//!    落在类型上：backend 必须先查能力，再执行。
//!
//! 真实实现（`NskBackend`）的职责，与设计文档 §8.1 对齐：
//! `create` → `start` → `wait`，**任何路径都必须 `cleanup`**。

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::types::{CapabilityState, PlatformCapabilities, SandboxOutcome, SandboxSpec};

/// 装箱 future 别名，避免引入 `async_trait` / `futures`。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// provider 元信息，用于 `/api/version` 与 `/api/config`。
#[derive(Debug, Clone)]
pub struct ProviderInfo {
    /// provider 名称，例如 `linux-bwrap`、`mock`。
    pub name: String,
    /// 平台标识，例如 `linux` / `macos` / `windows`。
    pub platform: String,
    /// 版本。
    pub version: String,
    /// 是否为真实内核实现。stub 后端必须为 `false`，
    /// 避免部署方误以为已在执行真实程序。
    pub real_kernel: bool,
}

/// 执行后端错误。
#[derive(Debug, Clone, thiserror::Error)]
pub enum BackendError {
    /// 需要的能力不可用。
    #[error("capability '{capability}' is {}", state.as_str())]
    CapabilityUnavailable {
        /// 能力键。
        capability: String,
        /// 能力状态。
        state: CapabilityState,
    },
    /// 进程创建失败。
    #[error("failed to spawn sandbox process: {0}")]
    SpawnFailed(String),
    /// 隔离建立失败（fail-closed）。
    #[error("failed to establish isolation: {0}")]
    IsolationFailed(String),
    /// 执行被取消。
    #[error("execution cancelled")]
    Cancelled,
    /// 其它内部错误。
    #[error("backend internal error: {0}")]
    Internal(String),
}

impl BackendError {
    /// 对应的内核状态；用于在无法拿到 `SandboxOutcome` 时仍能给出正确 verdict。
    pub fn status(&self) -> crate::types::SandboxStatus {
        use crate::types::SandboxStatus;
        match self {
            Self::CapabilityUnavailable { .. } => SandboxStatus::ResourceLimitUnavailable,
            Self::SpawnFailed(_) => SandboxStatus::SpawnFailed,
            Self::IsolationFailed(_) => SandboxStatus::IsolationFailed,
            Self::Cancelled => SandboxStatus::Cancelled,
            Self::Internal(_) => SandboxStatus::InternalError,
        }
    }
}

/// 取消信号。
///
/// 两层用途：
///
/// 1. 单次执行：服务层超时 / 客户端断开时置位，后端把它映射到
///    `SandboxManager::cancel`；
/// 2. 服务级：进程收到 `SIGTERM` 时由一个**父令牌**统一取消所有在途执行
///    （[`CancelToken::child_of`] 派生），这样关停不需要维护"在途请求表"，
///    也不会漏掉在取消与关停之间新起来的请求。
#[derive(Debug, Clone, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
    /// 父令牌：任一祖先被取消，本令牌即视为已取消。
    parent: Option<Arc<CancelToken>>,
}

impl CancelToken {
    /// 新建未取消信号。
    pub fn new() -> Self {
        Self::default()
    }

    /// 派生一个共享同一标志的句柄。
    pub fn handle(&self) -> Self {
        Self {
            flag: Arc::clone(&self.flag),
            parent: self.parent.clone(),
        }
    }

    /// 派生一个"父令牌被取消时我也取消"的独立令牌。
    ///
    /// 自己的 [`CancelToken::cancel`] 只影响自己，不会反向取消父令牌——
    /// 一次请求的业务取消绝不能让整个服务停摆。
    pub fn child_of(parent: &CancelToken) -> Self {
        Self {
            flag: Arc::new(AtomicBool::new(false)),
            parent: Some(Arc::new(parent.clone())),
        }
    }

    /// 触发取消（幂等）。
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    /// 是否已取消（含父令牌）。
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
            || self
                .parent
                .as_deref()
                .is_some_and(CancelToken::is_cancelled)
    }
}

/// 执行后端。
pub trait ExecutorBackend: Send + Sync + 'static {
    /// provider 元信息。
    fn provider_info(&self) -> ProviderInfo;

    /// 平台能力快照。服务启动时缓存一次即可，实现方自行保证廉价。
    fn capabilities(&self) -> PlatformCapabilities;

    /// 执行一次沙箱。
    ///
    /// 实现约定：
    ///
    /// - `spec.copy_in` 已经是物化后的字节，直接写入工作区；
    /// - `spec.copy_out` 里的每条路径都要从工作区读回并放进
    ///   [`SandboxOutcome::files`]，读不到的路径不要伪造空内容；
    /// - 无论成功、失败还是取消，返回前必须回收沙箱资源（`cleanup`）；
    /// - 不得为了“跑通”而静默降级隔离级别。
    fn execute<'a>(
        &'a self,
        spec: SandboxSpec,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<SandboxOutcome, BackendError>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_cancellation_propagates_to_children() {
        let service = CancelToken::new();
        let run = CancelToken::child_of(&service);
        let backend_view = run.handle();

        assert!(!run.is_cancelled());
        service.cancel();
        // 关停路径：父令牌置位后，后端手里的句柄立刻可见。
        assert!(run.is_cancelled());
        assert!(backend_view.is_cancelled());
    }

    #[test]
    fn child_cancellation_does_not_touch_the_parent() {
        let service = CancelToken::new();
        let other = CancelToken::child_of(&service);

        let run = CancelToken::child_of(&service);
        run.cancel();

        assert!(run.is_cancelled());
        assert!(!service.is_cancelled());
        // 一次请求的业务取消不能让同服务的其它请求一起停摆。
        assert!(!other.is_cancelled());
    }
}
