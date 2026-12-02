//! 事务状态表与快照可见性（DESIGN §7）。
//!
//! # 这个模块为什么这么小
//!
//! MiniDB 是**单写者**：任一时刻最多一个活动事务（`Wal` 里就一个 `txn` 字段）。
//! 所以「快照隔离」在这里退化成一条非常朴素的规则：
//!
//! ```text
//! 一个行版本对当前会话可见  ⇔  写它的 xmin 已提交（或就是我自己）
//!                       且  删它的 xmax 未提交（或不存在）
//! ```
//!
//! 没有并发读者，也就不需要 `xip` 列表、不需要 commit_ts、不需要事务快照的区间判定。
//! 保留的价值不是隔离性，而是**崩溃安全**：
//!
//! 1. 回滚中途崩溃时，loser 写过的行必须立刻对任何人不可见（哪怕 undo 还没做完）；
//! 2. 恢复时 undo 的每一步都要能判断「这行是不是我写的」，否则会误删别人已提交的行。
//!
//! 换句话说，MVCC 在这里是 undo 的**判据来源**，而不是并发控制手段。
//! 真要做多写者，缺的是每事务独立的 WAL 缓冲、行锁表与死锁检测——那是另一个量级的工作。

use std::collections::BTreeSet;

/// 一个事务对外的三种状态。`u32` 事务号不重号，所以状态一旦终结就不会再变。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxnStatus {
    /// 还没提交也没回滚（当前活动事务，或崩溃时正在运行的事务）。
    InProgress,
    Committed,
    Aborted,
}

/// 事务状态表。
///
/// 只显式记录 **Aborted**：事务号单调递增且不重用，所以「不在 aborted 里、
/// 也不是当前活动事务」就意味着已提交。这让状态表的大小等于「回滚过的事务数」，
/// 而不是「历史事务总数」。
#[derive(Clone, Debug, Default)]
pub struct TxnManager {
    aborted: BTreeSet<u32>,
}

impl TxnManager {
    pub fn new(aborted: impl IntoIterator<Item = u32>) -> Self {
        TxnManager {
            aborted: aborted.into_iter().collect(),
        }
    }

    pub fn mark_aborted(&mut self, txn_id: u32) {
        if txn_id != 0 {
            self.aborted.insert(txn_id);
        }
    }

    pub fn is_aborted(&self, txn_id: u32) -> bool {
        self.aborted.contains(&txn_id)
    }

    pub fn aborted_ids(&self) -> Vec<u32> {
        self.aborted.iter().copied().collect()
    }

    /// `active` 是当前活动事务（单写者，至多一个）。
    pub fn status(&self, txn_id: u32, active: Option<u32>) -> TxnStatus {
        if self.aborted.contains(&txn_id) {
            return TxnStatus::Aborted;
        }
        if Some(txn_id) == active {
            return TxnStatus::InProgress;
        }
        // 事务号 0 表示「不属于任何事务的写入」（catalog 引导、堆表直写），视为已提交。
        TxnStatus::Committed
    }
}

/// 某个语句执行期间的可见性视图。
///
/// 借用 `TxnManager` 而不是克隆：可见性判定在扫描热路径上，不该为每条语句
/// 复制一份状态表。
#[derive(Clone, Copy, Debug)]
pub struct Snapshot<'a> {
    /// 当前事务号；`None` 表示自动提交的单语句视图（看不见任何未提交写）。
    pub self_txn: Option<u32>,
    /// 全局唯一的活动事务（单写者）。正常情况下等于 `self_txn`。
    pub active: Option<u32>,
    pub txns: &'a TxnManager,
}

impl<'a> Snapshot<'a> {
    pub fn new(self_txn: Option<u32>, txns: &'a TxnManager) -> Self {
        Snapshot {
            self_txn,
            active: self_txn,
            txns,
        }
    }

    /// 事务自己写的东西永远看得见（`UPDATE t SET ... WHERE` 的自读自写依赖这点）。
    pub fn is_self(&self, txn_id: u32) -> bool {
        self.self_txn == Some(txn_id)
    }

    /// 行版本可见性（DESIGN §7.2 的单写者版本）。
    pub fn visible(&self, xmin: u32, xmax: u32) -> bool {
        match self.txns.status(xmin, self.active) {
            TxnStatus::Aborted => return false,
            // 别人未提交的插入不可见；自己未提交的插入可见
            TxnStatus::InProgress if !self.is_self(xmin) => return false,
            _ => {}
        }
        if xmax == crate::record::format::XMAX_NONE {
            return true;
        }
        if self.is_self(xmax) {
            return false;
        }
        // 别人还没提交的删除：行对我仍然可见（单写者下不会发生，留作防御）
        !matches!(
            self.txns.status(xmax, self.active),
            TxnStatus::Committed
        )
    }

    /// 便捷版：直接判断一段行字节是否可见（长度不够按不可见处理）。
    pub fn visible_bytes(&self, bytes: &[u8]) -> bool {
        match crate::record::format::row_header(bytes) {
            Some((xmin, xmax)) => self.visible(xmin, xmax),
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::format::XMAX_NONE;

    fn snap<'a>(txns: &'a TxnManager, self_txn: Option<u32>) -> Snapshot<'a> {
        Snapshot::new(self_txn, txns)
    }

    #[test]
    fn committed_row_is_visible_to_everyone() {
        let txns = TxnManager::default();
        assert!(snap(&txns, None).visible(7, XMAX_NONE));
        assert!(snap(&txns, Some(9)).visible(7, XMAX_NONE));
    }

    #[test]
    fn own_uncommitted_write_is_visible_only_to_self() {
        let txns = TxnManager::default();
        // 9 号事务正在跑，写了 xmin = 9 的行
        assert!(snap(&txns, Some(9)).visible(9, XMAX_NONE));
        // 旁观者视角：自己没有事务，但 9 号还没提交 → 看不见
        let outsider = Snapshot {
            self_txn: None,
            active: Some(9),
            txns: &txns,
        };
        assert!(!outsider.visible(9, XMAX_NONE));
    }

    #[test]
    fn aborted_row_is_invisible_even_to_its_writer() {
        let mut txns = TxnManager::default();
        txns.mark_aborted(9);
        assert!(!snap(&txns, Some(9)).visible(9, XMAX_NONE));
        assert!(!snap(&txns, None).visible(9, XMAX_NONE));
    }

    #[test]
    fn deleted_row_visibility_follows_the_deleter() {
        let mut txns = TxnManager::default();
        // 已提交事务 3 删掉的行：谁都看不见
        assert!(!snap(&txns, None).visible(7, 3));
        // 未提交的删除（同事务 9 自己删的）：对自己不可见
        assert!(!snap(&txns, Some(9)).visible(7, 9));
        // 中止的删除：行又活了
        txns.mark_aborted(9);
        assert!(snap(&txns, None).visible(7, 9));
    }

    #[test]
    fn zero_xmin_means_no_txn_and_counts_as_committed() {
        let txns = TxnManager::default();
        assert!(snap(&txns, Some(5)).visible(0, XMAX_NONE));
    }
}
