//! `nsk-server`：基于 NSK 的执行服务（HTTP）。
//!
//! 分层（对应设计文档 §4）：
//!
//! ```text
//! HTTP (axum)  →  nsk-judge（校验 / 映射 / 编排）  →  ExecutorBackend
//!                        ↓                                ↓
//!                  nsk-file-store           backend::nsk（nsk-runtime）
//! ```
//!
//! 后端由 `--backend` / `NSK_BACKEND` 显式选择：默认 `nsk`（真实内核），
//! `mock` 是脚本化桩后端（不执行任何程序），必须显式选。真实内核不可用时
//! 启动失败，不降级；`nsk` 却拿到内核自带的 mock provider 同样启动失败
//! （见 [`backend::ensure_backend_is_honest`]）。

pub mod auth;
pub mod backend;
pub mod config;
pub mod error;
pub mod handlers;
pub mod state;

pub use config::ServerConfig;
pub use error::ApiError;
pub use state::AppState;

use std::sync::Arc;

use axum::middleware;
use axum::routing::{get, post};
use axum::Router;
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::trace::TraceLayer;

/// 组装路由。
///
/// 路由表与设计文档 §5.1 Phase 1 对齐。`/metrics`（Phase 2）与
/// `/ws`、`/stream`（Phase 3）尚未挂载。
pub fn router(state: Arc<AppState>) -> Router {
    let max_body_bytes = state.config.max_body_bytes;

    Router::new()
        .route("/healthz", get(handlers::healthz))
        .route("/version", get(handlers::version))
        .route("/config", get(handlers::config))
        .route("/run", post(handlers::run))
        .route(
            "/file",
            get(handlers::list_files).post(handlers::upload_file),
        )
        .route(
            "/file/{file_id}",
            get(handlers::download_file).delete(handlers::delete_file),
        )
        .fallback(handlers::not_found)
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            auth::require_token,
        ))
        .layer(RequestBodyLimitLayer::new(max_body_bytes))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}
