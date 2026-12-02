//! 执行编排。
//!
//! 单次请求的固定流程（设计文档 §8.1）：
//!
//! 1. 解析并校验 JSON（`mapping::prepare`）；
//! 2. 路径安全检查（同上，在能力预检之前完成）；
//! 3. 能力预检，不支持则 `422`，且**不启动任何子进程**；
//! 4. 取并发预算；
//! 5. 物化 `copy_in`（`content` / `fileId` → 字节）；
//! 6. 调后端执行，同时施加服务层保护性超时；
//! 7. 处理 `copy_out_cached`，写入文件缓存；
//! 8. 映射 `SandboxOutcome` 为响应，保留全部 diagnostics；
//! 9. 释放并发预算。

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use nsk_file_store::FileStore;
use tokio::sync::Semaphore;

use crate::backend::{CancelToken, ExecutorBackend};
use crate::config::JudgeConfig;
use crate::dto::{RunRequest, RunResponse};
use crate::error::JudgeError;
use crate::mapping::{self, CopyInSource};
use crate::types::{CapabilityState, Diagnostic};

/// 执行编排器。可被多任务共享（内部只有 `Arc` 与不可变配置）。
pub struct Executor {
    backend: Arc<dyn ExecutorBackend>,
    files: Arc<FileStore>,
    config: JudgeConfig,
    permits: Arc<Semaphore>,
    /// 服务级取消令牌：进程关停时置位，所有在途执行都会看到取消。
    shutdown: CancelToken,
}

impl Executor {
    /// 创建编排器。
    pub fn new(
        backend: Arc<dyn ExecutorBackend>,
        files: Arc<FileStore>,
        config: JudgeConfig,
    ) -> Self {
        let permits = Arc::new(Semaphore::new(config.max_parallelism.max(1)));
        Self {
            backend,
            files,
            config,
            permits,
            shutdown: CancelToken::new(),
        }
    }

    /// 挂上服务级取消令牌（关停时统一取消在途执行）。
    pub fn with_shutdown_token(mut self, token: CancelToken) -> Self {
        self.shutdown = token;
        self
    }

    /// 配置快照。
    pub fn config(&self) -> &JudgeConfig {
        &self.config
    }

    /// 文件缓存句柄。
    pub fn files(&self) -> &Arc<FileStore> {
        &self.files
    }

    /// 后端句柄（用于 `/api/version`、`/api/config`）。
    pub fn backend(&self) -> &Arc<dyn ExecutorBackend> {
        &self.backend
    }

    /// 执行一次 `/api/run`。
    pub async fn run(&self, request: RunRequest) -> Result<RunResponse, JudgeError> {
        let prepared = mapping::prepare(request, &self.config)?;
        let mut diagnostics = prepared.diagnostics.clone();

        tracing::debug!(
            request_id = prepared.request_id.as_deref().unwrap_or("-"),
            executable = %prepared.spec.executable,
            "executing sandbox request"
        );

        // 请求显式要求降级，但服务端策略不允许：拒绝，而不是静默忽略。
        if prepared.relax_unsupported && !self.config.allow_relax_unsupported {
            return Err(JudgeError::CapabilityUnavailable {
                capability: "relax_unsupported".to_string(),
                state: CapabilityState::Unsupported,
                diagnostics: vec![Diagnostic::new(
                    "NSK3004",
                    "server policy does not allow relaxing unsupported capabilities",
                )],
            });
        }

        let relax = prepared.relax_unsupported && self.config.allow_relax_unsupported;
        let capabilities = self.backend.capabilities();
        let check = capabilities
            .check(&prepared.required_capabilities, relax)
            .map_err(|blocked| JudgeError::CapabilityUnavailable {
                capability: blocked.capability.clone(),
                state: blocked.state,
                diagnostics: vec![Diagnostic::new(
                    "NSK3000",
                    format!(
                        "required capability '{}' is {} on this platform ({}), request rejected before spawning",
                        blocked.capability,
                        blocked.state.as_str(),
                        capabilities.provider
                    ),
                )
                .with_detail(serde_json::json!({
                    "capability": blocked.capability,
                    "state": blocked.state,
                    "provider": capabilities.provider,
                    "platform": capabilities.platform,
                }))],
            })?;
        diagnostics.extend(check.relaxed);

        // 并发预算：拿不到就是 429，不排队。
        let _permit = self
            .permits
            .clone()
            .try_acquire_owned()
            .map_err(|_| JudgeError::BudgetExhausted)?;

        let mut spec = prepared.spec;
        // 降级必须传导到内核策略：后端按这份清单摘除对应的要求域，
        // 否则内核仍按全隔离 fail-closed，把显式降级变成 500。
        spec.relaxed_capabilities = check.relaxed_keys;
        for (path, source) in &prepared.copy_in_sources {
            let bytes = match source {
                CopyInSource::Inline(bytes) => bytes.clone(),
                CopyInSource::Store(id) => match self.files.get(id) {
                    Ok(entry) => entry.data,
                    Err(nsk_file_store::StoreError::NotFound(_)) => {
                        return Err(JudgeError::FileNotFound(id.to_string()));
                    }
                    Err(err) => return Err(JudgeError::FileStore(err)),
                },
            };
            spec.copy_in.insert(path.clone(), bytes);
        }

        // 单次执行的令牌挂在服务级令牌下：关停时父令牌置位，
        // 在途执行无需额外登记就会走取消路径。
        let cancel = CancelToken::child_of(&self.shutdown);
        let outcome = match tokio::time::timeout(
            self.config.request_timeout,
            self.backend.execute(spec, cancel.handle()),
        )
        .await
        {
            Err(_) => {
                cancel.cancel();
                return Err(JudgeError::RequestTimeout(self.config.request_timeout));
            }
            Ok(Err(err)) => return Err(JudgeError::from_backend(err)),
            Ok(Ok(outcome)) => outcome,
        };

        // copy_out_cached：读回的字节写入文件缓存，返回 fileId。
        // 作用域用 request_id，方便客户端按一次判题批量清理。
        let mut file_ids = BTreeMap::new();
        for name in &prepared.copy_out_cached {
            let Some(bytes) = outcome.files.get(name) else {
                continue;
            };
            let id = self.files.put(
                bytes.clone(),
                Some(name.clone()),
                prepared.request_id.clone(),
            )?;
            file_ids.insert(name.clone(), id.to_string());
        }

        Ok(mapping::build_response(
            prepared.request_id.clone(),
            outcome,
            file_ids,
            &prepared.copy_out,
            &prepared.copy_out_cached,
            self.config.verdict_mode,
            diagnostics,
        ))
    }
}

/// 便于在测试里构造一个默认超时的配置。
impl JudgeConfig {
    /// 设置并发预算。
    pub fn with_parallelism(mut self, parallelism: usize) -> Self {
        self.max_parallelism = parallelism;
        self
    }

    /// 设置服务层保护性超时。
    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{MockBackend, MockOutcome};
    use crate::types::capability;
    use crate::types::{CapabilityState, SandboxStatus};
    use nsk_file_store::FileStoreConfig;

    fn executor(backend: MockBackend, config: JudgeConfig) -> Executor {
        Executor::new(
            Arc::new(backend),
            Arc::new(FileStore::new(FileStoreConfig::default())),
            config,
        )
    }

    fn request(raw: &str) -> RunRequest {
        serde_json::from_str(raw).expect("valid payload")
    }

    #[tokio::test]
    async fn runs_successfully_and_returns_files() {
        let exec = executor(MockBackend::all_available(), JudgeConfig::default());
        let response = exec
            .run(request(
                r#"{"cmd": [{"args": ["/bin/echo"], "stdin": {"content": "hi"}, "copy_out": ["stdout"]}]}"#,
            ))
            .await
            .expect("should run");

        assert_eq!(response.verdict, "Accepted");
        assert_eq!(response.files.get("stdout").map(String::as_str), Some("hi"));
        assert!(response.diagnostics.is_empty());
    }

    #[tokio::test]
    async fn rejects_when_capability_unsupported() {
        let backend = MockBackend::all_available()
            .with_capability(capability::LIMIT_MEMORY, CapabilityState::Unsupported);
        let exec = executor(backend, JudgeConfig::default());

        let err = exec
            .run(request(
                r#"{"cmd": [{"args": ["/bin/true"], "memory_limit_bytes": 1024}]}"#,
            ))
            .await
            .unwrap_err();

        assert_eq!(err.code(), "NSK3000");
        match err {
            JudgeError::CapabilityUnavailable { capability, .. } => {
                assert_eq!(capability, capability::LIMIT_MEMORY)
            }
            other => panic!("unexpected error: {other}"),
        }
    }

    #[tokio::test]
    async fn relaxed_request_records_downgrade_diagnostic() {
        let backend = MockBackend::all_available()
            .with_capability(capability::LIMIT_MEMORY, CapabilityState::Unsupported);
        let config = JudgeConfig {
            allow_relax_unsupported: true,
            ..JudgeConfig::default()
        };
        let exec = executor(backend.clone(), config);

        let response = exec
            .run(request(
                r#"{"cmd": [{"args": ["/bin/true"], "memory_limit_bytes": 1024}], "relax_unsupported": true}"#,
            ))
            .await
            .expect("relaxed run should proceed");

        assert_eq!(response.verdict, "Accepted");
        assert!(response.diagnostics.iter().any(|d| d.code == "NSK3001"));

        // 降级必须传导给后端：spec 里带着被摘除的能力键。
        let spec = backend.last_spec().expect("backend saw a spec");
        assert_eq!(spec.relaxed_capabilities, vec![capability::LIMIT_MEMORY]);
    }

    #[tokio::test]
    async fn rejects_relax_when_server_disallows_it() {
        let exec = executor(MockBackend::all_available(), JudgeConfig::default());
        let err = exec
            .run(request(
                r#"{"cmd": [{"args": ["/bin/true"]}], "relax_unsupported": true}"#,
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "NSK3000");
    }

    #[tokio::test]
    async fn maps_kernel_status_to_verdict() {
        let backend = MockBackend::all_available();
        backend.push(MockOutcome::Status(SandboxStatus::MemoryLimitExceeded));
        let exec = executor(backend, JudgeConfig::default());

        let response = exec
            .run(request(
                r#"{"cmd": [{"args": ["/bin/true"], "memory_limit_bytes": 1024}]}"#,
            ))
            .await
            .expect("status is still a response");

        assert_eq!(response.status, "memory_limit_exceeded");
        assert_eq!(response.verdict, "Memory Limit Exceeded");
    }

    #[tokio::test]
    async fn enforces_service_level_timeout() {
        let backend = MockBackend::all_available().with_latency(Duration::from_millis(80));
        let exec = executor(
            backend,
            JudgeConfig::default().with_request_timeout(Duration::from_millis(10)),
        );

        let err = exec
            .run(request(r#"{"cmd": [{"args": ["/bin/true"]}]}"#))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "NSK5000");
    }

    #[tokio::test]
    async fn rejects_when_concurrency_budget_exhausted() {
        let backend = MockBackend::all_available().with_latency(Duration::from_millis(50));
        let exec = Arc::new(executor(
            backend,
            JudgeConfig::default().with_parallelism(1),
        ));

        let a = {
            let exec = Arc::clone(&exec);
            tokio::spawn(async move {
                exec.run(request(r#"{"cmd": [{"args": ["/bin/true"]}]}"#))
                    .await
            })
        };
        let b = {
            let exec = Arc::clone(&exec);
            tokio::spawn(async move {
                exec.run(request(r#"{"cmd": [{"args": ["/bin/true"]}]}"#))
                    .await
            })
        };

        let (a, b) = (a.await.unwrap(), b.await.unwrap());
        let codes: Vec<&str> = [
            a.as_ref().err().map(|e| e.code()),
            b.as_ref().err().map(|e| e.code()),
        ]
        .into_iter()
        .flatten()
        .collect();
        assert_eq!(
            codes,
            vec!["NSK4000"],
            "exactly one request should be rejected"
        );
    }

    #[tokio::test]
    async fn caches_copy_out_files_and_resolves_copy_in_file_id() {
        let backend = MockBackend::all_available();
        let exec = executor(backend.clone(), JudgeConfig::default());

        let first = exec
            .run(request(
                r#"{"cmd": [{"args": ["/bin/true"], "copy_out_cached": ["build/bin"]}]}"#,
            ))
            .await
            .expect("first run");
        let file_id = first.file_ids.get("build/bin").cloned().expect("file id");

        let second = exec
            .run(request(&format!(
                r#"{{"cmd": [{{"args": ["/bin/true"], "copy_in": {{"bin": {{"file_id": "{file_id}"}}}}, "copy_out": ["stdout"]}}]}}"#
            )))
            .await
            .expect("second run");
        assert_eq!(second.verdict, "Accepted");

        // copyIn 的 fileId 必须被物化成字节交给后端。
        let spec = backend.last_spec().expect("backend saw a spec");
        assert_eq!(
            spec.copy_in.get("bin").map(Vec::as_slice),
            Some(b"mock:build/bin\n".as_slice())
        );
    }

    #[tokio::test]
    async fn reports_unknown_file_id_as_invalid_request() {
        let exec = executor(MockBackend::all_available(), JudgeConfig::default());
        let err = exec
            .run(request(
                r#"{"cmd": [{"args": ["/bin/true"], "copy_in": {"a": {"file_id": "0123456789ABCDEF"}}}]}"#,
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code(), "NSK1002");
    }
}
