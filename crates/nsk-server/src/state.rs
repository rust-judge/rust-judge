//! 应用状态。

use std::sync::Arc;
use std::time::{Duration, Instant};

use nsk_file_store::FileStore;
use nsk_judge::backend::{CancelToken, ExecutorBackend, ProviderInfo};
use nsk_judge::Executor;

use crate::config::ServerConfig;

/// 共享应用状态。
pub struct AppState {
    /// 执行编排器。
    pub executor: Arc<Executor>,
    /// 文件缓存（与 `executor.files()` 同一实例）。
    pub files: Arc<FileStore>,
    /// 服务配置。
    pub config: ServerConfig,
    /// 服务级取消令牌：关停时置位，在途执行全部走取消路径。
    shutdown: CancelToken,
    started_at: Instant,
}

impl AppState {
    /// 按配置装配状态。
    pub fn new(backend: Arc<dyn ExecutorBackend>, config: ServerConfig) -> Arc<Self> {
        let files = Arc::new(FileStore::new(config.file_store_config()));
        let shutdown = CancelToken::new();
        let executor = Arc::new(
            Executor::new(backend, Arc::clone(&files), config.judge_config())
                .with_shutdown_token(shutdown.clone()),
        );

        Arc::new(Self {
            executor,
            files,
            config,
            shutdown,
            started_at: Instant::now(),
        })
    }

    /// 服务级取消句柄（给信号处理用）。
    ///
    /// 置位后：在途执行的轮询会看到取消 → 后端映射成 `cancel(id)` →
    /// 等内核确认终态 → 回收工作区，`/api/run` 以 `Cancelled` 返回。
    pub fn shutdown_token(&self) -> CancelToken {
        self.shutdown.clone()
    }

    /// 已运行时长。
    pub fn uptime(&self) -> Duration {
        self.started_at.elapsed()
    }

    /// 后端 provider 信息。
    pub fn provider(&self) -> ProviderInfo {
        self.executor.backend().provider_info()
    }
}
