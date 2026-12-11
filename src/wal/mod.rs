//! WAL 与崩溃恢复（DESIGN §5）。
//!
//! 三个子模块对应三件事：
//! - `record`：一条日志的字节布局与编解码，带 crc 与严格长度校验；
//! - `log`：追加、group commit、fsync 边界；
//! - `recovery`：从日志头部单趟重放到页上（`page_lsn` 判幂等）。

pub mod log;
pub mod record;
pub mod recovery;

pub use log::{Wal, WalStats};
pub use record::{MetaImage, Payload, Record, RecordType};
pub use recovery::{recover, RecoveryOutcome};
