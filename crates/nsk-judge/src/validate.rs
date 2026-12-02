//! 路径安全校验。
//!
//! 设计文档 §7.3：拒绝绝对路径、`..`、符号链接逃逸；`workspace_root.join(rel)`
//! 之后必须 `canonicalize()` 且仍在 root 内。
//!
//! 这里做的是**纯字符串层**的第一道校验，不依赖文件系统，因此可以在构造
//! `SandboxSpec` 之前完成——能力预检之前就要拒绝畸形请求。真实 backend 在
//! 落盘时还必须做第二道（canonicalize + starts_with）校验，两道缺一不可。

use std::path::{Component, Path, PathBuf};

use crate::error::JudgeError;

/// 单个路径分量长度上限（多数文件系统为 255 字节）。
const MAX_COMPONENT_LEN: usize = 255;
/// 相对路径总长度上限。
const MAX_PATH_LEN: usize = 4096;

/// 校验工作区内的相对路径。
///
/// 合法示例：`a.cc`、`out/bin/a`、`dir/sub/file.txt`。
pub fn validate_relative_path(raw: &str) -> Result<(), JudgeError> {
    let reject = |reason: &str| {
        Err(JudgeError::InvalidPath {
            path: raw.to_string(),
            reason: reason.to_string(),
        })
    };

    if raw.is_empty() {
        return reject("path must not be empty");
    }
    if raw.len() > MAX_PATH_LEN {
        return reject("path is too long");
    }
    if raw.contains('\0') {
        return reject("path contains NUL byte");
    }
    if raw.chars().any(|c| c.is_control()) {
        return reject("path contains control characters");
    }
    // 反斜杠在不同平台上语义不同，直接拒绝，避免跨平台歧义。
    if raw.contains('\\') {
        return reject("path must use '/' as separator; '\\' is not allowed");
    }
    if raw.starts_with('~') {
        return reject("home-relative paths are not allowed");
    }
    if raw.starts_with('/') {
        return reject("absolute paths are not allowed");
    }
    // Windows 盘符 / 备用数据流形式：`C:`、`C:foo`。
    if raw.len() >= 2 && raw.as_bytes()[1] == b':' && raw.as_bytes()[0].is_ascii_alphabetic() {
        return reject("drive-prefixed paths are not allowed");
    }

    for component in Path::new(raw).components() {
        match component {
            Component::Normal(part) => {
                if part.len() > MAX_COMPONENT_LEN {
                    return reject("path component is too long");
                }
            }
            Component::CurDir => return reject("'.' components are not allowed"),
            Component::ParentDir => return reject("'..' components are not allowed"),
            Component::RootDir | Component::Prefix(_) => {
                return reject("path must be relative to the workspace root")
            }
        }
    }

    Ok(())
}

/// 把相对路径拼到工作区根目录，并确认结果仍在根目录内。
///
/// 仅做词法校验；调用方在创建目录/文件后仍需 `canonicalize()` 复核，
/// 因为符号链接只能在文件系统层面判定。
pub fn join_within(root: &Path, rel: &str) -> Result<PathBuf, JudgeError> {
    validate_relative_path(rel)?;
    let joined = root.join(rel);
    if !joined.starts_with(root) {
        return Err(JudgeError::InvalidPath {
            path: rel.to_string(),
            reason: "path escapes the workspace root".to_string(),
        });
    }
    Ok(joined)
}

/// 复核一个已存在的路径确实位于根目录内（解析符号链接之后）。
pub fn ensure_canonical_within(root: &Path, candidate: &Path) -> Result<PathBuf, JudgeError> {
    let canonical_root = root.canonicalize().map_err(|err| {
        JudgeError::Internal(format!("failed to canonicalize workspace root: {err}"))
    })?;
    let canonical_candidate = candidate
        .canonicalize()
        .map_err(|err| JudgeError::InvalidPath {
            path: candidate.display().to_string(),
            reason: format!("failed to canonicalize: {err}"),
        })?;

    if !canonical_candidate.starts_with(&canonical_root) {
        return Err(JudgeError::InvalidPath {
            path: candidate.display().to_string(),
            reason: "resolved path escapes the workspace root (possible symlink escape)"
                .to_string(),
        });
    }
    Ok(canonical_candidate)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_plain_relative_paths() {
        for ok in ["a.cc", "out/bin/a", "dir/sub/file.txt", "a-b_c.1"] {
            validate_relative_path(ok).unwrap_or_else(|e| panic!("{ok} should pass: {e}"));
        }
    }

    #[test]
    fn rejects_traversal_and_absolute_paths() {
        for bad in [
            "",
            "/etc/passwd",
            "../escape",
            "a/../../b",
            "dir/../a",
            "./a",
            "//server/share",
            "C:/windows",
            "C:foo",
            "a\\b",
            "~/secret",
            "a\0b",
            "a\nb",
        ] {
            assert!(
                validate_relative_path(bad).is_err(),
                "{bad:?} should be rejected"
            );
        }
    }

    #[test]
    fn join_within_stays_under_root() {
        let root = Path::new("/tmp/workspace");
        assert_eq!(
            join_within(root, "a/b").unwrap(),
            PathBuf::from("/tmp/workspace/a/b")
        );
        assert!(join_within(root, "../x").is_err());
    }

    #[test]
    fn canonical_check_rejects_symlink_escape() {
        let tmp = std::env::temp_dir().join(format!("nsk-path-{}", std::process::id()));
        let root = tmp.join("root");
        let outside = tmp.join("outside.txt");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&outside, b"x").unwrap();

        let link = root.join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();

        #[cfg(unix)]
        assert!(ensure_canonical_within(&root, &link).is_err());

        std::fs::write(root.join("ok.txt"), b"y").unwrap();
        assert!(ensure_canonical_within(&root, &root.join("ok.txt")).is_ok());

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
