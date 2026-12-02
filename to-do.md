# to-do

任务清单。按优先级组织，每项都带**可验收的完成定义**，避免「看起来做完了」。

- 状态：`[ ]` 待办 ｜ `[~]` 进行中 ｜ `[x]` 已完成
- 优先级：**P0** 不做就无法交付 ｜ **P1** 生产可用前必须完成 ｜ **P2** 体验与扩展 ｜ **P3** 超出本项目范围
- 需求来源统一指向 [`executor-service-design.md`](./executor-service-design.md) 的章节号

---

## 里程碑

| 阶段 | 目标 | 状态 |
| --- | --- | --- |
| M0 · 骨架 | 可编译、可测试的服务层骨架 + 文档 | `[x]` 已完成（2026-12-01） |
| M1 · Phase 1 MVP | 接入真实内核，`/run` 能实际执行受限程序 | `[~]` P0-1 已完成，P0-2/3/4 待做 |
| M2 · Phase 2 守门 | 指标、鉴权、限流、gRPC、编译运行编排 | `[ ]` |
| M3 · Phase 3 交互 | WebSocket / 流式 / 多命令管道 | `[ ]` |

> M0 用的是桩后端：协议、映射、文件缓存、并发、鉴权、错误码都已跑通，但**不执行真实程序**。
> M1 的 `NskBackend` 已落地并跑通完整编排链路（成功 / 失败 / 取消，且都断言不残留工作区），
> 但真实隔离执行仍待 Linux 主机上的 P0-3 验收。默认后端仍是 `mock`（见 P0-4）。

---

## M0 · 已完成（骨架）

- [x] Cargo workspace（`resolver = 2`）、共享依赖版本、release profile
- [x] `nsk-file-store`：`fileId`（Crockford Base32，80 bit）、单文件/总量/条目上限、TTL 清扫、
      作用域批量清理、`entropy` 错误处理
- [x] `nsk-judge::dto`：请求/响应结构，兼容 snake_case 与 go-judge camelCase 别名，
      `deny_unknown_fields`
- [x] `nsk-judge::types`：`SandboxStatus`（13 状态）/ `ResourceLimits` / `OutputPolicy` /
      `SandboxSpec` / `SandboxOutcome` / `Diagnostic` / `PlatformCapabilities` 镜像类型
- [x] `nsk-judge::validate`：路径字符串层校验 + `canonicalize` 逃逸复核（含符号链接测试）
- [x] `nsk-judge::mapping`：DTO → `SandboxSpec`、能力需求推导、输出上限钳制、`File Error` 判定、
      非 UTF-8 文件 base64 回传
- [x] `nsk-judge::verdict`：完整状态映射表 + `extended` / `go-judge` 两种口径，
      内核失败状态强制错误化的单测守门
- [x] `nsk-judge::executor`：能力预检 → 并发预算 → `copyIn` 物化 → 执行（带服务层超时）→
      `copyOutCached` 入缓存 → 响应
- [x] `nsk-judge::mock`：可编程桩后端（能力可覆盖、脚本化状态、记录最近 spec）
- [x] `nsk-server`：8 个 Phase 1 端点、Bearer 鉴权中间件（常数时间比较）、
      请求体限额、结构化错误、配置（env + CLI）、后台 TTL 清扫、优雅停机
- [x] HTTP 集成测试 13 项（含 401/413/422/404/400 路径）
- [x] `README.md`、`to-do.md`、`.gitignore`、`rust-toolchain.toml`
- [x] `cargo fmt` / `cargo clippy -- -D warnings` / `cargo test --workspace` 全绿（60 个测试）

---

## P0 · 接入真实 NSK（M1 的唯一阻塞项）

### P0-1 `NskBackend` 实现 — `[x]` 开发完成（2026-12-02；Linux 实机验收随 P0-3）

- [x] 新建 `crates/nsk-server/src/backend/nsk.rs`，按 `ExecutorBackend` 实现
- [x] `provider_info()` 从 `nsk_runtime` 读取 provider 名与平台，`real_kernel = true`
      （内核自带 mock provider 除外：名字是 `mock` 时仍为 `false`，不谎报）
- [x] `capabilities()` 把 `PlatformCapabilities` 逐键映射为 `Available` / `Unsupported` / `Failed`，
      **不得压成布尔值**（`PermissionDenied` / `NotConfigured` / `Unknown` → `Failed`；
      多机制按 `available > failed > unsupported` 择优）
- [x] `execute()`：`create` → `start` → `wait`，把 `SandboxSpec` 映射到 `nsk_core` 的真实 spec
- [x] **cleanup 保证**：成功、失败、超时、取消、`copyOut` 出错五条路径都回收；
      `SandboxCleanup` 守卫在 `create` 前 arm，每路径显式 `release(CleanupPath::*)`，
      `Drop` 兜住"服务层超时把 future 丢掉"
- [x] `CancelToken` → `SandboxManager::cancel(id)` 的映射（`wait` 期间轮询转发，且等到终态）
- [x] `copy_in` 写入工作区（`WorkspaceSpec::ephemeral()` + `writable_paths`，
      路径由服务层按同一份 `WorkspaceManagerConfig` 派生，有单测对齐内核 `prepare`）
- [x] `copy_out` 读回工作区文件；读不到时**不伪造空内容**（记 `NSK1301` → 服务层判 `File Error`）
- [x] 内核 `diagnostics` / `ResourceUsage` 证据全量透传到 `SandboxOutcome`（含信号终止 `NSK1212`）

**落地时的取舍**（细节见 README「真实内核后端」）：

- `cleanup_on_exit` 置 `false`：`copyOut` 要在 `wait` 之后读，内核删了就读不到；
  代价是工作区由服务层自己删（同一个守卫里做）。
- 未要求的限额沿用 `SandboxPolicy::minimal()` 参考值；越界值钳制到内核边界并记 `NSK1211`。
- 新增 `NSK_BACKEND`/`--backend` 开关（默认仍是 `mock`，默认值决策属于 P0-4），
  启动日志逐键打印能力摘要。
- 开发机上（无可用隔离机制）已验证：`/version` 报 `real_kernel: true`、能力逐键上报、
  `/run` 在能力不足时 `422` 且不创建沙箱；编排全链路用内核 mock provider + 测试专用
  的 relax 档跑通（成功 / 失败 / 取消）。**真实隔离执行仍需 Linux 主机验收。**

### P0-2 字段映射对齐

- [ ] 关掉镜像类型与 `nsk-core` 的语义漂移：加一个编译期映射函数 + 单测，
      断言 `SandboxStatus` 13 个变体逐个对应
      （`backend/nsk.rs::map_status` 已按要求做到「13 变体逐个列出、无 `_ =>`」，
      单测 `maps_every_kernel_status` 守着；正式收口时确认是否放到 `nsk-judge`）
- [ ] `ResourceLimits` 的 `Option` 语义与内核核对（`None` = 未要求，不是无限）
- [ ] `OutputPolicy` 的 `combined_limit_bytes` 在内核侧是否原生支持；不支持则服务层自行裁剪
- [ ] ecosystem 版本口径：确认 NSK crate 版本与本项目声明的兼容矩阵（设计稿 §13-7）
- [ ] **新发现**：`relax_unsupported` 没有传导到内核策略。服务层允许降级时仍按"全隔离"
      构 spec，内核会以 `CapabilityInsufficient` 拒绝（500 而不是降级执行），
      需要在 `SandboxSpec` 镜像里加 relax 信息并在 `build_policy` 里摘除对应域

**完成定义**：映射单测覆盖 13 个状态 × 2 种 verdict 口径，无 `_ =>` 兜底分支。

### P0-3 Linux 真实集成测试

- [ ] 在 delegated cgroup v2 + bubblewrap 主机上跑通：正常执行、TLE、OOM、PID 超限、
      输出截断、磁盘超限
- [ ] 验证「能力不足时返回 422 且不创建任何 sandbox」（用进程数/审计日志断言）
- [ ] 验证取消：`kill -TERM` 服务后进程树被回收，无残留
- [ ] 验证符号链接逃逸在真实文件系统上被拒绝

**完成定义**：`cargo test -p nsk-server --features linux-integration` 在目标主机全绿，
且失败用例能给出可读诊断而不是超时。

### P0-4 后端选择机制

> 切换开关已随 P0-1 落地（`NSK_BACKEND`/`--backend`，默认 `mock`，取值非法或内核不可用
> 时启动失败）。剩下的是**默认值决策**与摘要日志的形态。

- [ ] `NSK_BACKEND=mock|nsk` 显式切换，默认值待定（建议默认 `nsk`，缺失内核时**启动失败**，
      而不是悄悄降级成 mock）
- [x] 启动时打印 provider、平台、能力摘要；`real_kernel: false` 继续保持 WARN 日志

---

## P1 · 生产守门（Phase 2）

### P1-1 可观测性

- [ ] `GET /metrics`（独立 monitor 端口，Prometheus 文本格式）：请求数/延迟直方图、
      verdict 分布、并发占用、缓存字节数与条目数、能力拒斥计数
- [ ] 结构化日志字段统一：`request_id` / `file_id` / `sandbox_id` / `verdict` / `duration_ms`
- [ ] 慢请求与 fail-closed 事件单独 WARN
- [ ] `/config` 增加 `sandbox_kernel_version` 与 `uptime`

### P1-2 鉴权与限流

- [ ] 令牌从静态字符串升级为可配置多令牌（含 scope：只读 / 可执行）
- [ ] 按令牌维度的速率限制（令牌桶），超限返回 `429` + `Retry-After`
- [ ] 请求体/输出/并发三层的限额与 `/config` 上报值严格一致（加一致性测试）
- [ ] 未鉴权访问的审计日志（来源 IP、路径、结果）

### P1-3 gRPC `Executor`

- [ ] proto 定义（`Exec` / `ExecStream` / `FileAdd` / `FileGet`），与 REST 共用 DTO 映射层
- [ ] `Exec` 与 `POST /run` 行为一致性测试（同一 fixture 双通道断言）
- [ ] 默认 `127.0.0.1:5051`，鉴权与 REST 共用令牌

### P1-4 `POST /judge` 编译→运行编排

- [ ] 两段 `/run` 串联：编译产出 `fileIds["binary"]` → 执行段 `copy_in` 引用
- [ ] 编译失败语义：编译段非 `Accepted` 时直接返回编译期 verdict，不进入执行段
- [ ] 临时 `fileId` 用 scope 统一清理，并在 `finally` 路径保证清理
- [ ] 语言配置化（`languages.yaml` 等价物：源文件名、编译命令、运行命令、限额模板）

### P1-5 文件缓存加固

- [ ] 磁盘后端（`-dir` 等价物），与内存后端共用 trait
- [ ] 容量耗尽的降级策略：LRU 淘汰 vs 直接拒绝，需明确选择并写进 `/config`
- [ ] 泄漏兜底：TTL + 条目上限 + 客户端 scope 清理三条防线各自的测试
- [ ] 大文件 streaming 上传（当前是全量读进内存）

### P1-6 契约与安全测试

- [ ] 把 go-judge 官方示例 JSON 固化为 fixtures，断言响应结构兼容（字段集、类型、枚举值）
- [ ] 安全用例：`fileId` 枚举、超大请求、畸形 UTF-8、路径穿越、符号链接、
      请求头注入（`Content-Disposition`）
- [ ] 故障注入：能力不支持、OOM 证据、PID 超限、输出截断、缓存满、后端超时

---

## P2 · 交互与流式（Phase 3）

- [ ] `/ws`：`/run` 的 WebSocket 版本，支持客户端断开时取消执行
- [ ] `/stream`：流式 stdin/stdout，需先解决「输出是有界 retained 前缀」这一内核语义差异
- [ ] 多命令 `cmd[]` + `pipeMapping`：服务层拆成多个 sandbox 并自行连接管道
      （或推动 NSK 扩展 spec，需评估）
- [ ] PTY 支持评估（交互题是否真的需要，还是用管道 + 轮询足够）
- [ ] 取消语义补齐：任一端退出时另一端必须被终止

---

## 工程债与杂项

- [ ] **内核注册表只增不减**：`SandboxManager` 没有公开的"移除条目"接口，
      `create/start/wait` 直连的用法会在长跑服务里累积终态记录（`execute()` 内部会
      `registry.remove`，但我们需要在 `start` 之前写 `copyIn`，用不了它）。
      单条约几 KB，短期可接受；生产前要么推动 NSK 提供 `release(id)`，
      要么把 `copyIn` 改到 `create` 之前（自建工作区根）
- [ ] 补 `LICENSE` 文件（`Cargo.toml` 已声明 `MIT OR Apache-2.0`，但仓库里没有文本）
- [ ] CI：`fmt --check` + `clippy -D warnings` + `test --workspace`（三平台 matrix）
- [ ] `Dockerfile`：**不用** `--privileged`，按设计稿 §10.1 精确授予 cgroup / namespace 能力
- [ ] OpenAPI 描述（Phase 1 验收项，目前 README 的手写表格只是临时替代）
- [ ] `benches/`：`/run` 空载吞吐、缓存 `put/get` 吞吐
- [ ] 首次提交与版本标签（当前仓库尚无 commit，`0.1.0` 是占位版本）
- [ ] 决定 `request_id` 是否强制、长度上限、是否参与日志采样

---

## 未决问题（设计稿 §13 的落地决策）

| # | 问题 | 需要谁决定 | 备注 |
| --- | --- | --- | --- |
| 1 | 多命令与管道由服务层拆 sandbox 还是扩展 NSK spec | 架构 | 影响 Phase 3 工作量，倾向服务层拆 |
| 2 | `/stream` 与「有界 retained 前缀」的输出语义如何共存 | 架构 | 可能需要内核提供流式输出通道 |
| 3 | `ProcessLimitExceeded` / `DiskLimitExceeded` / `Cancelled` 用扩展 verdict 还是折叠 | 产品 | 已实现两种口径（`--verdict-mode`），需定默认值 |
| 4 | 缓存满时 LRU 淘汰还是拒绝新上传 | 运维 | 当前是拒绝（`507`） |
| 5 | 服务层超时（`504`）后，内核侧是否保证进程树已死 | 内核 | 需要 NSK 给出终止保证，否则 `504` 不可信 |
| 6 | 默认后端是 `nsk` 还是 `mock` | 交付 | 建议 `nsk`，缺失即启动失败 |
| 7 | macOS / Windows 是否对外宣称「支持」 | 产品 | 机制性限制，建议明确标注「仅开发验证」 |

---

## 完成一项任务时的检查清单

1. 新逻辑有单测，错误路径有集成测试；
2. `cargo clippy --workspace --all-targets -- -D warnings` 干净；
3. 新增错误码写进 `README.md` 的错误码表；
4. 新增配置项写进 `README.md` 的配置表，并在 `/config` 上报；
5. 涉及 fail-closed 的改动，必须有「拒绝时未启动任何进程」的断言。
