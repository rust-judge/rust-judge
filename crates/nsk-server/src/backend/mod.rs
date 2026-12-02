//! 执行后端实现。
//!
//! 协议与编排层只认 `nsk_judge::backend::ExecutorBackend` 这一个 trait，
//! 具体实现在这里落地：
//!
//! | 实现 | 位置 | 说明 |
//! | --- | --- | --- |
//! | 桩后端 | `nsk_judge::mock::MockBackend` | 脚本化结果，不执行程序；服务层测试用 |
//! | 真实内核 | [`nsk::NskBackend`] | 包一层 `nsk-runtime`，真正执行受限程序 |
//!
//! 桩后端留在 `nsk-judge` 里是有意的：它不需要内核依赖，因此协议层与编排层
//! 在没有 NSK 的机器上依然可编译、可测试。

pub mod nsk;

pub use nsk::{NskBackend, NskBackendConfig};
