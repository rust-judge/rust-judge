//! HTTP 处理器。

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use nsk_file_store::FileId;
use nsk_judge::dto::{
    FileUploadResponse, HealthResponse, ProviderDto, RunRequest, RunResponse, VersionResponse,
};
use serde::Deserialize;
use serde_json::json;

use crate::error::ApiError;
use crate::state::AppState;

/// `GET /healthz`
pub async fn healthz(State(state): State<Arc<AppState>>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        uptime_secs: state.uptime().as_secs(),
    })
}

/// `GET /version`
pub async fn version(State(state): State<Arc<AppState>>) -> Json<VersionResponse> {
    let provider = state.provider();
    Json(VersionResponse {
        service: "nsk-server",
        version: env!("CARGO_PKG_VERSION"),
        api_version: "v1",
        provider: ProviderDto {
            name: provider.name,
            platform: provider.platform,
            version: provider.version,
            real_kernel: provider.real_kernel,
        },
    })
}

/// `GET /config`
///
/// 暴露 provider 能力与生效的限额。客户端应据此决定请求参数，
/// 而不是猜测平台支持什么。
pub async fn config(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    let provider = state.provider();
    let capabilities = state.executor.backend().capabilities();
    let store = state.files.stats();
    let config = &state.config;

    Json(json!({
        "provider": {
            "name": provider.name,
            "platform": provider.platform,
            "version": provider.version,
            "real_kernel": provider.real_kernel,
        },
        "capabilities": capabilities.capabilities,
        "limits": {
            "backend": config.backend.as_str(),
            "max_parallelism": config.max_parallelism,
            "max_body_bytes": config.max_body_bytes,
            "max_output_bytes": config.max_output_bytes,
            "max_file_bytes": config.max_file_bytes,
            "request_timeout_secs": config.request_timeout.as_secs(),
            "workspace_base": config
                .workspace_base
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_else(|| "<default>".to_string()),
            "allow_relax_unsupported": config.allow_relax_unsupported,
            "verdict_mode": match config.verdict_mode {
                nsk_judge::verdict::VerdictMode::Extended => "extended",
                nsk_judge::verdict::VerdictMode::GoJudgeCompat => "go-judge",
            },
        },
        "file_store": store,
    }))
}

/// `POST /run`
pub async fn run(
    State(state): State<Arc<AppState>>,
    payload: Result<Json<RunRequest>, JsonRejection>,
) -> Result<Json<RunResponse>, ApiError> {
    let Json(request) =
        payload.map_err(|rejection| ApiError::bad_request(rejection.body_text()))?;
    let response = state.executor.run(request).await?;
    Ok(Json(response))
}

/// `GET /file` —— 缓存文件 ID 到原始名称的映射。
pub async fn list_files(State(state): State<Arc<AppState>>) -> Json<BTreeMap<String, String>> {
    let map = state
        .files
        .list()
        .into_iter()
        .map(|meta| (meta.id.to_string(), meta.name.unwrap_or_default()))
        .collect();
    Json(map)
}

/// 上传时的查询参数。
#[derive(Debug, Deserialize)]
pub struct UploadQuery {
    /// 原始文件名（仅用于展示与下载时回填）。
    #[serde(default)]
    pub name: Option<String>,
    /// 作用域，便于按判题任务批量清理。
    #[serde(default)]
    pub scope: Option<String>,
}

/// `POST /file`
pub async fn upload_file(
    State(state): State<Arc<AppState>>,
    Query(query): Query<UploadQuery>,
    body: Bytes,
) -> Result<(StatusCode, Json<FileUploadResponse>), ApiError> {
    if body.is_empty() {
        return Err(ApiError::bad_request("request body must not be empty"));
    }

    let size = body.len() as u64;
    let id = state.files.put(body.to_vec(), query.name, query.scope)?;

    Ok((
        StatusCode::CREATED,
        Json(FileUploadResponse {
            file_id: id.to_string(),
            size,
        }),
    ))
}

/// `GET /file/:fileId`
pub async fn download_file(
    State(state): State<Arc<AppState>>,
    Path(raw_id): Path<String>,
) -> Result<Response, ApiError> {
    let id = FileId::parse(&raw_id)?;
    let entry = state.files.get(&id)?;

    // 文件名只回填到 Content-Disposition，且只接受安全字符，
    // 避免响应头注入。
    let disposition = match entry.name.as_deref() {
        Some(name) if is_safe_filename(name) => format!("inline; filename=\"{name}\""),
        _ => "inline".to_string(),
    };

    let response = (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "application/octet-stream"),
            (header::CONTENT_DISPOSITION, disposition.as_str()),
        ],
        Bytes::from(entry.data),
    )
        .into_response();

    Ok(response)
}

/// `DELETE /file/:fileId`
pub async fn delete_file(
    State(state): State<Arc<AppState>>,
    Path(raw_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let id = FileId::parse(&raw_id)?;
    state.files.delete(&id)?;
    Ok(StatusCode::NO_CONTENT)
}

/// 未知路径。
pub async fn not_found() -> ApiError {
    ApiError::not_found("no such endpoint")
}

fn is_safe_filename(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'))
}
