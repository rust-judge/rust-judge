//! HTTP 错误表达。
//!
//! 响应体形状固定为：
//!
//! ```json
//! { "error": { "code": "NSK3000", "message": "...", "diagnostics": [] } }
//! ```
//!
//! HTTP 状态码只是传输层语义；客户端应该依据 `code` 分支。

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use nsk_file_store::StoreError;
use nsk_judge::error::JudgeError;
use nsk_judge::types::Diagnostic;
use serde::Serialize;

/// API 错误。
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    diagnostics: Vec<Diagnostic>,
}

#[derive(Serialize)]
struct ErrorEnvelope {
    error: ErrorBody,
}

#[derive(Serialize)]
struct ErrorBody {
    code: &'static str,
    message: String,
    diagnostics: Vec<Diagnostic>,
}

impl ApiError {
    /// 构造一个业务错误。
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            diagnostics: Vec::new(),
        }
    }

    /// 400：请求结构非法。
    pub fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "NSK1000", message)
    }

    /// 404：路径不存在。
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "NSK1404", message)
    }

    /// 401：缺少或错误的访问令牌。
    pub fn unauthorized(message: impl Into<String>) -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "NSK1401", message)
    }

    /// 500：内部错误。
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "NSK5002", message)
    }

    /// 附加诊断。
    pub fn with_diagnostics(mut self, diagnostics: Vec<Diagnostic>) -> Self {
        self.diagnostics = diagnostics;
        self
    }
}

impl From<JudgeError> for ApiError {
    fn from(err: JudgeError) -> Self {
        let status = match &err {
            JudgeError::InvalidRequest { .. }
            | JudgeError::InvalidPath { .. }
            | JudgeError::FileNotFound(_) => StatusCode::BAD_REQUEST,
            JudgeError::FileStore(StoreError::TooLarge { .. }) => StatusCode::PAYLOAD_TOO_LARGE,
            JudgeError::FileStore(_) => StatusCode::INSUFFICIENT_STORAGE,
            JudgeError::CapabilityUnavailable { .. } => StatusCode::UNPROCESSABLE_ENTITY,
            JudgeError::BudgetExhausted => StatusCode::TOO_MANY_REQUESTS,
            JudgeError::RequestTimeout(_) => StatusCode::GATEWAY_TIMEOUT,
            JudgeError::Backend { .. } | JudgeError::Internal(_) => {
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };

        Self {
            status,
            code: err.code(),
            message: err.to_string(),
            diagnostics: err.diagnostics(),
        }
    }
}

impl From<StoreError> for ApiError {
    fn from(err: StoreError) -> Self {
        let status = match &err {
            StoreError::NotFound(_) | StoreError::InvalidId(_) => StatusCode::NOT_FOUND,
            StoreError::TooLarge { .. } => StatusCode::PAYLOAD_TOO_LARGE,
            StoreError::Full { .. } | StoreError::EntryLimit { .. } => {
                StatusCode::INSUFFICIENT_STORAGE
            }
            StoreError::Entropy(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        let code = match &err {
            StoreError::NotFound(_) => "NSK2404",
            StoreError::InvalidId(_) => "NSK1002",
            StoreError::TooLarge { .. } => "NSK2001",
            StoreError::Full { .. } => "NSK2002",
            StoreError::EntryLimit { .. } => "NSK2003",
            StoreError::Entropy(_) => "NSK2009",
        };
        Self {
            status,
            code,
            message: err.to_string(),
            diagnostics: Vec::new(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        if self.status.is_server_error() {
            tracing::error!(code = self.code, message = %self.message, "request failed");
        } else {
            tracing::debug!(code = self.code, message = %self.message, "request rejected");
        }

        let body = ErrorEnvelope {
            error: ErrorBody {
                code: self.code,
                message: self.message,
                diagnostics: self.diagnostics,
            },
        };

        (self.status, Json(body)).into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nsk_judge::types::CapabilityState;
    use std::time::Duration;

    fn status_of(err: JudgeError) -> StatusCode {
        ApiError::from(err).status
    }

    #[test]
    fn maps_error_codes_to_status() {
        assert_eq!(
            status_of(JudgeError::InvalidRequest {
                message: "bad".into()
            }),
            StatusCode::BAD_REQUEST
        );
        assert_eq!(
            status_of(JudgeError::CapabilityUnavailable {
                capability: "limits.memory".into(),
                state: CapabilityState::Unsupported,
                diagnostics: vec![],
            }),
            StatusCode::UNPROCESSABLE_ENTITY
        );
        assert_eq!(
            status_of(JudgeError::BudgetExhausted),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            status_of(JudgeError::RequestTimeout(Duration::from_secs(1))),
            StatusCode::GATEWAY_TIMEOUT
        );
    }
}
