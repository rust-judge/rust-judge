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
    let (status, body) = send(&app(), get("/healthz")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
}

#[tokio::test]
async fn version_reports_stub_backend_honestly() {
    let (status, body) = send(&app(), get("/version")).await;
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
    let (status, body) = send(&app(), get("/config")).await;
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
            "/run",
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
            "/run",
            r#"{"cmd": [{"args": ["/bin/a"]}, {"args": ["/bin/b"]}]}"#,
        ),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "NSK1000");
}

#[tokio::test]
async fn run_rejects_malformed_json_with_400() {
    let (status, body) = send(&app(), json_request("POST", "/run", "{ not json")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["code"], "NSK1000");
}

#[tokio::test]
async fn run_rejects_unsafe_path_with_400() {
    let (status, body) = send(
        &app(),
        json_request(
            "POST",
            "/run",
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
            "/run",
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
        .uri("/file?name=a.out&scope=job-1")
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .body(Body::from("binary-bytes"))
        .expect("valid request");
    let (status, body) = send(&app, upload).await;
    assert_eq!(status, StatusCode::CREATED);
    let file_id = body["file_id"].as_str().expect("file id").to_string();
    assert_eq!(body["size"], 12);

    // 列表
    let (status, body) = send(&app, get("/file")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body[&file_id], "a.out");

    // 下载
    let response = app
        .clone()
        .oneshot(get(&format!("/file/{file_id}")))
        .await
        .expect("download");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&bytes[..], b"binary-bytes");

    // 删除
    let delete = Request::builder()
        .method("DELETE")
        .uri(format!("/file/{file_id}"))
        .body(Body::empty())
        .expect("valid request");
    let (status, _) = send(&app, delete).await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // 再取就是 404
    let (status, body) = send(&app, get(&format!("/file/{file_id}"))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "NSK2404");
}

#[tokio::test]
async fn file_upload_rejects_invalid_id_and_empty_body() {
    let app = app();

    let (status, body) = send(&app, get("/file/not-an-id")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "NSK1002");

    let empty = Request::builder()
        .method("POST")
        .uri("/file")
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

    let (status, body) = send(&app, get("/version")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body["error"]["code"], "NSK1401");

    let authorized = Request::builder()
        .uri("/version")
        .header(header::AUTHORIZATION, "Bearer s3cret")
        .body(Body::empty())
        .expect("valid request");
    let (status, _) = send(&app, authorized).await;
    assert_eq!(status, StatusCode::OK);

    // 健康检查不需要令牌
    let (status, _) = send(&app, get("/healthz")).await;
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
        .uri("/file")
        .body(Body::from(vec![b'x'; 1024]))
        .expect("valid request");
    let response = app.clone().oneshot(big).await.expect("response");
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
}

#[tokio::test]
async fn unknown_endpoint_returns_json_404() {
    let (status, body) = send(&app(), get("/nope")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "NSK1404");
}
