//! `nsk-judge`：执行服务的编排层。
//!
//! 负责“协议 ↔ 内核”之间的全部翻译工作，不负责隔离与资源限制：
//!
//! | 模块 | 职责 |
//! | --- | --- |
//! | [`dto`] | HTTP / gRPC 请求与响应结构 |
//! | [`types`] | 与 NSK 内核对齐的执行语义镜像类型 |
//! | [`mapping`] | DTO → `SandboxSpec`，`SandboxOutcome` → 响应 |
//! | [`verdict`] | 内核状态 → OJ verdict |
//! | [`validate`] | 路径安全检查 |
//! | [`backend`] | 执行后端抽象（真实内核 / 桩） |
//! | [`executor`] | 编排：校验 → 能力预检 → 预算 → 执行 → 读回 |
//!
//! 依赖方向：`nsk-server → nsk-judge → nsk-file-store`。
//! 本 crate **不得**反向依赖 `nsk-server`，也不得为了迁就服务层去改内核接口。

pub mod backend;
pub mod config;
pub mod dto;
pub mod error;
pub mod executor;
pub mod mapping;
pub mod mock;
pub mod types;
pub mod util;
pub mod validate;
pub mod verdict;

pub use config::JudgeConfig;
pub use error::JudgeError;
pub use executor::Executor;
pub use mapping::{build_response, prepare, CopyInSource, PreparedRun};
pub use verdict::{Verdict, VerdictMode};
