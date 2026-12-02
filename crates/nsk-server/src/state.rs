//! 应用状态。

use std::sync::Arc;
use std::time::{Duration, Instant};

use nsk_file_store::FileStore;
use nsk_judge::backend::{ExecutorBackend, ProviderInfo};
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
    started_at: Instant,
}

impl AppState {
    /// 按配置装配状态。
    pub fn new(backend: Arc<dyn ExecutorBackend>, config: ServerConfig) -> Arc<Self> {
        let files = Arc::new(FileStore::new(config.file_store_config()));
        let executor = Arc::new(Executor::new(
            backend,
            Arc::clone(&files),
            config.judge_config(),
        ));

        Arc::new(Self {
            executor,
            files,
            config,
            started_at: Instant::now(),
        })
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
