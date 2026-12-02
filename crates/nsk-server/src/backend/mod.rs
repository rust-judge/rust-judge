//! 执行后端实现。
//!
//! 协议与编排层只认 `nsk_judge::backend::ExecutorBackend` 这一个 trait，
//! 具体实现在这里落地：
//!
//! | 实现 | 位置 | 说明 |
//! | --- | --- | --- |
//! | 桩后端 | `nsk_judge::mock::MockBackend` | 脚本化结果，不执行程序；服务层测试用 |
//! | 真实内核 | [`nsk::NskBackend`] | 包一层 `nsk-runtime`，真正执行受限程序 |
//!
//! 桩后端留在 `nsk-judge` 里是有意的：它不需要内核依赖，因此协议层与编排层
//! 在没有 NSK 的机器上依然可编译、可测试。
//!
//! ## 选择机制（P0-4）
//!
//! 默认 `nsk`；`mock` 必须显式选。除了"内核不可用时启动失败"，还有一道更容易
//! 漏掉的守门：[`ensure_backend_is_honest`] 检查 `NSK_BACKEND=nsk` 拿到的确实是
//! 真实 provider——内核自带的 mock provider 会成功装配、能力也"看起来可用"，
//! 但它不建立任何隔离。那种情况下继续启动就是**静默降级**，正是设计稿
//! §9「严禁为了跑通而静默降级」禁止的形态。

pub mod nsk;

use std::collections::BTreeMap;

pub use nsk::{NskBackend, NskBackendConfig, WarmupOutcome, WarmupReport};

use nsk_judge::backend::ProviderInfo;
use nsk_judge::types::{CapabilityState, PlatformCapabilities};

use crate::config::BackendKind;

/// 后端选择与实测 provider 不一致。
///
/// 只有一种情形：显式要求真实内核，装配出来的却是桩 provider。
/// 这是启动期的硬失败，**不允许**降级成"带 WARN 继续跑"。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BackendSelectionError {
    /// `nsk` 后端装配出了内核的桩 provider。
    #[error(
        "backend 'nsk' resolved to the kernel's stub provider '{provider}': it assembles and \
         reports capabilities, but executes nothing. Refusing to start, because that would be a \
         silent downgrade (design §9). Use NSK_BACKEND=mock if scripted results are really what \
         you want"
    )]
    StubKernelProvider {
        /// 内核实际给出的 provider 名（通常是 `mock`）。
        provider: String,
    },
}

/// 启动守门：请求的后端与实际 provider 的诚实性必须一致。
///
/// - `nsk` + 真实 provider → 通过；
/// - `nsk` + 桩 provider → [`BackendSelectionError::StubKernelProvider`]；
/// - `mock` → 通过（桩后端本来就明确宣称自己不执行程序）。
pub fn ensure_backend_is_honest(
    kind: BackendKind,
    provider: &ProviderInfo,
) -> Result<(), BackendSelectionError> {
    match kind {
        BackendKind::Mock => Ok(()),
        BackendKind::Nsk if provider.real_kernel => Ok(()),
        BackendKind::Nsk => Err(BackendSelectionError::StubKernelProvider {
            provider: provider.name.clone(),
        }),
    }
}

/// 能力摘要：启动日志的一行统计 + 退化清单。
///
/// `PlatformCapabilities` 本身是逐键的 `BTreeMap`，直接打日志看不出"这台机器
/// 到底能不能用于生产"。摘要把三元状态压成可被日志检索的计数，同时保留
/// 退化键的完整清单——**不丢失任何键**，压缩只发生在计数维度。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CapabilitySummary {
    /// 能力键总数。
    pub total: usize,
    /// `available` 的数量。
    pub available: usize,
    /// `failed` 的数量（有机制但当前用不上）。
    pub failed: usize,
    /// `unsupported` 的数量（平台没有这个机制）。
    pub unsupported: usize,
    /// 非 `available` 的键，`key=state` 形式，按 key 升序。
    pub degraded: Vec<String>,
}

impl CapabilitySummary {
    /// 统计一份能力快照。
    pub fn of(capabilities: &PlatformCapabilities) -> Self {
        Self::from_map(&capabilities.capabilities)
    }

    /// 从键值表统计（便于单测不构造整个 `PlatformCapabilities`）。
    pub fn from_map(map: &BTreeMap<String, CapabilityState>) -> Self {
        let mut summary = Self {
            total: map.len(),
            ..Self::default()
        };
        for (key, state) in map {
            match state {
                CapabilityState::Available => summary.available += 1,
                CapabilityState::Failed => summary.failed += 1,
                CapabilityState::Unsupported => summary.unsupported += 1,
            }
            if *state != CapabilityState::Available {
                summary.degraded.push(format!("{key}={}", state.as_str()));
            }
        }
        summary
    }

    /// 全部能力可用。
    pub fn all_available(&self) -> bool {
        self.degraded.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn provider(name: &str, real_kernel: bool) -> ProviderInfo {
        ProviderInfo {
            name: name.to_string(),
            platform: "linux".to_string(),
            version: "0.1.0".to_string(),
            real_kernel,
        }
    }

    #[test]
    fn accepts_the_real_kernel() {
        ensure_backend_is_honest(BackendKind::Nsk, &provider("linux", true))
            .expect("a real provider satisfies backend=nsk");
    }

    /// 内核自带 mock provider 能装配成功，但**不建立任何隔离**：继续启动就是
    /// 静默降级。这条是 P0-4 的核心守门，不允许改成 WARN。
    #[test]
    fn rejects_a_stub_provider_behind_backend_nsk() {
        let err = ensure_backend_is_honest(BackendKind::Nsk, &provider("mock", false))
            .expect_err("stub provider must not serve backend=nsk");
        let message = err.to_string();
        assert!(message.contains("stub provider"), "{message}");
        assert!(message.contains("NSK_BACKEND=mock"), "{message}");
    }

    /// 显式选桩后端是合法的：它自己就上报 `real_kernel: false`。
    #[test]
    fn allows_the_stub_backend_when_requested() {
        ensure_backend_is_honest(BackendKind::Mock, &provider("mock", false))
            .expect("mock backend is an explicit choice");
    }

    #[test]
    fn counts_capabilities_without_hiding_degraded_keys() {
        let map = BTreeMap::from([
            ("isolation.process".to_string(), CapabilityState::Available),
            ("isolation.network".to_string(), CapabilityState::Failed),
            ("isolation.ipc".to_string(), CapabilityState::Unsupported),
            ("limits.output".to_string(), CapabilityState::Available),
        ]);
        let summary = CapabilitySummary::from_map(&map);
        assert_eq!(summary.total, 4);
        assert_eq!(summary.available, 2);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.unsupported, 1);
        // 退化清单必须是 `key=state` 全量，不能只给计数。
        assert_eq!(
            summary.degraded,
            vec![
                "isolation.ipc=unsupported".to_string(),
                "isolation.network=failed".to_string(),
            ]
        );
        assert!(!summary.all_available());
    }

    #[test]
    fn an_all_available_snapshot_has_no_degraded_keys() {
        let map = BTreeMap::from([("limits.output".to_string(), CapabilityState::Available)]);
        let summary = CapabilitySummary::from_map(&map);
        assert!(summary.all_available());
        assert_eq!(summary.available, 1);
        assert_eq!(summary.failed, 0);
        assert_eq!(summary.unsupported, 0);
    }
}
