//! 桩后端（stub backend）。
//!
//! **它不执行任何真实程序**，只按脚本返回确定的结果。存在的意义：
//!
//! - 让服务层在没有 NSK 的机器上可以编译、可以跑集成测试；
//! - 让协议、映射、错误码、并发与文件缓存这些纯服务层逻辑先被锁定；
//! - 作为一个“能力可编程”的后端，用来测试 fail-closed 与能力降级路径。
//!
//! 真实内核接入后，`nsk-server` 的默认后端应切换为 `NskBackend`，
//! 本桩仅用于测试。`ProviderInfo::real_kernel` 为 `false` 就是为了让
//! `/api/version` 能诚实地暴露这一点。

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::backend::{BackendError, BoxFuture, CancelToken, ExecutorBackend, ProviderInfo};
use crate::types::{
    capability, CapabilityState, PlatformCapabilities, SandboxOutcome, SandboxSpec, SandboxStatus,
};

/// 脚本化的执行结果。
#[derive(Debug, Clone)]
pub enum MockOutcome {
    /// 正常结束，按 `copy_out` 生成模拟文件。
    Success,
    /// 返回指定终态。
    Status(SandboxStatus),
    /// 直接返回后端错误（模拟创建/隔离失败）。
    Failure(BackendError),
}

/// 桩后端。
#[derive(Clone)]
pub struct MockBackend {
    info: ProviderInfo,
    capabilities: PlatformCapabilities,
    scripted: Arc<Mutex<VecDeque<MockOutcome>>>,
    last_spec: Arc<Mutex<Option<SandboxSpec>>>,
    latency: Duration,
}

impl Default for MockBackend {
    fn default() -> Self {
        Self::all_available()
    }
}

impl MockBackend {
    /// 所有能力都声明为 available 的桩。
    pub fn all_available() -> Self {
        let mut caps = BTreeMap::new();
        for key in [
            capability::ISOLATION_PROCESS,
            capability::ISOLATION_FILESYSTEM,
            capability::ISOLATION_NETWORK,
            capability::ISOLATION_IPC,
            capability::ISOLATION_UTS,
            capability::SECURITY_NO_NEW_PRIVILEGES,
            capability::LIMIT_CPU_TIME,
            capability::LIMIT_MEMORY,
            capability::LIMIT_PROCESSES,
            capability::LIMIT_DISK,
            capability::LIMIT_OUTPUT,
            capability::LIFECYCLE_CANCEL,
        ] {
            caps.insert(key.to_string(), CapabilityState::Available);
        }

        Self {
            info: ProviderInfo {
                name: "mock".to_string(),
                platform: std::env::consts::OS.to_string(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                real_kernel: false,
            },
            capabilities: PlatformCapabilities::new("mock", std::env::consts::OS, caps),
            scripted: Arc::new(Mutex::new(VecDeque::new())),
            last_spec: Arc::new(Mutex::new(None)),
            latency: Duration::ZERO,
        }
    }

    /// 覆盖某个能力的状态，用于构造 fail-closed 场景。
    pub fn with_capability(mut self, key: &str, state: CapabilityState) -> Self {
        self.capabilities
            .capabilities
            .insert(key.to_string(), state);
        self
    }

    /// 设置模拟执行耗时。
    pub fn with_latency(mut self, latency: Duration) -> Self {
        self.latency = latency;
        self
    }

    /// 最近一次执行的 spec（便于测试断言 copyIn 是否被物化）。
    pub fn last_spec(&self) -> Option<SandboxSpec> {
        self.last_spec
            .lock()
            .expect("mock spec slot poisoned")
            .clone()
    }

    /// 追加一个脚本结果（FIFO）。
    pub fn push(&self, outcome: MockOutcome) -> &Self {
        self.scripted
            .lock()
            .expect("mock queue poisoned")
            .push_back(outcome);
        self
    }
}

impl ExecutorBackend for MockBackend {
    fn provider_info(&self) -> ProviderInfo {
        self.info.clone()
    }

    fn capabilities(&self) -> PlatformCapabilities {
        self.capabilities.clone()
    }

    fn execute<'a>(
        &'a self,
        spec: SandboxSpec,
        cancel: CancelToken,
    ) -> BoxFuture<'a, Result<SandboxOutcome, BackendError>> {
        Box::pin(async move {
            *self.last_spec.lock().expect("mock spec slot poisoned") = Some(spec.clone());

            if !self.latency.is_zero() {
                tokio::time::sleep(self.latency).await;
            }
            if cancel.is_cancelled() {
                return Err(BackendError::Cancelled);
            }

            // 显式块，确保 MutexGuard 不跨 await 存活。
            let next = {
                let mut queue = self.scripted.lock().expect("mock queue poisoned");
                queue.pop_front()
            };

            match next.unwrap_or(MockOutcome::Success) {
                MockOutcome::Success => Ok(simulate_success(&spec)),
                MockOutcome::Status(status) => {
                    let mut outcome = SandboxOutcome::new(status, None);
                    outcome.wall_time_ns = 1_000;
                    outcome.diagnostics.push(crate::types::Diagnostic::new(
                        "NSK-MOCK",
                        format!("mock backend reported {}", status.as_str()),
                    ));
                    Ok(outcome)
                }
                MockOutcome::Failure(err) => Err(err),
            }
        })
    }
}

fn simulate_success(spec: &SandboxSpec) -> SandboxOutcome {
    let stdin = match &spec.stdin {
        crate::types::StdinSpec::Closed => Vec::new(),
        crate::types::StdinSpec::Bytes(bytes) => bytes.clone(),
    };

    let mut files = BTreeMap::new();
    for name in &spec.copy_out {
        let content = match name.as_str() {
            "stdout" => stdin.clone(),
            "stderr" => Vec::new(),
            other => format!("mock:{other}\n").into_bytes(),
        };
        files.insert(name.clone(), content);
    }

    SandboxOutcome {
        status: SandboxStatus::Success,
        exit_status: Some(0),
        cpu_time_ns: 1_000_000,
        wall_time_ns: 1_200_000,
        memory_peak_bytes: 1024 * 1024,
        files,
        diagnostics: Vec::new(),
    }
}
