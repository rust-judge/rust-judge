#![cfg(all(target_os = "linux", feature = "linux-integration"))]
//! P0-3：Linux 真实集成测试（bubblewrap + cgroup v2）。
//!
//! 与 `tests/http.rs` 的区别：这里**真的执行程序**。每个用例拉起一个真实的
//! `nsk-server` 子进程（`NSK_BACKEND=nsk`，不是桩后端），走 HTTP 打进去，
//! 断言的是内核给出的状态、证据与副作用（进程树、工作区残留）。
//!
//! 运行方式（需要 delegated cgroup v2 + bubblewrap）：
//!
//! ```text
//! cargo test -p nsk-server --features linux-integration
//! ```
//!
//! 没有目标主机时用仓库自带的容器环境：`dev/linux-it/run.sh`。
//!
//! ## 为什么不用 `tower::oneshot` 打路由
//!
//! 取消用例要求「`kill -TERM` 服务进程后进程树被回收」，这只有在服务是
//! **真实进程**时才能验证（进程组的信号语义、关停排空、资源回收都由
//! 二进制承担）。既然如此，所有用例统一走同一条路子，免得一半测路由、
//! 一半测进程，结论不一致。
//!
//! ## 失败信息
//!
//! 所有断言都带上「服务端日志尾部 + 响应体」：失败时看到的是
//! `cgroup` / `bwrap` 的具体报错，而不是一个光秃秃的超时。

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// 测试专用令牌：证明真实链路上鉴权也生效（不是只有桩后端测过）。
const TOKEN: &str = "linux-integration-token";

/// 服务启动（含内核能力探测）的上限。探针要真跑一次 bwrap + 建一次 cgroup，
/// 冷启动比 HTTP 层慢得多，30s 是"再慢就是坏了"的量级。
const START_TIMEOUT: Duration = Duration::from_secs(30);

/// 单次 `/api/run` 的客户端读超时。取服务层保护性超时的两倍：服务层 30s 到期会
/// 返回 504，客户端在这里超时说明连 504 都没拿到——那是真的挂死了。
const RUN_TIMEOUT: Duration = Duration::from_secs(70);

/// 断言"没有残留"时的容忍窗口：回收是异步完成的，给一点观察时间。
const SETTLE_TIMEOUT: Duration = Duration::from_secs(10);

// ─────────────────────────── 服务进程夹具 ───────────────────────────

/// 一个跑在临时端口 + 临时工作区上的真实服务进程。
struct TestServer {
    child: Option<Child>,
    addr: SocketAddr,
    workspace_base: PathBuf,
    logs: Arc<Mutex<Vec<String>>>,
}

impl TestServer {
    /// 拉起服务并等到 `/api/healthz` 可读。
    fn start(name: &str) -> Self {
        require_linux_sandbox_host();

        let addr = reserve_port();
        let workspace_base = std::env::temp_dir().join(format!(
            "nsk-server-it-{name}-{}-{}",
            std::process::id(),
            monotonic_nonce()
        ));
        // 上一轮崩溃可能留下目录；这里只清自己名下这一个。
        let _ = std::fs::remove_dir_all(&workspace_base);

        let mut command = Command::new(env!("CARGO_BIN_EXE_nsk-server"));
        command
            .env("NSK_BACKEND", "nsk")
            .env("NSK_BIND", addr.to_string())
            .env("NSK_WORKSPACE_BASE", &workspace_base)
            .env("NSK_AUTH_TOKEN", TOKEN)
            // 取消用例要在服务层保护性超时之前注入 SIGTERM。
            .env("NSK_REQUEST_TIMEOUT_SECS", "120")
            .env("RUST_LOG", "info,nsk_server=debug,nsk_runtime=info")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = command.spawn().unwrap_or_else(|err| {
            panic!(
                "cannot spawn {}: {err}\n\
                 (integration tests need the server binary built for Linux)",
                env!("CARGO_BIN_EXE_nsk-server")
            )
        });

        let logs = Arc::new(Mutex::new(Vec::new()));
        drain_into(child.stdout.take(), Arc::clone(&logs));
        drain_into(child.stderr.take(), Arc::clone(&logs));

        let mut server = Self {
            child: Some(child),
            addr,
            workspace_base,
            logs,
        };
        server.wait_for_ready();
        server
    }

    fn wait_for_ready(&mut self) {
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            if let Some(status) = self.exit_status() {
                panic!(
                    "server exited during startup with {status}\n{}",
                    self.log_tail()
                );
            }
            if let Ok(response) = try_http(
                self.addr,
                "GET",
                "/api/healthz",
                None,
                Duration::from_secs(2),
            ) {
                if response.status == 200 {
                    return;
                }
            }
            if Instant::now() > deadline {
                panic!(
                    "server did not become ready within {START_TIMEOUT:?}\n{}",
                    self.log_tail()
                );
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn get(&self, path: &str) -> Response {
        http(self.addr, "GET", path, None, Duration::from_secs(10))
    }

    /// 发一次 `/api/run`，返回解析后的 JSON；非 200 时带着日志一起失败。
    fn run(&self, payload: Value) -> Value {
        let response = try_http(
            self.addr,
            "POST",
            "/api/run",
            Some(&payload.to_string()),
            RUN_TIMEOUT,
        )
        .unwrap_or_else(|err| {
            panic!(
                "POST /api/run failed after up to {RUN_TIMEOUT:?}: {err}\n{}",
                self.log_tail()
            )
        });
        assert_eq!(
            response.status,
            200,
            "POST /api/run failed\n{}\n{}",
            response.body,
            self.log_tail()
        );
        response.json()
    }

    /// 发一次 `/api/run` 并断言内核状态。
    fn run_expecting(&self, payload: Value, expected_status: &str) -> Value {
        let body = self.run(payload);
        assert_eq!(
            body["status"], expected_status,
            "expected status {expected_status:?}, got {}\n{}",
            body["status"], body
        );
        body
    }

    /// 工作区基准目录里不能留下任何沙箱目录。
    ///
    /// 内核在 `<base>/nsk-workspaces/<prefix><id.short()>` 下建工作区
    /// （`WorkspaceManagerConfig::effective_base`），所以观察的是那一层，
    /// 而不是 base 本身——base 里恒有一个 `nsk-workspaces`。
    fn assert_no_workspace_leftovers(&self, context: &str) {
        let sandboxes = self.workspace_base.join("nsk-workspaces");
        let deadline = Instant::now() + SETTLE_TIMEOUT;
        loop {
            let leftovers = match std::fs::read_dir(&sandboxes) {
                Ok(entries) => entries
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.path().display().to_string())
                    .collect::<Vec<_>>(),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                Err(err) => panic!("cannot read {}: {err}", sandboxes.display()),
            };
            if leftovers.is_empty() {
                return;
            }
            if Instant::now() > deadline {
                panic!(
                    "{context}: workspace leftovers under {}: {leftovers:?}\n{}",
                    sandboxes.display(),
                    self.log_tail()
                );
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    fn pid(&self) -> u32 {
        self.child.as_ref().expect("child is alive").id()
    }

    fn signal(&self, signal: &str) {
        let status = Command::new("kill")
            .arg(format!("-{signal}"))
            .arg(self.pid().to_string())
            .status()
            .expect("run kill(1)");
        assert!(status.success(), "kill -{signal} failed: {status}");
    }

    /// 非阻塞地看一眼子进程状态（`None` = 还在跑）。
    fn exit_status(&mut self) -> Option<ExitStatus> {
        let child = self.child.as_mut()?;
        match child.try_wait() {
            Ok(Some(status)) => Some(status),
            Ok(None) => None,
            Err(err) => panic!("try_wait failed: {err}"),
        }
    }

    /// 等到进程退出；超时先 SIGKILL 再失败（带日志）。
    fn wait_exit(&mut self, timeout: Duration) -> ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.exit_status() {
                return status;
            }
            if Instant::now() > deadline {
                let mut child = self.child.take().expect("child");
                let _ = child.kill();
                let _ = child.wait();
                panic!(
                    "server did not exit within {timeout:?} after the signal\n{}",
                    self.log_tail()
                );
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn log_tail(&self) -> String {
        let logs = self.logs.lock().unwrap_or_else(|err| err.into_inner());
        if logs.is_empty() {
            return "--- server log: (empty) ---".to_string();
        }
        let start = logs.len().saturating_sub(80);
        format!(
            "--- server log (last {}) ---\n{}",
            logs.len() - start,
            logs[start..].join("\n")
        )
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.workspace_base);
    }
}

// ─────────────────────────── 进程 / 环境探针 ───────────────────────────

/// 没有目标主机时给出可读的指引，而不是让 20 个用例各自超时。
fn require_linux_sandbox_host() {
    assert_eq!(
        std::env::consts::OS,
        "linux",
        "linux-integration 只能在 Linux 目标主机上运行（当前 {}）",
        std::env::consts::OS
    );
    assert!(
        Path::new("/sys/fs/cgroup/cgroup.controllers").exists(),
        "cgroup v2 未挂载在 /sys/fs/cgroup；本用例需要 delegated cgroup v2。\
         容器里请用 --privileged --cgroupns=host（见 dev/linux-it/run.sh）"
    );
    assert!(
        find_in_path("bwrap").is_some(),
        "bubblewrap (bwrap) 不在 PATH 里；请先安装（Debian/Ubuntu: apt-get install bubblewrap）"
    );
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// 扫 `/proc` 找命令行里带标记的进程（沙箱内进程在宿主 PID 命名空间里可见）。
fn pids_with_marker(marker: &str) -> Vec<u32> {
    let needle = marker.as_bytes();
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return found;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|raw| raw.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(cmdline) = std::fs::read(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        if cmdline.windows(needle.len()).any(|window| window == needle) {
            found.push(pid);
        }
    }
    found
}

fn count_bwrap_processes() -> usize {
    // bwrap 是沙箱进程树的根；数量不变才能说明"没建任何沙箱"。
    pids_with_marker("bwrap").len()
}

fn reserve_port() -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("reserve a port");
    let addr = listener.local_addr().expect("local addr");
    drop(listener);
    addr
}

fn monotonic_nonce() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ COUNTER.fetch_add(1, Ordering::Relaxed)
}

fn drain_into<R: Read + Send + 'static>(stream: Option<R>, sink: Arc<Mutex<Vec<String>>>) {
    let Some(stream) = stream else { return };
    thread::spawn(move || {
        let mut reader = std::io::BufReader::new(stream);
        let mut line = String::new();
        loop {
            line.clear();
            match std::io::BufRead::read_line(&mut reader, &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let mut logs = sink.lock().unwrap_or_else(|err| err.into_inner());
                    // 长跑服务会刷很多日志；夹具只保留尾部。
                    if logs.len() >= 400 {
                        logs.drain(..200);
                    }
                    logs.push(line.trim_end().to_string());
                }
            }
        }
    });
}

// ─────────────────────────── 极简 HTTP 客户端 ───────────────────────────

struct Response {
    status: u16,
    body: String,
}

impl Response {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|err| {
            panic!(
                "response is not JSON ({err}):\nHTTP {}\n{}",
                self.status, self.body
            )
        })
    }
}

fn try_http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout: Duration,
) -> std::io::Result<Response> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;

    let payload = body.unwrap_or("");
    let request = format!(
        "{method} {path} HTTP/1.1\r\n\
         Host: {addr}\r\n\
         Authorization: Bearer {TOKEN}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n{payload}",
        payload.len()
    );
    stream.write_all(request.as_bytes())?;
    stream.flush()?;

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    if raw.is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "peer closed the connection without a response",
        ));
    }
    Ok(parse_response(&raw))
}

fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    body: Option<&str>,
    timeout: Duration,
) -> Response {
    try_http(addr, method, path, body, timeout).unwrap_or_else(|err| {
        panic!(
            "{method} {path} on {addr} failed after up to {timeout:?}: {err}\
             \n(连接被拒绝 = 服务已退出；超时 = 请求没在预算内返回)"
        )
    })
}

/// 解析 HTTP/1.1 响应：支持 `Content-Length` 与 `Transfer-Encoding: chunked`。
fn parse_response(raw: &[u8]) -> Response {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or_else(|| {
            panic!(
                "malformed HTTP response: {:?}",
                String::from_utf8_lossy(raw)
            )
        });
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let body_bytes = &raw[split + 4..];

    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or_else(|| panic!("malformed status line: {status_line:?}"));

    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }

    let body = if headers
        .get("transfer-encoding")
        .is_some_and(|value| value.contains("chunked"))
    {
        decode_chunked(body_bytes)
    } else if let Some(length) = headers.get("content-length").and_then(|v| v.parse().ok()) {
        let length: usize = length;
        body_bytes[..length.min(body_bytes.len())].to_vec()
    } else {
        body_bytes.to_vec()
    };

    Response {
        status,
        body: String::from_utf8_lossy(&body).to_string(),
    }
}

fn decode_chunked(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(end) = raw.windows(2).position(|window| window == b"\r\n") {
        let size_line = String::from_utf8_lossy(&raw[..end]).to_string();
        let size = usize::from_str_radix(size_line.split(';').next().unwrap_or("0").trim(), 16)
            .unwrap_or(0);
        raw = &raw[end + 2..];
        if size == 0 {
            break;
        }
        let take = size.min(raw.len());
        out.extend_from_slice(&raw[..take]);
        raw = &raw[(take + 2).min(raw.len())..];
    }
    out
}

// ─────────────────────────── 用例 ───────────────────────────

/// 先证明"这台机器真的能跑沙箱"，否则后面的用例失败会像是脚本 bug。
#[test]
fn host_reports_a_real_kernel_and_the_required_capabilities() {
    let server = TestServer::start("host");

    let version = server.get("/api/version");
    assert_eq!(version.status, 200, "{}", version.body);
    let version = version.json();
    assert_eq!(
        version["provider"]["real_kernel"], true,
        "backend must be the real kernel in this suite: {version}"
    );
    assert_eq!(version["provider"]["platform"], "linux");

    let config = server.get("/api/config").json();
    let capabilities = config["capabilities"]
        .as_object()
        .unwrap_or_else(|| panic!("no capabilities in /config: {config}"));
    let mut unavailable = Vec::new();
    for (key, state) in capabilities {
        if state != "available" {
            unavailable.push(format!("{key}={state}"));
        }
    }
    assert!(
        unavailable.is_empty(),
        "this host cannot enforce every capability the service requires: {unavailable:?}\n\
         {}",
        server.log_tail()
    );
}

#[test]
fn executes_a_real_program_and_returns_its_files() {
    let server = TestServer::start("normal");

    let body = server.run(json!({
        "request_id": "it-normal",
        "cmd": [{
            "args": ["/bin/sh", "-c", "cat input.txt > copy.txt && echo done"],
            "copy_in": { "input.txt": { "content": "hello from the host" } },
            "copy_out": ["stdout", "copy.txt"],
            "memory_limit_bytes": 134_217_728_u64,
            "wall_time_ns": 5_000_000_000_u64,
            "cpu_limit_ns": 3_000_000_000_u64
        }]
    }));

    assert_eq!(body["status"], "success", "{body}");
    assert_eq!(body["verdict"], "Accepted", "{body}");
    assert_eq!(body["exit_status"], 0, "{body}");
    assert_eq!(body["files"]["stdout"], "done\n", "{body}");
    // copy_in → 沙箱内执行 → copy_out 的闭环：内容必须原样回来。
    assert_eq!(body["files"]["copy.txt"], "hello from the host", "{body}");
    // 墙钟必须真实（桩后端的 0 会在这里露馅）。
    assert!(body["wall_time_ns"].as_u64().unwrap_or(0) > 0, "{body}");
    // 允许内核给出"磁盘限额降级为看门狗"这类 advisory 诊断，
    // 但不允许出现服务层自己的失败码（NSK13xx 读不到文件 / NSK5xxx 后端故障）。
    for diagnostic in body["diagnostics"].as_array().cloned().unwrap_or_default() {
        let code = diagnostic["code"].as_str().unwrap_or_default();
        assert!(
            !(code.starts_with("NSK13") || code.starts_with("NSK5")),
            "unexpected failure diagnostic {code}: {body}"
        );
    }

    server.assert_no_workspace_leftovers("after a successful run");
}

#[test]
fn wall_clock_limit_is_enforced() {
    let server = TestServer::start("tle");

    let body = server.run_expecting(
        json!({
            "cmd": [{
                "args": ["/bin/sh", "-c", "sleep 5"],
                "wall_time_ns": 500_000_000_u64,
                "cpu_limit_ns": 400_000_000_u64
            }]
        }),
        "time_limit_exceeded",
    );
    assert_eq!(body["verdict"], "Time Limit Exceeded", "{body}");
    let wall = body["wall_time_ns"].as_u64().expect("wall time");
    assert!(
        (400_000_000..5_000_000_000).contains(&wall),
        "wall time {wall}ns should be just past the 500ms limit, not the 5s sleep: {body}"
    );

    server.assert_no_workspace_leftovers("after a time-limit kill");
}

#[test]
fn memory_limit_is_enforced_with_oom_evidence() {
    let server = TestServer::start("oom");

    // 命令替换把 100 MB 攒进 shell 堆里 → 撞 memory.max（cgroup 硬限）。
    // 注意不要用 `read x < /dev/zero`：dash 的 read 用固定缓冲，不会涨内存。
    let body = server.run_expecting(
        json!({
            "cmd": [{
                "args": ["/bin/sh", "-c", "x=$(yes a | head -c 100000000); echo length=${#x}"],
                "memory_limit_bytes": 67_108_864_u64,
                "wall_time_ns": 20_000_000_000_u64
            }]
        }),
        "memory_limit_exceeded",
    );
    assert_eq!(body["verdict"], "Memory Limit Exceeded", "{body}");
    // 峰值必须贴着限额（cgroup memory.peak 的证据），而不是靠退出码猜。
    let peak = body["memory_bytes"].as_u64().unwrap_or(0);
    assert!(
        (64 * 1024 * 1024..=96 * 1024 * 1024).contains(&peak),
        "peak memory {peak} should sit at the 64 MiB cgroup limit: {body}"
    );
    // 被 SIGKILL 打死时退出码为 null，信号信息在诊断里（NSK1212 / signal 9）；
    // 有些内核路径会把它折成 137，两种都是同一次 OOM kill。
    let killed_by_sigkill = body["diagnostics"]
        .as_array()
        .is_some_and(|list| list.iter().any(|d| d["detail"]["signal"] == 9));
    assert!(
        killed_by_sigkill || body["exit_status"] == 137,
        "the OOM kill must be attributed (signal 9 / exit 137): {body}"
    );

    server.assert_no_workspace_leftovers("after an OOM kill");
}

#[test]
fn process_limit_is_enforced() {
    let server = TestServer::start("pids");

    let body = server.run_expecting(
        json!({
            "cmd": [{
                // 有限次数的 fork 风暴：撞到 pids.max 后继续把循环走完再**正常退出**。
                // 内核的判定顺序是"墙钟优先"，一个死循环只会被判成 TLE，
                // 只有正常退出时才会去看 pids.events 的证据。
                "args": ["/bin/sh", "-c", "i=0; while [ $i -lt 50 ]; do sleep 5 & i=$((i+1)); done; echo forked"],
                "process_limit": 8,
                "wall_time_ns": 10_000_000_000_u64
            }]
        }),
        "process_limit_exceeded",
    );
    assert_eq!(body["verdict"], "Process Limit Exceeded", "{body}");

    server.assert_no_workspace_leftovers("after a pids-limit kill");
}

#[test]
fn output_is_truncated_at_the_limit() {
    let server = TestServer::start("output");

    let body = server.run(json!({
        "cmd": [{
            "args": ["/bin/sh", "-c", "i=0; while [ $i -lt 400 ]; do echo 0123456789012345678901234567890123456789; i=$((i+1)); done"],
            "copy_out": ["stdout"],
            "output_limit_bytes": 4096_u64,
            "wall_time_ns": 10_000_000_000_u64
        }]
    }));

    assert_eq!(body["status"], "output_limit_exceeded", "{body}");
    let stdout = body["files"]["stdout"].as_str().unwrap_or_default();
    assert_eq!(
        stdout.len(),
        4096,
        "the retained prefix must be exactly the limit (16 KiB produced, 4 KiB kept): {body}"
    );
    assert!(
        stdout
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'\n'),
        "truncation must not corrupt the prefix"
    );

    server.assert_no_workspace_leftovers("after an output-limit kill");
}

#[test]
fn disk_limit_is_enforced_by_the_workspace_watchdog() {
    let server = TestServer::start("disk");

    // 8 × 4 MiB = 32 MiB，对 8 MiB 的限额是 4 倍超写；写完就 sleep，
    // 让看门狗**一定**还有下一次采样（它在 200ms~2s 之间自适应）。
    //
    // 内存给到 768 MiB 不是随口：写文件会占用 cgroup 的 page cache，
    // 默认 256 MiB 会被 dd 先撞成 OOM（`MemoryLimitExceeded`），
    // 那样测到的就不是磁盘看门狗了——这个用例要的是"只有磁盘超限"。
    let body = server.run_expecting(
        json!({
            "cmd": [{
                "args": ["/bin/sh", "-c", "i=0; while [ $i -lt 8 ]; do dd if=/dev/zero of=f$i.bin bs=1048576 count=4 2>/dev/null; i=$((i+1)); done; sleep 5"],
                "max_disk_bytes": 8_388_608_u64,
                "memory_limit_bytes": 805_306_368_u64,
                "wall_time_ns": 20_000_000_000_u64
            }]
        }),
        "disk_limit_exceeded",
    );
    assert_eq!(body["verdict"], "Disk Limit Exceeded", "{body}");
    assert!(
        body["wall_time_ns"].as_u64().unwrap_or(u64::MAX) < 20_000_000_000,
        "the watchdog should kill well before the wall-clock limit: {body}"
    );

    server.assert_no_workspace_leftovers("after a disk-limit kill");
}

/// 符号链接逃逸：沙箱里能建 `leak -> /etc/passwd`，但读回时必须被拒。
#[test]
fn copy_out_refuses_a_symlink_that_escapes_the_workspace() {
    let server = TestServer::start("symlink");

    let body = server.run(json!({
        "cmd": [{
            "args": ["/bin/sh", "-c", "ln -sf /etc/passwd leak && echo made-link > regular.txt"],
            "copy_out": ["stdout", "leak", "regular.txt"],
            "wall_time_ns": 5_000_000_000_u64
        }]
    }));

    // 声明了 leak 却读不到 → File Error，而不是伪造一份宿主 /etc/passwd。
    assert_eq!(body["verdict"], "File Error", "{body}");
    assert!(
        body["files"].get("leak").is_none(),
        "an escaping symlink must never be read back: {body}"
    );
    assert!(
        !body.to_string().contains("root:"),
        "host /etc/passwd content leaked into the response: {body}"
    );
    // 正常文件仍然读得回来（拒绝逃逸不等于拒绝所有文件）。
    assert_eq!(body["files"]["regular.txt"], "made-link\n", "{body}");
    assert!(
        body["diagnostics"]
            .as_array()
            .is_some_and(|list| list.iter().any(|d| d["code"] == "NSK1301")),
        "the refusal must be attributed (NSK1301): {body}"
    );

    server.assert_no_workspace_leftovers("after a copy-out refusal");
}

/// `kill -TERM` 服务：在途执行必须被取消，且进程树不能留下孤儿。
#[test]
fn sigterm_cancels_in_flight_execution_and_reaps_the_process_tree() {
    let mut server = TestServer::start("cancel");

    let marker = format!("nsk-it-cancel-{}", monotonic_nonce());
    let payload = json!({
        "request_id": "it-cancel",
        "cmd": [{
            // 睡 120s：既不会被 wall_time 结束，也不会被服务层 120s 超时结束，
            // 唯一能结束它的就是 SIGTERM 触发的取消链路。
            "args": ["/bin/sh", "-c", format!("sleep 120; : {marker}")],
            "wall_time_ns": 300_000_000_000_u64
        }]
    });

    let addr = server.addr;
    let body = payload.to_string();
    // 客户端在另一个线程里等响应：主线程要腾出来发信号。
    let client = thread::spawn(move || {
        try_http(
            addr,
            "POST",
            "/api/run",
            Some(&body),
            Duration::from_secs(120),
        )
    });

    // 等沙箱真的跑起来（否则"没有残留"是空断言）。
    let started = Instant::now();
    while pids_with_marker(&marker).is_empty() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "sandboxed process never appeared; cancellation would be untested\n{}",
            server.log_tail()
        );
        thread::sleep(Duration::from_millis(50));
    }

    server.signal("TERM");
    let status = server.wait_exit(Duration::from_secs(20));
    assert!(
        status.success(),
        "server must shut down cleanly after SIGTERM (got {status})\n{}",
        server.log_tail()
    );

    // 进程树回收：标记进程必须消失（bwrap 的 pid namespace / cgroup.kill 生效）。
    let deadline = Instant::now() + SETTLE_TIMEOUT;
    loop {
        let survivors = pids_with_marker(&marker);
        if survivors.is_empty() {
            break;
        }
        if Instant::now() > deadline {
            panic!(
                "sandboxed processes survived SIGTERM (pids {survivors:?})\n{}",
                server.log_tail()
            );
        }
        thread::sleep(Duration::from_millis(50));
    }

    // 关停路径也必须走 cleanup：工作区不能留在磁盘上。
    server.assert_no_workspace_leftovers("after SIGTERM cancellation");

    // 客户端要么收到取消结果，要么连接被关掉；绝不能是 Accepted。
    match client.join().expect("client thread") {
        Ok(response) => {
            let json = serde_json::from_str::<Value>(&response.body).unwrap_or(Value::Null);
            assert_ne!(
                json["verdict"], "Accepted",
                "a cancelled execution must not report Accepted: {}",
                response.body
            );
        }
        Err(_) => {
            // 服务在响应前退出：连接被重置，这是允许的收尾方式。
        }
    }
}

/// 能力不足：422 必须在**创建沙箱之前**发生。
///
/// 手法：把 provider 的 bwrap 指到一个不存在的路径——这是真实部署里
/// "容器缺 bubblewrap" 的样子。断言三件事，缺一不可：
///
/// 1. `422` + `NSK3000`（预检拒绝，不是运行期 `NSK5001`）；
/// 2. 工作区基准目录里没有新建任何沙箱目录；
/// 3. `bwrap` 进程数没有变化（没有启动任何进程）。
#[tokio::test]
async fn insufficient_capabilities_return_422_without_creating_a_sandbox() {
    use axum::body::Body;
    use axum::http::{header, Request, StatusCode};
    use http_body_util::BodyExt;
    use nsk_server::backend::{NskBackend, NskBackendConfig};
    use nsk_server::{router, AppState, ServerConfig};
    use tower::ServiceExt;

    require_linux_sandbox_host();

    let workspace_base = std::env::temp_dir().join(format!(
        "nsk-server-it-degraded-{}-{}",
        std::process::id(),
        monotonic_nonce()
    ));
    let _ = std::fs::remove_dir_all(&workspace_base);

    let provider = std::sync::Arc::new(nsk_provider_linux::LinuxProvider::new(
        nsk_provider_linux::LinuxProviderConfig {
            bwrap_path: Some(PathBuf::from("/nonexistent/nsk-it/bwrap")),
            ..Default::default()
        },
    ));
    let backend = NskBackend::with_provider(
        provider,
        NskBackendConfig {
            workspace_base: Some(workspace_base.clone()),
            ..NskBackendConfig::default()
        },
    )
    .await
    .expect("a broken launcher still assembles a backend (capabilities are reported honestly)");

    let capabilities = nsk_judge::backend::ExecutorBackend::capabilities(&backend);
    assert!(
        capabilities
            .capabilities
            .values()
            .any(|state| *state != nsk_judge::types::CapabilityState::Available),
        "the degraded provider must report at least one unavailable capability: {capabilities:?}"
    );

    let app = router(AppState::new(
        std::sync::Arc::new(backend),
        ServerConfig {
            workspace_base: Some(workspace_base.clone()),
            ..ServerConfig::default()
        },
    ));

    let bwrap_before = count_bwrap_processes();
    let payload = json!({
        "cmd": [{
            "args": ["/bin/sh", "-c", "echo should-never-run"],
            "memory_limit_bytes": 134_217_728_u64
        }]
    });
    let request = Request::builder()
        .method("POST")
        .uri("/api/run")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(payload.to_string()))
        .expect("build request");
    let response = app.oneshot(request).await.expect("router responds");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    let body: Value = serde_json::from_slice(&bytes).expect("error body is JSON");

    assert_eq!(
        status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a missing isolation mechanism must be a pre-flight 422: {body}"
    );
    assert_eq!(body["error"]["code"], "NSK3000", "{body}");
    let diagnostics = body["error"]["diagnostics"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        diagnostics.iter().any(|d| {
            let state = d["detail"]["state"].as_str().unwrap_or_default();
            // 缺 launcher 时内核报 Unsupported（平台没有可用机制），
            // 委托不全时报 Failed（有机制但用不上）——两者都是"不可用"。
            state == "failed" || state == "unsupported"
        }),
        "the rejection must name the probed capability state: {body}"
    );

    // 2 + 3：拒绝发生在创建之前——既没有沙箱目录，也没有新进程。
    // 注意内核的工作区在 `<base>/nsk-workspaces/<id>` 下，base 层恒有一个
    // `nsk-workspaces`（装配时就建好了），要观察的是它里面。
    let sandboxes = workspace_base.join("nsk-workspaces");
    let leftovers: Vec<_> = std::fs::read_dir(&sandboxes)
        .map(|entries| entries.filter_map(|e| e.ok()).map(|e| e.path()).collect())
        .unwrap_or_default();
    assert!(
        leftovers.is_empty(),
        "no workspace may be created for a rejected request: {leftovers:?}"
    );
    assert_eq!(
        count_bwrap_processes(),
        bwrap_before,
        "no sandbox process may be spawned for a rejected request"
    );

    let _ = std::fs::remove_dir_all(&workspace_base);
}
