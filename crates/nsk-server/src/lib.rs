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

use axum::http::header;
use axum::middleware;
use axum::routing::{get, post};
use axum::Router;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::limit::RequestBodyLimitLayer;
use tower_http::trace::TraceLayer;

use crate::config::CorsOrigins;

/// 所有 HTTP 接口的统一前缀。
///
/// 根路径留给反向代理后面的静态页面（见 README「前端连不上执行服务」），
/// 接口只挂在 `/api` 下，页面路由与接口路由不会互相抢路径。
pub const API_PREFIX: &str = "/api";

/// 组装路由。
///
/// 路由表与设计文档 §5.1 Phase 1 对齐，全部挂在 [`API_PREFIX`] 之下
/// （`/api/run`、`/api/file` …）。`/metrics`（Phase 2）与
/// `/ws`、`/stream`（Phase 3）尚未挂载。
pub fn router(state: Arc<AppState>) -> Router {
    let max_body_bytes = state.config.max_body_bytes;
    let cors = cors_layer(&state.config.cors);

    let api = Router::new()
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
        );

    let router = Router::new()
        // 内层 router 用默认 fallback，`/api` 下未匹配的路径会落到外层
        // 的 `not_found`，仍然是统一的 JSON 错误体。
        .nest(API_PREFIX, api)
        .fallback(handlers::not_found)
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            auth::require_token,
        ))
        .layer(RequestBodyLimitLayer::new(max_body_bytes))
        .layer(TraceLayer::new_for_http());

    // CORS 必须是最外层：浏览器的预检 `OPTIONS` 不带 `Authorization`，
    // 放在鉴权层里就会被 401 掉，跨域请求永远过不去。
    let router = match cors {
        Some(layer) => router.layer(layer),
        None => router,
    };

    router.with_state(state)
}

/// 按策略构造 CORS 层；`Disabled` 返回 `None`（一个头都不加）。
fn cors_layer(origins: &CorsOrigins) -> Option<CorsLayer> {
    let allow_origin = match origins {
        CorsOrigins::Disabled => return None,
        CorsOrigins::Any => AllowOrigin::any(),
        CorsOrigins::List(list) => {
            // 取值在 config 里已经逐个校验过，这里不可能失败；仍然不 panic：
            // 一个坏来源最多让这一层拒绝该来源，不该把整个服务打挂。
            let values: Vec<header::HeaderValue> = list
                .iter()
                .filter_map(|origin| header::HeaderValue::from_str(origin).ok())
                .collect();
            if values.is_empty() {
                return None;
            }
            AllowOrigin::list(values)
        }
    };

    Some(
        CorsLayer::new()
            .allow_origin(allow_origin)
            .allow_methods([
                axum::http::Method::GET,
                axum::http::Method::POST,
                axum::http::Method::DELETE,
                axum::http::Method::OPTIONS,
            ])
            .allow_headers([header::CONTENT_TYPE, header::AUTHORIZATION])
            // 预检结果缓存 10 分钟，避免每次点"运行"都多一个往返。
            .max_age(std::time::Duration::from_secs(600)),
    )
}
