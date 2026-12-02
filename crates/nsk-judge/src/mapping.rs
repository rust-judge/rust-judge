//! 请求映射：DTO → `SandboxSpec`，以及 `SandboxOutcome` → 响应。
//!
//! 映射层是纯函数，不碰文件系统、不碰网络，因此可以被单元测试完全覆盖。
//! 这一层的输出必须满足：能拒绝的畸形输入在这里就拒绝，绝不把可疑数据
//! 交给后端去“试试看”。

use std::collections::{BTreeMap, BTreeSet};

use nsk_file_store::FileId;

use crate::config::JudgeConfig;
use crate::dto::{CmdRequest, CopyInRequest, RunRequest, RunResponse};
use crate::error::JudgeError;
use crate::types::{
    bounds, capability, Diagnostic, NetworkPolicy, OutputPolicy, ResourceLimits, SandboxOutcome,
    SandboxSpec, StdinSpec,
};
use crate::util::base64_encode;
use crate::validate::validate_relative_path;
use crate::verdict::{map_status, Verdict, VerdictMode};

/// `copy_in` 的取值来源。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopyInSource {
    /// 请求里直接内联的内容。
    Inline(Vec<u8>),
    /// 引用文件缓存，需要在调用后端之前物化。
    Store(FileId),
}

/// 通过校验、等待执行的请求。
#[derive(Debug)]
pub struct PreparedRun {
    /// 回显的请求标识。
    pub request_id: Option<String>,
    /// 沙箱描述（`copy_in` 尚未填充，由编排层物化后写入）。
    pub spec: SandboxSpec,
    /// `copy_in` 来源表，键为工作区内相对路径。
    pub copy_in_sources: BTreeMap<String, CopyInSource>,
    /// 读回并放进响应的文件。
    pub copy_out: Vec<String>,
    /// 读回并写入文件缓存的文件。
    pub copy_out_cached: Vec<String>,
    /// 本次请求要求的能力键。
    pub required_capabilities: Vec<&'static str>,
    /// 请求是否允许摘除不支持的能力要求。
    pub relax_unsupported: bool,
    /// 映射阶段产生的诊断（例如限流钳制）。
    pub diagnostics: Vec<Diagnostic>,
}

/// 校验并映射一次 `/api/run` 请求。
pub fn prepare(request: RunRequest, config: &JudgeConfig) -> Result<PreparedRun, JudgeError> {
    let mut diagnostics = Vec::new();

    if request.cmd.len() != 1 {
        return Err(JudgeError::InvalidRequest {
            message: format!(
                "phase 1 accepts exactly one command in 'cmd', got {}",
                request.cmd.len()
            ),
        });
    }

    let cmd = request
        .cmd
        .into_iter()
        .next()
        .expect("length checked to be 1");

    let mapped = build_cmd(cmd, config, &mut diagnostics)?;

    // 后端为每一次执行都向内核请求全部隔离域与 no_new_privileges
    // （fail-closed 默认档案），所以它们无条件进入预检；
    // 其余能力按请求内容按需加入。
    let mut required = vec![
        capability::LIMIT_OUTPUT,
        capability::ISOLATION_PROCESS,
        capability::ISOLATION_NETWORK,
        capability::ISOLATION_IPC,
        capability::ISOLATION_UTS,
        capability::SECURITY_NO_NEW_PRIVILEGES,
    ];
    let touches_files = !mapped.copy_in_sources.is_empty() || !mapped.spec.copy_out.is_empty();
    if touches_files {
        required.push(capability::ISOLATION_FILESYSTEM);
    }
    if mapped.spec.limits.cpu_time_ns.is_some() || mapped.spec.limits.cpu_rate_limit_milli.is_some()
    {
        required.push(capability::LIMIT_CPU_TIME);
    }
    if mapped.spec.limits.memory_bytes.is_some() {
        required.push(capability::LIMIT_MEMORY);
    }
    if mapped.spec.limits.max_processes.is_some() {
        required.push(capability::LIMIT_PROCESSES);
    }
    if mapped.spec.limits.max_disk_bytes.is_some() {
        required.push(capability::LIMIT_DISK);
    }

    Ok(PreparedRun {
        request_id: request.request_id,
        spec: mapped.spec,
        copy_in_sources: mapped.copy_in_sources,
        copy_out: mapped.copy_out,
        copy_out_cached: mapped.copy_out_cached,
        required_capabilities: required,
        relax_unsupported: request.relax_unsupported,
        diagnostics,
    })
}

/// 单条命令的映射产物。
struct MappedCmd {
    spec: SandboxSpec,
    copy_in_sources: BTreeMap<String, CopyInSource>,
    copy_out: Vec<String>,
    copy_out_cached: Vec<String>,
}

fn build_cmd(
    cmd: CmdRequest,
    config: &JudgeConfig,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<MappedCmd, JudgeError> {
    if cmd.args.is_empty() {
        return Err(JudgeError::InvalidRequest {
            message: "'args' must contain at least the executable as args[0]".to_string(),
        });
    }

    let mut args = cmd.args.into_iter();
    let executable = args.next().expect("non-empty checked above");
    if executable.is_empty() {
        return Err(JudgeError::InvalidRequest {
            message: "'args[0]' must not be empty".to_string(),
        });
    }
    if executable.contains('\0') {
        return Err(JudgeError::InvalidRequest {
            message: "'args[0]' contains NUL byte".to_string(),
        });
    }
    // 内核只接受绝对路径或裸程序名（相对路径会被 PATH 语义歧义化），
    // 在这里拒成 400，而不是放行进内核换一个 500。
    let exe_path = std::path::Path::new(&executable);
    if !exe_path.is_absolute() && exe_path.components().count() != 1 {
        return Err(JudgeError::InvalidRequest {
            message: format!(
                "'args[0]' must be an absolute path or a bare program name, got {executable:?}"
            ),
        });
    }
    let program_args: Vec<String> = args.collect();
    if program_args.len() > bounds::MAX_ARGS {
        return Err(JudgeError::InvalidRequest {
            message: format!(
                "too many arguments: {} (limit {})",
                program_args.len(),
                bounds::MAX_ARGS
            ),
        });
    }
    for (index, arg) in program_args.iter().enumerate() {
        if arg.contains('\0') {
            return Err(JudgeError::InvalidRequest {
                message: format!("argument {index} contains NUL byte"),
            });
        }
        if arg.len() > bounds::MAX_ARG_LEN {
            return Err(JudgeError::InvalidRequest {
                message: format!(
                    "argument {index} is too long: {} bytes (limit {})",
                    arg.len(),
                    bounds::MAX_ARG_LEN
                ),
            });
        }
    }

    let env = parse_env(&cmd.env)?;

    if let Some(dir) = cmd.working_directory.as_deref() {
        validate_relative_path(dir)?;
    }

    // go-judge 的 files 数组：只识别 stdin / stdout / stderr 三个位置。
    let mut stdin_from_files: Option<String> = None;
    let mut stdout_cap: Option<u64> = None;
    let mut stderr_cap: Option<u64> = None;
    if let Some(files) = cmd.files.as_ref() {
        for (index, file) in files.iter().enumerate() {
            match (index, file.name.as_deref()) {
                (0, None) => {
                    if let Some(content) = &file.content {
                        stdin_from_files = Some(content.clone());
                    }
                }
                (_, Some("stdin")) => {
                    if let Some(content) = &file.content {
                        stdin_from_files = Some(content.clone());
                    }
                }
                (_, Some("stdout")) => stdout_cap = file.max,
                (_, Some("stderr")) => stderr_cap = file.max,
                _ => diagnostics.push(Diagnostic::new(
                    "NSK1201",
                    format!("files[{index}] is ignored in phase 1"),
                )),
            }
        }
    }

    let stdin = match (cmd.stdin.as_ref(), stdin_from_files) {
        (Some(stdin), _) => StdinSpec::Bytes(stdin.content.clone().into_bytes()),
        (None, Some(content)) => StdinSpec::Bytes(content.into_bytes()),
        (None, None) => StdinSpec::Closed,
    };

    let output_total = match cmd.output_limit_bytes {
        Some(requested) if requested > config.max_output_bytes => {
            diagnostics.push(
                Diagnostic::new(
                    "NSK1200",
                    format!(
                        "output_limit_bytes {requested} exceeds server limit {}; clamped",
                        config.max_output_bytes
                    ),
                )
                .with_detail(serde_json::json!({
                    "requested": requested,
                    "applied": config.max_output_bytes,
                })),
            );
            config.max_output_bytes
        }
        Some(requested) => requested,
        None => config.max_output_bytes,
    };

    let output = OutputPolicy {
        max_stdout_bytes: stdout_cap.map_or(output_total, |cap| cap.min(output_total)),
        max_stderr_bytes: stderr_cap.map_or(output_total, |cap| cap.min(output_total)),
        combined_limit_bytes: output_total,
        terminate_on_limit: true,
    };

    let limits = ResourceLimits {
        cpu_time_ns: cmd.cpu_limit_ns,
        wall_time_ns: cmd.wall_time_ns,
        memory_bytes: cmd.memory_limit_bytes,
        max_processes: cmd.process_limit,
        cpu_rate_limit_milli: cmd.cpu_rate_limit_milli,
        max_file_size_bytes: Some(config.max_file_bytes),
        max_disk_bytes: cmd.max_disk_bytes,
        max_output_bytes: Some(output_total),
    };

    let mut copy_in: BTreeMap<String, CopyInSource> = BTreeMap::new();
    for (path, source) in cmd.copy_in {
        validate_relative_path(&path)?;
        let resolved = match source {
            CopyInRequest::Content { content } => CopyInSource::Inline(content.into_bytes()),
            CopyInRequest::File { file_id } => {
                let id = FileId::parse(&file_id).map_err(|_| JudgeError::InvalidRequest {
                    message: format!("copy_in entry {path:?} has a malformed file_id"),
                })?;
                CopyInSource::Store(id)
            }
        };
        copy_in.insert(path, resolved);
    }

    let copy_out = unique_paths(&cmd.copy_out, "copy_out")?;
    let copy_out_cached = unique_paths(&cmd.copy_out_cached, "copy_out_cached")?;

    let total_outputs = copy_out.len() + copy_out_cached.len();
    if total_outputs > config.max_copy_out_files {
        return Err(JudgeError::InvalidRequest {
            message: format!(
                "too many copy-out files: {total_outputs} (limit {})",
                config.max_copy_out_files
            ),
        });
    }

    // 后端只需要一份“要读回的路径”清单，去重但保持确定性顺序。
    let mut all_outputs: Vec<String> = copy_out.clone();
    for path in &copy_out_cached {
        if !all_outputs.contains(path) {
            all_outputs.push(path.clone());
        }
    }

    Ok(MappedCmd {
        spec: SandboxSpec {
            executable,
            args: program_args,
            env,
            working_directory: cmd.working_directory,
            stdin,
            limits,
            output,
            network: NetworkPolicy::Disabled,
            copy_in: BTreeMap::new(),
            copy_out: all_outputs,
            // 由编排层在能力预检之后填写（relax_unsupported 生效时非空）。
            relaxed_capabilities: Vec::new(),
        },
        copy_in_sources: copy_in,
        copy_out,
        copy_out_cached,
    })
}

fn parse_env(raw: &[String]) -> Result<Vec<(String, String)>, JudgeError> {
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    for entry in raw {
        let (key, value) = entry
            .split_once('=')
            .ok_or_else(|| JudgeError::InvalidRequest {
                message: format!("env entry {entry:?} must be in KEY=VALUE form"),
            })?;
        // 键字符集与值长度直接采用内核规则（`nsk-core::validation`），
        // 在这里拒成 400，而不是放行进内核换一个 500。
        if !bounds::is_valid_env_key(key) {
            return Err(JudgeError::InvalidRequest {
                message: format!("env entry {entry:?} has an invalid key"),
            });
        }
        if value.len() > bounds::MAX_ENV_VALUE_LEN {
            return Err(JudgeError::InvalidRequest {
                message: format!(
                    "env entry {key:?} value is too long: {} bytes (limit {})",
                    value.len(),
                    bounds::MAX_ENV_VALUE_LEN
                ),
            });
        }
        if key.contains('\0') || value.contains('\0') {
            return Err(JudgeError::InvalidRequest {
                message: "env entry contains NUL byte".to_string(),
            });
        }
        seen.insert(key.to_string(), value.to_string());
    }
    if seen.len() > bounds::MAX_ENV_COUNT {
        return Err(JudgeError::InvalidRequest {
            message: format!(
                "too many env entries: {} (limit {})",
                seen.len(),
                bounds::MAX_ENV_COUNT
            ),
        });
    }
    Ok(seen.into_iter().collect())
}

fn unique_paths(input: &[String], field: &str) -> Result<Vec<String>, JudgeError> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(input.len());

    for path in input {
        validate_relative_path(path)?;
        if path.ends_with('/') {
            return Err(JudgeError::InvalidRequest {
                message: format!("{field} entry {path:?} looks like a directory"),
            });
        }
        if seen.insert(path.clone()) {
            out.push(path.clone());
        }
    }
    Ok(out)
}

/// 把执行结果映射为响应。
///
/// `requested_copy_out` 用来判定“声明了却没读到”的 `File Error`；
/// `cached_outputs` 是 `copy_out_cached` 的路径清单：这些文件的内容已经
/// 以 `fileId` 的形式返回，**不再重复放回 `files`**——否则一份 24 kB 的
/// 产物会被 base64 回传一次，白占带宽和一次序列化，而调用方根本不用它。
/// 同一个路径若同时出现在 `copy_out` 里，仍按 `copy_out` 的语义回内容。
/// `extra_diagnostics` 承载映射/能力阶段累积的诊断，不会被丢弃。
pub fn build_response(
    request_id: Option<String>,
    outcome: SandboxOutcome,
    file_ids: BTreeMap<String, String>,
    requested_copy_out: &[String],
    cached_outputs: &[String],
    mode: VerdictMode,
    extra_diagnostics: Vec<Diagnostic>,
) -> RunResponse {
    let mapped = map_status(outcome.status, mode);

    let mut diagnostics = extra_diagnostics;
    diagnostics.extend(outcome.diagnostics.clone());
    diagnostics.extend(mapped.diagnostics);

    let mut verdict = mapped.verdict;

    // 正常结束却没有读出声明的文件：这是服务层能确定的失败，不能报 Accepted。
    if verdict == Verdict::Accepted {
        let missing: Vec<&String> = requested_copy_out
            .iter()
            .filter(|path| !outcome.files.contains_key(*path))
            .collect();
        if !missing.is_empty() {
            verdict = Verdict::FileError;
            diagnostics.push(
                Diagnostic::new(
                    "NSK1003",
                    format!("declared copy_out files were not produced: {missing:?}"),
                )
                .with_detail(serde_json::json!({ "missing": missing })),
            );
        }
    }

    let mut files = BTreeMap::new();
    for (name, bytes) in &outcome.files {
        // `copy_out_cached` 的产物已经由 fileId 代表，不重复回传内容。
        if cached_outputs.iter().any(|path| path == name)
            && !requested_copy_out.iter().any(|path| path == name)
        {
            continue;
        }
        match std::str::from_utf8(bytes) {
            Ok(text) => {
                files.insert(name.clone(), text.to_string());
            }
            Err(_) => {
                diagnostics.push(
                    Diagnostic::new(
                        "NSK1300",
                        format!("file {name:?} is not valid UTF-8; encoded as base64"),
                    )
                    .with_detail(serde_json::json!({ "file": name, "encoding": "base64" })),
                );
                files.insert(name.clone(), base64_encode(bytes));
            }
        }
    }

    RunResponse {
        request_id,
        status: outcome.status.as_str(),
        verdict: verdict.as_str(),
        exit_status: outcome.exit_status,
        time_ns: outcome.cpu_time_ns,
        memory_bytes: outcome.memory_peak_bytes,
        wall_time_ns: outcome.wall_time_ns,
        files,
        file_ids,
        diagnostics,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dto::RunRequest;
    use crate::types::SandboxStatus;

    fn parse(raw: &str) -> RunRequest {
        serde_json::from_str(raw).expect("valid test payload")
    }

    #[test]
    fn maps_basic_request() {
        let req = parse(
            r#"{
                "request_id": "req-1",
                "cmd": [{
                    "args": ["/bin/echo", "hi"],
                    "env": ["PATH=/bin"],
                    "stdin": { "content": "1 2" },
                    "cpu_limit_ns": 1000,
                    "wall_time_ns": 2000,
                    "memory_limit_bytes": 4096,
                    "process_limit": 8,
                    "output_limit_bytes": 4096,
                    "copy_in": { "a.cc": { "content": "int main(){}" } },
                    "copy_out": ["stdout"],
                    "copy_out_cached": ["a"]
                }]
            }"#,
        );

        let prepared = prepare(req, &JudgeConfig::default()).expect("should map");
        assert_eq!(prepared.spec.executable, "/bin/echo");
        assert_eq!(prepared.spec.args, vec!["hi".to_string()]);
        assert_eq!(
            prepared.spec.env,
            vec![("PATH".to_string(), "/bin".to_string())]
        );
        assert_eq!(prepared.spec.stdin, StdinSpec::Bytes(b"1 2".to_vec()));
        assert_eq!(prepared.spec.limits.cpu_time_ns, Some(1000));
        assert_eq!(prepared.spec.limits.max_processes, Some(8));
        assert_eq!(prepared.spec.output.combined_limit_bytes, 4096);
        assert_eq!(prepared.spec.network, NetworkPolicy::Disabled);
        assert_eq!(
            prepared.spec.copy_out,
            vec!["stdout".to_string(), "a".to_string()]
        );
        assert!(prepared
            .required_capabilities
            .contains(&capability::ISOLATION_FILESYSTEM));
        assert!(prepared
            .required_capabilities
            .contains(&capability::LIMIT_MEMORY));
    }

    /// 磁盘限额是显式字段（不靠内核 64 MiB 的隐含默认），
    /// 且一旦给出就必须进入能力预检：没有看门狗的平台上不能静默放行。
    #[test]
    fn maps_disk_limit_and_requires_the_capability() {
        let req = parse(r#"{"cmd": [{"args": ["/bin/sh"], "max_disk_bytes": 8388608}]}"#);
        let prepared = prepare(req, &JudgeConfig::default()).expect("should map");
        assert_eq!(prepared.spec.limits.max_disk_bytes, Some(8 * 1024 * 1024));
        assert!(prepared
            .required_capabilities
            .contains(&capability::LIMIT_DISK));

        let req = parse(r#"{"cmd": [{"args": ["/bin/sh"]}]}"#);
        let prepared = prepare(req, &JudgeConfig::default()).expect("should map");
        assert_eq!(prepared.spec.limits.max_disk_bytes, None);
        assert!(!prepared
            .required_capabilities
            .contains(&capability::LIMIT_DISK));
    }

    #[test]
    fn rejects_multi_command() {
        let req = parse(r#"{"cmd": [{"args": ["/bin/a"]}, {"args": ["/bin/b"]}]}"#);
        let err = prepare(req, &JudgeConfig::default()).unwrap_err();
        assert_eq!(err.code(), "NSK1000");
    }

    #[test]
    fn rejects_unsafe_copy_in_path() {
        let req = parse(
            r#"{"cmd": [{"args": ["/bin/true"], "copy_in": {"../../etc/passwd": {"content": "x"}}}]}"#,
        );
        let err = prepare(req, &JudgeConfig::default()).unwrap_err();
        assert_eq!(err.code(), "NSK1001");
    }

    #[test]
    fn rejects_malformed_file_id() {
        let req =
            parse(r#"{"cmd": [{"args": ["/bin/true"], "copy_in": {"a": {"file_id": "nope"}}}]}"#);
        let err = prepare(req, &JudgeConfig::default()).unwrap_err();
        assert_eq!(err.code(), "NSK1000");
    }

    #[test]
    fn clamps_output_limit_to_server_cap() {
        let req =
            parse(r#"{"cmd": [{"args": ["/bin/true"], "output_limit_bytes": 999999999999}]}"#);
        let config = JudgeConfig::default();
        let prepared = prepare(req, &config).expect("should map");
        assert_eq!(
            prepared.spec.output.combined_limit_bytes,
            config.max_output_bytes
        );
        assert!(prepared.diagnostics.iter().any(|d| d.code == "NSK1200"));
    }

    #[test]
    fn maps_go_judge_files_array() {
        let req = parse(
            r#"{"cmd": [{
                "args": ["/bin/cat"],
                "files": [{ "content": "hello" }, { "name": "stdout", "max": 128 }]
            }]}"#,
        );
        let prepared = prepare(req, &JudgeConfig::default()).expect("should map");
        assert_eq!(prepared.spec.stdin, StdinSpec::Bytes(b"hello".to_vec()));
        assert_eq!(prepared.spec.output.max_stdout_bytes, 128);
    }

    #[test]
    fn rejects_env_without_value() {
        let req = parse(r#"{"cmd": [{"args": ["/bin/true"], "env": ["PATH"]}]}"#);
        assert_eq!(
            prepare(req, &JudgeConfig::default()).unwrap_err().code(),
            "NSK1000"
        );
    }

    #[test]
    fn rejects_relative_executable_with_path_components() {
        // 内核只接受绝对路径或裸程序名；相对路径在这里就要拒成 400。
        for exe in ["bin/echo", "./echo", "../echo"] {
            let req = parse(&format!(r#"{{"cmd": [{{"args": ["{exe}"]}}]}}"#));
            assert_eq!(
                prepare(req, &JudgeConfig::default()).unwrap_err().code(),
                "NSK1000",
                "executable {exe:?} must be rejected"
            );
        }
        // 裸程序名与绝对路径都合法。
        for exe in ["echo", "/bin/echo"] {
            let req = parse(&format!(r#"{{"cmd": [{{"args": ["{exe}"]}}]}}"#));
            prepare(req, &JudgeConfig::default())
                .unwrap_or_else(|err| panic!("executable {exe:?} should be accepted: {err}"));
        }
    }

    #[test]
    fn rejects_env_keys_outside_the_kernel_charset() {
        for entry in ["A-B=x", "1A=x", "A B=x"] {
            let req = parse(&format!(
                r#"{{"cmd": [{{"args": ["/bin/true"], "env": ["{entry}"]}}]}}"#
            ));
            assert_eq!(
                prepare(req, &JudgeConfig::default()).unwrap_err().code(),
                "NSK1000",
                "env entry {entry:?} must be rejected"
            );
        }
        let req = parse(r#"{"cmd": [{"args": ["/bin/true"], "env": ["_A1=ok"]}]}"#);
        prepare(req, &JudgeConfig::default()).expect("valid key should pass");
    }

    #[test]
    fn rejects_oversized_env_and_args() {
        let long_value = "x".repeat(bounds::MAX_ENV_VALUE_LEN + 1);
        let req = parse(&format!(
            r#"{{"cmd": [{{"args": ["/bin/true"], "env": ["K={long_value}"]}}]}}"#
        ));
        assert_eq!(
            prepare(req, &JudgeConfig::default()).unwrap_err().code(),
            "NSK1000"
        );

        let long_arg = "x".repeat(bounds::MAX_ARG_LEN + 1);
        let req = parse(&format!(
            r#"{{"cmd": [{{"args": ["/bin/true", "{long_arg}"]}}]}}"#
        ));
        assert_eq!(
            prepare(req, &JudgeConfig::default()).unwrap_err().code(),
            "NSK1000"
        );

        let envs: Vec<String> = (0..=bounds::MAX_ENV_COUNT)
            .map(|i| format!("\"K{i}=v\""))
            .collect();
        let req = parse(&format!(
            r#"{{"cmd": [{{"args": ["/bin/true"], "env": [{}]}}]}}"#,
            envs.join(",")
        ));
        assert_eq!(
            prepare(req, &JudgeConfig::default()).unwrap_err().code(),
            "NSK1000"
        );
    }

    #[test]
    fn every_run_requires_all_isolation_domains() {
        // 后端为每次执行都请求全部隔离域与 nnp，预检必须覆盖它们，
        // 否则平台缺某个域时会从 422（预检拒绝）退化成 500（内核拒绝）。
        let req = parse(r#"{"cmd": [{"args": ["/bin/true"]}]}"#);
        let prepared = prepare(req, &JudgeConfig::default()).expect("should map");
        for key in [
            capability::ISOLATION_PROCESS,
            capability::ISOLATION_FILESYSTEM, // 无文件读写时不要求
            capability::ISOLATION_NETWORK,
            capability::ISOLATION_IPC,
            capability::ISOLATION_UTS,
            capability::SECURITY_NO_NEW_PRIVILEGES,
        ] {
            let expected = key != capability::ISOLATION_FILESYSTEM;
            assert_eq!(
                prepared.required_capabilities.contains(&key),
                expected,
                "capability {key}"
            );
        }
    }

    #[test]
    fn response_reports_file_error_for_missing_copy_out() {
        let mut outcome = SandboxOutcome::new(SandboxStatus::Success, Some(0));
        outcome.files.insert("stdout".to_string(), b"ok".to_vec());

        let response = build_response(
            None,
            outcome,
            BTreeMap::new(),
            &["stdout".to_string(), "a".to_string()],
            &[],
            VerdictMode::Extended,
            Vec::new(),
        );
        assert_eq!(response.verdict, "File Error");
        assert_eq!(response.files.get("stdout").map(String::as_str), Some("ok"));
    }

    #[test]
    fn response_base64_encodes_binary_files() {
        let mut outcome = SandboxOutcome::new(SandboxStatus::Success, Some(0));
        outcome.files.insert("bin".to_string(), vec![0xff, 0x00]);

        let response = build_response(
            None,
            outcome,
            BTreeMap::new(),
            &[],
            &[],
            VerdictMode::Extended,
            Vec::new(),
        );
        assert_eq!(response.files.get("bin").map(String::as_str), Some("/wA="));
        assert!(response.diagnostics.iter().any(|d| d.code == "NSK1300"));
    }

    /// `copy_out_cached` 的产物只以 fileId 提供，不再把内容 base64 回传。
    ///
    /// 一次 C++ 编译的产物约 24 kB，回传内容等于每次编译白跑 24 kB 带宽，
    /// 而且调用方只用 fileId。这里同时断言**没有**触发 `NSK1300`——
    /// 被跳过的文件不是「非 UTF-8 文件」，不该产生诊断。
    #[test]
    fn cached_outputs_are_not_copied_into_files() {
        let mut outcome = SandboxOutcome::new(SandboxStatus::Success, Some(0));
        outcome.files.insert("stdout".to_string(), b"ok".to_vec());
        outcome
            .files
            .insert("a".to_string(), vec![0x7f, b'E', b'L', b'F']);

        let response = build_response(
            Some("req-1".to_string()),
            outcome,
            BTreeMap::from([("a".to_string(), "KJR6M2YYE11K3NTK".to_string())]),
            &["stdout".to_string()],
            &["a".to_string()],
            VerdictMode::Extended,
            Vec::new(),
        );

        assert_eq!(response.verdict, "Accepted");
        assert_eq!(response.files.get("stdout").map(String::as_str), Some("ok"));
        assert!(
            !response.files.contains_key("a"),
            "cached artifact must only be referenced by fileId"
        );
        assert_eq!(
            response.file_ids.get("a").map(String::as_str),
            Some("KJR6M2YYE11K3NTK")
        );
        assert!(
            !response.diagnostics.iter().any(|d| d.code == "NSK1300"),
            "skipping a cached file is not a non-UTF-8 event"
        );
    }

    /// 同一路径既在 `copy_out` 又在 `copy_out_cached` 里时，显式的 `copy_out`
    /// 语义优先——调用方明确要了内容，就不能只给 fileId。
    #[test]
    fn copy_out_wins_over_caching_for_the_same_path() {
        let mut outcome = SandboxOutcome::new(SandboxStatus::Success, Some(0));
        outcome
            .files
            .insert("a".to_string(), b"binary-ish".to_vec());

        let response = build_response(
            None,
            outcome,
            BTreeMap::from([("a".to_string(), "ID".to_string())]),
            &["a".to_string()],
            &["a".to_string()],
            VerdictMode::Extended,
            Vec::new(),
        );

        assert_eq!(
            response.files.get("a").map(String::as_str),
            Some("binary-ish")
        );
        assert_eq!(response.file_ids.get("a").map(String::as_str), Some("ID"));
    }
}
