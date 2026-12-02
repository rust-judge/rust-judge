//! 编排层配置。

use std::time::Duration;

use crate::verdict::VerdictMode;

/// 判题层配置。
#[derive(Debug, Clone)]
pub struct JudgeConfig {
    /// 并发执行预算。
    pub max_parallelism: usize,
    /// 单次请求允许的最大输出字节数（stdout + stderr 合计）。
    pub max_output_bytes: u64,
    /// 单个读回文件的大小上限，同时作为文件缓存单文件上限。
    pub max_file_bytes: u64,
    /// 服务层保护性超时。超过该时间仍未拿到终态，返回 `504`。
    pub request_timeout: Duration,
    /// 单次请求允许声明的 `copy_out` / `copy_out_cached` 条目总数。
    pub max_copy_out_files: usize,
    /// verdict 输出口径。
    pub verdict_mode: VerdictMode,
    /// 是否允许请求主动降级不支持的能力要求。
    pub allow_relax_unsupported: bool,
}

impl Default for JudgeConfig {
    fn default() -> Self {
        Self {
            max_parallelism: 8,
            max_output_bytes: 8 * 1024 * 1024,
            max_file_bytes: 64 * 1024 * 1024,
            request_timeout: Duration::from_secs(30),
            max_copy_out_files: 16,
            verdict_mode: VerdictMode::Extended,
            allow_relax_unsupported: false,
        }
    }
}
