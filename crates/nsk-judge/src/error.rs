//! 服务层错误与错误码。
//!
//! 错误码是稳定契约（客户端会据此分支），HTTP 状态码只是传输层表达。

use std::time::Duration;

use nsk_file_store::StoreError;

use crate::backend::BackendError;
use crate::types::Diagnostic;

/// 判题错误。
#[derive(Debug, thiserror::Error)]
pub enum JudgeError {
    /// 请求结构非法、字段缺失或越界。
    #[error("invalid request: {message}")]
    InvalidRequest {
        /// 具体原因。
        message: String,
    },
    /// 路径不安全（绝对路径、`..`、符号链接逃逸、控制字符等）。
    #[error("invalid path {path:?}: {reason}")]
    InvalidPath {
        /// 被拒绝的路径。
        path: String,
        /// 拒绝原因。
        reason: String,
    },
    /// `copy_in` 引用的 `fileId` 不存在。
    #[error("copy_in references unknown file id: {0}")]
    FileNotFound(String),
    /// 平台能力不足，且未允许降级。
    #[error("required capability '{capability}' is {}", state.as_str())]
    CapabilityUnavailable {
        /// 缺失的能力键。
        capability: String,
        /// 该能力的状态。
        state: crate::types::CapabilityState,
        /// 附加诊断。
        diagnostics: Vec<Diagnostic>,
    },
    /// 并发预算耗尽。
    #[error("concurrency budget exhausted")]
    BudgetExhausted,
    /// 服务层保护性超时（区别于沙箱自身的 `TimeLimitExceeded`）。
    #[error("request timed out after {0:?}")]
    RequestTimeout(Duration),
    /// 文件缓存错误。
    #[error("file store error: {0}")]
    FileStore(#[from] StoreError),
    /// 后端执行失败（无法给出 `SandboxOutcome` 的路径）。
    #[error("backend failure: {message}")]
    Backend {
        /// 说明。
        message: String,
        /// 诊断。
        diagnostics: Vec<Diagnostic>,
    },
    /// 内部错误。
    #[error("internal error: {0}")]
    Internal(String),
}

impl JudgeError {
    /// 稳定错误码。
    pub fn code(&self) -> &'static str {
        match self {
            Self::InvalidRequest { .. } => "NSK1000",
            Self::InvalidPath { .. } => "NSK1001",
            Self::FileNotFound(_) => "NSK1002",
            Self::FileStore(StoreError::TooLarge { .. }) => "NSK2001",
            Self::FileStore(StoreError::Full { .. }) => "NSK2002",
            Self::FileStore(StoreError::EntryLimit { .. }) => "NSK2003",
            Self::FileStore(_) => "NSK2009",
            Self::CapabilityUnavailable { .. } => "NSK3000",
            Self::BudgetExhausted => "NSK4000",
            Self::RequestTimeout(_) => "NSK5000",
            Self::Backend { .. } => "NSK5001",
            Self::Internal(_) => "NSK5002",
        }
    }

    /// 随错误一起下发的诊断。
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        match self {
            Self::InvalidRequest { message } => vec![Diagnostic::new("NSK1000", message.clone())],
            Self::InvalidPath { path, reason } => vec![Diagnostic::new(
                "NSK1001",
                format!("path {path:?} rejected: {reason}"),
            )],
            Self::FileNotFound(id) => vec![Diagnostic::new(
                "NSK1002",
                format!("copy_in references unknown file id: {id}"),
            )],
            Self::CapabilityUnavailable { diagnostics, .. } => diagnostics.clone(),
            Self::BudgetExhausted => vec![Diagnostic::new(
                "NSK4000",
                "server concurrency budget is exhausted; retry later",
            )],
            Self::RequestTimeout(timeout) => vec![Diagnostic::new(
                "NSK5000",
                format!("service-level request timeout after {timeout:?}"),
            )],
            Self::FileStore(err) => vec![Diagnostic::new("NSK2009", err.to_string())],
            Self::Backend { diagnostics, .. } => diagnostics.clone(),
            Self::Internal(message) => vec![Diagnostic::new("NSK5002", message.clone())],
        }
    }

    /// 由 backend 错误构造，保留状态语义。
    pub fn from_backend(err: BackendError) -> Self {
        let status = err.status();
        let diagnostic = Diagnostic::new(
            match status {
                crate::types::SandboxStatus::IsolationFailed => "NSK3002",
                crate::types::SandboxStatus::ResourceLimitUnavailable => "NSK3003",
                crate::types::SandboxStatus::Cancelled => "NSK4001",
                _ => "NSK5001",
            },
            err.to_string(),
        );

        match err {
            BackendError::CapabilityUnavailable { capability, state } => {
                Self::CapabilityUnavailable {
                    capability,
                    state,
                    diagnostics: vec![diagnostic],
                }
            }
            other => Self::Backend {
                message: other.to_string(),
                diagnostics: vec![diagnostic],
            },
        }
    }
}
