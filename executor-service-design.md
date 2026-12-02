# 基于 NSK 的类 go-judge 执行服务设计

> 状态：设计稿（2026-12-01）  
> 目标：在 NSK 内核之上，参考 go-judge 的服务分层与 API 契约，新建一个可独立部署的后端服务，为在线判题（OJ）、在线代码执行、受限任务运行等场景提供 REST / gRPC 执行能力。  
> 原则：**借鉴 go-judge 的“壳”，保留 NSK 的“核”**。服务层负责协议、文件、编排和鉴权；NSK 负责隔离、资源限制、进程监管与状态判定。不要为了模仿 go-judge 而修改 NSK 内核。

---

## 1. 背景与定位

### 1.1 NSK 是什么

NSK（Native Sandbox Kernel）是一个 Rust 编写的、跨平台、操作系统原生的程序隔离执行内核。它不面向任何业务系统，职责只有一件事：在宿主操作系统上为任意程序建立受策略约束的执行环境，管理其资源、进程、权限与生命周期，并在执行完成后可靠回收资源。

关键设计原则：

- **Fail-closed**：策略要求的隔离无法建立时拒绝执行，绝不静默降级为普通进程。
- **能力诚实上报**：Available / Unsupported / Failed 等，而不是布尔值。
- **状态确定性判定**：OOM / PID / 磁盘超限只认内核事件或证据，不用退出码臆断。

现有能力：

- `nsk-runtime`：`Runtime` / `SandboxManager`，提供 `create` / `start` / `wait` / `cancel` / `inspect` / `cleanup` / `execute` / `capabilities` / `subscribe` / `list`。
- `nsk-scheduler`：FIFO 队列 + 全局并发预算 + 取消。
- `nsk-provider`：Linux / macOS / Windows 三平台实现。
- `nsk-core`：`SandboxSpec` / `SandboxResult` / `SandboxStatus` / `ResourceLimits` / `OutputPolicy` / `Diagnostic` 等类型。
- `nsk-cli`：`doctor` / `capabilities` / `run` / `ps` / `cancel` / `inspect` / `cleanup`。

### 1.2 go-judge 是什么

go-judge 是一个把沙箱封装成 REST / gRPC 的执行服务，定位是“Fast, Simple, Secure”的沙箱服务。其官方架构图表达的核心分层是：

```
+----------------------------------------------------------+
| Transport Layer (HTTP / WebSocket / FFI / ...)           |
+----------------------------------------------------------+
| Sandbox Worker (Environment Pool w/ Environment Builder) |
+-----------------------------+----------------------------+
| EnvExec                     | File Store                 |
+--------------+--------------+---------------+------------+
| Linux        | Windows      | macOS         | Memory/Disk|
| go-sandbox   | winc         | app sandbox   | file cache |
+--------------+--------------+---------------+------------+
```

### 1.3 为什么要加服务层

NSK 是内核，不是服务。它缺少 OJ / 代码执行平台直接需要的能力：

- HTTP / gRPC / WebSocket 接口；
- 文件上传缓存与 `fileId` 生命周期管理；
- `copyIn` / `copyOut` 的协议层封装；
- 并发请求调度与 HTTP 层限流；
- 编译 → 运行的编排；
- 多命令 `pipeMapping` 与交互式运行；
- 鉴权、指标、配置下发。

这些都**不应该塞进 NSK 内核**，而应新建一个独立服务层。

---

## 2. go-judge 设计风格拆解

### 2.1 端点清单

| 端点 | 作用 |
| --- | --- |
| `POST /run` | 在受限环境执行一个或多个程序 |
| `GET /file` | 列出缓存文件 ID 到原始名称的映射 |
| `POST /file` | 上传文件到服务缓存，返回 `fileId` |
| `GET /file/:fileId` | 下载缓存文件 |
| `DELETE /file/:fileId` | 删除缓存文件 |
| `/ws` | `/run` 的 WebSocket 版本 |
| `/stream` | 支持流式输入输出的 WebSocket 运行接口 |
| `GET /version` | 构建版本与运行时信息 |
| `GET /config` | 服务配置与支持的能力 |
| gRPC `Executor` | `Exec` / `ExecStream` / `FileAdd` / `FileGet` 等 |
| `GET /metrics` | Prometheus 指标（独立 monitor 端口） |

### 2.2 `/run` 请求形状

```json
{
  "cmd": [{
    "args": ["/usr/bin/g++", "a.cc", "-o", "a"],
    "env": ["PATH=/usr/bin:/bin"],
    "files": [
      { "content": "" },
      { "name": "stdout", "max": 10240 },
      { "name": "stderr", "max": 10240 }
    ],
    "cpuLimit": 10000000000,
    "clockLimit": 5000000000,
    "memoryLimit": 268435456,
    "procLimit": 50,
    "copyIn": {
      "a.cc": { "content": "#include <iostream>\nint main(){std::cout<<1;}" }
    },
    "copyOut": ["stdout", "stderr"],
    "copyOutCached": ["a"]
  }],
  "pipeMapping": []
}
```

### 2.3 `/run` 响应形状

```json
[
  {
    "status": "Accepted",
    "exitStatus": 0,
    "time": 303225231,
    "memory": 32243712,
    "runTime": 524177700,
    "files": { "stdout": "", "stderr": "" },
    "fileIds": { "a": "5LWIZAA45JHX4Y4Z" }
  }
]
```

### 2.4 状态枚举

`Accepted`、`Memory Limit Exceeded`、`Time Limit Exceeded`、`Output Limit Exceeded`、`File Error`、`Nonzero Exit Status`、`Signalled`、`Dangerous Syscall`、`Internal Error`。

### 2.5 运维与安全前提

- 默认监听 `localhost:5050`，gRPC 默认 `localhost:5051`，monitor 默认 `localhost:5052`。
- `-auth-token` 做令牌鉴权；`-parallelism` 控制并发；`-output-limit`、`-copy-out-limit` 控制输出。
- 文件缓存默认在 `/dev/shm`，可用 `-dir` 落盘，需 `-file-timeout` 控制 TTL。
- Linux 生产依赖 cgroup；Docker 部署通常需要 `--privileged`，官方明确 Windows/macOS 为实验性。

### 2.6 借鉴与不借鉴

**借鉴：**

- 传输层 / Worker 层 / 能力层分离；
- 简洁的 `cmd[]` + limits + copyIn/copyOut 契约；
- `fileId` 缓存模型与显式清理；
- 能力通过 `/config` 暴露；
- 独立 metrics 端口。

**不借鉴：**

- 特权容器部署方式；
- 用退出码推断 TLE/OOM 的判定习惯；
- 把 Windows/macOS 当生产级隔离；
- 把文件缓存状态放进内核。

---

## 3. NSK 现状与缺口

### 3.1 可直接复用

| 能力 | NSK 现状 |
| --- | --- |
| 执行生命周期 | `SandboxManager::{create, start, wait, cancel, inspect, cleanup, execute}` |
| 资源限额 | `ResourceLimits`：wall_time / cpu_time / cpu_quota / memory_bytes / max_processes / max_open_files / max_file_size_bytes / max_disk_bytes / max_output_bytes |
| 输出限额 | `OutputPolicy`：max_stdout_bytes / max_stderr_bytes / combined_limit_bytes / terminate_on_limit |
| 工作区 | `WorkspaceSpec`：kernel-managed 临时目录、writable_paths、readonly_paths、cleanup_on_exit |
| 能力报告 | `PlatformCapabilities` + diagnostics |
| 结果证据 | `ResourceUsage::{oom_events, pids_limit_hits, disk_limit_hits, memory_peak_bytes, process_count}` |
| 并发 | `nsk-scheduler` FIFO + 并发预算 + 取消 |
| 跨进程控制 | 运行注册表 + 取消信箱 |

### 3.2 必须新建

| 能力 | 归属 | 说明 |
| --- | --- | --- |
| HTTP / gRPC / WS | 服务层 | 建议 `nsk-server`（axum + tonic） |
| File store | 服务层 | `fileId`、TTL、大小上限、内存/磁盘后端 |
| 请求校验与映射 | 服务层 | go-judge DTO → `SandboxSpec` |
| 状态映射 | 服务层 | `SandboxStatus` → OJ verdict |
| 编译/运行编排 | 服务层 | 多次 `/run` 调用串联 |
| 鉴权与限流 | 服务层 | token / JWT / 速率限制 |
| Metrics endpoint | 服务层 | Prometheus exposition |
| 多 cmd 管道编排 | 服务层或后续扩展 | NSK 单 spec 只支持一个 command |

---

## 4. 服务总体架构

```mermaid
flowchart TB
    Client["OJ / API client"] --> HTTP["REST · gRPC · WebSocket<br/>nsk-server"]
    HTTP --> FS["File store<br/>fileId · TTL · copyOut"]
    HTTP --> EX["Executor pool<br/>validate · permit · cancel"]
    EX --> MAP["Status mapping<br/>diagnostics · verdict"]
    EX --> SCHED["nsk-scheduler<br/>FIFO · concurrency budget"]
    SCHED --> RT["nsk-runtime<br/>SandboxManager"]
    RT --> PROV["Linux / macOS / Windows Provider"]
    MAP --> HTTP
    FS --> EX
```

### 4.1 建议的 crate 边界

在 workspace 中新增（作为普通成员，**不属于内核分层**）：

```
crates/
├── nsk-server/        # axum HTTP + tonic gRPC + 配置 + 启动
├── nsk-file-store/    # 文件缓存：fileId 生成、TTL、内存/磁盘后端
└── nsk-judge/         # 编排：DTO → SandboxSpec、状态映射、compile/run 流程
```

依赖方向：

```
nsk-server → nsk-judge → nsk-runtime → nsk-provider(*) → nsk-core
nsk-judge → nsk-file-store
```

必须遵守：

- 不修改 `nsk-core` / `nsk-policy` / `nsk-provider` 的接口来迁就服务层；
- 文件缓存状态留在服务层，不进入 workspace 或 kernel；
- 服务层只能调用 `nsk-runtime` 公共 API；
- 服务层不得绕过 `nsk-policy` 的能力匹配与 fail-closed。

---

## 5. API 契约（Phase 1）

### 5.1 端点

| 方法 | 路径 | 说明 | Phase |
| --- | --- | --- | --- |
| POST | `/run` | 执行一次受限程序 | 1 |
| GET | `/file` | 列出缓存文件 | 1 |
| POST | `/file` | 上传文件，返回 `fileId` | 1 |
| GET | `/file/:fileId` | 下载缓存文件 | 1 |
| DELETE | `/file/:fileId` | 删除缓存文件 | 1 |
| GET | `/version` | 构建版本与运行时信息 | 1 |
| GET | `/config` | 服务配置与平台能力 | 1 |
| GET | `/healthz` | 存活探针 | 1 |
| GET | `/metrics` | Prometheus 指标 | 2 |
| gRPC | `Executor/{Exec,File*}` | 与 REST 等价 | 2 |
| WS | `/ws`, `/stream` | 交互与流式运行 | 3 |

> Phase 1 的 `/run` 接受 `cmd` 数组，但**只接受长度为 1**；长度不为 1 返回 `400`。这是为未来多命令保留兼容的字段形状。

### 5.2 `/run` 请求

```json
{
  "request_id": "req-001",
  "cmd": [{
    "args": ["/usr/bin/g++", "a.cc", "-o", "a"],
    "env": ["PATH=/usr/bin:/bin"],
    "stdin": { "content": "1 2" },
    "cpu_limit_ns": 10000000000,
    "wall_time_ns": 5000000000,
    "memory_limit_bytes": 268435456,
    "process_limit": 16,
    "cpu_rate_limit_milli": 1000,
    "output_limit_bytes": 8388608,
    "copy_in": {
      "a.cc": { "content": "#include <iostream>\nint main(){int a,b;std::cin>>a>>b;std::cout<<a+b;}" }
    },
    "copy_out": ["stdout", "stderr"],
    "copy_out_cached": ["a"]
  }]
}
```

字段说明：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `request_id` | string? | WebSocket / 日志关联用 |
| `cmd[].args` | string[] | `args[0]` 为可执行文件路径，其余为参数；不解释 shell |
| `cmd[].env` | string[] | 环境变量白名单，格式 `KEY=VALUE` |
| `cmd[].stdin.content` | string | 固定 stdin 字节；Phase 1 不支持 PTY |
| `cpu_limit_ns` | u64 | CPU 时间预算，纳秒 |
| `wall_time_ns` | u64 | 墙钟超时，纳秒 |
| `memory_limit_bytes` | u64 | 内存上限，字节 |
| `process_limit` | u32 | 最大进程数 |
| `cpu_rate_limit_milli` | u32? | CPU 速率，1000 = 1 核 |
| `output_limit_bytes` | u64 | 输出上限 |
| `copy_in` | map | 目标路径 → 内容或 `fileId` |
| `copy_out` | string[] | 执行后从工作区读回的文件 |
| `copy_out_cached` | string[] | 读回并存入 file store，返回 `fileId`（内容不回传 `files`） |

### 5.3 `/run` 响应

```json
{
  "request_id": "req-001",
  "status": "Accepted",
  "verdict": "Accepted",
  "exit_status": 0,
  "time_ns": 1173000,
  "memory_bytes": 10637312,
  "wall_time_ns": 1100200,
  "files": { "stdout": "3\n", "stderr": "" },
  "file_ids": { "a": "5LWIZAA45JHX4Y4Z" },
  "diagnostics": []
}
```

`status` 是 NSK 原始状态名（snake_case），`verdict` 是 go-judge 兼容判定。两者都保留，方便调试与客户端兼容。

### 5.4 错误响应

```json
{
  "error": {
    "code": "NSK3000",
    "message": "required capability 'isolation.filesystem' is Failed on this platform",
    "diagnostics": [ ... ]
  }
}
```

HTTP 语义：

- `400`：请求结构非法、字段缺失、`cmd` 长度不为 1、路径不安全；
- `422`：平台能力不足、策略 fail-closed；
- `429`：并发预算耗尽；
- `500`：内部错误；
- `504`：等待执行结果超时（服务层保护性超时，区别于沙盒 `TimeLimitExceeded`）。

---

## 6. 字段映射表

### 6.1 请求映射

| go-judge 字段 | NSK 字段 | 转换说明 |
| --- | --- | --- |
| `cmd[].args[0]` | `CommandSpec.executable` | 必须是绝对路径或裸文件名；不做 shell 解析 |
| `cmd[].args[1..]` | `CommandSpec.args` | 直接映射 |
| `cmd[].env` | `EnvironmentSpec.variables` | 按 `KEY=VALUE` 拆分；宿主环境不继承 |
| `files[0].content` | `StdinSpec::Bytes` | Phase 1 只支持固定 stdin |
| `files[1].max` / `files[2].max` | `OutputPolicy.max_stdout_bytes` / `max_stderr_bytes` | 有界保留前缀 |
| `cpuLimit` | `ResourceLimits.cpu_time` | 纳秒 → `Duration` |
| `clockLimit` | `ResourceLimits.wall_time` | 纳秒 → `Duration` |
| `memoryLimit` | `ResourceLimits.memory_bytes` | 字节 |
| `procLimit` | `ResourceLimits.max_processes` | 数量 |
| `cpuRateLimit` | `ResourceLimits.cpu_quota.cores` | `cores = value / 1000` |
| `copyIn` | `WorkspaceSpec.writable_paths` + 写文件 | 服务层在 `create` 前写入工作区 |
| `copyOut` | 服务层读工作区文件 | 在 `wait` 完成后读取 |
| `copyOutCached` | `nsk-file-store` | 读回后生成 `fileId` |
| `copyOutMax` | `max_file_size_bytes` / 服务层上限 | 双重限制 |
| `pipeMapping` | 暂不支持 | Phase 3 设计 |

### 6.2 状态映射

| NSK `SandboxStatus` | `verdict` | 备注 |
| --- | --- | --- |
| `Success` | `Accepted` | |
| `NonZeroExit` | `Nonzero Exit Status` | 保留 `exit_status` |
| `TimeLimitExceeded` | `Time Limit Exceeded` | |
| `CpuLimitExceeded` | `Time Limit Exceeded` | 可另给 `Cpu Limit Exceeded` 扩展码 |
| `MemoryLimitExceeded` | `Memory Limit Exceeded` | 只由 `oom_events` 等证据判定 |
| `ProcessLimitExceeded` | `Process Limit Exceeded` | 扩展 verdict；兼容模式映射为 `Internal Error` + diagnostic |
| `OutputLimitExceeded` | `Output Limit Exceeded` | |
| `DiskLimitExceeded` | `Disk Limit Exceeded` | 扩展 verdict；兼容模式映射为 `Output Limit Exceeded` + diagnostic |
| `Cancelled` | `Cancelled` | 扩展 verdict |
| `SpawnFailed` | `Internal Error` | **绝不映射为 Accepted** |
| `IsolationFailed` | `Internal Error` | fail-closed，必须带 diagnostic |
| `ResourceLimitUnavailable` | `Internal Error` | fail-closed |
| `InternalError` | `Internal Error` | |

强制规则：所有 `is_kernel_failure()` 为真的状态必须映射为错误类 verdict，并保留完整 `diagnostics`。

---

## 7. 文件存储设计

### 7.1 职责

- `POST /api/file`：接收内容，生成随机 `fileId`，返回给客户端；
- `GET /api/file/:fileId`：读取内容；
- `DELETE /api/file/:fileId`：删除；
- 后台定期清理超过 TTL 的条目；
- 启动时可指定内存后端（Phase 1）或磁盘目录（Phase 2）。

### 7.2 约束

- `fileId` 使用密码学随机数，不可预测；
- 单文件大小上限可配置，默认 64 MiB；
- 缓存总大小上限可配置，超限拒绝新上传；
- TTL 默认 30 分钟；
- 客户端库应提供“上下文/作用域”概念，统一清理本任务产生的 `fileId`，避免缓存泄漏；
- **不得**把文件缓存目录直接挂在 NSK workspace 内；workspace 是每次执行的临时目录，生命周期由内核管理。

### 7.3 copyIn / copyOut 流程

```
copyIn 请求项
  ├─ content → 服务层写入 workspace/writable_paths 下的安全相对路径
  └─ fileId  → 从 file store 读取后写入 workspace

执行
  └─ nsk-runtime create → start → wait

copyOut 请求项
  ├─ 从 workspace 读取 → 放入响应 files
  └─ copy_out_cached → 写入 file store → 放入响应 file_ids（内容不再回传 files；
     同路径同时出现在 copy_out 时，按 copy_out 回内容）
```

路径安全：拒绝绝对路径、`..`、符号链接逃逸；`workspace_root.join(rel)` 后必须 `canonicalize()` 且仍在 root 内。

---

## 8. 执行编排

### 8.1 单次请求流程

1. 解析并校验 JSON；拒绝未知字段过多或超限请求。
2. 路径安全检查（所有 `copy_in` / `copy_out` 目标）。
3. 能力预检：读取 `/config` 等价的 `PlatformCapabilities`，请求的能力不支持则返回 `422`。
4. 从并发预算获取 permit（复用 `nsk-scheduler` 或 Phase 1 服务层 semaphore）。
5. 构造 `SandboxSpec`：
   - `CommandSpec`：executable / args / working_directory / stdin；
   - `EnvironmentSpec`：显式白名单；
   - `WorkspaceSpec::ephemeral()` + 写入 copyIn 文件；
   - `SandboxPolicy`：按请求设置资源、输出、隔离、网络策略。
6. `manager.create(spec)` → `start(id)` → `wait(id)`，同时监听取消 token。
7. 读取 copyOut 文件，写入 file store（若需要）。
8. 映射 `SandboxResult` 为响应，保留 `diagnostics`。
9. 释放 permit；调用 `cleanup(id)`。

### 8.2 失败路径

任何阶段失败都必须走 `cleanup`：

- 能力不足：不创建 sandbox，直接返回 `422`。
- 创建失败：返回 `500` + diagnostic。
- 超时 / 取消：调用 `cancel(id)`，等待终态，返回 `Cancelled` 或 `Time Limit Exceeded`。
- 内核 fail-closed：返回 `Internal Error`，附上完整 diagnostic。
- copyOut 失败：返回 `File Error` 等价错误，但仍需 cleanup。

### 8.3 编译与运行编排

go-judge 的 compile/run 是两个独立 `/run` 请求，由客户端串联。服务层可以提供一个便利端点 `POST /api/judge`（Phase 2+）：

```
POST /api/judge
  → /api/run{compile}  → fileIds["binary"]
  → /api/run{execute}  → verdict
  → 清理临时 fileIds
```

该编排属于 `nsk-judge`，不属于 NSK 内核。

---

## 9. 能力探测与 fail-closed

- 服务启动时调用 `nsk_runtime::create_default_provider()` 并缓存 `PlatformCapabilities`。
- `/config` 返回：
  - provider 名称与平台；
  - 各能力 Available / Unsupported / Failed；
  - 关键配置：并发上限、文件存储上限、输出上限、TTL。
- 请求中的隔离/资源要求若不被支持：
  - 默认**拒绝**，返回 `422` + diagnostic；
  - 显式 `relax_unsupported=true`（对应 go-judge 的 `--relax-unsupported`）才摘除，且**必须**在响应 diagnostics 中记录每一项降级。
- 严禁为了“跑通”而静默降级到无隔离执行。

---

## 10. 部署与安全前提

### 10.1 Linux（生产推荐）

- 内核 ≥ 5.x，cgroup v2 已挂载且 delegated；
- 安装 `bubblewrap`；
- 服务以专用非 root 用户运行，该用户拥有 cgroup 子树写权限；
- 不使用 `--privileged` Docker；如需容器部署，应精确授予 cgroup / namespace 能力；
- seccomp allowlist 默认关闭，启用前按 NSK `§10.8` 验证；
- 监听 `127.0.0.1`，通过反向代理暴露，并启用 token 鉴权。

### 10.2 macOS / Windows

仅用于开发和能力验证，不建议作为判题生产环境：

- macOS：Seatbelt 已弃用，内存/进程数为反应式看门狗，CPU 配额降级为告警；
- Windows：无 `isolate_root`，网络策略只支持 `Disabled`，授权 ACE 不回滚。

### 10.3 资源上限

服务层必须配置并强制：

- `max_parallelism`；
- `max_request_body_bytes`；
- `max_output_bytes`；
- `max_file_store_bytes`；
- `max_file_size_bytes`；
- `request_timeout`；
- `file_ttl`。

---

## 11. 开发阶段与验收标准

### Phase 1 · 执行服务 MVP

交付物：

- `nsk-server` crate，axum HTTP server；
- `POST /api/run`（单命令）、`/api/file` 四个端点、`/api/version`、`/api/config`、`/api/healthz`；
- `nsk-judge` 中的 DTO → `SandboxSpec` 映射与状态映射；
- `nsk-file-store` 内存后端 + TTL；
- 与 mock provider 的集成测试；
- README 与 OpenAPI 描述。

验收标准：

- 用 `cargo test -p nsk-server` 全绿；
- go-judge 官方“单执行”示例请求可得到等价响应结构；
- 能力不足时返回 `422` 且不启动任何子进程；
- 所有 fail-closed 状态映射为错误 verdict；
- `/file` 上传→引用→下载→删除闭环可用。

### Phase 2 · 生产守门

交付物：

- 能力预检与 diagnostics 透传；
- Prometheus `/metrics`；
- token 鉴权与基础限流；
- gRPC `Executor` 服务；
- `POST /judge` 编译→运行编排；
- Linux provider 真实集成测试。

验收标准：

- 在 delegated cgroup v2 主机上通过 Linux 隔离验收；
- 并发预算耗尽返回 `429`；
- 取消请求能终止进程树并写终态诊断；
- file store TTL 与容量上限生效，无泄漏。

### Phase 3 · 交互与流式

交付物：

- WebSocket `/ws` 与 `/stream`；
- 多命令 `cmd[]` + `pipeMapping` 的服务层编排；
- PTY 支持评估（若需要）。

验收标准：

- go-judge 官方“交互题”示例可等价运行；
- 流式输入/输出不突破输出上限；
- 任一端退出时另一端被终止。

### Phase 4 · 完整 OJ 集成

交付物：

- 题目 / 提交 / 测试用例管理；
- Redis 队列 + PostgreSQL；
- 语言配置化（类似 `languages.yaml`）；
- 判题结果持久化与 WebSocket 推送。

> Phase 4 已超出“执行服务”范围，应按独立项目规划。

---

## 12. 测试策略

| 层 | 内容 |
| --- | --- |
| 单元测试 | DTO → `SandboxSpec` 映射；状态映射表；路径安全检查；file store TTL；配置解析 |
| 集成测试（mock provider） | `/run` 全链路；能力不足拒绝；取消；copyIn/copyOut；错误响应 |
| 契约测试 | 用 go-judge 官方示例 JSON 作为 fixtures，断言响应结构兼容 |
| Linux 验收 | 真实 bubblewrap + cgroup v2 下执行、限额、终止、诊断 |
| 故障注入 | 能力不支持、OOM 证据、PID 超限、输出截断、file store 满、超时 |
| 安全测试 | 路径穿越、符号链接逃逸、`fileId` 猜测、超大请求、未鉴权访问 |

---

## 13. 风险与未决问题

1. **多命令与管道**：NSK 单 `SandboxSpec` 只支持一个 command；`pipeMapping` 需服务层拆成多个 sandbox 并自行连接管道，或未来扩展 NSK spec。
2. **流式 IO**：NSK `StdinSpec` 只有 `Closed` / `Bytes`，输出是有界 retained 前缀，不是流；`/stream` 需额外设计。
3. **状态语义差异**：NSK 的 `ProcessLimitExceeded` / `DiskLimitExceeded` / `Cancelled` 不在 go-judge 原始状态枚举中；需决定扩展 verdict 还是兼容映射。
4. **文件缓存泄漏**：客户端必须显式清理 `fileId`；服务端必须有 TTL 与容量上限兜底。
5. **证据保留**：不要把 NSK 的 diagnostics / limit evidence 在映射时丢掉；它们是 fail-closed 与状态判定的依据。
6. **平台边界**：macOS / Windows 的限制是机制性的，不是 bug；不要承诺 OJ 级生产隔离。
7. **版本口径**：README 写 V0.2，但 crate 版本仍是 `0.1.0`，仓库只有 `v0.1` 标签；新服务应明确自己的版本号与兼容矩阵。

---

## 14. 参考资料

- go-judge 仓库：<https://github.com/criyle/go-judge>
- go-judge API 文档：<https://docs.goj.ac/api>
- go-judge 示例：<https://docs.goj.ac/example>
- NSK 架构：`docs/architecture.md`
- NSK 开发计划与进度：`docs/development-plan.md`
- NSK 安全模型：`docs/security-model.md`
- NSK Linux Provider：`docs/linux-provider.md`
- NSK 测试体系：`docs/testing.md`
