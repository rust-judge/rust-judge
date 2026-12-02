//! 文件缓存：`fileId` 生成、TTL、容量上限。
//!
//! 这是**服务层**组件，属于 `nsk-judge` 的依赖，**不属于 NSK 内核**。
//! 文件缓存状态不得进入内核或 workspace —— workspace 是每次执行的临时目录，
//! 生命周期由内核管理（见设计文档 §7.2）。
//!
//! ```no_run
//! use nsk_file_store::{FileStore, FileStoreConfig};
//!
//! let store = FileStore::new(FileStoreConfig::default());
//! let id = store.put(b"binary".to_vec(), Some("a.out".into()), None)?;
//! let entry = store.get(&id)?;
//! assert_eq!(entry.data, b"binary");
//! # Ok::<(), nsk_file_store::StoreError>(())
//! ```

mod id;
mod store;

pub use id::{FileId, FILE_ID_LEN};
pub use store::{FileEntry, FileMeta, FileStore, FileStoreConfig, StoreError, StoreStats};
