//! B+Tree 索引（DESIGN §6）。
//!
//! - `key`：多列键的保序编码，树内一切比较都退化成 `memcmp`
//! - `node`：节点层（条目编解码、页内二分、带日志的原地修改）
//! - `tree`：树层（查询、自顶向下分裂插入、删除摘空节点、范围扫描）

pub mod key;
pub mod node;
pub mod tree;

pub use key::{encode_key, KeyBuilder};
pub use tree::{BTree, TreeStats};
