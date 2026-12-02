//! 服务入口。

use std::future::IntoFuture;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use nsk_judge::backend::ExecutorBackend;
use nsk_judge::mock::MockBackend;
use nsk_server::backend::{
    ensure_backend_is_honest, CapabilitySummary, NskBackend, NskBackendConfig, WarmupOutcome,
};
use nsk_server::config::BackendKind;
use nsk_server::{router, AppState, ServerConfig};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

/// 关停时的排空硬上限：超过就放弃等待并如实报失败。
const SHUTDOWN_DRAIN: Duration = Duration::from_secs(15);

#[tokio::main]
async fn main() -> ExitCode {
    let raw_args: Vec<String> = std::env::args().skip(1).collect();

    if raw_args.iter().any(|arg| arg == "-h" || arg == "--help") {
        print!("{}", ServerConfig::help());
        return ExitCode::SUCCESS;
    }
    if raw_args.iter().any(|arg| arg == "-V" || arg == "--version") {
        println!("nsk-server {}", env!("CARGO_PKG_VERSION"));
        return ExitCode::SUCCESS;
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,tower_http=warn")),
        )
        .init();

    let config = match ServerConfig::from_env().and_then(|mut config| {
        config.apply_args(&raw_args)?;
        Ok(config)
    }) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("configuration error: {err}");
            eprintln!("\n{}", ServerConfig::help());
            return ExitCode::FAILURE;
        }
    };

    if config.auth_token.is_none() && !config.bind.ip().is_loopback() {
        tracing::warn!(
            bind = %config.bind,
            "listening on a non-loopback address without --auth-token; anyone who can reach this port can execute code"
        );
    }

    let backend = match build_backend(&config).await {
        Ok(backend) => backend,
        Err(message) => {
            tracing::error!("{message}");
            return ExitCode::FAILURE;
        }
    };
    let provider = backend.provider_info();

    // 第二道守门：`nsk` 装配成功还不够，provider 必须是真实内核。
    // 内核自带的 mock provider 会"装配成功、能力看起来可用"，但什么都不执行；
    // 继续启动就是静默降级，直接拒绝。
    if let Err(err) = ensure_backend_is_honest(config.backend, &provider) {
        tracing::error!("{err}");
        return ExitCode::FAILURE;
    }

    let capabilities = backend.capabilities();
    if !provider.real_kernel {
        tracing::warn!(
            provider = %provider.name,
            "no real sandbox kernel is wired in: /run returns scripted results and executes nothing"
        );
    }
    log_backend_summary(&provider, &capabilities, config.backend);

    let state = AppState::new(backend, config.clone());

    // 后台清扫过期缓存文件；容量与 TTL 是 fileId 泄漏的兜底手段。
    {
        let files = Arc::clone(&state.files);
        let interval = config.sweep_interval;
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            loop {
                ticker.tick().await;
                let removed = files.sweep();
                if removed > 0 {
                    tracing::debug!(removed, "swept expired cached files");
                }
            }
        });
    }

    let app = router(Arc::clone(&state));

    let listener = match TcpListener::bind(config.bind).await {
        Ok(listener) => listener,
        Err(err) => {
            tracing::error!(bind = %config.bind, error = %err, "failed to bind");
            return ExitCode::FAILURE;
        }
    };

    tracing::info!(
        bind = %config.bind,
        provider = %provider.name,
        parallelism = config.max_parallelism,
        auth = config.auth_token.is_some(),
        cors = config.cors.as_str(),
        "nsk-server listening"
    );

    // 信号 → 取消在途执行 → 停止接受新连接并排空。
    //
    // 三件事分开做是有原因的：取消必须发生在 axum 开始排空**之前**，
    // 否则排空会一直等那些跑满 wall_time 的判题（分钟级），系统管理器
    // 通常只给几十秒就会 SIGKILL——那才是真正留下孤儿进程树的路径。
    let (signal_seen, signal_rx) = tokio::sync::oneshot::channel();
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let shutdown_token = state.shutdown_token();
    tokio::spawn(async move {
        wait_for_signal().await;
        shutdown_token.cancel();
        tracing::info!("cancelling in-flight executions before draining");
        let _ = signal_seen.send(());
        // 留一点时间让取消传播到内核，再让 axum 收口。
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _ = stop_tx.send(());
    });

    let drain = async move {
        let _ = stop_rx.await;
    };
    // axum 0.8 的 `WithGracefulShutdown` 只实现 `IntoFuture`，
    // 要放进 select/timeout 得先显式转成 future。
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(drain)
        .into_future();
    tokio::pin!(server);

    // 正常运行时**没有**超时；只有收到信号之后的排空阶段才有硬上限：
    // 取消后的执行应当几毫秒内收尾，真拖过上限就放弃等待并如实报失败。
    let outcome = tokio::select! {
        result = &mut server => result,
        _ = signal_rx => {
            match tokio::time::timeout(SHUTDOWN_DRAIN, &mut server).await {
                Ok(result) => result,
                Err(_) => {
                    tracing::error!(
                        after_ms = SHUTDOWN_DRAIN.as_millis() as u64,
                        "in-flight executions did not drain in time; exiting with possible leftovers"
                    );
                    return ExitCode::FAILURE;
                }
            }
        }
    };

    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            tracing::error!(error = %err, "server error");
            ExitCode::FAILURE
        }
    }
}

/// 选择执行后端。
///
/// 真实内核缺失时**启动失败**，不退回桩后端：静默降级会让人以为沙箱在跑，
/// 而实际上代码是裸奔执行的（桩后端则根本不执行）。
async fn build_backend(config: &ServerConfig) -> Result<Arc<dyn ExecutorBackend>, String> {
    match config.backend {
        BackendKind::Mock => Ok(Arc::new(MockBackend::all_available())),
        BackendKind::Nsk => {
            let kernel_config = NskBackendConfig {
                workspace_base: config.workspace_base.clone(),
                warmup: config.warmup,
                ..NskBackendConfig::default()
            };
            match NskBackend::from_config(kernel_config.clone()).await {
                Ok(backend) => {
                    let backend = Arc::new(backend);
                    if kernel_config.warmup {
                        spawn_warmup(Arc::clone(&backend));
                    }
                    Ok(backend)
                }
                Err(err) => Err(format!(
                    "failed to start the NSK backend: {err}. The kernel must be usable on this host \
                     (Linux: delegated cgroup v2 + bubblewrap). Use NSK_BACKEND=mock only if you \
                     really want scripted results without execution"
                )),
            }
        }
    }
}

/// 后台预热工具链。
///
/// 冷启动实测：`rustc -O` 第一次 `real 3.51s` 但 `user+sys` 只有 0.20s——
/// 慢的是云盘把编译器与标准库读进内存。预热把这笔成本挪到启动后立刻执行，
/// 用户点「运行」时工具链已经是热的。
///
/// 失败只 WARN：预热是优化，不是能力。缺 g++ 的宿主照样按原有语义拒绝请求。
fn spawn_warmup(backend: Arc<NskBackend>) {
    tokio::spawn(async move {
        tracing::info!("warming toolchains in the background");
        for report in backend.warm_toolchains().await {
            let elapsed_ms = report.elapsed.as_millis() as u64;
            match report.outcome {
                WarmupOutcome::Warmed => {
                    tracing::info!(toolchain = report.toolchain, elapsed_ms, "toolchain warmed")
                }
                WarmupOutcome::NotInstalled => tracing::info!(
                    toolchain = report.toolchain,
                    elapsed_ms,
                    "toolchain not installed on this host; warmup skipped"
                ),
                WarmupOutcome::Failed(error) => tracing::warn!(
                    toolchain = report.toolchain,
                    elapsed_ms,
                    %error,
                    "toolchain warmup failed; the first run of this language may be slow"
                ),
            }
        }
    });
}

/// 启动时打印 provider、平台与能力摘要（P0-4 定下的形态）。
///
/// 三段：
///
/// 1. **一行摘要**：后端、provider、平台、内核兼容版本、`real_kernel`，
///    以及能力的 `total / available / failed / unsupported` 计数——运维第一眼
///    就能判断"这台机器能不能用于生产"；
/// 2. **逐键明细**：每个能力键一行，不做布尔化压缩（`failed` 和 `unsupported`
///    的处置完全不同）；
/// 3. **一条退化告警**：只要有键不是 `available`，就把完整清单压成一行 WARN。
///    用 WARN 是因为这直接决定请求会不会被 422 拒绝，不该埋在 INFO 里翻。
fn log_backend_summary(
    provider: &nsk_judge::backend::ProviderInfo,
    capabilities: &nsk_judge::types::PlatformCapabilities,
    kind: BackendKind,
) {
    let summary = CapabilitySummary::of(capabilities);
    tracing::info!(
        backend = %kind.as_str(),
        provider = %provider.name,
        platform = %provider.platform,
        kernel_version = %provider.version,
        real_kernel = provider.real_kernel,
        capabilities_total = summary.total,
        capabilities_available = summary.available,
        capabilities_failed = summary.failed,
        capabilities_unsupported = summary.unsupported,
        "execution backend ready"
    );
    for (capability, state) in &capabilities.capabilities {
        tracing::info!(
            capability = %capability,
            state = state.as_str(),
            "platform capability"
        );
    }
    if !summary.all_available() {
        tracing::warn!(
            degraded = %summary.degraded.join(", "),
            "execution backend is degraded: requests requiring these capabilities are rejected with 422 (see /config for the same snapshot)"
        );
    }
}

/// 等一个关停信号（SIGINT / SIGTERM）。
async fn wait_for_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut signal) => {
                signal.recv().await;
            }
            Err(err) => {
                tracing::warn!(error = %err, "failed to install SIGTERM handler");
                std::future::pending::<()>().await;
            }
        }
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => tracing::info!("received SIGINT, shutting down"),
        _ = terminate => tracing::info!("received SIGTERM, shutting down"),
    }
}
