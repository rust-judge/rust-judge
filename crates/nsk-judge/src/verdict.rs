//! `SandboxStatus` → OJ verdict 映射。
//!
//! 强制规则（设计文档 §6.2）：所有 `is_kernel_failure()` 为真的状态
//! 必须映射为错误类 verdict，并保留完整 diagnostics。**绝不映射为 `Accepted`**。

use crate::types::{Diagnostic, SandboxStatus};

/// 判题判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Verdict {
    /// 通过。
    Accepted,
    /// 非零退出。
    NonzeroExitStatus,
    /// 墙钟超时。
    TimeLimitExceeded,
    /// CPU 时间耗尽（扩展 verdict）。
    CpuLimitExceeded,
    /// 内存超限。
    MemoryLimitExceeded,
    /// 进程数超限（扩展 verdict）。
    ProcessLimitExceeded,
    /// 输出超限。
    OutputLimitExceeded,
    /// 磁盘超限（扩展 verdict）。
    DiskLimitExceeded,
    /// 文件读写错误。
    FileError,
    /// 被信号终止。
    Signalled,
    /// 触发危险系统调用。
    DangerousSyscall,
    /// 被取消（扩展 verdict）。
    Cancelled,
    /// 服务或内核内部错误。
    InternalError,
}

impl Verdict {
    /// go-judge 兼容字符串。扩展 verdict 使用同样的命名风格。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Accepted => "Accepted",
            Self::NonzeroExitStatus => "Nonzero Exit Status",
            Self::TimeLimitExceeded => "Time Limit Exceeded",
            Self::CpuLimitExceeded => "Cpu Limit Exceeded",
            Self::MemoryLimitExceeded => "Memory Limit Exceeded",
            Self::ProcessLimitExceeded => "Process Limit Exceeded",
            Self::OutputLimitExceeded => "Output Limit Exceeded",
            Self::DiskLimitExceeded => "Disk Limit Exceeded",
            Self::FileError => "File Error",
            Self::Signalled => "Signalled",
            Self::DangerousSyscall => "Dangerous Syscall",
            Self::Cancelled => "Cancelled",
            Self::InternalError => "Internal Error",
        }
    }

    /// 是否属于错误类 verdict。
    pub fn is_error(&self) -> bool {
        !matches!(self, Self::Accepted | Self::NonzeroExitStatus)
    }
}

/// verdict 输出口径。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VerdictMode {
    /// 扩展模式：保留 NSK 独有的状态语义（CPU / 进程数 / 磁盘 / 取消）。
    #[default]
    Extended,
    /// go-judge 兼容模式：把 NSK 独有状态折叠到 go-judge 已有枚举，
    /// 并**必须**同时产出一条诊断说明折叠原因。
    GoJudgeCompat,
}

/// 状态映射结果。
pub struct MappedVerdict {
    /// 判定。
    pub verdict: Verdict,
    /// 映射过程中产生的诊断（折叠、降级等）。
    pub diagnostics: Vec<Diagnostic>,
}

/// 把内核状态映射为 verdict。
pub fn map_status(status: SandboxStatus, mode: VerdictMode) -> MappedVerdict {
    let mut diagnostics = Vec::new();

    let verdict = match status {
        SandboxStatus::Success => Verdict::Accepted,
        SandboxStatus::NonZeroExit => Verdict::NonzeroExitStatus,
        SandboxStatus::TimeLimitExceeded => Verdict::TimeLimitExceeded,
        SandboxStatus::CpuLimitExceeded => match mode {
            VerdictMode::Extended => Verdict::CpuLimitExceeded,
            VerdictMode::GoJudgeCompat => {
                diagnostics.push(fold_note("cpu_limit_exceeded", Verdict::TimeLimitExceeded));
                Verdict::TimeLimitExceeded
            }
        },
        SandboxStatus::MemoryLimitExceeded => Verdict::MemoryLimitExceeded,
        SandboxStatus::ProcessLimitExceeded => match mode {
            VerdictMode::Extended => Verdict::ProcessLimitExceeded,
            VerdictMode::GoJudgeCompat => {
                diagnostics.push(fold_note("process_limit_exceeded", Verdict::InternalError));
                Verdict::InternalError
            }
        },
        SandboxStatus::OutputLimitExceeded => Verdict::OutputLimitExceeded,
        SandboxStatus::DiskLimitExceeded => match mode {
            VerdictMode::Extended => Verdict::DiskLimitExceeded,
            VerdictMode::GoJudgeCompat => {
                diagnostics.push(fold_note(
                    "disk_limit_exceeded",
                    Verdict::OutputLimitExceeded,
                ));
                Verdict::OutputLimitExceeded
            }
        },
        SandboxStatus::Cancelled => match mode {
            VerdictMode::Extended => Verdict::Cancelled,
            VerdictMode::GoJudgeCompat => {
                diagnostics.push(fold_note("cancelled", Verdict::InternalError));
                Verdict::InternalError
            }
        },
        // 内核侧失败：一律错误类 verdict，且必须带诊断。
        SandboxStatus::SpawnFailed => {
            diagnostics.push(Diagnostic::new(
                "NSK5001",
                "sandbox process could not be spawned",
            ));
            Verdict::InternalError
        }
        SandboxStatus::IsolationFailed => {
            diagnostics.push(Diagnostic::new(
                "NSK3002",
                "sandbox isolation could not be established (fail-closed)",
            ));
            Verdict::InternalError
        }
        SandboxStatus::ResourceLimitUnavailable => {
            diagnostics.push(Diagnostic::new(
                "NSK3003",
                "requested resource limit could not be enforced on this platform (fail-closed)",
            ));
            Verdict::InternalError
        }
        SandboxStatus::InternalError => {
            diagnostics.push(Diagnostic::new(
                "NSK5002",
                "sandbox kernel reported an internal error",
            ));
            Verdict::InternalError
        }
    };

    MappedVerdict {
        verdict,
        diagnostics,
    }
}

fn fold_note(status: &str, target: Verdict) -> Diagnostic {
    Diagnostic::new(
        "NSK3100",
        format!(
            "status '{status}' is not part of the go-judge verdict enum; folded to '{}'",
            target.as_str()
        ),
    )
    .with_detail(serde_json::json!({
        "kernel_status": status,
        "folded_to": target.as_str(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: &[SandboxStatus] = &[
        SandboxStatus::Success,
        SandboxStatus::NonZeroExit,
        SandboxStatus::TimeLimitExceeded,
        SandboxStatus::CpuLimitExceeded,
        SandboxStatus::MemoryLimitExceeded,
        SandboxStatus::ProcessLimitExceeded,
        SandboxStatus::OutputLimitExceeded,
        SandboxStatus::DiskLimitExceeded,
        SandboxStatus::Cancelled,
        SandboxStatus::SpawnFailed,
        SandboxStatus::IsolationFailed,
        SandboxStatus::ResourceLimitUnavailable,
        SandboxStatus::InternalError,
    ];

    #[test]
    fn every_kernel_failure_maps_to_error_verdict() {
        for status in ALL.iter().filter(|s| s.is_kernel_failure()) {
            for mode in [VerdictMode::Extended, VerdictMode::GoJudgeCompat] {
                let mapped = map_status(*status, mode);
                assert!(
                    mapped.verdict.is_error(),
                    "{status:?} must not map to {:?}",
                    mapped.verdict
                );
                assert!(
                    !mapped.diagnostics.is_empty(),
                    "{status:?} must carry a diagnostic"
                );
            }
        }
    }

    /// P0-2 完成定义：13 个状态 × 2 种 verdict 口径逐个断言。
    ///
    /// 期望表是全量的——内核或映射新增/改动任何一个分支，这里都会失败；
    /// `map_status` 本身没有 `_ =>` 兜底，新增状态会直接编译失败。
    #[test]
    fn maps_all_thirteen_statuses_in_both_modes() {
        use Verdict::*;
        // (状态, Extended 期望, GoJudgeCompat 期望, compat 是否折叠出诊断)
        let table: [(SandboxStatus, Verdict, Verdict, bool); 13] = [
            (SandboxStatus::Success, Accepted, Accepted, false),
            (
                SandboxStatus::NonZeroExit,
                NonzeroExitStatus,
                NonzeroExitStatus,
                false,
            ),
            (
                SandboxStatus::TimeLimitExceeded,
                TimeLimitExceeded,
                TimeLimitExceeded,
                false,
            ),
            (
                SandboxStatus::CpuLimitExceeded,
                CpuLimitExceeded,
                TimeLimitExceeded,
                true,
            ),
            (
                SandboxStatus::MemoryLimitExceeded,
                MemoryLimitExceeded,
                MemoryLimitExceeded,
                false,
            ),
            (
                SandboxStatus::ProcessLimitExceeded,
                ProcessLimitExceeded,
                InternalError,
                true,
            ),
            (
                SandboxStatus::OutputLimitExceeded,
                OutputLimitExceeded,
                OutputLimitExceeded,
                false,
            ),
            (
                SandboxStatus::DiskLimitExceeded,
                DiskLimitExceeded,
                OutputLimitExceeded,
                true,
            ),
            (SandboxStatus::Cancelled, Cancelled, InternalError, true),
            (
                SandboxStatus::SpawnFailed,
                InternalError,
                InternalError,
                false,
            ),
            (
                SandboxStatus::IsolationFailed,
                InternalError,
                InternalError,
                false,
            ),
            (
                SandboxStatus::ResourceLimitUnavailable,
                InternalError,
                InternalError,
                false,
            ),
            (
                SandboxStatus::InternalError,
                InternalError,
                InternalError,
                false,
            ),
        ];
        assert_eq!(table.len(), 13, "内核 13 个状态一个都不能少");

        for (status, extended, compat, folded) in table {
            let mapped = map_status(status, VerdictMode::Extended);
            assert_eq!(mapped.verdict, extended, "extended: {status:?}");

            let mapped = map_status(status, VerdictMode::GoJudgeCompat);
            assert_eq!(mapped.verdict, compat, "go-judge compat: {status:?}");
            if folded {
                assert!(
                    mapped.diagnostics.iter().any(|d| d.code == "NSK3100"),
                    "folded status {status:?} must carry a fold diagnostic"
                );
            }
        }
    }

    #[test]
    fn success_maps_to_accepted() {
        let mapped = map_status(SandboxStatus::Success, VerdictMode::Extended);
        assert_eq!(mapped.verdict, Verdict::Accepted);
        assert!(mapped.diagnostics.is_empty());
    }

    #[test]
    fn compat_mode_folds_extended_verdicts_with_diagnostics() {
        let extended = map_status(SandboxStatus::DiskLimitExceeded, VerdictMode::Extended);
        assert_eq!(extended.verdict, Verdict::DiskLimitExceeded);
        assert!(extended.diagnostics.is_empty());

        let compat = map_status(SandboxStatus::DiskLimitExceeded, VerdictMode::GoJudgeCompat);
        assert_eq!(compat.verdict, Verdict::OutputLimitExceeded);
        assert_eq!(compat.diagnostics.len(), 1);
    }

    #[test]
    fn verdict_strings_match_go_judge() {
        assert_eq!(Verdict::Accepted.as_str(), "Accepted");
        assert_eq!(Verdict::NonzeroExitStatus.as_str(), "Nonzero Exit Status");
        assert_eq!(
            Verdict::MemoryLimitExceeded.as_str(),
            "Memory Limit Exceeded"
        );
        assert_eq!(Verdict::InternalError.as_str(), "Internal Error");
    }
}
