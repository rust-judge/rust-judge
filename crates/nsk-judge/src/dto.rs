//! HTTP / gRPC 共用的 DTO。
//!
//! 字段名以 snake_case 为准，同时接受 go-judge 的 camelCase 别名，
//! 这样官方示例请求可以直接打进 `/api/run`（契约测试依赖这一点），
//! 而本项目自己的客户端仍使用显式单位的字段名（`_ns` / `_bytes`）。

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::types::Diagnostic;

/// `POST /run` 请求体。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunRequest {
    /// 请求标识，用于日志与 WebSocket 关联。
    #[serde(default, alias = "requestId")]
    pub request_id: Option<String>,
    /// 命令列表。Phase 1 只接受长度为 1。
    pub cmd: Vec<CmdRequest>,
    /// 显式允许摘除本平台不支持的能力要求。
    ///
    /// 即使为 `true`，服务端仍可能通过配置拒绝降级；所有降级都会写入
    /// 响应 `diagnostics`。
    #[serde(default, alias = "relaxUnsupported")]
    pub relax_unsupported: bool,
}

/// 单条命令。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CmdRequest {
    /// `args[0]` 为可执行文件，其余为参数。不做 shell 解析。
    pub args: Vec<String>,
    /// 环境变量白名单，`KEY=VALUE`；宿主环境不继承。
    #[serde(default)]
    pub env: Vec<String>,
    /// 固定 stdin。
    #[serde(default)]
    pub stdin: Option<StdinRequest>,
    /// go-judge 风格的 `files` 数组。Phase 1 只识别：
    /// `files[0].content` → stdin，`files[1].max` → stdout 上限，
    /// `files[2].max` → stderr 上限。
    #[serde(default)]
    pub files: Option<Vec<FileRequest>>,
    /// CPU 时间预算，纳秒。
    #[serde(default, alias = "cpuLimit")]
    pub cpu_limit_ns: Option<u64>,
    /// 墙钟超时，纳秒。
    #[serde(default, alias = "clockLimit")]
    pub wall_time_ns: Option<u64>,
    /// 内存上限，字节。
    #[serde(default, alias = "memoryLimit")]
    pub memory_limit_bytes: Option<u64>,
    /// 最大进程数。
    #[serde(default, alias = "procLimit")]
    pub process_limit: Option<u32>,
    /// CPU 速率，1000 = 1 核。
    #[serde(default, alias = "cpuRateLimit")]
    pub cpu_rate_limit_milli: Option<u32>,
    /// 工作区写入总量上限，字节。
    ///
    /// 内核按工作区看门狗反应式执行（超限杀树，`DiskLimitExceeded`）；
    /// 未给出时沿用内核参考值 64 MiB。
    #[serde(default, alias = "diskLimit")]
    pub max_disk_bytes: Option<u64>,
    /// 输出总量上限，字节。
    #[serde(default)]
    pub output_limit_bytes: Option<u64>,
    /// 工作目录（工作区内相对路径）。
    #[serde(default)]
    pub working_directory: Option<String>,
    /// 执行前写入工作区的文件：路径 → 内容或 `fileId`。
    #[serde(default, alias = "copyIn")]
    pub copy_in: BTreeMap<String, CopyInRequest>,
    /// 执行后读回并放进响应 `files` 的文件。
    #[serde(default, alias = "copyOut")]
    pub copy_out: Vec<String>,
    /// 执行后读回并写入文件缓存、返回 `fileId` 的文件。
    #[serde(default, alias = "copyOutCached")]
    pub copy_out_cached: Vec<String>,
}

/// 固定 stdin。
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StdinRequest {
    /// 内容（UTF-8 字符串）。
    pub content: String,
}

/// go-judge 风格的文件描述项。
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileRequest {
    /// 文件名（`stdin` / `stdout` / `stderr`）。
    #[serde(default)]
    pub name: Option<String>,
    /// 预置内容。
    #[serde(default)]
    pub content: Option<String>,
    /// 保留上限。
    #[serde(default)]
    pub max: Option<u64>,
}

/// `copy_in` 的单项：内联内容或文件缓存引用。
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum CopyInRequest {
    /// 引用文件缓存中的内容。
    File {
        /// 文件缓存标识。
        #[serde(alias = "fileId")]
        file_id: String,
    },
    /// 内联内容。
    Content {
        /// 文件内容（UTF-8 字符串）。
        content: String,
    },
}

/// `POST /run` 响应体。
#[derive(Debug, Clone, Serialize)]
pub struct RunResponse {
    /// 请求标识（回显）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// NSK 原始状态名（snake_case）。
    pub status: &'static str,
    /// go-judge 兼容判定。
    pub verdict: &'static str,
    /// 退出码。
    pub exit_status: Option<i32>,
    /// CPU 时间，纳秒。
    pub time_ns: u64,
    /// 内存峰值，字节。
    pub memory_bytes: u64,
    /// 墙钟耗时，纳秒。
    pub wall_time_ns: u64,
    /// 读回的文件内容（非 UTF-8 时以 base64 编码）。
    pub files: BTreeMap<String, String>,
    /// `copy_out_cached` 产生的文件标识。
    pub file_ids: BTreeMap<String, String>,
    /// 诊断信息。
    pub diagnostics: Vec<Diagnostic>,
}

/// 文件上传响应。
#[derive(Debug, Clone, Serialize)]
pub struct FileUploadResponse {
    /// 文件标识。
    pub file_id: String,
    /// 字节数。
    pub size: u64,
}

/// `GET /version` 响应。
#[derive(Debug, Clone, Serialize)]
pub struct VersionResponse {
    /// 服务名。
    pub service: &'static str,
    /// 服务版本。
    pub version: &'static str,
    /// API 版本。
    pub api_version: &'static str,
    /// 后端 provider 信息。
    pub provider: ProviderDto,
}

/// provider 信息。
#[derive(Debug, Clone, Serialize)]
pub struct ProviderDto {
    /// provider 名称。
    pub name: String,
    /// 平台。
    pub platform: String,
    /// provider 版本。
    pub version: String,
    /// 是否为真实内核实现（stub 后端为 `false`）。
    pub real_kernel: bool,
}

/// `GET /healthz` 响应。
#[derive(Debug, Clone, Serialize)]
pub struct HealthResponse {
    /// 固定为 `ok`。
    pub status: &'static str,
    /// 服务已运行秒数。
    pub uptime_secs: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_camel_case_go_judge_payload() {
        let raw = r#"{
            "cmd": [{
                "args": ["/usr/bin/g++", "a.cc", "-o", "a"],
                "env": ["PATH=/usr/bin:/bin"],
                "files": [{ "content": "" }, { "name": "stdout", "max": 10240 }],
                "cpuLimit": 10000000000,
                "clockLimit": 5000000000,
                "memoryLimit": 268435456,
                "procLimit": 50,
                "copyIn": { "a.cc": { "content": "int main(){}" } },
                "copyOut": ["stdout"]
            }]
        }"#;
        let req: RunRequest = serde_json::from_str(raw).expect("should parse");
        assert_eq!(req.cmd.len(), 1);
        let cmd = &req.cmd[0];
        assert_eq!(cmd.cpu_limit_ns, Some(10_000_000_000));
        assert_eq!(cmd.process_limit, Some(50));
        assert_eq!(cmd.copy_out, vec!["stdout".to_string()]);
        assert!(matches!(
            cmd.copy_in.get("a.cc"),
            Some(CopyInRequest::Content { .. })
        ));
    }

    #[test]
    fn accepts_snake_case_native_payload() {
        let raw = r#"{
            "request_id": "req-1",
            "cmd": [{
                "args": ["/bin/echo", "hi"],
                "stdin": { "content": "" },
                "cpu_limit_ns": 1000,
                "wall_time_ns": 2000,
                "memory_limit_bytes": 4096,
                "output_limit_bytes": 1024,
                "copy_out_cached": ["a"]
            }],
            "relax_unsupported": true
        }"#;
        let req: RunRequest = serde_json::from_str(raw).expect("should parse");
        assert_eq!(req.request_id.as_deref(), Some("req-1"));
        assert!(req.relax_unsupported);
        assert_eq!(req.cmd[0].copy_out_cached, vec!["a".to_string()]);
    }

    #[test]
    fn rejects_unknown_fields() {
        let raw = r#"{"cmd": [{"args": ["/bin/true"], "surprise": 1}]}"#;
        assert!(serde_json::from_str::<RunRequest>(raw).is_err());
    }

    #[test]
    fn copy_in_accepts_file_id_reference() {
        let raw = r#"{"cmd": [{"args": ["/bin/true"], "copyIn": {"in.txt": {"fileId": "0123456789ABCDEF"}}}]}"#;
        let req: RunRequest = serde_json::from_str(raw).expect("should parse");
        match req.cmd[0].copy_in.get("in.txt") {
            Some(CopyInRequest::File { file_id }) => assert_eq!(file_id, "0123456789ABCDEF"),
            other => panic!("unexpected: {other:?}"),
        }
    }
}
