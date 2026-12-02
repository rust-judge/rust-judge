//! 内存文件缓存（Phase 1 后端）。
//!
//! 设计约束来自 `executor-service-design.md` §7：
//!
//! - `fileId` 密码学随机；
//! - 单文件大小上限、缓存总量上限、条目数上限；
//! - TTL 到期后由后台清扫任务回收；
//! - 支持“作用域”（scope），便于客户端统一清理一次判题产生的所有文件；
//! - **不得**把缓存目录挂进 NSK workspace —— workspace 生命周期由内核管理。

use std::collections::HashMap;
use std::sync::RwLock;
use std::time::{Duration, Instant};

use serde::Serialize;
use thiserror::Error;

pub use crate::id::FileId;

/// 文件缓存错误。
#[derive(Debug, Error)]
pub enum StoreError {
    /// 指定的 `fileId` 不存在（可能是过期、已删除或从未存在）。
    #[error("file not found: {0}")]
    NotFound(FileId),
    /// 缓存总容量已满。
    #[error("file store full: {used} / {limit} bytes")]
    Full {
        /// 已占用字节数。
        used: u64,
        /// 容量上限。
        limit: u64,
    },
    /// 单文件超过大小上限。
    #[error("file too large: {size} bytes exceeds limit of {limit} bytes")]
    TooLarge {
        /// 实际大小。
        size: u64,
        /// 允许的上限。
        limit: u64,
    },
    /// 条目数量超过上限。
    #[error("file store entry limit reached: {limit}")]
    EntryLimit {
        /// 允许的条目数。
        limit: usize,
    },
    /// `fileId` 格式非法。
    #[error("invalid file id: {0:?}")]
    InvalidId(String),
    /// 随机源不可用。
    #[error("failed to obtain randomness: {0}")]
    Entropy(String),
}

/// 文件缓存配置。
#[derive(Debug, Clone)]
pub struct FileStoreConfig {
    /// 单文件字节上限，默认 64 MiB。
    pub max_file_bytes: u64,
    /// 缓存总字节上限，默认 512 MiB。
    pub max_total_bytes: u64,
    /// 条目数上限，默认 4096。
    pub max_entries: usize,
    /// 条目存活时间，默认 30 分钟。
    pub ttl: Duration,
}

impl Default for FileStoreConfig {
    fn default() -> Self {
        Self {
            max_file_bytes: 64 * 1024 * 1024,
            max_total_bytes: 512 * 1024 * 1024,
            max_entries: 4096,
            ttl: Duration::from_secs(30 * 60),
        }
    }
}

/// 缓存条目元信息（不含内容本身）。
#[derive(Debug, Clone, Serialize)]
pub struct FileMeta {
    /// 文件标识。
    pub id: FileId,
    /// 上传时提供的原始名称。
    pub name: Option<String>,
    /// 作用域，用于批量清理。
    pub scope: Option<String>,
    /// 字节数。
    pub size: u64,
    /// 剩余存活时间（秒）。
    pub expires_in_secs: u64,
}

/// 读取结果，包含内容。
#[derive(Debug, Clone)]
pub struct FileEntry {
    /// 文件标识。
    pub id: FileId,
    /// 上传时提供的原始名称。
    pub name: Option<String>,
    /// 作用域。
    pub scope: Option<String>,
    /// 文件内容。
    pub data: Vec<u8>,
}

/// 缓存统计。
#[derive(Debug, Clone, Serialize)]
pub struct StoreStats {
    /// 当前条目数。
    pub entries: usize,
    /// 当前占用字节数。
    pub used_bytes: u64,
    /// 总字节上限。
    pub max_total_bytes: u64,
    /// 单文件字节上限。
    pub max_file_bytes: u64,
    /// 条目数上限。
    pub max_entries: usize,
    /// TTL 秒数。
    pub ttl_secs: u64,
}

struct Entry {
    name: Option<String>,
    scope: Option<String>,
    data: Vec<u8>,
    expires_at: Instant,
}

#[derive(Default)]
struct Inner {
    entries: HashMap<FileId, Entry>,
    used_bytes: u64,
}

/// 内存文件缓存。
///
/// 使用 `std::sync::RwLock` 而非异步锁：所有操作都是纯内存拷贝，
/// 临界区不含 `.await`，避免把锁带进异步调度。
pub struct FileStore {
    config: FileStoreConfig,
    inner: RwLock<Inner>,
}

impl FileStore {
    /// 按配置创建空缓存。
    pub fn new(config: FileStoreConfig) -> Self {
        Self {
            config,
            inner: RwLock::new(Inner::default()),
        }
    }

    /// 当前生效的配置。
    pub fn config(&self) -> &FileStoreConfig {
        &self.config
    }

    /// 写入一份内容，返回新生成的 `fileId`。
    pub fn put(
        &self,
        data: Vec<u8>,
        name: Option<String>,
        scope: Option<String>,
    ) -> Result<FileId, StoreError> {
        let size = data.len() as u64;
        if size > self.config.max_file_bytes {
            return Err(StoreError::TooLarge {
                size,
                limit: self.config.max_file_bytes,
            });
        }

        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        self.sweep_locked(&mut inner, Instant::now());

        if inner.entries.len() >= self.config.max_entries {
            return Err(StoreError::EntryLimit {
                limit: self.config.max_entries,
            });
        }

        let projected = inner.used_bytes + size;
        if projected > self.config.max_total_bytes {
            return Err(StoreError::Full {
                used: inner.used_bytes,
                limit: self.config.max_total_bytes,
            });
        }

        let id = FileId::generate()?;
        inner.used_bytes = projected;
        inner.entries.insert(
            id.clone(),
            Entry {
                name,
                scope,
                data,
                expires_at: Instant::now() + self.config.ttl,
            },
        );
        Ok(id)
    }

    /// 读取内容。
    pub fn get(&self, id: &FileId) -> Result<FileEntry, StoreError> {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        self.sweep_locked(&mut inner, now);

        let entry = inner
            .entries
            .get(id)
            .ok_or_else(|| StoreError::NotFound(id.clone()))?;
        Ok(FileEntry {
            id: id.clone(),
            name: entry.name.clone(),
            scope: entry.scope.clone(),
            data: entry.data.clone(),
        })
    }

    /// 判断是否存在且未过期（不返回内容）。
    pub fn contains(&self, id: &FileId) -> bool {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        inner
            .entries
            .get(id)
            .is_some_and(|entry| entry.expires_at > Instant::now())
    }

    /// 删除单个条目。
    pub fn delete(&self, id: &FileId) -> Result<(), StoreError> {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let entry = inner
            .entries
            .remove(id)
            .ok_or_else(|| StoreError::NotFound(id.clone()))?;
        inner.used_bytes = inner.used_bytes.saturating_sub(entry.data.len() as u64);
        Ok(())
    }

    /// 列出全部条目元信息（已按过期清理）。
    pub fn list(&self) -> Vec<FileMeta> {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        self.sweep_locked(&mut inner, now);

        let mut out: Vec<FileMeta> = inner
            .entries
            .iter()
            .map(|(id, entry)| FileMeta {
                id: id.clone(),
                name: entry.name.clone(),
                scope: entry.scope.clone(),
                size: entry.data.len() as u64,
                expires_in_secs: entry.expires_at.saturating_duration_since(now).as_secs(),
            })
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    /// 清理某个作用域下的所有条目，返回清理数量。
    pub fn delete_scope(&self, scope: &str) -> usize {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        let ids: Vec<FileId> = inner
            .entries
            .iter()
            .filter(|(_, entry)| entry.scope.as_deref() == Some(scope))
            .map(|(id, _)| id.clone())
            .collect();

        let mut removed = 0usize;
        for id in ids {
            if let Some(entry) = inner.entries.remove(&id) {
                inner.used_bytes = inner.used_bytes.saturating_sub(entry.data.len() as u64);
                removed += 1;
            }
        }
        removed
    }

    /// 清理全部过期条目，返回清理数量。
    pub fn sweep(&self) -> usize {
        let mut inner = self.inner.write().unwrap_or_else(|e| e.into_inner());
        self.sweep_locked(&mut inner, Instant::now())
    }

    /// 缓存统计快照。
    pub fn stats(&self) -> StoreStats {
        let inner = self.inner.read().unwrap_or_else(|e| e.into_inner());
        StoreStats {
            entries: inner.entries.len(),
            used_bytes: inner.used_bytes,
            max_total_bytes: self.config.max_total_bytes,
            max_file_bytes: self.config.max_file_bytes,
            max_entries: self.config.max_entries,
            ttl_secs: self.config.ttl.as_secs(),
        }
    }

    fn sweep_locked(&self, inner: &mut Inner, now: Instant) -> usize {
        let expired: Vec<FileId> = inner
            .entries
            .iter()
            .filter(|(_, entry)| entry.expires_at <= now)
            .map(|(id, _)| id.clone())
            .collect();

        let mut removed = 0usize;
        for id in expired {
            if let Some(entry) = inner.entries.remove(&id) {
                inner.used_bytes = inner.used_bytes.saturating_sub(entry.data.len() as u64);
                removed += 1;
            }
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> FileStore {
        FileStore::new(FileStoreConfig::default())
    }

    #[test]
    fn put_get_delete_roundtrip() {
        let store = store();
        let id = store
            .put(b"hello".to_vec(), Some("a.cc".into()), None)
            .expect("put");
        let entry = store.get(&id).expect("get");
        assert_eq!(entry.data, b"hello");
        assert_eq!(entry.name.as_deref(), Some("a.cc"));

        assert_eq!(store.stats().used_bytes, 5);
        store.delete(&id).expect("delete");
        assert!(matches!(store.get(&id), Err(StoreError::NotFound(_))));
        assert_eq!(store.stats().used_bytes, 0);
    }

    #[test]
    fn rejects_oversized_file() {
        let store = FileStore::new(FileStoreConfig {
            max_file_bytes: 4,
            ..Default::default()
        });
        let err = store.put(b"12345".to_vec(), None, None).unwrap_err();
        assert!(matches!(err, StoreError::TooLarge { .. }));
    }

    #[test]
    fn rejects_when_capacity_exhausted() {
        let store = FileStore::new(FileStoreConfig {
            max_total_bytes: 8,
            ..Default::default()
        });
        store.put(b"12345".to_vec(), None, None).unwrap();
        let err = store.put(b"6789".to_vec(), None, None).unwrap_err();
        assert!(matches!(err, StoreError::Full { .. }));
    }

    #[test]
    fn ttl_expiry_sweeps_entries() {
        let store = FileStore::new(FileStoreConfig {
            ttl: Duration::from_millis(10),
            ..Default::default()
        });
        let id = store.put(b"x".to_vec(), None, None).unwrap();
        std::thread::sleep(Duration::from_millis(25));
        assert!(!store.contains(&id));
        assert!(matches!(store.get(&id), Err(StoreError::NotFound(_))));
        assert_eq!(store.sweep(), 0, "get 已经顺手清理过");
        assert_eq!(store.stats().used_bytes, 0);
    }

    #[test]
    fn scope_cleanup_removes_only_matching_entries() {
        let store = store();
        store
            .put(b"1".to_vec(), None, Some("job-1".into()))
            .unwrap();
        store
            .put(b"2".to_vec(), None, Some("job-1".into()))
            .unwrap();
        store
            .put(b"3".to_vec(), None, Some("job-2".into()))
            .unwrap();

        assert_eq!(store.delete_scope("job-1"), 2);
        assert_eq!(store.list().len(), 1);
    }
}
