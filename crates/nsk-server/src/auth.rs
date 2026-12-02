//! 令牌鉴权中间件。

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::header::AUTHORIZATION;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::error::ApiError;
use crate::state::AppState;
use crate::API_PREFIX;

/// 免鉴权的子路径（相对 [`API_PREFIX`]）：存活探针不应依赖令牌。
const OPEN_SUBPATHS: &[&str] = &["/healthz"];

/// Bearer 令牌校验。
pub async fn require_token(
    State(state): State<Arc<AppState>>,
    request: Request,
    next: Next,
) -> Response {
    if is_open_path(request.uri().path()) {
        return next.run(request).await;
    }

    let Some(expected) = state.config.auth_token.as_deref() else {
        return next.run(request).await;
    };

    let presented = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(str::trim);

    match presented {
        Some(token) if constant_time_eq(token.as_bytes(), expected.as_bytes()) => {
            next.run(request).await
        }
        _ => ApiError::unauthorized("missing or invalid bearer token").into_response(),
    }
}

/// 路径是否免鉴权。只认带 [`API_PREFIX`] 的完整路径，避免前缀外的
/// 同名路径被意外放行。
fn is_open_path(path: &str) -> bool {
    path.strip_prefix(API_PREFIX)
        .is_some_and(|rest| OPEN_SUBPATHS.contains(&rest))
}

/// 常数时间比较，避免通过响应耗时泄露令牌前缀。
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_eq_matches_semantics() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secreT"));
        assert!(!constant_time_eq(b"secret", b"secre"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn only_the_prefixed_healthz_is_open() {
        assert!(is_open_path("/api/healthz"));
        assert!(!is_open_path("/healthz"), "前缀外的同名路径不能放行");
        assert!(!is_open_path("/api/healthz/extra"));
        assert!(!is_open_path("/api/run"));
    }
}
