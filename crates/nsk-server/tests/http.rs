//! HTTP 层集成测试：路由、错误码、鉴权、文件闭环。
//!
//! 全部跑在桩后端上，不依赖 NSK，也不启动真实进程。

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use nsk_judge::mock::MockBackend;
use nsk_judge::types::{capability, CapabilityState};
use nsk_server::{router, AppState, ServerConfig};
use serde_json::Value;
use tower::ServiceExt;

fn app_with(config: ServerConfig, backend: MockBackend) -> Router {
    router(AppState::new(Arc::new(backend), config))
}

fn app() -> Router {
    app_with(ServerConfig::default(), MockBackend::all_available())
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("router should respond");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body should be readable")
        .to_bytes();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, json)
}

fn json_request(method: &str, uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("valid request")
}

fn get(uri: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .body(Body::empty())
        .expect("valid request")
}

#[tokio::test]
async fn healthz_is_open_and_reports_ok() {
    let (status, body) = send(&app(), get("/api/healthz")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
}

#[tokio::test]
async fn version_reports_stub_backend_honestly() {
    let (status, body) = send(&app(), get("/api/version")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["service"], "nsk-server");
    assert_eq!(body["provider"]["name"], "mock");
    assert_eq!(
        body["provider"]["real_kernel"], false,
        "stub backend must not pretend to run a real kernel"
    );
}

#[tokio::test]
async fn config_exposes_capabilities_and_limits() {
    let (status, body) = send(&app(), get("/api/config")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["capabilities"][capability::ISOLATION_FILESYSTEM],
        "available"
    );
    assert_eq!(body["limits"]["max_parallelism"], 8);
    assert!(body["file_store"]["max_total_bytes"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn run_returns_verdict_and_files() {
    let (status, body) = send(
        &app(),
        json_request(
            "POST",
            "/api/run",
            r#"{"request_id": "req-1", "cmd": [{"args": ["/bin/echo"], "stdin": {"content": "hello"}, "copy_out": ["stdout"]}]}"#,
        ),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["request_id"], "req-1");
    assert_eq!(body["status"], "success");
    assert_eq!(body["verdict"], "Accepted");
    assert_eq!(body["files"]["stdout"], "hello");
    assert!(body["diagnostics"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn run_rejects_multi_command_with_400() {
    let (status, body) = send(
        &app(),
        json_request(
            "POST",
            "/api/run",
            r#"{"cmd": [{"args": ["/bin/a"]}, {"args": ["/bin/b"]}]}"#,
        ),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "NSK1000");
}

#[tokio::test]
async fn run_rejects_malformed_json_with_400() {
    let (status, body) = send(&app(), json_request("POST", "/api/run", "{ not json")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "NSK1000");
}

#[tokio::test]
async fn run_rejects_unsafe_path_with_400() {
    let (status, body) = send(
        &app(),
        json_request(
            "POST",
            "/api/run",
            r#"{"cmd": [{"args": ["/bin/true"], "copy_in": {"../../etc/passwd": {"content": "x"}}}]}"#,
        ),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "NSK1001");
}

#[tokio::test]
async fn run_returns_422_when_capability_missing() {
    let backend = MockBackend::all_available()
        .with_capability(capability::LIMIT_MEMORY, CapabilityState::Unsupported);
    let app = app_with(ServerConfig::default(), backend);

    let (status, body) = send(
        &app,
        json_request(
            "POST",
            "/api/run",
            r#"{"cmd": [{"args": ["/bin/true"], "memory_limit_bytes": 1024}]}"#,
        ),
    )
    .await;

    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "NSK3000");
    assert!(body["error"]["diagnostics"].as_array().unwrap().len() == 1);
}

#[tokio::test]
async fn file_lifecycle_roundtrip() {
    let app = app();

    // 上传
    let upload = Request::builder()
        .method("POST")
        .uri("/api/file?name=a.out&scope=job-1")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::from("binary-bytes"))
        .expect("valid request");
    let (status, body) = send(&app, upload).await;
    assert_eq!(status, StatusCode::CREATED);
    let file_id = body["file_id"].as_str().expect("file id").to_string();
    assert_eq!(body["size"], 12);

    // 列表
    let (status, body) = send(&app, get("/api/file")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body[&file_id], "a.out");

    // 下载
    let response = app
        .clone()
        .oneshot(get(&format!("/api/file/{file_id}")))
        .await
        .expect("download");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&bytes[..], b"binary-bytes");

    // 删除
    let delete = Request::builder()
        .method("DELETE")
        .uri(format!("/api/file/{file_id}"))
        .body(Body::empty())
        .expect("valid request");
    let (status, _) = send(&app, delete).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // 再取就是 404
    let (status, body) = send(&app, get(&format!("/api/file/{file_id}"))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "NSK2404");
}

#[tokio::test]
async fn file_upload_rejects_invalid_id_and_empty_body() {
    let app = app();

    let (status, body) = send(&app, get("/api/file/not-an-id")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "NSK1002");

    let empty = Request::builder()
        .method("POST")
        .uri("/api/file")
        .body(Body::empty())
        .expect("valid request");
    let (status, body) = send(&app, empty).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "NSK1000");
}

#[tokio::test]
async fn auth_token_is_enforced() {
    let config = ServerConfig {
        auth_token: Some("s3cret".to_string()),
        ..ServerConfig::default()
    };
    let app = app_with(config, MockBackend::all_available());

    let (status, body) = send(&app, get("/api/version")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "NSK1401");

    let authorized = Request::builder()
        .uri("/api/version")
        .header(header::AUTHORIZATION, "Bearer s3cret")
        .body(Body::empty())
        .expect("valid request");
    let (status, _) = send(&app, authorized).await;
    assert_eq!(status, StatusCode::OK);

    // 健康检查不需要令牌
    let (status, _) = send(&app, get("/api/healthz")).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn body_limit_is_enforced() {
    let config = ServerConfig {
        max_body_bytes: 64,
        ..ServerConfig::default()
    };
    let app = app_with(config, MockBackend::all_available());

    let big = Request::builder()
        .method("POST")
        .uri("/api/file")
        .body(Body::from(vec![b'x'; 1024]))
        .expect("valid request");
    let response = app.clone().oneshot(big).await.expect("response");
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn unknown_endpoint_returns_json_404() {
    let (status, body) = send(&app(), get("/api/nope")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "NSK1404");
}

/// 接口只挂在 `/api` 下：老的无前缀路径必须是 404，不能再悄悄可用。
#[tokio::test]
async fn bare_paths_without_the_api_prefix_are_gone() {
    let (status, _) = send(&app(), get("/version")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ─────────────────────────── CORS ───────────────────────────

/// 预检请求：浏览器的跨域 POST 一定先发这个，必须由 CORS 层在鉴权之前答掉。
fn preflight(uri: &str, origin: &str, method: &str) -> Request<Body> {
    Request::builder()
        .method("OPTIONS")
        .uri(uri)
        .header(header::ORIGIN, origin)
        .header("access-control-request-method", method)
        .header("access-control-request-headers", "content-type")
        .body(Body::empty())
        .expect("valid request")
}

async fn cors_headers(app: &Router, request: Request<Body>) -> (StatusCode, Option<String>) {
    let response = app
        .clone()
        .oneshot(request)
        .await
        .expect("router should respond");
    let origin = response
        .headers()
        .get("access-control-allow-origin")
        .map(|v| v.to_str().unwrap_or_default().to_string());
    (response.status(), origin)
}

/// 页面在 `http://host`、API 在 `http://host:5050` 是本项目的线上形态：
/// 端口不同即跨域。这条用例守的就是"前端点运行能不能拿到响应"。
#[tokio::test]
async fn preflight_succeeds_for_cross_origin_post() {
    let (status, origin) = cors_headers(
        &app(),
        preflight("/api/run", "http://118.25.142.110", "POST"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "预检不该被 405/401 挡掉");
    assert_eq!(origin.as_deref(), Some("*"), "默认允许任意来源");
}

#[tokio::test]
async fn actual_response_carries_cors_header() {
    let request = Request::builder()
        .method("POST")
        .uri("/api/run")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ORIGIN, "http://118.25.142.110")
        .body(Body::from(
            r#"{"request_id":"c1","cmd":[{"args":["/bin/echo","hi"]}]}"#,
        ))
        .expect("valid request");
    let (status, origin) = cors_headers(&app(), request).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        origin.as_deref(),
        Some("*"),
        "没有这个头，浏览器会丢弃响应体，页面只能看到 Failed to fetch"
    );
}

/// 开了令牌时预检照样要过：预检不带 Authorization，CORS 层必须在鉴权之外。
#[tokio::test]
async fn preflight_passes_before_auth() {
    let config = ServerConfig {
        auth_token: Some("s3cret".into()),
        ..ServerConfig::default()
    };
    let app = app_with(config, MockBackend::all_available());
    let (status, origin) = cors_headers(
        &app,
        preflight("/api/run", "https://judge.example.com", "POST"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(origin.is_some());
}

/// 同源反代部署可以彻底关掉 CORS：一个头都不下发。
#[tokio::test]
async fn cors_can_be_disabled() {
    let config = ServerConfig {
        cors: nsk_server::config::CorsOrigins::Disabled,
        ..ServerConfig::default()
    };
    let app = app_with(config, MockBackend::all_available());
    let (status, origin) =
        cors_headers(&app, preflight("/api/run", "http://example.com", "POST")).await;
    assert_ne!(status, StatusCode::OK, "关掉之后预检就是普通请求，会被 405");
    assert_eq!(origin, None);
}

/// 白名单模式只对配置的来源放行。
#[tokio::test]
async fn cors_list_only_allows_listed_origin() {
    let config = ServerConfig {
        cors: nsk_server::config::CorsOrigins::List(vec!["https://judge.example.com".into()]),
        ..ServerConfig::default()
    };
    let app = app_with(config, MockBackend::all_available());

    let (status, origin) = cors_headers(
        &app,
        preflight("/api/run", "https://judge.example.com", "POST"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(origin.as_deref(), Some("https://judge.example.com"));

    let (_, origin) =
        cors_headers(&app, preflight("/api/run", "https://evil.example", "POST")).await;
    assert_eq!(origin, None, "不在清单里的来源不能拿到放行头");
}
