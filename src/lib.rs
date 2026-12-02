//! MiniDB —— 教学级嵌入式关系型数据库。
//!
//! 分层（详见 `docs/DESIGN.md` §2）：
//! `sql/exec` → `catalog/txn` → `heap/btree` → `buffer_pool` → `pager/wal`。

pub mod btree;
pub mod catalog;
pub mod common;
pub mod database;
pub mod db;
pub mod exec;
pub mod heap;
pub mod record;
pub mod sql;
pub mod storage;
pub mod txn;
pub mod wal;

/// 数据库格式版本（写入 META 页，升级需写迁移逻辑）。
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
