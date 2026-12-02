//! 事务层：状态表、快照可见性、undo 回滚（DESIGN §7）。

pub mod manager;
pub mod undo;

pub use manager::{Snapshot, TxnManager, TxnStatus};
