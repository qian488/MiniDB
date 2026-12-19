//! 数据库句柄：把 pager / WAL / buffer pool 组装起来，并把恢复流程藏进 `open`。
//!
//! 打开顺序是固定的，调换任何一步都会破坏崩溃恢复的正确性：
//!
//! ```text
//! 1. Pager::open_or_create   读 META，补齐文件缺口（此时还不知道日志说了什么）
//! 2. recover(&mut pager)     重放 WAL 到页上，落盘 + fsync，截断撕裂尾
//! 3. Wal::open(next_lsn)     从日志末尾继续追加
//! 4. attach_wal + BufferPool 之后所有页写都要先过 WAL
//! ```

use std::cell::RefCell;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::common::consts::DEFAULT_BUFFER_FRAMES;
use crate::common::error::{DbError, Result};
use crate::storage::buffer_pool::{BufferPool, BufferPoolStats};
use crate::storage::pager::{Meta, Pager};
use crate::wal::log::{Wal, WalStats};
use crate::wal::record::{Record, RecordType};
use crate::wal::recovery::{recover, RecoveryOutcome};

/// 数据库文件对应的 WAL 文件：`xxx.db` -> `xxx.db.wal`。
///
/// 不做「同目录隐藏文件」而是并排同名，是为了备份/迁移时不会漏掉日志。
pub fn wal_path_for(db_path: &Path) -> PathBuf {
    let mut s = db_path.as_os_str().to_os_string();
    s.push(".wal");
    PathBuf::from(s)
}

pub struct Db {
    pool: BufferPool,
    recovery: RecoveryOutcome,
    path: PathBuf,
    wal_path: PathBuf,
}

impl Db {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path, DEFAULT_BUFFER_FRAMES)
    }

    pub fn open_with(path: impl AsRef<Path>, frames: usize) -> Result<Self> {
        Self::open_with_sync(path, frames, true)
    }

    /// `sync_on_commit = false` 只用于基准测试：COMMIT 不再 fsync，
    /// 进程崩溃会丢掉已提交事务（DESIGN §5.2 规则 2 被主动违反）。
    pub fn open_with_sync(
        path: impl AsRef<Path>,
        frames: usize,
        sync_on_commit: bool,
    ) -> Result<Self> {
        let db_path = path.as_ref().to_path_buf();
        let wal_path = wal_path_for(&db_path);

        let mut pager = Pager::open_or_create(&db_path)?;
        // 恢复必须在接 WAL 之前完成：此时的 Pager 是「裸」的，写页不会再去刷日志。
        let outcome = recover(&mut pager, &wal_path)?;

        let mut wal = Wal::open(&wal_path, outcome.next_lsn)?;
        // 事务号必须越过崩溃前的最大值，否则旧事务的 lsn 链会被新事务复用。
        let seed = pager
            .meta()
            .next_txn_id
            .max(outcome.max_txn_id.saturating_add(1))
            .max(1);
        wal.seed_txn_id(seed);
        wal.set_sync_on_commit(sync_on_commit);
        pager.attach_wal(Rc::new(RefCell::new(wal)));

        let pool = BufferPool::new(pager, frames)?;
        Ok(Db {
            pool,
            recovery: outcome,
            path: db_path,
            wal_path,
        })
    }

    pub fn pool(&self) -> &BufferPool {
        &self.pool
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn wal_path(&self) -> &Path {
        &self.wal_path
    }

    /// 最近一次打开时做了什么恢复（新库为全零）。
    pub fn recovery(&self) -> &RecoveryOutcome {
        &self.recovery
    }

    pub fn meta(&self) -> Meta {
        self.pool.meta()
    }

    pub fn stats(&self) -> BufferPoolStats {
        self.pool.stats()
    }

    pub fn wal_stats(&self) -> Option<WalStats> {
        self.pool
            .wal()
            .and_then(|h| h.try_borrow().ok().map(|w| w.stats()))
    }

    pub fn wal_next_lsn(&self) -> Option<u32> {
        self.pool
            .wal()
            .and_then(|h| h.try_borrow().ok().map(|w| w.next_lsn()))
    }

    // ---------- 事务 ----------

    fn with_wal<T>(&self, f: impl FnOnce(&mut Wal) -> Result<T>) -> Result<T> {
        let handle = self
            .pool
            .wal()
            .ok_or(DbError::Internal("数据库未接 WAL，无法开启事务"))?;
        let mut wal = handle
            .try_borrow_mut()
            .map_err(|_| DbError::Internal("WAL 正被占用，不能重入"))?;
        f(&mut wal)
    }

    pub fn begin(&self) -> Result<u32> {
        self.with_wal(|wal| wal.begin())
    }

    pub fn commit(&self, txn_id: u32) -> Result<()> {
        self.with_wal(|wal| wal.commit(txn_id))
    }

    pub fn abort(&self, txn_id: u32) -> Result<()> {
        self.with_wal(|wal| wal.abort(txn_id))
    }

    /// 把崩溃前未提交的事务接回日志链，准备回滚。
    ///
    /// 只设置「当前事务 + 链尾」，不写 BEGIN：原 BEGIN 已经在日志里了。
    pub fn resume_txn(&self, txn_id: u32, last_lsn: u32) -> Result<()> {
        self.with_wal(|wal| {
            wal.resume_for_rollback(txn_id, last_lsn);
            Ok(())
        })
    }

    /// 逆序读出某个事务在日志里的全部记录（最后写的最先返回）。
    ///
    /// 先 `flush_all` 再读文件：撤销动作需要「日志已经落盘」这个前提，
    /// 否则撤销记录可能排在缓冲里，而页已经改了（违反 WAL 规则 1）。
    pub fn txn_records(&self, txn_id: u32) -> Result<Vec<Record>> {
        let (mut lsn, path, base) = {
            let handle = self
                .pool
                .wal()
                .ok_or(DbError::Internal("数据库未接 WAL，无法回滚"))?;
            let mut wal = handle
                .try_borrow_mut()
                .map_err(|_| DbError::Internal("WAL 正被占用，不能重入"))?;
            wal.flush_all()?;
            (
                wal.txn_last_lsn().unwrap_or(0),
                self.wal_path.clone(),
                wal.base_lsn(),
            )
        };

        let mut file = File::open(path)?;
        let mut buf = Vec::new();
        let mut out = Vec::new();
        while lsn != 0 {
            let rec = Wal::read_record_from(&mut file, base, lsn, &mut buf)?;
            if rec.txn_id != txn_id
                || rec.prev_lsn >= lsn
                || (rec.prev_lsn == 0) != (rec.kind == RecordType::Begin)
            {
                return Err(DbError::Corruption {
                    page_id: u32::MAX,
                    reason: "事务日志链断裂或形成环",
                });
            }
            lsn = rec.prev_lsn;
            out.push(rec);
        }
        Ok(out)
    }

    pub fn current_txn(&self) -> Option<u32> {
        self.pool
            .wal()
            .and_then(|h| h.try_borrow().ok().and_then(|w| w.current_txn()))
    }

    // ---------- 生命周期 ----------

    /// 检查点：把脏页刷盘、把下一步事务号写进 META，再 fsync。
    ///
    /// 不写 CHECKPOINT_BEGIN/END：本版本恢复总是从日志头部开始重放，
    /// checkpoint 记录暂时没有消费者，写了反而会让人误以为「可以从这里开始」。
    pub fn checkpoint(&self) -> Result<()> {
        self.pool.checkpoint(self.wal_next_txn_id())
    }

    fn wal_next_txn_id(&self) -> Option<u32> {
        self.pool
            .wal()
            .and_then(|h| h.try_borrow().ok().map(|w| w.next_txn_id()))
    }

    /// 正常关闭：checkpoint 后释放。返回 checkpoint 的错误（Drop 里没法上报）。
    pub fn close(self) -> Result<()> {
        let out = self.checkpoint();
        drop(self);
        out
    }
}

impl Drop for Db {
    fn drop(&mut self) {
        // BufferPool 的 Drop 会刷脏页，但不会写 META；这里补一次完整 checkpoint
        // （崩溃模拟时 `is_abandoned()` 为真，必须跳过）。
        if !self.pool.is_abandoned() {
            let _ = self.pool.checkpoint(self.wal_next_txn_id());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "minidb_db_{tag}_{}_{}.db",
            std::process::id(),
            nanos
        ))
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(wal_path_for(path));
    }

    #[test]
    fn open_creates_db_and_wal() {
        let path = temp_path("open");
        let db = Db::open(&path).unwrap();
        assert_eq!(db.recovery().records, 0);
        assert!(db.wal_path().exists(), "打开数据库必须建好 WAL 文件");
        assert!(db.wal_stats().is_some());
        db.close().unwrap();
        cleanup(&path);
    }

    #[test]
    fn reopen_is_clean_when_closed_properly() {
        let path = temp_path("reopen");
        {
            let db = Db::open(&path).unwrap();
            db.close().unwrap();
        }
        let db = Db::open(&path).unwrap();
        assert!(db.recovery().losers.is_empty());
        db.close().unwrap();
        cleanup(&path);
    }

    #[test]
    fn txn_ids_do_not_restart_after_crash() {
        let path = temp_path("txnseed");
        let last = {
            let db = Db::open(&path).unwrap();
            let a = db.begin().unwrap();
            db.commit(a).unwrap();
            let b = db.begin().unwrap();
            db.commit(b).unwrap();
            // 模拟崩溃：不 checkpoint，直接丢弃内存
            db.pool().abandon();
            b
        };
        let db = Db::open(&path).unwrap();
        let next = db.begin().unwrap();
        assert!(
            next > last,
            "事务号必须越过崩溃前的最大值（上次 {last}，本次 {next}）"
        );
        db.commit(next).unwrap();
        db.close().unwrap();
        cleanup(&path);
    }
}
