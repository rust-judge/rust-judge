//! 与 NSK 内核对齐的执行语义类型。
//!
//! 这些类型是 `nsk-core` / `nsk-runtime` 对应类型的**镜像（mirror）**，
//! 不是替代品。引入镜像层的唯一目的，是让服务层与内核之间有一条显式的
//! 适配边界：真实内核接入时，在 `backend` 实现里做一次 1:1 映射即可，
//! 服务层其余代码不需要改动。
//!
//! 镜像必须遵守的规则：
//!
//! - 不新增/删减状态语义，枚举变体与内核 `SandboxStatus` 一一对应；
//! - 不把退出码当作状态判据（OOM / PID / 磁盘超限只认内核证据）；
//! - `is_kernel_failure()` 为真的状态一律映射为错误类 verdict。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// 沙箱终态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxStatus {
    /// 程序正常退出且退出码为 0。
    Success,
    /// 程序退出码非 0。
    NonZeroExit,
    /// 墙钟超时。
    TimeLimitExceeded,
    /// CPU 时间预算耗尽。
    CpuLimitExceeded,
    /// 内存超限（只由内核 OOM 事件等证据判定）。
    MemoryLimitExceeded,
    /// 进程数超限。
    ProcessLimitExceeded,
    /// 输出超限。
    OutputLimitExceeded,
    /// 磁盘写入超限。
    DiskLimitExceeded,
    /// 被取消。
    Cancelled,
    /// 进程创建失败。
    SpawnFailed,
    /// 隔离建立失败（fail-closed）。
    IsolationFailed,
    /// 请求的资源限额在当前平台无法实施（fail-closed）。
    ResourceLimitUnavailable,
    /// 内核内部错误。
    InternalError,
}

impl SandboxStatus {
    /// 序列化用名称（snake_case，与内核一致）。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::NonZeroExit => "non_zero_exit",
            Self::TimeLimitExceeded => "time_limit_exceeded",
            Self::CpuLimitExceeded => "cpu_limit_exceeded",
            Self::MemoryLimitExceeded => "memory_limit_exceeded",
            Self::ProcessLimitExceeded => "process_limit_exceeded",
            Self::OutputLimitExceeded => "output_limit_exceeded",
            Self::DiskLimitExceeded => "disk_limit_exceeded",
            Self::Cancelled => "cancelled",
            Self::SpawnFailed => "spawn_failed",
            Self::IsolationFailed => "isolation_failed",
            Self::ResourceLimitUnavailable => "resource_limit_unavailable",
            Self::InternalError => "internal_error",
        }
    }

    /// 是否属于“内核侧失败”。这类状态必须映射为错误类 verdict。
    pub fn is_kernel_failure(&self) -> bool {
        matches!(
            self,
            Self::SpawnFailed
                | Self::IsolationFailed
                | Self::ResourceLimitUnavailable
                | Self::InternalError
        )
    }
}

/// 资源限额。
///
/// 全部为 `Option`：`None` 表示“未要求”，不是“无限”。
/// 内核只对显式要求的限额负责，未要求时行为由内核默认策略决定。
///
/// P0-2 已逐项与内核对齐（`nsk-core::policy::ResourceLimits`）：
///
/// - 内核侧**必填**的字段（`wall_time` / `memory_bytes` / `max_processes` /
///   `max_file_size_bytes` / `max_output_bytes`）：`None` 时由后端沿用
///   `SandboxPolicy::minimal()` 的参考值，并受内核边界钳制；
/// - 内核侧**可选**的字段（`cpu_time` / `cpu_quota`）：`None` 原样映射为
///   “不限”，绝不套用 minimal 的默认值（否则多线程程序会被无声限速）；
/// - 请求值越出内核边界（`nsk-core::validation`）时钳制并记 `NSK1211`，
///   另有两条内核不变量由后端保证：`cpu_time <= wall_time`、
///   `resources.max_output_bytes >= output.combined_limit_bytes`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResourceLimits {
    /// CPU 时间预算，纳秒。
    pub cpu_time_ns: Option<u64>,
    /// 墙钟超时，纳秒。
    pub wall_time_ns: Option<u64>,
    /// 内存上限，字节。
    pub memory_bytes: Option<u64>,
    /// 最大进程数。
    pub max_processes: Option<u32>,
    /// CPU 速率，1000 = 1 核。
    pub cpu_rate_limit_milli: Option<u32>,
    /// 单个文件大小上限，字节。
    pub max_file_size_bytes: Option<u64>,
    /// 工作区总量上限，字节。
    ///
    /// 不是硬配额：内核用工作区看门狗**反应式**执行（采样 → 超限杀树 →
    /// 以 `disk_limit_hits` 证据判定 `DiskLimitExceeded`，见设计稿 §7.4）。
    /// 因此 `None` 时内核沿用 `minimal()` 的 64 MiB 参考值——这是唯一一个
    /// 「未要求也有隐形上限」的字段，写放大程序时需要显式抬高。
    pub max_disk_bytes: Option<u64>,
    /// 输出总量上限，字节。
    pub max_output_bytes: Option<u64>,
}

/// 输出保留策略。
///
/// 输出是**有界 retained 前缀**，不是流：超限后的字节直接丢弃，
/// 不会因为客户端读得慢而反压子进程。
///
/// `combined_limit_bytes` 由内核原生实施（P0-2 已核对）：supervisor 的
/// `OutputTracker` 同时跟踪单流与合计字节数，触顶即通过 watch 通道上报，
/// 服务层不需要自行裁剪。唯一要维护的不变量是
/// `combined >= max(stdout, stderr)` 且 `resources.max_output_bytes >= combined`，
/// 映射层与后端钳制时必须保住它（否则内核 normalize 会悄悄改写我们的值）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputPolicy {
    /// stdout 保留上限。
    pub max_stdout_bytes: u64,
    /// stderr 保留上限。
    pub max_stderr_bytes: u64,
    /// stdout + stderr 合计上限。
    pub combined_limit_bytes: u64,
    /// 触达上限后是否终止进程。
    pub terminate_on_limit: bool,
}

impl Default for OutputPolicy {
    fn default() -> Self {
        Self {
            max_stdout_bytes: 1024 * 1024,
            max_stderr_bytes: 1024 * 1024,
            combined_limit_bytes: 2 * 1024 * 1024,
            terminate_on_limit: true,
        }
    }
}

/// stdin 输入方式。Phase 1 只支持固定字节，不支持 PTY、不支持流式。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StdinSpec {
    /// 立即关闭 stdin（读到 EOF）。
    Closed,
    /// 写入固定内容后关闭。
    Bytes(Vec<u8>),
}

/// 网络策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkPolicy {
    /// 完全禁止网络。
    Disabled,
    /// 允许 loopback。
    Loopback,
}

/// 一次沙箱执行的完整描述。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxSpec {
    /// 可执行文件路径（绝对路径或裸文件名，不做 shell 解析）。
    pub executable: String,
    /// 参数列表，不含可执行文件本身。
    pub args: Vec<String>,
    /// 环境变量白名单，宿主环境不继承。
    pub env: Vec<(String, String)>,
    /// 工作目录（工作区内的相对路径）。
    pub working_directory: Option<String>,
    /// stdin。
    pub stdin: StdinSpec,
    /// 资源限额。
    pub limits: ResourceLimits,
    /// 输出策略。
    pub output: OutputPolicy,
    /// 网络策略。
    pub network: NetworkPolicy,
    /// 需要在执行前写入工作区的内容，键为工作区内相对路径。
    ///
    /// 由服务层解析完成（`content` 与 `fileId` 都已物化为字节），
    /// 后端只负责写入，不需要访问文件缓存。
    pub copy_in: BTreeMap<String, Vec<u8>>,
    /// 需要在执行后从工作区读回的文件路径（工作区内相对路径）。
    ///
    /// 后端把读到的内容放进 [`SandboxOutcome::files`]，键与这里一致；
    /// 读不到的路径不放入 map，由服务层判定为 `File Error`。
    pub copy_out: Vec<String>,
    /// 能力预检在 `relax_unsupported` 下放行的能力键（见 [`capability`]）。
    ///
    /// 空列表 = 全量要求（生产默认）。非空时后端**必须**在内核策略里摘除
    /// 对应的要求域（例如 `isolation.network` → 不再请求网络隔离），否则
    /// 内核会以 `CapabilityInsufficient` 拒绝，把一次显式降级变成 500。
    /// 每一项降级在服务层（`NSK3001`）与后端（`NSK1215`）各留一条诊断，
    /// 绝不静默。
    pub relaxed_capabilities: Vec<&'static str>,
}

/// 诊断信息。是 fail-closed 与降级行为的证据，映射时不得丢弃。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diagnostic {
    /// 机器可读代码，例如 `NSK3000`。
    pub code: String,
    /// 人类可读说明。
    pub message: String,
    /// 附加上下文。
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub detail: Option<serde_json::Value>,
}

impl Diagnostic {
    /// 构造一条诊断。
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            detail: None,
        }
    }

    /// 附加结构化上下文。
    pub fn with_detail(mut self, detail: serde_json::Value) -> Self {
        self.detail = Some(detail);
        self
    }
}

/// 执行结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxOutcome {
    /// 终态。
    pub status: SandboxStatus,
    /// 退出码（信号终止时为 `None`）。
    pub exit_status: Option<i32>,
    /// 消耗的 CPU 时间，纳秒。
    pub cpu_time_ns: u64,
    /// 墙钟耗时，纳秒。
    pub wall_time_ns: u64,
    /// 内存峰值，字节。
    pub memory_peak_bytes: u64,
    /// 读回的文件内容，键为工作区内相对路径。
    pub files: BTreeMap<String, Vec<u8>>,
    /// 诊断信息。
    pub diagnostics: Vec<Diagnostic>,
}

impl SandboxOutcome {
    /// 构造一个只有状态与退出码的最小结果，其余字段为零值。
    pub fn new(status: SandboxStatus, exit_status: Option<i32>) -> Self {
        Self {
            status,
            exit_status,
            cpu_time_ns: 0,
            wall_time_ns: 0,
            memory_peak_bytes: 0,
            files: BTreeMap::new(),
            diagnostics: Vec::new(),
        }
    }
}

/// 能力状态。**不是布尔值** —— `Failed` 与 `Unsupported` 含义不同：
/// 前者是“本应可用但坏了”，后者是“本平台机制上就不提供”。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityState {
    /// 可用。
    Available,
    /// 平台机制上不支持。
    Unsupported,
    /// 支持但当前不可用（初始化失败、权限不足等）。
    Failed,
}

impl CapabilityState {
    /// 序列化用名称。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::Unsupported => "unsupported",
            Self::Failed => "failed",
        }
    }
}

/// 服务层使用的能力键。
///
/// 这些键与 NSK `PlatformCapabilities` 的键对齐；接入真实内核时由
/// backend 直接上报，服务层只做查询与 fail-closed 判定。
///
/// 隔离域（5 个）与 `security.no_new_privileges` 是后端为**每一次**执行
/// 都会向内核请求的硬要求（fail-closed），因此全部进入能力预检；
/// 其余键按请求内容按需加入。
pub mod capability {
    /// 进程隔离（pid namespace 等）。
    pub const ISOLATION_PROCESS: &str = "isolation.process";
    /// 文件系统隔离（copyIn / copyOut 的前提）。
    pub const ISOLATION_FILESYSTEM: &str = "isolation.filesystem";
    /// 网络隔离（默认要求禁用网络）。
    pub const ISOLATION_NETWORK: &str = "isolation.network";
    /// IPC 隔离。
    pub const ISOLATION_IPC: &str = "isolation.ipc";
    /// UTS 隔离（hostname 等）。
    pub const ISOLATION_UTS: &str = "isolation.uts";
    /// 以 `no_new_privileges` 启动子进程。
    pub const SECURITY_NO_NEW_PRIVILEGES: &str = "security.no_new_privileges";
    /// CPU 时间限额。
    pub const LIMIT_CPU_TIME: &str = "limits.cpu_time";
    /// 内存限额。
    pub const LIMIT_MEMORY: &str = "limits.memory";
    /// 进程数限额。
    pub const LIMIT_PROCESSES: &str = "limits.processes";
    /// 磁盘写入限额。
    pub const LIMIT_DISK: &str = "limits.disk";
    /// 输出限额。
    pub const LIMIT_OUTPUT: &str = "limits.output";
    /// 取消执行。
    pub const LIFECYCLE_CANCEL: &str = "lifecycle.cancel";
}

/// 请求结构边界。是 `nsk-core::validation` 的**镜像常量**：
/// 服务层用它们在映射阶段就把畸形输入拒成 `400`，而不是放行进内核
/// 换一个 `500`。取值必须与服务端内核逐字节一致——
/// `nsk-server` 的 `kernel_bounds_match_the_mirror` 单测直接对着
/// `nsk-core::validation` 断言，漂移会编译期可见地失败。
pub mod bounds {
    /// 最大参数个数（不含可执行文件本身）。
    pub const MAX_ARGS: usize = 4096;
    /// 单个参数最大长度（字节）。
    pub const MAX_ARG_LEN: usize = 64 * 1024;
    /// 环境变量白名单最大条数。
    pub const MAX_ENV_COUNT: usize = 128;
    /// 环境变量键最大长度。
    pub const MAX_ENV_KEY_LEN: usize = 256;
    /// 环境变量值最大长度（字节）。
    pub const MAX_ENV_VALUE_LEN: usize = 16 * 1024;

    /// 环境变量键的字符集：`[A-Za-z_][A-Za-z0-9_]*`（与内核同一规则）。
    pub fn is_valid_env_key(key: &str) -> bool {
        if key.is_empty() || key.len() > MAX_ENV_KEY_LEN {
            return false;
        }
        let mut chars = key.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        if !(first.is_ascii_alphabetic() || first == '_') {
            return false;
        }
        chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
    }
}

/// 平台能力快照。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlatformCapabilities {
    /// provider 名称，例如 `linux-bwrap`。
    pub provider: String,
    /// 平台标识，例如 `linux`。
    pub platform: String,
    /// 能力键 → 状态。
    pub capabilities: BTreeMap<String, CapabilityState>,
}

impl PlatformCapabilities {
    /// 构造能力快照。
    pub fn new(
        provider: impl Into<String>,
        platform: impl Into<String>,
        capabilities: BTreeMap<String, CapabilityState>,
    ) -> Self {
        Self {
            provider: provider.into(),
            platform: platform.into(),
            capabilities,
        }
    }

    /// 查询单个能力，未知键视为 `Unsupported`（fail-closed）。
    pub fn state(&self, key: &str) -> CapabilityState {
        self.capabilities
            .get(key)
            .copied()
            .unwrap_or(CapabilityState::Unsupported)
    }

    /// 校验一组能力要求。
    ///
    /// - `relax == false`：任一能力不可用即返回 [`CapabilityBlocked`]；
    /// - `relax == true`：摘除不可用要求，并为每一项产出降级诊断。
    ///
    /// 注意：即使允许降级，也**不得**静默降级 —— 每一项降级都必须是
    /// 响应 diagnostics 里的一条记录；被摘除的键同时放进
    /// [`CapabilityCheck::relaxed_keys`]，由编排层写进
    /// [`SandboxSpec::relaxed_capabilities`] 传导给后端。
    pub fn check(
        &self,
        required: &[&'static str],
        relax: bool,
    ) -> Result<CapabilityCheck, CapabilityBlocked> {
        let mut relaxed = Vec::new();
        let mut relaxed_keys = Vec::new();

        for key in required {
            let state = self.state(key);
            if state == CapabilityState::Available {
                continue;
            }
            if !relax {
                return Err(CapabilityBlocked {
                    capability: (*key).to_string(),
                    state,
                });
            }
            relaxed_keys.push(*key);
            relaxed.push(
                Diagnostic::new(
                    "NSK3001",
                    format!(
                        "capability '{key}' is {} on this platform; requirement dropped",
                        state.as_str()
                    ),
                )
                .with_detail(serde_json::json!({
                    "capability": key,
                    "state": state,
                    "provider": self.provider,
                    "platform": self.platform,
                })),
            );
        }

        Ok(CapabilityCheck {
            relaxed,
            relaxed_keys,
        })
    }
}

/// 能力校验通过的结果。
#[derive(Debug, Clone, Default)]
pub struct CapabilityCheck {
    /// 被摘除的要求（每一项一条诊断）。
    pub relaxed: Vec<Diagnostic>,
    /// 被摘除的能力键，与 [`Self::relaxed`] 一一对应。
    pub relaxed_keys: Vec<&'static str>,
}

/// 能力校验不通过。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("required capability '{capability}' is {}", state.as_str())]
pub struct CapabilityBlocked {
    /// 缺失的能力键。
    pub capability: String,
    /// 该能力的状态。
    pub state: CapabilityState,
}
