//! 服务入口。

use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use nsk_judge::backend::ExecutorBackend;
use nsk_judge::mock::MockBackend;
use nsk_server::backend::NskBackend;
use nsk_server::config::BackendKind;
use nsk_server::{router, AppState, ServerConfig};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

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

    let backend = match build_backend(config.backend).await {
        Ok(backend) => backend,
        Err(message) => {
            tracing::error!("{message}");
            return ExitCode::FAILURE;
        }
    };
    let provider = backend.provider_info();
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

    let app = router(state);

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
        "nsk-server listening"
    );

    match axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
    {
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
async fn build_backend(kind: BackendKind) -> Result<Arc<dyn ExecutorBackend>, String> {
    match kind {
        BackendKind::Mock => Ok(Arc::new(MockBackend::all_available())),
        BackendKind::Nsk => match NskBackend::new().await {
            Ok(backend) => Ok(Arc::new(backend)),
            Err(err) => Err(format!(
                "failed to start the NSK backend: {err}. The kernel must be usable on this host \
                 (Linux: delegated cgroup v2 + bubblewrap). Use NSK_BACKEND=mock only if you \
                 really want scripted results without execution"
            )),
        },
    }
}

/// 启动时打印 provider、平台与能力摘要。
///
/// 这是运维判断"这台机器到底能跑什么"的第一手信息，按能力键逐条打印，
/// 不做布尔化压缩。
fn log_backend_summary(
    provider: &nsk_judge::backend::ProviderInfo,
    capabilities: &nsk_judge::types::PlatformCapabilities,
    kind: BackendKind,
) {
    tracing::info!(
        backend = kind.as_str(),
        provider = %provider.name,
        platform = %provider.platform,
        real_kernel = provider.real_kernel,
        "execution backend ready"
    );
    for (capability, state) in &capabilities.capabilities {
        tracing::info!(
            capability = %capability,
            state = state.as_str(),
            "platform capability"
        );
    }
}

async fn shutdown_signal() {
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

    // 给在途请求一点时间，但不无限等待。
    tokio::time::sleep(Duration::from_millis(100)).await;
}
