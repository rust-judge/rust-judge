//! 真实内核后端：把 [`ExecutorBackend`] 接到 `nsk-runtime::SandboxManager`。
//!
//! 这是设计稿 §8.1 的一次具体落地：
//!
//! ```text
//! create(spec)  →  写 copyIn  →  start(id)  →  wait(id)〔同时监听取消〕
//!               →  读 copyOut  →  cleanup(id)
//! ```
//!
//! ## 为什么 cleanup 要单独抽成守卫
//!
//! 内核的硬要求是「任何路径都不得留下沙箱资源」，而 Rust 里至少有三种写法
//! 很容易漏掉回收：提前 `return`、`?` 短路、以及**服务层超时直接 drop future**。
//! 所以这里不靠人肉 review：
//!
//! 1. [`SandboxCleanup`] 在 `create` **之前**就 arm（此时 `sandbox id` 已确定，
//!    工作区路径也由它派生），每条退出路径显式 `release(CleanupPath::*)`；
//! 2. `Drop` 作为兜底：future 被 drop 时把回收动作交给后台任务。
//!
//! 五条必须覆盖的路径（审查方式：`git grep -n "CleanupPath::" src/backend/nsk.rs`）：
//!
//! | 路径 | 触发点 |
//! | --- | --- |
//! | `Success` | 正常返回前 |
//! | `Failure` | `create` / `copyIn` 落盘 / `start` / `wait` 失败 |
//! | `Timeout` | 服务层 `504` 之后 future 被 drop（`Drop` 兜底） |
//! | `Cancelled` | `CancelToken` 置位 → `SandboxManager::cancel(id)` → 终态 |
//! | `CopyOutFailed` | `wait` 之后工作区已不可读 |
//!
//! ## 工作区归谁管
//!
//! `WorkspaceSpec::ephemeral()` 让内核建临时目录，但这里把 `cleanup_on_exit`
//! 显式关掉：`copyOut` 必须在 `wait` 之后读，而内核一旦删了工作区就读不到。
//! 代价是目录由服务层自己删（[`SandboxCleanup`] 里做），所以两边都不会泄漏。

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nsk_core::capability::{CapabilityStatus, Platform};
use nsk_core::error::SandboxError;
use nsk_core::id::SandboxId;
use nsk_core::policy::{
    CpuQuota, FilesystemPolicy, IsolationPolicy, NetworkPolicy as CoreNetworkPolicy,
    OutputPolicy as CoreOutputPolicy, ProcessPolicy, SandboxPolicy as CorePolicy, SecurityPolicy,
};
use nsk_core::result::{SandboxResult, SandboxStatus as CoreStatus};
use nsk_core::spec::{
    CommandSpec, EnvironmentSpec, EnvironmentVariable, SandboxSpec as CoreSpec,
    StdinSpec as CoreStdin, WorkspaceSpec,
};
use nsk_core::validation;
use nsk_provider::traits::SandboxProvider;
use nsk_runtime::{Runtime, SandboxRuntime, SandboxRuntimeBuilder};
use nsk_workspace::manager::WorkspaceManagerConfig;

use nsk_judge::backend::{BackendError, BoxFuture, CancelToken, ExecutorBackend, ProviderInfo};
use nsk_judge::types::{
    self as judge, capability, CapabilityState, Diagnostic, PlatformCapabilities, SandboxOutcome,
    SandboxSpec, SandboxStatus, StdinSpec,
};

/// `copy_out` 里指向内核输出流的两个特殊名字（go-judge 的 `files[].name` 习惯）。
const STDOUT_STREAM: &str = "stdout";
/// `copy_out` 里指向 stderr 流的名字。
const STDERR_STREAM: &str = "stderr";

/// 取消信号的轮询间隔。
///
/// `CancelToken` 只是一个 `AtomicBool`，没有 waker，所以用定时轮询而不是订阅。
/// 25ms 对判题场景的取消延迟足够小，代价是一次空转可以忽略。
const DEFAULT_CANCEL_POLL: Duration = Duration::from_millis(25);

/// 本后端编译时对齐的 NSK 版本（设计稿 §13-7 的兼容矩阵）。
///
/// 内核 crate 没有在运行时暴露自身版本，这里显式声明"我编译时对着哪个版本"，
/// 比谎报服务自身版本诚实。
const NSK_COMPAT_VERSION: &str = "0.1.0";

// 服务层自己产生的诊断码。前缀与 `nsk-judge` 的 1xxx 段保持一致，
// 便于客户端只按前缀分类。
const DIAG_LIMIT_CLAMPED: &str = "NSK1211";
const DIAG_SIGNALLED: &str = "NSK1212";
const DIAG_COPY_OUT_MISSING: &str = "NSK1301";
const DIAG_CLEANUP_FAILED: &str = "NSK1500";
/// `relax_unsupported` 传导：内核策略里被摘除的要求域。
const DIAG_RELAX_STRIPPED: &str = "NSK1215";
/// `relax_unsupported` 传导：无法识别的能力键（镜像漂移的信号）。
const DIAG_RELAX_UNKNOWN: &str = "NSK1216";

/// 预热时每个工具链跑的命令：编译 + 链接一个空程序。
///
/// 冷启动的代价**不在 CPU**。线上实测（腾讯云 2 vCPU / 3.6 GB / 云硬盘）：
/// `rustc -O` 第一次 `real 3.51s`、`user+sys` 只有 0.20s——95% 的时间是
/// 等磁盘把 `rustc` 本体、sysroot 的 rlib、`cc1plus`、libstdc++ 头文件
/// 读进 page cache。g++ 同理（浏览器实测 6.58s vs 热态的 0.34s）。
///
/// 所以预热只做一件事：把「编译+链接」这条路走一遍，让内核、链接器和
/// 头文件都进内存。解释型语言也要跑，因为它们同样只有冷/热两个态。
const WARMUP_SCRIPTS: &[(&str, &str)] = &[
    (
        "g++",
        "printf 'int main(){return 0;}' | g++ -O2 -x c++ - -o w",
    ),
    (
        "gcc",
        "printf 'int main(void){return 0;}' | gcc -O2 -x c - -o w",
    ),
    ("rustc", "printf 'fn main(){}' | rustc -O - -o w"),
    // 沙箱不挂载 $HOME：与前端 compile 命令一样显式给出绝对 GOCACHE。
    (
        "go",
        "printf 'package main\\nfunc main(){}\\n' > w.go && GOCACHE=/tmp/nsk-go-build GO111MODULE=off go build -o w w.go",
    ),
    // 与前端同一条 javac → jar → java 路径，把 JVM 启动也一并预热。
    (
        "javac",
        "printf 'public class Main{public static void main(String[] a){}}' > Main.java && mkdir -p classes && javac --release 25 -encoding UTF-8 -d classes Main.java && (cd classes && jar cfe ../a Main .) && java -jar a",
    ),
    ("python3", "python3 -c pass"),
    ("node", "node -e 0"),
];

/// 单个工具链的预热结果。
///
/// 预热是**性能优化，不是能力**：失败只写日志，绝不阻塞启动，也绝不
/// 让服务进入降级态——对应语言该有的行为（包括缺 g++ 时的 422/编译失败）
/// 完全不变。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WarmupOutcome {
    /// 编译+链接走通，工具链已在 page cache 里。
    Warmed,
    /// 宿主没装这个工具链（`/bin/sh` 的 127）。
    ///
    /// 这不是预热失败：装有 JavaScript 却没有 node 的宿主本来就跑不了 JS，
    /// 预热没必要把它报成异常，只记一条「跳过」。
    NotInstalled,
    /// 其它失败（权限、限额、内核拒绝……）。
    Failed(String),
}

/// 一个工具链的预热报告。
#[derive(Debug, Clone)]
pub struct WarmupReport {
    /// 工具链名字（即 [`WARMUP_SCRIPTS`] 的第一项）。
    pub toolchain: &'static str,
    /// 从建沙箱到回收的总耗时（正是用户视角的「第一次运行」）。
    pub elapsed: Duration,
    /// 结果。
    pub outcome: WarmupOutcome,
}

/// 后端配置。
#[derive(Debug, Clone)]
pub struct NskBackendConfig {
    /// 内核工作区的基准目录；`None` 用内核默认（`<tmp>/nsk-workspaces`）。
    ///
    /// 这里显式下传同一个 [`WorkspaceManagerConfig`] 给内核，服务层再按同一份
    /// 配置派生工作区路径——两边必须一致，否则 `copyIn` 会写到别处去。
    pub workspace_base: Option<PathBuf>,
    /// 取消信号轮询间隔。
    pub cancel_poll_interval: Duration,
    /// 启动后是否在后台预热工具链（见 [`NskBackend::warm_toolchains`]）。
    ///
    /// 默认开启：把冷启动的磁盘读成本挪到服务启动时。关掉它（`NSK_WARMUP=0`
    /// 或 `--no-warmup`）会让每一次「切到某个久未使用的语言」重新付这笔钱。
    pub warmup: bool,
}

impl Default for NskBackendConfig {
    fn default() -> Self {
        Self {
            workspace_base: None,
            cancel_poll_interval: DEFAULT_CANCEL_POLL,
            warmup: true,
        }
    }
}

/// 真实内核后端。
pub struct NskBackend {
    runtime: Runtime,
    info: ProviderInfo,
    capabilities: PlatformCapabilities,
    /// 与内核共用的工作区配置（路径派生的唯一依据）。
    workspace: WorkspaceManagerConfig,
    /// 工作区基准目录的 canonical 形式。
    workspace_base: PathBuf,
    cancel_poll: Duration,
    /// 是否在策略里摘除隔离要求。
    ///
    /// 生产路径恒为 `false`：只有单测（`with_relaxed_isolation_for_tests`）
    /// 会置位，用来在没有可用隔离机制的开发机上跑通完整编排链路。
    /// 这与 `nsk-cli --no-isolation` 是同一个显式降级动作，绝不隐式发生。
    relax_isolation: bool,
}

impl std::fmt::Debug for NskBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NskBackend")
            .field("provider", &self.info.name)
            .field("platform", &self.info.platform)
            .field("workspace_base", &self.workspace_base)
            .finish()
    }
}

impl NskBackend {
    /// 用当前平台的默认 provider 装配后端。
    ///
    /// 装配即探测：provider 不可用（缺 bubblewrap、缺 cgroup 等）时返回错误，
    /// 由启动流程决定是否终止进程——绝不悄悄降级成桩后端。
    pub async fn new() -> Result<Self, BackendError> {
        Self::from_config(NskBackendConfig::default()).await
    }

    /// 用当前平台的默认 provider + 显式配置装配后端。
    pub async fn from_config(config: NskBackendConfig) -> Result<Self, BackendError> {
        let provider = nsk_runtime::create_default_provider()
            .map_err(|err| kernel_error(&err, &[]))
            .map_err(|err| {
                BackendError::Internal(format!("cannot create the platform provider: {err}"))
            })?;
        Self::with_provider(provider, config).await
    }

    /// 用给定 provider 装配后端（测试注入 mock provider 用）。
    pub async fn with_provider(
        provider: Arc<dyn SandboxProvider>,
        config: NskBackendConfig,
    ) -> Result<Self, BackendError> {
        Self::assemble(provider, config, false).await
    }

    /// 装配一个"策略里不带隔离要求"的后端，**仅供单测**。
    ///
    /// 用途：在没有可用隔离机制的机器上（例如开发机上的 mock provider）
    /// 也能跑通 create → copyIn → start → wait → copyOut → cleanup 全链路，
    /// 让编排本身在 Linux 集成测试之前就有覆盖。生产代码没有调用点。
    #[cfg(test)]
    async fn with_relaxed_isolation_for_tests(
        provider: Arc<dyn SandboxProvider>,
        config: NskBackendConfig,
    ) -> Result<Self, BackendError> {
        Self::assemble(provider, config, true).await
    }

    async fn assemble(
        provider: Arc<dyn SandboxProvider>,
        config: NskBackendConfig,
        relax_isolation: bool,
    ) -> Result<Self, BackendError> {
        let workspace = WorkspaceManagerConfig {
            base_dir: config.workspace_base,
            ..WorkspaceManagerConfig::default()
        };

        // 先把基准目录建出来并 canonical 化：内核在 prepare 时会对工作区根做
        // `canonicalize()`，服务层派生的路径必须与它逐字节相同，否则
        // `copyIn` / `working_directory` 会指向一个不存在的路径。
        let base = workspace.effective_base();
        std::fs::create_dir_all(&base).map_err(|err| {
            BackendError::Internal(format!(
                "cannot prepare the workspace base {}: {err}",
                base.display()
            ))
        })?;
        let workspace_base = base.canonicalize().map_err(|err| {
            BackendError::Internal(format!(
                "cannot canonicalize the workspace base {}: {err}",
                base.display()
            ))
        })?;

        let runtime = SandboxRuntimeBuilder::new()
            .with_provider(provider)
            .with_workspace_config(workspace.clone())
            .build()
            .await
            .map_err(|err| kernel_error(&err, &[]))?;

        let provider_name = runtime.provider_name().to_string();
        let capabilities = map_capabilities(runtime.capabilities());

        Ok(Self {
            info: ProviderInfo {
                name: provider_name.clone(),
                platform: platform_name(Platform::current()).to_string(),
                version: NSK_COMPAT_VERSION.to_string(),
                // 内核自带的 mock provider 也走这条路径，但它不建立任何隔离，
                // 所以不能对外宣称在跑真实沙箱。
                real_kernel: provider_name != "mock",
            },
            capabilities,
            workspace,
            workspace_base,
            cancel_poll: config.cancel_poll_interval,
            relax_isolation,
            runtime,
        })
    }

    /// 派生某个沙箱的内核工作区根目录。
    ///
    /// 内核在 `prepare` 里按 `<base>/<prefix><id.short()>` 建目录（见
    /// `nsk-workspace` 的 `WorkspaceManager::prepare`）。这里用**同一份配置**
    /// 复算同一条路径，因此两边不可能漂移；`derives_the_kernel_workspace_root`
    /// 单测直接对着内核的 `prepare` 断言这一点。
    fn workspace_root(&self, id: &SandboxId) -> PathBuf {
        self.workspace_base
            .join(format!("{}{}", self.workspace.prefix, id.short()))
    }

    /// 预热工具链：逐个跑一遍 [`WARMUP_SCRIPTS`]，把编译器、链接器与标准库
    /// 读进 page cache。
    ///
    /// 三点设计取舍：
    ///
    /// - **串行**：预热在启动期，用户还不在；并发冷读只会让云盘更慢。
    /// - **不走编排层**：不经过 `Executor` 的并发信号量，避免预热挤掉真实请求，
    ///   也避免为了预热去伪造一次「用户请求」。
    /// - **只报告不失败**：返回结果交给启动流程打日志，失败就是一条 WARN。
    pub async fn warm_toolchains(&self) -> Vec<WarmupReport> {
        let mut reports = Vec::with_capacity(WARMUP_SCRIPTS.len());
        for (toolchain, script) in WARMUP_SCRIPTS {
            let started = std::time::Instant::now();
            let outcome = self
                .execute_sandbox(warmup_spec(script), CancelToken::new())
                .await;
            let result = match outcome {
                Ok(outcome) => match outcome.exit_status {
                    Some(0) => WarmupOutcome::Warmed,
                    // 127 = sh 没找到命令：宿主没装这个工具链，跳过即可。
                    Some(127) => WarmupOutcome::NotInstalled,
                    Some(code) => WarmupOutcome::Failed(format!("exited with status {code}")),
                    None => WarmupOutcome::Failed("exited without an exit status".to_string()),
                },
                Err(err) => WarmupOutcome::Failed(err.to_string()),
            };
            reports.push(WarmupReport {
                toolchain,
                elapsed: started.elapsed(),
                outcome: result,
            });
        }
        reports
    }

    async fn execute_sandbox(
        &self,
        spec: SandboxSpec,
        cancel: CancelToken,
    ) -> Result<SandboxOutcome, BackendError> {
        let id = SandboxId::new();
        let workspace_root = self.workspace_root(&id);

        // 纯映射，不碰内核；失败时还没有任何内核资源，无需 cleanup。
        let planned = plan_request(spec, id, &workspace_root, self.relax_isolation)?;
        let mut diagnostics = planned.diagnostics;

        let mut guard = SandboxCleanup::arm(self.runtime.clone(), id, workspace_root.clone());

        // 入队前就被取消：什么都没创建，直接拒绝，不为一次取消付创建成本。
        if cancel.is_cancelled() {
            return Err(BackendError::Cancelled);
        }

        // ── ① create：内核在这里建工作区、解析策略、建立隔离 ──
        if let Err(err) = self.runtime.manager().create(planned.spec).await {
            let mut cleanup = guard.release(CleanupPath::Failure).await;
            diagnostics.append(&mut cleanup);
            return Err(kernel_error(&err, &diagnostics));
        }

        // ── ② copyIn：写进内核刚建好的工作区 ──
        if let Err(err) = materialize_copy_in(&workspace_root, &planned.copy_in) {
            let mut cleanup = guard.release(CleanupPath::Failure).await;
            diagnostics.append(&mut cleanup);
            return Err(err);
        }

        // ── ③ start ──
        if let Err(err) = self.runtime.manager().start(id).await {
            let mut cleanup = guard.release(CleanupPath::Failure).await;
            diagnostics.append(&mut cleanup);
            return Err(kernel_error(&err, &diagnostics));
        }

        // ── ④ wait，同时把 CancelToken 映射成 cancel(id) ──
        let waited = self.wait_with_cancel(id, &cancel).await;
        let cancelled = waited.1;
        let result = match waited.0 {
            Ok(result) => result,
            Err(err) => {
                let mut cleanup = guard.release(CleanupPath::Failure).await;
                diagnostics.append(&mut cleanup);
                return Err(kernel_error(&err, &diagnostics));
            }
        };

        // 取消只有在**内核确认**为取消时才剪掉 copyOut：如果取消信号恰好落在
        // 程序正常退出之后，结果就是成功，文件也该照常读回（否则会把一次正常
        // 执行误判成 File Error）。
        if cancelled && result.status == CoreStatus::Cancelled {
            // 被取消的进程不会产出有意义的文件，只保留流式输出（证据仍然有效）。
            let mut files = BTreeMap::new();
            collect_streams(&result, &planned.copy_out, &mut files);
            diagnostics.push(Diagnostic::new(
                "NSK1213",
                "execution cancelled; workspace copy_out was skipped",
            ));
            let mut cleanup = guard.release(CleanupPath::Cancelled).await;
            diagnostics.append(&mut cleanup);
            return Ok(build_outcome(result, files, diagnostics));
        }

        // ── ⑤ copyOut：读回工作区文件；读不到就明说，绝不伪造空内容 ──
        let mut files = BTreeMap::new();
        collect_streams(&result, &planned.copy_out, &mut files);
        if let Err(err) = read_copy_out(
            &workspace_root,
            &planned.copy_out,
            &mut files,
            &mut diagnostics,
        ) {
            let mut cleanup = guard.release(CleanupPath::CopyOutFailed).await;
            diagnostics.append(&mut cleanup);
            return Err(err);
        }

        let mut outcome = build_outcome(result, files, diagnostics);
        let mut cleanup = guard.release(CleanupPath::Success).await;
        outcome.diagnostics.append(&mut cleanup);
        Ok(outcome)
    }

    /// 等终态；期间把取消信号转发给内核。
    ///
    /// 返回 `(内核结果, 是否转发过取消)`。取消后**仍然等终态**：只有等到终态
    /// 才知道进程树确实已经死了，`cleanup` 才有意义（设计稿 §8.2）。
    async fn wait_with_cancel(
        &self,
        id: SandboxId,
        cancel: &CancelToken,
    ) -> (Result<Arc<SandboxResult>, SandboxError>, bool) {
        let mut ticker = tokio::time::interval(self.cancel_poll);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut forwarded = false;

        loop {
            tokio::select! {
                result = self.runtime.manager().wait(id) => return (result, forwarded),
                _ = ticker.tick() => {
                    if forwarded || !cancel.is_cancelled() {
                        continue;
                    }
                    forwarded = true;
                    if let Err(err) = self.runtime.manager().cancel(id).await {
                        // 已经进入终态时 cancel 返回 InvalidOperation，属于正常竞争。
                        tracing::debug!(
                            sandbox_id = %id,
                            error = %err,
                            "cancel was not forwarded (sandbox already terminal)"
                        );
                    } else {
                        tracing::info!(sandbox_id = %id, "cancel forwarded to the sandbox kernel");
                    }
                }
            }
        }
    }
}

impl ExecutorBackend for NskBackend {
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
        Box::pin(self.execute_sandbox(spec, cancel))
    }
}

// ─────────────────────────── 请求映射（纯函数） ───────────────────────────

/// 一次执行的内核侧计划：真实 spec + 需要在工作区落地的字节。
struct Planned {
    spec: CoreSpec,
    /// 工作区内相对路径 → 内容。
    copy_in: BTreeMap<String, Vec<u8>>,
    /// 要读回的名字（含 `stdout` / `stderr` 两个流）。
    copy_out: Vec<String>,
    /// 映射阶段的诊断（限额钳制等），必须透传给响应。
    diagnostics: Vec<Diagnostic>,
}

/// 预热的执行规格：`/bin/sh -c <script>`，限额给足（预热的是 I/O 不是算力）。
///
/// 与真实请求一样走 `/bin/sh -c`，而不是直接 spawn `g++`：这样预热命中
/// 的路径（shell 解析 PATH、内核建工作区、链接器落盘）与用户请求逐字节相同，
/// 不会出现「预热到了但用户那条路仍然是冷的」。
fn warmup_spec(script: &str) -> SandboxSpec {
    const SECS_20: u64 = 20 * 1_000_000_000;
    // 内核不变量：combined >= max(stdout, stderr)，resources.max_output_bytes >= combined。
    const STREAM_LIMIT: u64 = 128 * 1024;

    SandboxSpec {
        executable: "/bin/sh".to_string(),
        args: vec!["-c".to_string(), script.to_string()],
        env: Vec::new(),
        working_directory: None,
        stdin: judge::StdinSpec::Closed,
        limits: judge::ResourceLimits {
            cpu_time_ns: Some(SECS_20),
            wall_time_ns: Some(SECS_20),
            memory_bytes: Some(1024 * 1024 * 1024),
            max_processes: Some(64),
            cpu_rate_limit_milli: None,
            max_file_size_bytes: None,
            max_disk_bytes: None,
            max_output_bytes: Some(STREAM_LIMIT),
        },
        output: judge::OutputPolicy {
            max_stdout_bytes: STREAM_LIMIT,
            max_stderr_bytes: STREAM_LIMIT,
            combined_limit_bytes: STREAM_LIMIT,
            terminate_on_limit: true,
        },
        network: judge::NetworkPolicy::Disabled,
        copy_in: BTreeMap::new(),
        copy_out: Vec::new(),
        relaxed_capabilities: Vec::new(),
    }
}

/// 把服务层 `SandboxSpec` 映射成内核 spec。
///
/// 两条语义差异在此一次说清（P0-2 已逐项与 `nsk-core` 核对）：
///
/// - 服务层的 `None` 限额是「未要求」，内核字段却是必填 → 未要求时沿用
///   `SandboxPolicy::minimal()` 的参考值；内核侧本身可选的字段
///   （`cpu_time` / `cpu_quota`）`None` 原样映射为「不限」；
/// - 工作目录在内核侧是**宿主路径**（由 provider 映射进沙箱），
///   服务层给的是工作区内的相对路径 → 这里拼成工作区根下的绝对路径。
///
/// `spec.relaxed_capabilities` 非空时（`relax_unsupported` 生效），
/// 对应的要求域会在 [`build_policy`] 里从内核策略中摘除。
fn plan_request(
    spec: SandboxSpec,
    id: SandboxId,
    workspace_root: &Path,
    relax_isolation: bool,
) -> Result<Planned, BackendError> {
    let SandboxSpec {
        executable,
        args,
        env,
        working_directory,
        stdin,
        limits,
        output,
        network,
        copy_in,
        copy_out,
        relaxed_capabilities,
    } = spec;

    let mut diagnostics = Vec::new();

    // 内核必须能进到这些目录里写东西：统一交给内核的 writable_paths 创建，
    // 这样目录安全校验（逃逸 / 符号链接）由内核做，服务层不重复实现一遍。
    let writable_paths = writable_subdirs(&copy_in, &copy_out, working_directory.as_deref());

    let command = CommandSpec {
        executable: PathBuf::from(executable),
        args: args.into_iter().map(OsString::from).collect(),
        working_directory: match working_directory {
            // 空路径 = 由内核解析成工作区根（`SandboxSpec::working_directory`）。
            None => PathBuf::new(),
            Some(relative) => workspace_root.join(relative),
        },
        stdin: match stdin {
            StdinSpec::Closed => CoreStdin::Closed,
            StdinSpec::Bytes(bytes) => CoreStdin::Bytes(bytes),
        },
    };

    let workspace = WorkspaceSpec {
        root: PathBuf::new(),
        writable_paths,
        readonly_paths: Vec::new(),
        // 关掉内核删除：copyOut 在 wait 之后读，删了就读不到。
        cleanup_on_exit: false,
    };

    let environment = EnvironmentSpec {
        variables: env
            .into_iter()
            .map(|(key, value)| EnvironmentVariable::new(key, value))
            .collect(),
    };

    let policy = build_policy(
        &limits,
        &output,
        network,
        &relaxed_capabilities,
        relax_isolation,
        &mut diagnostics,
    );

    Ok(Planned {
        spec: CoreSpec {
            id,
            command,
            workspace,
            environment,
            policy,
        },
        copy_in,
        copy_out,
        diagnostics,
    })
}

/// 组装内核策略：隔离/安全取 fail-closed 默认值，限额逐项映射。
///
/// P0-2 逐项核对过的内核不变量（违反任意一条，内核会以
/// `PolicyValidation` 拒绝，客户端看到的就从「钳制 + 诊断」退化成 500）：
///
/// - `0 < cpu_time <= wall_time`（`nsk-policy::validate`）；
/// - `combined_limit_bytes >= max(max_stdout, max_stderr)`；
/// - `resources.max_output_bytes >= output.combined_limit_bytes`；
/// - `process.max_processes == resources.max_processes`；
/// - `filesystem.isolate_root` / `deny_host_paths` 依赖 `isolate_filesystem`；
/// - 所有限额取值都在 `nsk-core::validation` 的边界内（越界一律钳制 + `NSK1211`）。
///
/// `relaxed` 是能力预检在 `relax_unsupported` 下放行的能力键：
/// 对应的要求域在这里从策略里摘除（P0-2 修复：不摘除的话内核仍按
/// 全隔离 fail-closed，把一次显式降级变成 500）。
fn build_policy(
    limits: &judge::ResourceLimits,
    output: &judge::OutputPolicy,
    network: judge::NetworkPolicy,
    relaxed: &[&'static str],
    relax_isolation: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> CorePolicy {
    let mut policy = CorePolicy::minimal();

    if let Some(ns) = limits.wall_time_ns {
        policy.resources.wall_time = clamp_wall_time(ns, diagnostics);
    }
    if let Some(ns) = limits.cpu_time_ns {
        // 内核要求 0 < cpu_time <= wall_time：越界钳制而不是被拒。
        policy.resources.cpu_time =
            Some(clamp_cpu_time(ns, policy.resources.wall_time, diagnostics));
    }
    // `None` = 未要求 CPU 速率：显式清掉 minimal 的 1 核默认值，
    // 否则跑多线程程序会被无声地限速。
    policy.resources.cpu_quota = limits
        .cpu_rate_limit_milli
        .map(|milli| clamp_cpu_quota(milli, diagnostics));
    if let Some(bytes) = limits.memory_bytes {
        policy.resources.memory_bytes = clamp_memory(bytes, diagnostics);
    }
    if let Some(processes) = limits.max_processes {
        let clamped = processes.clamp(validation::MIN_PROCESSES, validation::MAX_PROCESSES);
        if clamped != processes {
            push_clamp_note(
                diagnostics,
                "max_processes",
                u64::from(processes),
                u64::from(clamped),
            );
        }
        policy.resources.max_processes = clamped;
        policy.process.max_processes = clamped;
    }
    if let Some(bytes) = limits.max_file_size_bytes {
        policy.resources.max_file_size_bytes = bytes.clamp(
            validation::MIN_FILE_SIZE_BYTES,
            validation::MAX_FILE_SIZE_BYTES,
        );
    }
    // 磁盘限额：内核没有硬配额，靠工作区看门狗反应式执行（§7.4）；
    // 越界只钳制不改语义，`None` 时保留 minimal() 的 64 MiB 参考值。
    if let Some(bytes) = limits.max_disk_bytes {
        let clamped = bytes.clamp(validation::MIN_DISK_BYTES, validation::MAX_DISK_BYTES);
        if clamped != bytes {
            push_clamp_note(diagnostics, "max_disk_bytes", bytes, clamped);
        }
        policy.resources.max_disk_bytes = clamped;
    }

    // 输出限额：`combined_limit_bytes` 由内核 supervisor 原生实施
    // （OutputTracker 同时跟踪单流与合计），服务层不自行裁剪，
    // 只负责把三个值钳进内核边界并保住两条不变量。
    let max_stdout = clamp_output("max_stdout_bytes", output.max_stdout_bytes, diagnostics);
    let max_stderr = clamp_output("max_stderr_bytes", output.max_stderr_bytes, diagnostics);
    let combined_requested = clamp_output(
        "combined_limit_bytes",
        output.combined_limit_bytes,
        diagnostics,
    );
    let combined = combined_requested.max(max_stdout).max(max_stderr);
    if combined != combined_requested {
        push_clamp_note(
            diagnostics,
            "combined_limit_bytes",
            combined_requested,
            combined,
        );
    }
    policy.output = CoreOutputPolicy {
        max_stdout_bytes: max_stdout,
        max_stderr_bytes: max_stderr,
        combined_limit_bytes: combined,
        terminate_on_limit: output.terminate_on_limit,
    };
    // `limits.max_output_bytes` 是全局输出天花板：`None` 时与 combined 对齐，
    // 显式给出时也必须 >= combined（内核校验的不变量）。
    let max_output_requested = limits
        .max_output_bytes
        .map(|bytes| clamp_output("max_output_bytes", bytes, diagnostics))
        .unwrap_or(combined);
    policy.resources.max_output_bytes = max_output_requested.max(combined);
    if policy.resources.max_output_bytes != max_output_requested {
        push_clamp_note(
            diagnostics,
            "max_output_bytes",
            max_output_requested,
            policy.resources.max_output_bytes,
        );
    }

    policy.network = match network {
        judge::NetworkPolicy::Disabled => CoreNetworkPolicy::Disabled,
        judge::NetworkPolicy::Loopback => CoreNetworkPolicy::LoopbackOnly,
    };
    // 隔离与安全策略保持最小档案的 fail-closed 默认（所有域都要求隔离）。
    policy.isolation = IsolationPolicy::default();
    policy.filesystem = FilesystemPolicy::default();
    policy.security = SecurityPolicy::default();
    policy.process = ProcessPolicy {
        max_processes: policy.resources.max_processes,
        kill_process_tree: true,
        allow_daemonize: false,
    };

    strip_relaxed_requirements(&mut policy, relaxed, diagnostics);

    if relax_isolation {
        // 只有单测会走到这里（见 `with_relaxed_isolation_for_tests`）。
        // 与 `nsk-cli --no-isolation` 等价：显式摘除隔离要求，而不是让内核
        // 悄悄放行。
        policy.isolation = IsolationPolicy {
            isolate_process: false,
            isolate_filesystem: false,
            isolate_network: false,
            isolate_ipc: false,
            isolate_uts: false,
        };
        policy.filesystem.isolate_root = false;
        policy.filesystem.deny_host_paths = false;
        policy.security.drop_privileges = false;
        policy.security.no_new_privileges = false;
        diagnostics.push(Diagnostic::new(
            "NSK1214",
            "isolation requirements were dropped by the test-only relaxed profile",
        ));
    }

    policy
}

/// 把 `relax_unsupported` 放行的能力键落到内核策略上：摘除对应的要求域。
///
/// 每个键的摘除范围与内核 `nsk-policy` 的 fail-closed 检查一一对应；
/// 无法摘除的限额（内核必填且零机制时必拒）保持原值，由内核自己裁决——
/// 那仍然是 fail-closed，不是静默放行。
fn strip_relaxed_requirements(
    policy: &mut CorePolicy,
    relaxed: &[&'static str],
    diagnostics: &mut Vec<Diagnostic>,
) {
    let mut stripped: Vec<&'static str> = Vec::new();
    for &key in relaxed {
        match key {
            capability::ISOLATION_PROCESS => {
                policy.isolation.isolate_process = false;
                stripped.push("isolation.process");
            }
            capability::ISOLATION_FILESYSTEM => {
                policy.isolation.isolate_filesystem = false;
                // 内核校验：isolate_root / deny_host_paths 都依赖文件系统
                // 隔离，必须一起摘除，否则策略自身矛盾（POLICY_CONFLICT）。
                policy.filesystem.isolate_root = false;
                policy.filesystem.deny_host_paths = false;
                stripped.push("isolation.filesystem");
            }
            capability::ISOLATION_NETWORK => {
                policy.isolation.isolate_network = false;
                stripped.push("isolation.network");
            }
            capability::ISOLATION_IPC => {
                policy.isolation.isolate_ipc = false;
                stripped.push("isolation.ipc");
            }
            capability::ISOLATION_UTS => {
                policy.isolation.isolate_uts = false;
                stripped.push("isolation.uts");
            }
            capability::SECURITY_NO_NEW_PRIVILEGES => {
                policy.security.no_new_privileges = false;
                stripped.push("security.no_new_privileges");
            }
            capability::LIMIT_CPU_TIME => {
                // 内核侧本来就是 Option：摘除 = 不限。
                policy.resources.cpu_time = None;
                policy.resources.cpu_quota = None;
                stripped.push("limits.cpu_time");
            }
            // memory / processes 在内核是必填且零机制时必拒（没有「不限」
            // 的编码）；磁盘内核本来就降级为 advisory；输出由 supervisor
            // 无条件实施；取消不涉及策略。这些键没有可摘除的域。
            capability::LIMIT_MEMORY
            | capability::LIMIT_PROCESSES
            | capability::LIMIT_DISK
            | capability::LIMIT_OUTPUT
            | capability::LIFECYCLE_CANCEL => {}
            other => diagnostics.push(
                Diagnostic::new(
                    DIAG_RELAX_UNKNOWN,
                    format!("relaxed capability '{other}' has no kernel policy mapping; ignored"),
                )
                .with_detail(serde_json::json!({ "capability": other })),
            ),
        }
    }
    if !stripped.is_empty() {
        diagnostics.push(
            Diagnostic::new(
                DIAG_RELAX_STRIPPED,
                format!(
                    "kernel policy requirements dropped under relax_unsupported: {}",
                    stripped.join(", ")
                ),
            )
            .with_detail(serde_json::json!({ "stripped": stripped })),
        );
    }
}

fn clamp_wall_time(ns: u64, diagnostics: &mut Vec<Diagnostic>) -> Duration {
    let requested = Duration::from_nanos(ns);
    let clamped = requested.clamp(validation::MIN_WALL_TIME, validation::MAX_WALL_TIME);
    if clamped != requested {
        push_clamp_note(
            diagnostics,
            "wall_time_ns",
            ns,
            clamped.as_nanos().min(u128::from(u64::MAX)) as u64,
        );
    }
    clamped
}

/// 内核不变量：`0 < cpu_time <= wall_time`。
fn clamp_cpu_time(ns: u64, wall_time: Duration, diagnostics: &mut Vec<Diagnostic>) -> Duration {
    let requested = Duration::from_nanos(ns);
    let clamped = requested.clamp(Duration::from_nanos(1), wall_time);
    if clamped != requested {
        push_clamp_note(
            diagnostics,
            "cpu_time_ns",
            ns,
            clamped.as_nanos().min(u128::from(u64::MAX)) as u64,
        );
    }
    clamped
}

fn clamp_cpu_quota(milli: u32, diagnostics: &mut Vec<Diagnostic>) -> CpuQuota {
    let requested = f64::from(milli) / 1000.0;
    let cores = requested.clamp(validation::MIN_CPU_CORES, validation::MAX_CPU_CORES);
    if cores != requested {
        push_clamp_note(
            diagnostics,
            "cpu_rate_limit_milli",
            u64::from(milli),
            (cores * 1000.0) as u64,
        );
    }
    CpuQuota::new(cores)
}

fn clamp_memory(bytes: u64, diagnostics: &mut Vec<Diagnostic>) -> u64 {
    let clamped = bytes.clamp(validation::MIN_MEMORY_BYTES, validation::MAX_MEMORY_BYTES);
    if clamped != bytes {
        push_clamp_note(diagnostics, "memory_bytes", bytes, clamped);
    }
    clamped
}

fn clamp_output(field: &str, bytes: u64, diagnostics: &mut Vec<Diagnostic>) -> u64 {
    let clamped = bytes.clamp(validation::MIN_OUTPUT_BYTES, validation::MAX_OUTPUT_BYTES);
    if clamped != bytes {
        push_clamp_note(diagnostics, field, bytes, clamped);
    }
    clamped
}

fn push_clamp_note(diagnostics: &mut Vec<Diagnostic>, field: &str, requested: u64, applied: u64) {
    diagnostics.push(
        Diagnostic::new(
            DIAG_LIMIT_CLAMPED,
            format!("{field} {requested} is outside the kernel bounds; clamped to {applied}"),
        )
        .with_detail(
            serde_json::json!({ "field": field, "requested": requested, "applied": applied }),
        ),
    );
}

/// 需要由内核创建并放行写入的子目录。
///
/// 只有 `copy_in` / `copy_out` 的父目录与工作目录需要；工作区根本身始终可写。
fn writable_subdirs(
    copy_in: &BTreeMap<String, Vec<u8>>,
    copy_out: &[String],
    working_directory: Option<&str>,
) -> Vec<PathBuf> {
    let mut dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut note = |path: &str| {
        if let Some(parent) = Path::new(path).parent() {
            if !parent.as_os_str().is_empty() {
                dirs.insert(parent.to_path_buf());
            }
        }
    };

    for name in copy_in.keys() {
        note(name);
    }
    for name in copy_out {
        if name != STDOUT_STREAM && name != STDERR_STREAM {
            note(name);
        }
    }
    if let Some(dir) = working_directory {
        dirs.insert(PathBuf::from(dir));
    }

    dirs.into_iter().collect()
}

// ─────────────────────────── 工作区读写 ───────────────────────────

/// 把 `copy_in` 的字节写进工作区。
///
/// 用 `create_new` 而不是「先检查再写」：`copy_in` 的目标只可能是我们刚写进去
/// 的文件，出现已存在的路径就意味着请求里有重复/逃逸，直接失败比覆盖安全。
fn materialize_copy_in(root: &Path, files: &BTreeMap<String, Vec<u8>>) -> Result<(), BackendError> {
    for (name, bytes) in files {
        let target = root.join(name);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent).map_err(|err| {
                BackendError::Internal(format!(
                    "cannot create the directory for copy_in entry {name:?}: {err}"
                ))
            })?;
        }
        // 复核父目录没有因为符号链接跑到工作区外面（工作区由内核建，正常情况不会）。
        verify_inside(root, target.parent().unwrap_or(root)).map_err(|err| {
            BackendError::Internal(format!("copy_in entry {name:?} is unsafe: {err}"))
        })?;

        std::fs::write(&target, bytes).map_err(|err| {
            BackendError::Internal(format!("cannot write copy_in entry {name:?}: {err}"))
        })?;
        tracing::debug!(file = %name, bytes = bytes.len(), "copy_in materialized");
    }
    Ok(())
}

/// 读回 `copy_out`。
///
/// 读不到的文件**不放进** `files`：`nsk-judge` 会据此判定 `File Error`，
/// 这比返回一个空文件诚实得多。工作区整体不可读才是硬错误（内核侧异常）。
fn read_copy_out(
    root: &Path,
    requested: &[String],
    files: &mut BTreeMap<String, Vec<u8>>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(), BackendError> {
    let mut workspace_files = requested
        .iter()
        .filter(|name| name.as_str() != STDOUT_STREAM && name.as_str() != STDERR_STREAM);

    if workspace_files.next().is_none() {
        return Ok(());
    }
    if !root.is_dir() {
        return Err(BackendError::Internal(format!(
            "workspace {} disappeared before copy_out could be read",
            root.display()
        )));
    }

    for name in requested {
        if name == STDOUT_STREAM || name == STDERR_STREAM {
            continue;
        }
        let target = root.join(name);
        match verify_inside(root, &target) {
            Err(reason) => {
                diagnostics.push(Diagnostic::new(
                    DIAG_COPY_OUT_MISSING,
                    format!("copy_out entry {name:?} was not read: {reason}"),
                ));
            }
            Ok(()) => match std::fs::read(&target) {
                Ok(bytes) => {
                    files.insert(name.clone(), bytes);
                }
                Err(err) => {
                    diagnostics.push(Diagnostic::new(
                        DIAG_COPY_OUT_MISSING,
                        format!("copy_out entry {name:?} could not be read: {err}"),
                    ));
                }
            },
        }
    }
    Ok(())
}

/// 确认 `path` 解析后仍在 `root` 内（符号链接逃逸的第二道校验）。
fn verify_inside(root: &Path, path: &Path) -> Result<(), String> {
    let resolved = path
        .canonicalize()
        .map_err(|err| format!("path {} is not accessible: {err}", path.display()))?;
    if !resolved.starts_with(root) {
        return Err(format!(
            "path {} escapes the workspace {}",
            resolved.display(),
            root.display()
        ));
    }
    Ok(())
}

fn collect_streams(
    result: &SandboxResult,
    requested: &[String],
    files: &mut BTreeMap<String, Vec<u8>>,
) {
    for name in requested {
        match name.as_str() {
            STDOUT_STREAM => {
                files.insert(name.clone(), result.output.stdout.retained.clone());
            }
            STDERR_STREAM => {
                files.insert(name.clone(), result.output.stderr.retained.clone());
            }
            _ => {}
        }
    }
}

// ─────────────────────────── 结果映射 ───────────────────────────

/// 内核结果 → 服务层结果；证据（usage / diagnostics / 信号）全量透传。
fn build_outcome(
    result: Arc<SandboxResult>,
    files: BTreeMap<String, Vec<u8>>,
    mut diagnostics: Vec<Diagnostic>,
) -> SandboxOutcome {
    let status = map_status(result.status);
    diagnostics.extend(result.diagnostics.iter().map(map_diagnostic));

    if let Some(exit) = result.exit_info {
        if let Some(signal) = exit.signal {
            diagnostics.push(
                Diagnostic::new(
                    DIAG_SIGNALLED,
                    format!(
                        "process was terminated by signal {signal}{}",
                        if exit.core_dumped {
                            " (core dumped)"
                        } else {
                            ""
                        }
                    ),
                )
                .with_detail(serde_json::json!({
                    "signal": signal,
                    "core_dumped": exit.core_dumped,
                })),
            );
        }
    }

    let usage = &result.resource_usage;
    SandboxOutcome {
        status,
        exit_status: result.exit_info.and_then(|exit| exit.exit_code),
        cpu_time_ns: usage
            .cpu_time
            .map(|d| d.as_nanos().min(u128::from(u64::MAX)) as u64)
            .unwrap_or(0),
        wall_time_ns: usage.wall_time.as_nanos().min(u128::from(u64::MAX)) as u64,
        memory_peak_bytes: usage.memory_peak_bytes.unwrap_or(0),
        files,
        diagnostics,
    }
}

/// 内核状态 → 镜像状态。13 个变体逐个列出，**不用 `_ =>` 兜底**：
/// 内核新增状态时这里必须编译失败，而不是悄悄折叠。
///
/// P0-2 收口结论：这个函数留在 `nsk-server` 而不是放进 `nsk-judge`——
/// 镜像层的全部意义就是让 `nsk-judge` 不依赖 `nsk-core`，把映射函数挪过去
/// 会迫使编排层引入内核依赖，方向反了。漂移守门由三件套承担：
/// 无 `_ =>` 的穷尽 match（编译期）、`maps_every_kernel_status`（变体逐个断言）、
/// `mirror_status_matches_the_kernel`（序列化名称与 `is_kernel_failure` 逐变体对齐）。
fn map_status(status: CoreStatus) -> SandboxStatus {
    match status {
        CoreStatus::Success => SandboxStatus::Success,
        CoreStatus::NonZeroExit => SandboxStatus::NonZeroExit,
        CoreStatus::TimeLimitExceeded => SandboxStatus::TimeLimitExceeded,
        CoreStatus::CpuLimitExceeded => SandboxStatus::CpuLimitExceeded,
        CoreStatus::MemoryLimitExceeded => SandboxStatus::MemoryLimitExceeded,
        CoreStatus::ProcessLimitExceeded => SandboxStatus::ProcessLimitExceeded,
        CoreStatus::OutputLimitExceeded => SandboxStatus::OutputLimitExceeded,
        CoreStatus::DiskLimitExceeded => SandboxStatus::DiskLimitExceeded,
        CoreStatus::Cancelled => SandboxStatus::Cancelled,
        CoreStatus::SpawnFailed => SandboxStatus::SpawnFailed,
        CoreStatus::IsolationFailed => SandboxStatus::IsolationFailed,
        CoreStatus::ResourceLimitUnavailable => SandboxStatus::ResourceLimitUnavailable,
        CoreStatus::InternalError => SandboxStatus::InternalError,
    }
}

/// 内核诊断 → 服务层诊断：code / message 原样保留，严重级别与附加说明放进 `detail`。
fn map_diagnostic(source: &nsk_core::diagnostic::Diagnostic) -> Diagnostic {
    let mapped = Diagnostic::new(source.code.clone(), source.message.clone());
    match &source.details {
        Some(details) => mapped.with_detail(serde_json::json!({
            "source": "nsk",
            "severity": source.severity,
            "details": details,
        })),
        None => mapped.with_detail(serde_json::json!({
            "source": "nsk",
            "severity": source.severity,
        })),
    }
}

// ─────────────────────────── 能力映射 ───────────────────────────

fn platform_name(platform: Platform) -> &'static str {
    match platform {
        Platform::Linux => "linux",
        Platform::MacOS => "macos",
        Platform::Windows => "windows",
        Platform::Unknown => "unknown",
    }
}

/// 内核能力状态 → 镜像能力状态。
///
/// 内核有 6 种状态，镜像只有 3 种。压缩规则是**保守**的：
/// `PermissionDenied` / `NotConfigured` / `Unknown` 一律落到 `Failed`
/// （"有机制但当前用不上"），只有内核明确说"本平台没有这个机制"才是
/// `Unsupported`。`Unknown` 绝不升级成 `Available`——那是 fail-open。
fn map_capability_status(status: CapabilityStatus) -> CapabilityState {
    match status {
        CapabilityStatus::Available => CapabilityState::Available,
        CapabilityStatus::Unsupported => CapabilityState::Unsupported,
        CapabilityStatus::PermissionDenied => CapabilityState::Failed,
        CapabilityStatus::NotConfigured => CapabilityState::Failed,
        CapabilityStatus::Failed => CapabilityState::Failed,
        CapabilityStatus::Unknown => CapabilityState::Failed,
    }
}

/// 多个备选机制里挑最优状态。
///
/// 优先级 `Available > Failed > Unsupported`：只要有一条路能走就算可用；
/// 全都走不通时，`Failed` 比 `Unsupported` 更可操作（"能修" vs "平台没有"）。
fn combine_status(statuses: &[CapabilityStatus]) -> CapabilityState {
    let mut worst = CapabilityState::Unsupported;
    for status in statuses {
        match map_capability_status(*status) {
            CapabilityState::Available => return CapabilityState::Available,
            CapabilityState::Failed => worst = CapabilityState::Failed,
            CapabilityState::Unsupported => {}
        }
    }
    worst
}

/// 把内核 `PlatformCapabilities` 逐键映射成服务层能力快照。
///
/// 每一项都写明"服务层这个键由内核的哪些机制兑现"，不做布尔化压缩：
/// 客户端需要区分"平台没有"和"有但坏了"，运维也需要知道原因。
fn map_capabilities(core: &nsk_core::capability::PlatformCapabilities) -> PlatformCapabilities {
    let isolation = &core.isolation;
    let resources = &core.resources;
    let mut caps = BTreeMap::new();

    caps.insert(
        capability::ISOLATION_PROCESS.to_string(),
        map_capability_status(isolation.pid_namespace),
    );
    caps.insert(
        capability::ISOLATION_FILESYSTEM.to_string(),
        combine_status(&[isolation.filesystem_isolation, isolation.mount_namespace]),
    );
    caps.insert(
        capability::ISOLATION_NETWORK.to_string(),
        combine_status(&[isolation.network_isolation, isolation.network_namespace]),
    );
    caps.insert(
        capability::ISOLATION_IPC.to_string(),
        map_capability_status(isolation.ipc_namespace),
    );
    caps.insert(
        capability::ISOLATION_UTS.to_string(),
        map_capability_status(isolation.uts_namespace),
    );
    caps.insert(
        capability::SECURITY_NO_NEW_PRIVILEGES.to_string(),
        map_capability_status(core.security.no_new_privileges),
    );
    caps.insert(
        capability::LIMIT_CPU_TIME.to_string(),
        combine_status(&[
            resources.controllers.cpu,
            resources.cgroup_v2,
            resources.rlimits,
        ]),
    );
    caps.insert(
        capability::LIMIT_MEMORY.to_string(),
        combine_status(&[
            resources.controllers.memory,
            resources.rlimit_address_space,
            resources.memory_watchdog,
            resources.job_objects,
        ]),
    );
    caps.insert(
        capability::LIMIT_PROCESSES.to_string(),
        combine_status(&[
            resources.controllers.pids,
            resources.rlimit_processes,
            resources.process_watchdog,
            resources.job_objects,
        ]),
    );
    caps.insert(
        capability::LIMIT_DISK.to_string(),
        combine_status(&[resources.disk_quota, resources.disk_watchdog]),
    );
    // 输出限额由内核 supervisor 自行实施（有界 retained 前缀），
    // 与操作系统的资源机制无关，因此在任何能跑内核的平台上都可用。
    caps.insert(
        capability::LIMIT_OUTPUT.to_string(),
        CapabilityState::Available,
    );
    caps.insert(
        capability::LIFECYCLE_CANCEL.to_string(),
        combine_status(&[resources.process_tree_kill]),
    );

    PlatformCapabilities::new(
        format!("nsk-{}", platform_name(core.platform)),
        platform_name(core.platform),
        caps,
    )
}

// ─────────────────────────── 错误映射 ───────────────────────────

/// 内核错误 → 后端错误。
///
/// 铁律：**任何内核失败都不能变成 `Accepted`**。拦截在创建前的错误映射成
/// 隔离/限额类（fail-closed），已发生的执行失败映射成 `SpawnFailed` / `Internal`。
fn kernel_error(err: &SandboxError, diagnostics: &[Diagnostic]) -> BackendError {
    let mut message = err.to_string();
    if !diagnostics.is_empty() {
        let notes: Vec<String> = diagnostics
            .iter()
            .map(|d| format!("{}: {}", d.code, d.message))
            .collect();
        message.push_str(&format!(" (diagnostics: {})", notes.join("; ")));
    }

    match err {
        SandboxError::CapabilityInsufficient { .. } | SandboxError::Isolation(_) => {
            BackendError::IsolationFailed(message)
        }
        SandboxError::ResourceLimit(_) => BackendError::CapabilityUnavailable {
            capability: "kernel.resource_limit".to_string(),
            state: CapabilityState::Failed,
        },
        SandboxError::Spawn(_) => BackendError::SpawnFailed(message),
        SandboxError::Cancelled => BackendError::Cancelled,
        SandboxError::Provider { .. } => BackendError::IsolationFailed(message),
        // 策略校验失败说明服务层映射有缺口（能拦的在 mapping 里就拦了），
        // 生命周期/IO/内部错误都是内核侧问题：一律按内部错误上报，
        // 绝不猜成某个"看起来合理"的判题结果。
        _ => BackendError::Internal(message),
    }
}

// ─────────────────────────── 回收守卫 ───────────────────────────

/// 回收路径标签，只用于日志与审查（`git grep "CleanupPath::"` 能数出五条）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CleanupPath {
    /// 成功返回。
    Success,
    /// `create` / `copyIn` 落盘 / `start` / `wait` 失败。
    Failure,
    /// 服务层超时把 future drop 掉（`Drop` 兜底）。
    Timeout,
    /// 取消。
    Cancelled,
    /// `wait` 之后工作区已不可读。
    CopyOutFailed,
}

impl CleanupPath {
    fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::Failure => "failure",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::CopyOutFailed => "copy_out_failed",
        }
    }
}

/// 沙箱资源回收守卫。
///
/// `create` 之前就 arm，因为内核在 `create` 里就已经可能建出工作区；
/// 而工作区路径由 `id` 派生，所以那时候我们已经知道自己要收什么。
struct SandboxCleanup {
    runtime: Runtime,
    id: SandboxId,
    workspace_root: PathBuf,
    released: bool,
}

impl SandboxCleanup {
    fn arm(runtime: Runtime, id: SandboxId, workspace_root: PathBuf) -> Self {
        Self {
            runtime,
            id,
            workspace_root,
            released: false,
        }
    }

    /// 显式回收；返回回收过程中产生的诊断（挂进响应，不吞掉）。
    async fn release(&mut self, path: CleanupPath) -> Vec<Diagnostic> {
        if self.released {
            return Vec::new();
        }
        self.released = true;
        tracing::debug!(
            sandbox_id = %self.id,
            path = path.as_str(),
            "releasing sandbox resources"
        );
        cleanup_sandbox(&self.runtime, self.id, &self.workspace_root).await
    }
}

impl Drop for SandboxCleanup {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        // 走到这里只剩一种情况：future 在回收之前被 drop（服务层 `504` 超时
        // 会把 `execute()` 的 future 直接丢掉，拿不到 await 的机会）。
        // 进程树由内核的 wall_time 限额兜底终止，这里只负责把资源交还给内核。
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                sandbox_id = %self.id,
                "sandbox cleanup dropped outside a tokio runtime; resources may leak until the kernel forgets them"
            );
            return;
        };
        tracing::warn!(
            sandbox_id = %self.id,
            path = CleanupPath::Timeout.as_str(),
            "execution future was dropped before cleanup; scheduling it in the background"
        );
        let runtime = self.runtime.clone();
        let id = self.id;
        let workspace_root = self.workspace_root.clone();
        handle.spawn(async move {
            let diagnostics = cleanup_sandbox(&runtime, id, &workspace_root).await;
            for diagnostic in diagnostics {
                tracing::warn!(code = %diagnostic.code, message = %diagnostic.message, "cleanup issue");
            }
        });
    }
}

/// 真正的回收动作：内核侧 cleanup（幂等）+ 删掉我们自己留着的工作区。
///
/// 内核在正常收尾时已经 clean 过一次（`cleanup_done` 幂等），所以这里通常是
/// 一次空转；真正干活的是删工作区——因为 `cleanup_on_exit` 被我们关掉了。
async fn cleanup_sandbox(
    runtime: &Runtime,
    id: SandboxId,
    workspace_root: &Path,
) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    match runtime.manager().cleanup(id).await {
        // `create` 连注册都没走到（例如 provider 探测失败）时是 NotFound，
        // 这不是问题：本来就没有资源可收。
        Ok(_) | Err(SandboxError::NotFound(_)) => {}
        Err(SandboxError::Cleanup(nested)) => {
            for diagnostic in nested {
                diagnostics.push(map_diagnostic(&diagnostic));
            }
        }
        Err(err) => diagnostics.push(Diagnostic::new(
            DIAG_CLEANUP_FAILED,
            format!("sandbox {id} cleanup failed: {err}"),
        )),
    }

    match std::fs::remove_dir_all(workspace_root) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => diagnostics.push(Diagnostic::new(
            DIAG_CLEANUP_FAILED,
            format!(
                "sandbox {id} workspace {} could not be removed: {err}",
                workspace_root.display()
            ),
        )),
    }

    diagnostics
}

#[cfg(test)]
mod tests {
    use super::*;
    use judge::OutputPolicy;
    use nsk_core::capability::{
        CgroupControllers, IsolationCapabilities, PlatformCapabilities as CoreCapabilities,
        ResourceCapabilities, SecurityCapabilities, ToolInfo,
    };
    use nsk_workspace::manager::WorkspaceManager;

    fn workspace_root() -> PathBuf {
        Path::new("/tmp/nsk-workspaces/nsk-ws-abc12345").to_path_buf()
    }

    fn sample_spec() -> SandboxSpec {
        SandboxSpec {
            executable: "/bin/echo".to_string(),
            args: vec!["hi".to_string()],
            env: vec![("PATH".to_string(), "/bin".to_string())],
            working_directory: Some("sub".to_string()),
            stdin: StdinSpec::Bytes(b"3\n".to_vec()),
            limits: judge::ResourceLimits {
                cpu_time_ns: Some(1_000_000),
                wall_time_ns: Some(2_000_000_000),
                memory_bytes: Some(256 * 1024 * 1024),
                max_processes: Some(8),
                cpu_rate_limit_milli: Some(1500),
                max_file_size_bytes: Some(1024 * 1024),
                max_disk_bytes: Some(32 * 1024 * 1024),
                max_output_bytes: Some(4096),
            },
            output: OutputPolicy {
                max_stdout_bytes: 2048,
                max_stderr_bytes: 1024,
                combined_limit_bytes: 4096,
                terminate_on_limit: true,
            },
            network: judge::NetworkPolicy::Disabled,
            copy_in: BTreeMap::from([("a/b.txt".to_string(), b"x".to_vec())]),
            copy_out: vec!["stdout".to_string(), "a/b.txt".to_string()],
            relaxed_capabilities: Vec::new(),
        }
    }

    /// 内核 13 个状态 ↔ 镜像 13 个状态的全量对照表，多个测试共用。
    const STATUS_PAIRS: [(CoreStatus, SandboxStatus); 13] = [
        (CoreStatus::Success, SandboxStatus::Success),
        (CoreStatus::NonZeroExit, SandboxStatus::NonZeroExit),
        (
            CoreStatus::TimeLimitExceeded,
            SandboxStatus::TimeLimitExceeded,
        ),
        (
            CoreStatus::CpuLimitExceeded,
            SandboxStatus::CpuLimitExceeded,
        ),
        (
            CoreStatus::MemoryLimitExceeded,
            SandboxStatus::MemoryLimitExceeded,
        ),
        (
            CoreStatus::ProcessLimitExceeded,
            SandboxStatus::ProcessLimitExceeded,
        ),
        (
            CoreStatus::OutputLimitExceeded,
            SandboxStatus::OutputLimitExceeded,
        ),
        (
            CoreStatus::DiskLimitExceeded,
            SandboxStatus::DiskLimitExceeded,
        ),
        (CoreStatus::Cancelled, SandboxStatus::Cancelled),
        (CoreStatus::SpawnFailed, SandboxStatus::SpawnFailed),
        (CoreStatus::IsolationFailed, SandboxStatus::IsolationFailed),
        (
            CoreStatus::ResourceLimitUnavailable,
            SandboxStatus::ResourceLimitUnavailable,
        ),
        (CoreStatus::InternalError, SandboxStatus::InternalError),
    ];

    /// 预热规格必须满足内核的策略不变量。
    ///
    /// 这些关系一旦写错，预热会以 `PolicyValidation` 失败——而预热失败只留一条
    /// WARN，很容易被忽略，结果是「以为预热了其实没有」。把关系式钉在测试里。
    #[test]
    fn warmup_spec_satisfies_the_kernel_invariants() {
        let planned = plan_request(
            warmup_spec("printf 'int main(){return 0;}' | g++ -O2 -x c++ - -o w"),
            SandboxId::new(),
            &workspace_root(),
            false,
        )
        .expect("warmup spec must plan");

        // 交给内核自己的校验器判定：手抄不变量容易漏项，而预热失败只留 WARN，
        // 漏掉的那一项会安静地让预热失效。
        nsk_policy::validate::validate_spec(&planned.spec)
            .expect("the kernel must accept the warmup spec");

        // 与真实请求同一条 /bin/sh -c 路径：否则预热命中的路径和用户请求不同，
        // 会出现「预热到了但用户那条路还是冷的」。
        assert_eq!(planned.spec.command.executable, PathBuf::from("/bin/sh"));
        assert_eq!(planned.spec.command.args.len(), 2);
        assert!(matches!(planned.spec.command.stdin, CoreStdin::Closed));
        assert!(planned.copy_in.is_empty());
        assert!(planned.copy_out.is_empty());
    }

    #[test]
    fn maps_every_kernel_status() {
        // 内核 13 个变体必须一个不漏地出现在断言表里。
        assert_eq!(STATUS_PAIRS.len(), 13);
        for (kernel, expected) in STATUS_PAIRS {
            assert_eq!(map_status(kernel), expected, "status {kernel:?}");
        }
    }

    /// 镜像与内核不允许语义漂移：序列化名称（客户端可见的 `status` 字符串）
    /// 与 `is_kernel_failure` 分类必须逐变体一致。
    #[test]
    fn mirror_status_matches_the_kernel() {
        for (kernel, mirror) in STATUS_PAIRS {
            let kernel_name = serde_json::to_string(&kernel).expect("kernel status serializes");
            assert_eq!(
                kernel_name,
                format!("\"{}\"", mirror.as_str()),
                "serialized name drift on {kernel:?}"
            );
            assert_eq!(
                kernel.is_kernel_failure(),
                mirror.is_kernel_failure(),
                "failure classification drift on {kernel:?}"
            );
        }
    }

    /// `nsk-judge::types::bounds` 是 `nsk-core::validation` 的镜像常量，
    /// 取值必须逐字节一致（漂移会让客户端收到 500 而不是 400）。
    #[test]
    fn kernel_bounds_match_the_mirror() {
        assert_eq!(judge::bounds::MAX_ARGS, validation::MAX_ARGS);
        assert_eq!(judge::bounds::MAX_ARG_LEN, validation::MAX_ARG_LEN);
        assert_eq!(judge::bounds::MAX_ENV_COUNT, validation::MAX_ENV_COUNT);
        assert_eq!(judge::bounds::MAX_ENV_KEY_LEN, validation::MAX_ENV_KEY_LEN);
        assert_eq!(
            judge::bounds::MAX_ENV_VALUE_LEN,
            validation::MAX_ENV_VALUE_LEN
        );
        for key in ["PATH", "_A1", "1A", "A-B", "A B", ""] {
            assert_eq!(
                judge::bounds::is_valid_env_key(key),
                validation::is_valid_env_key(key),
                "env key rule drift on {key:?}"
            );
        }
    }

    /// `NSK_COMPAT_VERSION` 必须等于内核工作区的真实版本（设计稿 §13-7
    /// 的版本口径）：内核升级而这里没跟上时，这个测试会失败。
    #[test]
    fn compat_version_matches_the_kernel_workspace() {
        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        let workspace_root = manifest_dir
            .join("../..")
            .canonicalize()
            .expect("workspace root");
        let root_manifest =
            std::fs::read_to_string(workspace_root.join("Cargo.toml")).expect("workspace manifest");
        // workspace 根用 path 依赖指向内核检出，从那里找到内核的位置。
        let dep_line = root_manifest
            .lines()
            .find(|line| line.trim_start().starts_with("nsk-core"))
            .expect("nsk-core dependency in workspace manifest");
        let dep_path = dep_line
            .split("path = \"")
            .nth(1)
            .and_then(|rest| rest.split('"').next())
            .expect("nsk-core path");
        let core_dir = workspace_root.join(dep_path);
        let core_manifest =
            std::fs::read_to_string(core_dir.join("Cargo.toml")).expect("nsk-core manifest");

        let version = if core_manifest.contains("version.workspace") {
            // nsk-core 用 version.workspace = true：版本在内核工作区根部。
            let kernel_ws = std::fs::read_to_string(core_dir.join("../../Cargo.toml"))
                .expect("kernel workspace manifest");
            manifest_section_version(&kernel_ws, "[workspace.package]")
        } else {
            manifest_section_version(&core_manifest, "[package]")
        };
        assert_eq!(
            version.as_deref(),
            Some(NSK_COMPAT_VERSION),
            "NSK_COMPAT_VERSION is stale; bump it after re-checking the mapping"
        );
    }

    /// 从 Cargo 清单的某个 section 里读 `version = "..."`。
    fn manifest_section_version(manifest: &str, section: &str) -> Option<String> {
        let mut in_section = false;
        for line in manifest.lines() {
            let line = line.trim();
            if line.starts_with('[') {
                in_section = line == section;
                continue;
            }
            if in_section && line.starts_with("version") {
                return line.split('"').nth(1).map(str::to_string);
            }
        }
        None
    }

    #[test]
    fn kernel_failure_states_stay_errors() {
        for status in [
            CoreStatus::SpawnFailed,
            CoreStatus::IsolationFailed,
            CoreStatus::ResourceLimitUnavailable,
            CoreStatus::InternalError,
        ] {
            assert!(
                map_status(status).is_kernel_failure(),
                "{status:?} must stay a kernel failure"
            );
        }
    }

    #[test]
    fn maps_capability_status_without_collapsing() {
        assert_eq!(
            map_capability_status(CapabilityStatus::Available),
            CapabilityState::Available
        );
        assert_eq!(
            map_capability_status(CapabilityStatus::Unsupported),
            CapabilityState::Unsupported
        );
        // 有机制但用不上 ≠ 平台没有；Unknown 绝不升级成 Available。
        for status in [
            CapabilityStatus::PermissionDenied,
            CapabilityStatus::NotConfigured,
            CapabilityStatus::Failed,
            CapabilityStatus::Unknown,
        ] {
            assert_eq!(map_capability_status(status), CapabilityState::Failed);
        }
    }

    #[test]
    fn combines_alternative_mechanisms() {
        use CapabilityStatus::*;
        assert_eq!(
            combine_status(&[Unsupported, Available]),
            CapabilityState::Available
        );
        assert_eq!(
            combine_status(&[Unsupported, PermissionDenied]),
            CapabilityState::Failed
        );
        assert_eq!(
            combine_status(&[Unsupported, Unsupported]),
            CapabilityState::Unsupported
        );
        assert_eq!(
            combine_status(&[Failed, Unsupported]),
            CapabilityState::Failed
        );
    }

    fn core_caps() -> CoreCapabilities {
        CoreCapabilities {
            platform: Platform::Linux,
            isolation: IsolationCapabilities {
                filesystem_isolation: CapabilityStatus::Available,
                network_isolation: CapabilityStatus::Unsupported,
                mount_namespace: CapabilityStatus::Available,
                network_namespace: CapabilityStatus::PermissionDenied,
                pid_namespace: CapabilityStatus::Available,
                ipc_namespace: CapabilityStatus::Unsupported,
                uts_namespace: CapabilityStatus::Available,
                launcher: ToolInfo::default(),
                ..IsolationCapabilities::default()
            },
            resources: ResourceCapabilities {
                cgroup_v2: CapabilityStatus::Available,
                controllers: CgroupControllers {
                    cpu: CapabilityStatus::Available,
                    memory: CapabilityStatus::NotConfigured,
                    pids: CapabilityStatus::Available,
                },
                rlimits: CapabilityStatus::Available,
                rlimit_address_space: CapabilityStatus::Available,
                rlimit_processes: CapabilityStatus::Available,
                process_tree_kill: CapabilityStatus::Available,
                disk_quota: CapabilityStatus::Unsupported,
                disk_watchdog: CapabilityStatus::Available,
                ..ResourceCapabilities::default()
            },
            security: SecurityCapabilities {
                no_new_privileges: CapabilityStatus::Available,
                ..SecurityCapabilities::default()
            },
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn maps_capabilities_key_by_key() {
        let mapped = map_capabilities(&core_caps());
        assert_eq!(mapped.platform, "linux");
        assert_eq!(mapped.provider, "nsk-linux");
        assert_eq!(
            mapped.state(capability::ISOLATION_PROCESS),
            CapabilityState::Available
        );
        assert_eq!(
            mapped.state(capability::ISOLATION_FILESYSTEM),
            CapabilityState::Available
        );
        // 域能力 Unsupported，但机制存在的 namespace 是 PermissionDenied：
        // 备选机制择优后应当是 Failed，而不是悄悄当成可用。
        assert_eq!(
            mapped.state(capability::ISOLATION_NETWORK),
            CapabilityState::Failed
        );
        assert_eq!(
            mapped.state(capability::ISOLATION_IPC),
            CapabilityState::Unsupported
        );
        assert_eq!(
            mapped.state(capability::ISOLATION_UTS),
            CapabilityState::Available
        );
        assert_eq!(
            mapped.state(capability::SECURITY_NO_NEW_PRIVILEGES),
            CapabilityState::Available
        );
        assert_eq!(
            mapped.state(capability::LIMIT_MEMORY),
            CapabilityState::Available
        );
        assert_eq!(
            mapped.state(capability::LIMIT_DISK),
            CapabilityState::Available
        );
        assert_eq!(
            mapped.state(capability::LIMIT_OUTPUT),
            CapabilityState::Available
        );
        // 未知键仍然是 fail-closed。
        assert_eq!(
            mapped.state("isolation.something_new"),
            CapabilityState::Unsupported
        );
    }

    #[test]
    fn unmapped_platform_reports_unsupported_isolation() {
        let caps = CoreCapabilities::unimplemented(Platform::Windows, "provider pending");
        let mapped = map_capabilities(&caps);
        assert_eq!(mapped.platform, "windows");
        for key in [
            capability::ISOLATION_PROCESS,
            capability::ISOLATION_FILESYSTEM,
            capability::ISOLATION_NETWORK,
            capability::ISOLATION_IPC,
            capability::ISOLATION_UTS,
        ] {
            assert_eq!(
                mapped.state(key),
                CapabilityState::Unsupported,
                "capability {key}"
            );
        }
    }

    #[test]
    fn maps_request_into_kernel_spec() {
        let id = SandboxId::new();
        let root = workspace_root();
        let planned = plan_request(sample_spec(), id, &root, false).expect("valid mapping");

        assert_eq!(planned.spec.id, id);
        assert_eq!(planned.spec.command.executable, PathBuf::from("/bin/echo"));
        assert_eq!(planned.spec.command.args, vec![OsString::from("hi")]);
        // 工作目录是宿主路径：工作区根 + 相对路径。
        assert_eq!(planned.spec.command.working_directory, root.join("sub"));
        assert_eq!(
            planned.spec.command.stdin,
            CoreStdin::Bytes(b"3\n".to_vec())
        );
        assert_eq!(
            planned.spec.environment.variables,
            vec![EnvironmentVariable::new("PATH", "/bin")]
        );

        // 工作区：内核建目录（root 为空），且不删（copyOut 要读）。
        assert!(planned.spec.workspace.root.as_os_str().is_empty());
        assert!(!planned.spec.workspace.cleanup_on_exit);
        assert_eq!(
            planned.spec.workspace.writable_paths,
            vec![PathBuf::from("a"), PathBuf::from("sub")]
        );

        // 限额逐项落地。
        let resources = &planned.spec.policy.resources;
        assert_eq!(resources.wall_time, Duration::from_secs(2));
        assert_eq!(resources.cpu_time, Some(Duration::from_millis(1)));
        assert_eq!(resources.memory_bytes, 256 * 1024 * 1024);
        assert_eq!(resources.max_processes, 8);
        assert_eq!(resources.max_file_size_bytes, 1024 * 1024);
        assert_eq!(resources.max_output_bytes, 4096);
        assert_eq!(resources.cpu_quota.map(|quota| quota.cores), Some(1.5));
        assert_eq!(planned.spec.policy.output.max_stdout_bytes, 2048);
        assert_eq!(planned.spec.policy.output.combined_limit_bytes, 4096);
        assert_eq!(planned.spec.policy.network, CoreNetworkPolicy::Disabled);
        // 隔离保持 fail-closed 默认：所有域都要求隔离。
        assert!(planned.spec.policy.isolation.isolate_network);
        assert!(planned.spec.policy.isolation.isolate_ipc);
        assert!(planned.spec.policy.filesystem.deny_host_paths);
        assert!(planned.spec.policy.security.no_new_privileges);
        assert!(planned.diagnostics.is_empty());
    }

    #[test]
    fn unrequested_limits_use_reference_defaults() {
        let mut spec = sample_spec();
        spec.limits = judge::ResourceLimits::default();
        spec.working_directory = None;
        spec.copy_in.clear();
        spec.copy_out = vec!["stdout".to_string()];

        let planned =
            plan_request(spec, SandboxId::new(), &workspace_root(), false).expect("mapping");
        let policy = &planned.spec.policy;
        // `None` 不是"无限"：未要求的限额沿用内核 minimal 参考档案的取值。
        assert_eq!(policy.resources.wall_time, Duration::from_secs(5));
        assert_eq!(policy.resources.memory_bytes, 256 * 1024 * 1024);
        assert_eq!(policy.resources.max_processes, 16);
        // CPU 速率未要求时不能悄悄套用 1 核默认值。
        assert_eq!(policy.resources.cpu_quota, None);
        assert_eq!(policy.resources.cpu_time, None);
        assert!(planned
            .spec
            .command
            .working_directory
            .as_os_str()
            .is_empty());
    }

    #[test]
    fn clamps_out_of_bound_limits_with_diagnostics() {
        let mut spec = sample_spec();
        spec.limits.wall_time_ns = Some(1); // 1ns
        spec.limits.memory_bytes = Some(1); // 1B
        spec.limits.max_processes = Some(0);

        let planned =
            plan_request(spec, SandboxId::new(), &workspace_root(), false).expect("mapping");
        assert_eq!(
            planned.spec.policy.resources.wall_time,
            validation::MIN_WALL_TIME
        );
        assert_eq!(
            planned.spec.policy.resources.memory_bytes,
            validation::MIN_MEMORY_BYTES
        );
        assert_eq!(
            planned.spec.policy.resources.max_processes,
            validation::MIN_PROCESSES
        );
        assert!(planned
            .diagnostics
            .iter()
            .all(|d| d.code == DIAG_LIMIT_CLAMPED));
        assert_eq!(planned.diagnostics.len(), 3);
    }

    /// 内核不变量 `0 < cpu_time <= wall_time`：越界钳制 + 诊断，而不是
    /// 放行进内核换一个 `PolicyValidation`（500）。
    #[test]
    fn clamps_cpu_time_into_the_wall_time_window() {
        let mut spec = sample_spec();
        spec.limits.wall_time_ns = Some(2_000_000_000); // 2s
        spec.limits.cpu_time_ns = Some(10_000_000_000); // 10s > wall
        let planned =
            plan_request(spec, SandboxId::new(), &workspace_root(), false).expect("mapping");
        assert_eq!(
            planned.spec.policy.resources.cpu_time,
            Some(Duration::from_secs(2))
        );
        assert!(planned
            .diagnostics
            .iter()
            .any(|d| d.code == DIAG_LIMIT_CLAMPED && d.message.contains("cpu_time_ns")));

        // 0 也是非法值（内核要求 > 0）。
        let mut spec = sample_spec();
        spec.limits.cpu_time_ns = Some(0);
        let planned =
            plan_request(spec, SandboxId::new(), &workspace_root(), false).expect("mapping");
        assert_eq!(
            planned.spec.policy.resources.cpu_time,
            Some(Duration::from_nanos(1))
        );
    }

    /// CPU 速率两端都钳到内核边界（0.05 ..= 1024 核）。
    #[test]
    fn clamps_cpu_quota_to_kernel_bounds() {
        let mut spec = sample_spec();
        spec.limits.cpu_rate_limit_milli = Some(2_000_000); // 2000 核
        let planned =
            plan_request(spec, SandboxId::new(), &workspace_root(), false).expect("mapping");
        assert_eq!(
            planned.spec.policy.resources.cpu_quota.map(|q| q.cores),
            Some(validation::MAX_CPU_CORES)
        );

        let mut spec = sample_spec();
        spec.limits.cpu_rate_limit_milli = Some(10); // 0.01 核
        let planned =
            plan_request(spec, SandboxId::new(), &workspace_root(), false).expect("mapping");
        assert_eq!(
            planned.spec.policy.resources.cpu_quota.map(|q| q.cores),
            Some(validation::MIN_CPU_CORES)
        );
        assert!(planned
            .diagnostics
            .iter()
            .all(|d| d.code == DIAG_LIMIT_CLAMPED));
    }

    /// 输出三值钳进内核边界，且两条不变量始终成立：
    /// `combined >= max(stdout, stderr)`、`resources.max_output >= combined`。
    #[test]
    fn clamps_output_limits_and_keeps_kernel_invariants() {
        let mut spec = sample_spec();
        spec.output = OutputPolicy {
            max_stdout_bytes: 100, // < MIN_OUTPUT_BYTES
            max_stderr_bytes: 4096,
            combined_limit_bytes: 50, // < 单流上限
            terminate_on_limit: true,
        };
        spec.limits.max_output_bytes = Some(10); // < combined
        let planned =
            plan_request(spec, SandboxId::new(), &workspace_root(), false).expect("mapping");
        let policy = &planned.spec.policy;
        assert_eq!(policy.output.max_stdout_bytes, validation::MIN_OUTPUT_BYTES);
        assert_eq!(policy.output.max_stderr_bytes, 4096);
        assert_eq!(
            policy.output.combined_limit_bytes,
            policy
                .output
                .max_stdout_bytes
                .max(policy.output.max_stderr_bytes)
        );
        assert!(policy.resources.max_output_bytes >= policy.output.combined_limit_bytes);
        assert!(planned
            .diagnostics
            .iter()
            .all(|d| d.code == DIAG_LIMIT_CLAMPED));

        // 显式给出的 max_output_bytes 在合法时被尊重，而不是被 combined 覆盖。
        let mut spec = sample_spec();
        spec.limits.max_output_bytes = Some(64 * 1024);
        let planned =
            plan_request(spec, SandboxId::new(), &workspace_root(), false).expect("mapping");
        assert_eq!(planned.spec.policy.resources.max_output_bytes, 64 * 1024);
        assert!(planned.diagnostics.is_empty());
    }

    /// P0-2 修复的核心理由：relax 放行的能力必须落到内核策略上，
    /// 否则内核按全隔离 fail-closed，把显式降级变成 500。
    #[test]
    fn relaxed_capabilities_strip_the_matching_policy_domains() {
        let mut spec = sample_spec();
        spec.relaxed_capabilities = vec![
            capability::ISOLATION_PROCESS,
            capability::ISOLATION_FILESYSTEM,
            capability::ISOLATION_NETWORK,
            capability::ISOLATION_IPC,
            capability::ISOLATION_UTS,
            capability::SECURITY_NO_NEW_PRIVILEGES,
            capability::LIMIT_CPU_TIME,
        ];
        let planned =
            plan_request(spec, SandboxId::new(), &workspace_root(), false).expect("mapping");
        let policy = &planned.spec.policy;

        assert!(!policy.isolation.isolate_process);
        assert!(!policy.isolation.isolate_filesystem);
        assert!(!policy.isolation.isolate_network);
        assert!(!policy.isolation.isolate_ipc);
        assert!(!policy.isolation.isolate_uts);
        assert!(!policy.security.no_new_privileges);
        // 内核校验：isolate_root / deny_host_paths 依赖文件系统隔离，一起摘除。
        assert!(!policy.filesystem.isolate_root);
        assert!(!policy.filesystem.deny_host_paths);
        // limits.cpu_time 的摘除 = 内核侧 Option 归 None（不限）。
        assert_eq!(policy.resources.cpu_time, None);
        assert_eq!(policy.resources.cpu_quota, None);

        let note = planned
            .diagnostics
            .iter()
            .find(|d| d.code == DIAG_RELAX_STRIPPED)
            .expect("strip diagnostic");
        assert!(note.message.contains("isolation.filesystem"));
        assert!(note.message.contains("security.no_new_privileges"));
    }

    /// 没有可摘除域的限额键保持原值（内核自己 fail-closed 裁决），
    /// 未知键产出诊断而不是被静默吞掉。
    #[test]
    fn relax_keeps_unstrippable_limits_and_flags_unknown_keys() {
        let mut spec = sample_spec();
        spec.relaxed_capabilities = vec![
            capability::LIMIT_MEMORY,
            capability::LIMIT_PROCESSES,
            capability::LIMIT_DISK,
            "isolation.from_the_future",
        ];
        let planned =
            plan_request(spec, SandboxId::new(), &workspace_root(), false).expect("mapping");
        let policy = &planned.spec.policy;

        // 值原样保留：内核没有任何机制时仍会 fail-closed，这才是诚实的。
        assert_eq!(policy.resources.memory_bytes, 256 * 1024 * 1024);
        assert_eq!(policy.resources.max_processes, 8);
        assert!(planned
            .diagnostics
            .iter()
            .any(|d| d.code == DIAG_RELAX_UNKNOWN));
        // 没有域被摘除，就不该有 NSK1215。
        assert!(!planned
            .diagnostics
            .iter()
            .any(|d| d.code == DIAG_RELAX_STRIPPED));
    }

    #[test]
    fn derives_the_kernel_workspace_root() {
        // 路径派生必须与内核 `WorkspaceManager::prepare` 完全一致，
        // 否则 copyIn 会写到另一个目录里（静默丢文件，最难查的那种 bug）。
        let base = std::env::temp_dir().join("nsk-judge-workspace-derivation-test");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("temp base");

        let config = WorkspaceManagerConfig {
            base_dir: Some(base.clone()),
            ..WorkspaceManagerConfig::default()
        };
        let manager = WorkspaceManager::new(config.clone());
        let id = SandboxId::new();

        let kernel = manager
            .prepare(&WorkspaceSpec::ephemeral(), &id)
            .expect("kernel workspace");
        // 与 `NskBackend::with_provider` 完全相同的派生方式。
        let derived = config
            .effective_base()
            .canonicalize()
            .expect("canonical base")
            .join(format!("{}{}", config.prefix, id.short()));

        assert_eq!(kernel.root, derived);
        assert!(kernel.kernel_created);

        manager.cleanup(&kernel).expect("kernel cleanup");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_copy_in_that_escapes_the_workspace() {
        let base = std::env::temp_dir().join("nsk-judge-copy-in-escape-test");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("temp base");
        let root = base.canonicalize().expect("canonical");

        // `..` 已在 DTO 层被拒；这里守住的是落盘前的那一道（符号链接 / 绝对路径）。
        let files = BTreeMap::from([("/etc/passwd".to_string(), b"x".to_vec())]);
        let err = materialize_copy_in(&root, &files).unwrap_err();
        assert!(matches!(err, BackendError::Internal(_)));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn copy_out_missing_files_are_reported_not_invented() {
        let base = std::env::temp_dir().join("nsk-judge-copy-out-test");
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).expect("temp base");
        let root = base.canonicalize().expect("canonical");
        std::fs::write(root.join("present.txt"), b"ok").expect("seed file");

        let mut files = BTreeMap::new();
        let mut diagnostics = Vec::new();
        let requested = vec!["present.txt".to_string(), "absent.txt".to_string()];
        read_copy_out(&root, &requested, &mut files, &mut diagnostics).expect("readable workspace");

        assert_eq!(
            files.get("present.txt").map(Vec::as_slice),
            Some(b"ok".as_slice())
        );
        // 读不到就是不放进 files（服务层据此判 File Error），绝不伪造空内容。
        assert!(!files.contains_key("absent.txt"));
        assert!(diagnostics.iter().any(|d| d.code == DIAG_COPY_OUT_MISSING));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn copy_out_of_a_vanished_workspace_is_fatal() {
        let root = std::env::temp_dir().join("nsk-judge-copy-out-vanished");
        let _ = std::fs::remove_dir_all(&root);
        let mut files = BTreeMap::new();
        let mut diagnostics = Vec::new();
        let err = read_copy_out(
            &root,
            &["out.txt".to_string()],
            &mut files,
            &mut diagnostics,
        )
        .unwrap_err();
        assert!(matches!(err, BackendError::Internal(_)));
    }

    #[test]
    fn stream_outputs_come_from_the_kernel_result() {
        let mut result = SandboxResult::new(SandboxId::new(), CoreStatus::Success);
        result.output.stdout.retained = b"hi\n".to_vec();
        result.output.stderr.retained = b"warn\n".to_vec();

        let mut files = BTreeMap::new();
        collect_streams(
            &result,
            &[
                "stdout".to_string(),
                "stderr".to_string(),
                "out.txt".to_string(),
            ],
            &mut files,
        );
        assert_eq!(
            files.get("stdout").map(Vec::as_slice),
            Some(b"hi\n".as_slice())
        );
        assert_eq!(
            files.get("stderr").map(Vec::as_slice),
            Some(b"warn\n".as_slice())
        );
        assert!(!files.contains_key("out.txt"));
    }

    #[test]
    fn outcome_keeps_usage_and_diagnostics() {
        let mut result = SandboxResult::new(SandboxId::new(), CoreStatus::MemoryLimitExceeded);
        result.exit_info = Some(nsk_core::result::ExitInfo::from_signal(9, false));
        result.resource_usage.cpu_time = Some(Duration::from_millis(3));
        result.resource_usage.wall_time = Duration::from_millis(7);
        result.resource_usage.memory_peak_bytes = Some(4096);
        result.diagnostics = vec![nsk_core::diagnostic::Diagnostic::error(
            nsk_core::diagnostic::codes::OOM_CONFIRMED,
            "cgroup memory.events oom_kill=1",
        )];

        let outcome = build_outcome(Arc::new(result), BTreeMap::new(), Vec::new());
        assert_eq!(outcome.status, SandboxStatus::MemoryLimitExceeded);
        // 信号终止没有退出码，但证据不能被丢掉。
        assert_eq!(outcome.exit_status, None);
        assert_eq!(outcome.cpu_time_ns, 3_000_000);
        assert_eq!(outcome.wall_time_ns, 7_000_000);
        assert_eq!(outcome.memory_peak_bytes, 4096);
        assert!(outcome.diagnostics.iter().any(|d| d.code == "NSK4101"));
        assert!(outcome.diagnostics.iter().any(|d| d.code == DIAG_SIGNALLED));
    }

    #[test]
    fn kernel_errors_never_become_accepted() {
        let cases = [
            SandboxError::Isolation("bwrap missing".into()),
            SandboxError::Spawn("exec failed".into()),
            SandboxError::ResourceLimit("cgroup unavailable".into()),
            SandboxError::CapabilityInsufficient {
                code: "NSK1100".into(),
                message: "no pid namespace".into(),
            },
            SandboxError::Internal("boom".into()),
            SandboxError::Cancelled,
        ];
        for err in cases {
            let mapped = kernel_error(&err, &[]);
            assert!(
                mapped.status().is_kernel_failure() || mapped.status() == SandboxStatus::Cancelled
            );
        }
        assert!(matches!(
            kernel_error(&SandboxError::Cancelled, &[]),
            BackendError::Cancelled
        ));
    }

    #[tokio::test]
    async fn fails_closed_when_the_provider_cannot_isolate() {
        // 内核自带的 mock provider 明确报告"不建立任何隔离"。请求全隔离的
        // spec 时必须被拒绝，且不能有结果出来（哪怕是 Success）。
        let backend = NskBackend::with_provider(
            nsk_provider::create_mock_provider(),
            NskBackendConfig::default(),
        )
        .await
        .expect("backend with mock provider");

        // 诚实上报：mock provider 不是真实内核。
        assert!(!backend.provider_info().real_kernel);
        assert_eq!(backend.provider_info().name, "mock");

        let mut spec = sample_spec();
        spec.copy_in.clear();
        spec.copy_out = vec!["stdout".to_string()];
        spec.working_directory = None;

        let err = backend
            .execute(spec, CancelToken::new())
            .await
            .expect_err("full isolation cannot be honoured by the mock provider");
        assert_eq!(err.status(), SandboxStatus::IsolationFailed);
    }

    #[tokio::test]
    async fn cancelled_requests_never_reach_create() {
        let backend = NskBackend::with_provider(
            nsk_provider::create_mock_provider(),
            NskBackendConfig::default(),
        )
        .await
        .expect("backend with mock provider");

        let cancel = CancelToken::new();
        cancel.cancel();
        let err = backend
            .execute(sample_spec(), cancel)
            .await
            .expect_err("already-cancelled request must be refused");
        assert!(matches!(err, BackendError::Cancelled));
    }

    /// 全链路：create → copyIn → start → wait → copyOut → cleanup。
    ///
    /// 用 mock provider + 显式放开隔离，目的是让**编排本身**在开发机上就被
    /// 覆盖；真正的隔离执行由 P0-3 的 Linux 集成测试负责。
    #[tokio::test]
    async fn runs_a_program_end_to_end_and_reclaims_the_workspace() {
        let base = std::env::temp_dir().join(format!("nsk-judge-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let backend = NskBackend::with_relaxed_isolation_for_tests(
            nsk_provider::create_mock_provider(),
            NskBackendConfig {
                workspace_base: Some(base.clone()),
                ..NskBackendConfig::default()
            },
        )
        .await
        .expect("backend with mock provider");

        let mut spec = sample_spec();
        spec.executable = "/bin/cat".to_string();
        spec.args = vec!["data.txt".to_string()];
        spec.working_directory = None;
        spec.env.clear();
        spec.copy_in = BTreeMap::from([("data.txt".to_string(), b"hello kernel\n".to_vec())]);
        spec.copy_out = vec!["stdout".to_string(), "data.txt".to_string()];
        spec.limits = judge::ResourceLimits {
            wall_time_ns: Some(10_000_000_000),
            ..judge::ResourceLimits::default()
        };

        let outcome = backend
            .execute(spec, CancelToken::new())
            .await
            .expect("sandbox should run");

        assert_eq!(outcome.status, SandboxStatus::Success);
        assert_eq!(outcome.exit_status, Some(0));
        // copyIn 真的落到了工作区，程序能读到（`cat data.txt` 原样输出）。
        assert_eq!(
            outcome.files.get("stdout").map(Vec::as_slice),
            Some(b"hello kernel\n".as_slice())
        );
        // copyOut 读回的是工作区里的文件本身。
        assert_eq!(
            outcome.files.get("data.txt").map(Vec::as_slice),
            Some(b"hello kernel\n".as_slice())
        );
        assert!(outcome.wall_time_ns > 0);

        // 成功路径也必须回收：基准目录下不应残留任何工作区。
        let leftovers = leftover_entries(&base);
        assert!(
            leftovers.is_empty(),
            "workspace should be reclaimed, found {leftovers:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 执行失败后同样不能留下工作区（`create` 之后 `start` 失败的那条路径）。
    #[tokio::test]
    async fn a_failed_start_leaves_no_workspace_behind() {
        let base = std::env::temp_dir().join(format!("nsk-judge-e2e-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let backend = NskBackend::with_relaxed_isolation_for_tests(
            nsk_provider::create_mock_provider(),
            NskBackendConfig {
                workspace_base: Some(base.clone()),
                ..NskBackendConfig::default()
            },
        )
        .await
        .expect("backend with mock provider");

        let mut spec = sample_spec();
        // 不存在的可执行文件：内核能建工作区与隔离，但 spawn 一定失败。
        spec.executable = "/nonexistent/nsk-judge-binary".to_string();
        spec.args.clear();
        spec.working_directory = None;
        spec.copy_in.clear();
        spec.copy_out.clear();

        let err = backend
            .execute(spec, CancelToken::new())
            .await
            .expect_err("spawning a missing executable must fail");
        assert!(!matches!(err, BackendError::Cancelled));

        let leftovers = leftover_entries(&base);
        assert!(
            leftovers.is_empty(),
            "workspace should be reclaimed on the failure path, found {leftovers:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 取消路径：`CancelToken` → `cancel(id)`，等到终态再收尾。
    #[tokio::test]
    async fn cancel_is_forwarded_and_the_tree_is_reclaimed() {
        let base =
            std::env::temp_dir().join(format!("nsk-judge-e2e-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let backend = NskBackend::with_relaxed_isolation_for_tests(
            nsk_provider::create_mock_provider(),
            NskBackendConfig {
                workspace_base: Some(base.clone()),
                ..NskBackendConfig::default()
            },
        )
        .await
        .expect("backend with mock provider");

        let mut spec = sample_spec();
        spec.executable = "/bin/sleep".to_string();
        spec.args = vec!["5".to_string()];
        spec.working_directory = None;
        spec.env.clear();
        spec.copy_in.clear();
        spec.copy_out = vec!["stdout".to_string()];
        spec.limits = judge::ResourceLimits {
            wall_time_ns: Some(30_000_000_000),
            ..judge::ResourceLimits::default()
        };

        let cancel = CancelToken::new();
        let handle = cancel.handle();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            handle.cancel();
        });

        let started = std::time::Instant::now();
        let outcome = backend
            .execute(spec, cancel)
            .await
            .expect("a cancelled run still reports its terminal state");
        let elapsed = started.elapsed();

        assert_eq!(outcome.status, SandboxStatus::Cancelled);
        // 5 秒的程序必须在取消后被终止，而不是等它自己跑完。
        assert!(
            elapsed < Duration::from_secs(3),
            "cancel should not wait for the program to finish (took {elapsed:?})"
        );
        assert!(
            !outcome.files.contains_key("stdout") || outcome.files["stdout"].is_empty(),
            "cancelled runs do not fabricate output"
        );

        let leftovers = leftover_entries(&base);
        assert!(
            leftovers.is_empty(),
            "workspace should be reclaimed after cancellation, found {leftovers:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 列出基准目录下残留的工作区（`<base>/nsk-workspaces/*`）。
    fn leftover_entries(base: &Path) -> Vec<String> {
        let workspaces = base.join("nsk-workspaces");
        match std::fs::read_dir(&workspaces) {
            Ok(entries) => entries
                .flatten()
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => panic!("cannot inspect {}: {err}", workspaces.display()),
        }
    }

    /// P0-2 的 relax 传导全链路：mock provider 什么隔离都没有，
    /// `relax_unsupported` 放行的降级必须落到内核策略上并真的执行，
    /// 而不是被内核按「全隔离」拒成 500（修复前的行为）。
    ///
    /// 走的是**生产装配**（`with_provider`，非 test-only relax 档）+
    /// 真实编排器：DTO → 预检 → relax 传导 → 内核策略 → 执行。
    #[tokio::test]
    async fn relaxed_requests_execute_instead_of_failing_closed_in_the_kernel() {
        let base = std::env::temp_dir().join(format!("nsk-judge-e2e-relax-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let backend = NskBackend::with_provider(
            nsk_provider::create_mock_provider(),
            NskBackendConfig {
                workspace_base: Some(base.clone()),
                ..NskBackendConfig::default()
            },
        )
        .await
        .expect("backend with mock provider");

        let executor = nsk_judge::Executor::new(
            Arc::new(backend),
            Arc::new(nsk_file_store::FileStore::new(
                nsk_file_store::FileStoreConfig::default(),
            )),
            nsk_judge::JudgeConfig {
                allow_relax_unsupported: true,
                ..nsk_judge::JudgeConfig::default()
            },
        );

        // 不 relax：能力预检 fail-closed（422 / NSK3000），不会触碰内核。
        let strict: nsk_judge::dto::RunRequest = serde_json::from_str(
            r#"{"cmd": [{"args": ["/bin/echo", "hi"], "copy_out": ["stdout"]}]}"#,
        )
        .expect("request");
        let err = executor.run(strict).await.expect_err("must refuse");
        assert_eq!(err.code(), "NSK3000");

        // relax：每一项降级都有诊断，且程序真的执行了。
        let relaxed: nsk_judge::dto::RunRequest = serde_json::from_str(
            r#"{"cmd": [{"args": ["/bin/echo", "relaxed"], "copy_out": ["stdout"]}], "relax_unsupported": true}"#,
        )
        .expect("request");
        let response = executor
            .run(relaxed)
            .await
            .expect("a relaxed run must execute, not fail closed in the kernel");

        assert_eq!(response.verdict, "Accepted");
        assert_eq!(
            response.files.get("stdout").map(String::as_str),
            Some("relaxed\n")
        );
        // 服务层预检的降级诊断 + 后端策略摘除的诊断，一条都不能少。
        assert!(response.diagnostics.iter().any(|d| d.code == "NSK3001"));
        assert!(response
            .diagnostics
            .iter()
            .any(|d| d.code == DIAG_RELAX_STRIPPED));

        // 降级执行同样要回收工作区。
        let leftovers = leftover_entries(&base);
        assert!(
            leftovers.is_empty(),
            "workspace should be reclaimed after a relaxed run, found {leftovers:?}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }
}
