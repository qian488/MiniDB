//! undo：用日志里的 before 镜像反向撤销事务（DESIGN §7.4）。
//!
//! # 为什么不做 CLR
//!
//! ARIES 用 CLR（补偿日志记录）+ `undo_next_lsn` 避免「撤销动作本身再被撤销」。
//! 本实现换了一条更朴素的等价路线：
//!
//! 1. **redo 永远从头重放**（WAL 不回收），所以页的最终状态由整份日志唯一确定；
//! 2. **undo 只由日志驱动**，不看页上「有没有撤过」这种状态；
//! 3. **每个逆操作都是幂等的**：删一个不存在的键 = 空操作，把 `xmax` 置 0 两次 =
//!    一次，把 `before` 写回两次 = 一次。
//!
//! 于是「崩溃在回滚中途」自然收敛：下次恢复重放全部日志（包括已写下的撤销动作），
//! 再按**逆序**撤销，先「解除」已写下的撤销动作、再撤销原动作，净效果与一次做完相同。
//! 代价是重复劳动，收益是少一份需要持久化的状态机。
//!
//! # 逆操作的三个来源
//!
//! | 日志记录 | 逆操作 |
//! | --- | --- |
//! | `Insert{page, slot}` | 把该行标成已删除（写 `XMAX_NO_TXN`），行留在页里等 GC |
//! | `Update/Delete{page, slot, before}` | 把 `before` 整段写回（等长，原地覆盖） |
//! | `BtreeInsert/BtreeDelete{index_id, entry}` | 按 `(key, RID)` 做逻辑删除 / 重新插入 |
//!
//! 内部节点的条目（分裂提升的分隔键）**不撤销**：分隔键是「松下界」，删掉叶子条目后
//! 它仍然成立；而按位置恢复一个已经失效的槽号只会把树写坏。

use crate::btree::{node, BTree};
use crate::catalog::Catalog;
use crate::common::error::{DbError, Result};
use crate::db::Db;
use crate::record::format::{row_header, set_row_xmax, XMAX_NONE, XMAX_NO_TXN};
use crate::storage::buffer_pool::BufferPool;
use crate::storage::page::PageType;
use crate::wal::record::{Payload, Record};

/// 一次回滚做了什么（用于 notice 与测试断言）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct UndoStats {
    /// 扫过的日志记录数
    pub records: usize,
    /// 实际撤销的行版本数
    pub rows: usize,
    /// 实际撤销/恢复的索引条目数
    pub index_entries: usize,
}

/// 撤销一个事务的全部写操作。**调用方负责随后写 ABORT 记录**。
///
/// 顺序：先 `flush_all` 让日志文件里真的有这些记录（`txn_records` 从文件读），
/// 再逆序应用。撤销动作自己也是普通日志记录，所以「崩溃在撤销中途」等价于
/// 「撤销了前 k 条」，下次恢复会从头再来一遍。
pub fn rollback_txn(
    pool: &BufferPool,
    catalog: &mut Catalog,
    db: &Db,
    txn_id: u32,
) -> Result<UndoStats> {
    let records = db.txn_records(txn_id)?;
    let mut stats = UndoStats {
        records: records.len(),
        ..Default::default()
    };
    for rec in &records {
        apply_inverse(pool, Some(catalog), rec, &mut stats)?;
    }
    Ok(stats)
}

/// 恢复时先撤销堆记录，再加载目录，最后撤销仍存在的索引中的逻辑操作。
/// CREATE TABLE/INDEX 可能只写了一部分目录行；在堆记录恢复前无法可靠加载目录。
pub(crate) fn rollback_recovery(db: &Db, txn_id: u32) -> Result<Catalog> {
    let pool = db.pool();
    let records = db.txn_records(txn_id)?;
    let mut stats = UndoStats::default();
    for rec in &records {
        apply_inverse(pool, None, rec, &mut stats)?;
    }
    let catalog = Catalog::open(pool)?;
    for rec in &records {
        if matches!(
            rec.payload,
            Payload::BtreeInsert { .. } | Payload::BtreeDelete { .. }
        ) {
            apply_inverse(pool, Some(&catalog), rec, &mut stats)?;
        }
    }
    Ok(catalog)
}

fn apply_inverse(
    pool: &BufferPool,
    catalog: Option<&Catalog>,
    rec: &Record,
    stats: &mut UndoStats,
) -> Result<()> {
    match &rec.payload {
        // 堆表插入 → 标记删除。锚点页换根用的是同一种记录类型，靠页类型区分。
        Payload::Insert {
            page_id, slot_id, ..
        } => {
            if page_type(pool, *page_id)? == PageType::Heap && uninsert(pool, *page_id, *slot_id)? {
                stats.rows += 1;
            }
        }
        // 原地改写（含逻辑删除写的 xmax）→ 写回 before
        Payload::Update {
            page_id,
            slot_id,
            before,
            ..
        }
        | Payload::Delete {
            page_id,
            slot_id,
            before,
        } => {
            if restore(pool, *page_id, *slot_id, before)? {
                stats.rows += 1;
            }
        }
        // 索引插入 → 逻辑删除该条目
        Payload::BtreeInsert {
            index_id, entry, ..
        } => {
            let Some(catalog) = catalog else {
                return Ok(());
            };
            let Some((key, rid)) = node::decode_leaf_entry(entry) else {
                return Ok(()); // 内部节点条目：不撤销
            };
            let Some(tree) = open_tree(pool, catalog, *index_id)? else {
                return Ok(()); // 索引已不存在（DDL 不能在事务里，纯防御）
            };
            // 循环删：崩溃在分裂中途可能留下同一 (key,RID) 的多份副本
            // （§3.8 的「条目最多重复、绝不丢失」），只删一份会留下幽灵条目。
            let mut removed = false;
            while tree.delete(pool, &key, rid)? {
                removed = true;
            }
            if removed {
                stats.index_entries += 1;
            }
        }
        // 索引删除 → 重新插入该条目
        Payload::BtreeDelete {
            index_id, entry, ..
        } => {
            let Some(catalog) = catalog else {
                return Ok(());
            };
            let Some((key, rid)) = node::decode_leaf_entry(entry) else {
                return Ok(());
            };
            let Some(tree) = open_tree(pool, catalog, *index_id)? else {
                return Ok(());
            };
            // 幂等：已经存在就不再插第二遍（否则同一 (key,RID) 会有两条条目）
            if tree.get(pool, &key)?.contains(&rid) {
                return Ok(());
            }
            tree.insert(pool, &key, rid)?;
            stats.index_entries += 1;
        }
        // NEW_PAGE / SET_NEXT_PAGE / UPDATE_META / 事务控制：不撤销。
        // 页分配只泄漏不损坏（回滚掉的表留下孤儿页，等 VACUUM）；
        // META 的 page_count 是只升不降的高水位，回退它反而会让已有页越界。
        _ => {}
    }
    Ok(())
}

fn page_type(pool: &BufferPool, page_id: u32) -> Result<PageType> {
    let guard = pool.fetch(page_id)?;
    let page = guard.page();
    page.page_type()
}

fn open_tree(pool: &BufferPool, catalog: &Catalog, index_id: i64) -> Result<Option<BTree>> {
    match catalog.indexes().iter().find(|i| i.index_id == index_id) {
        Some(idx) => Ok(Some(BTree::open(pool, idx.index_id, idx.anchor_page)?)),
        None => Ok(None),
    }
}

/// 撤销一次插入：只写 `xmax`，不动物理空间。
fn uninsert(pool: &BufferPool, page_id: u32, slot_id: u16) -> Result<bool> {
    let before = {
        let guard = pool.fetch(page_id)?;
        let page = guard.page();
        match page.get_record(slot_id) {
            Some(bytes) => bytes.to_vec(),
            None => return Ok(false),
        }
    };
    let Some((_, xmax)) = row_header(&before) else {
        return Ok(false);
    };
    if xmax != XMAX_NONE {
        // 已经撤过（崩溃后重放），别再改一遍
        return Ok(false);
    }
    let mut after = before.clone();
    set_row_xmax(&mut after, XMAX_NO_TXN);
    write_row(pool, page_id, slot_id, before, after)
}

/// 把 `before` 整段写回。已经是 `before` 就跳过（幂等）。
fn restore(pool: &BufferPool, page_id: u32, slot_id: u16, before: &[u8]) -> Result<bool> {
    let cur = {
        let guard = pool.fetch(page_id)?;
        let page = guard.page();
        match page.get_record(slot_id) {
            Some(bytes) => bytes.to_vec(),
            // 槽被物理回收过（只可能来自未来的 VACUUM）：没法恢复，别把库写坏
            None => return Ok(false),
        }
    };
    if cur == before {
        return Ok(false);
    }
    write_row(pool, page_id, slot_id, cur, before.to_vec())
}

/// 先写日志、再改页（与正常写路径同一套顺序，重放时不会看到「页改了日志没写」）。
fn write_row(
    pool: &BufferPool,
    page_id: u32,
    slot_id: u16,
    before: Vec<u8>,
    after: Vec<u8>,
) -> Result<bool> {
    let lsn = pool.log(Payload::Update {
        page_id,
        slot_id,
        before,
        after: after.clone(),
    })?;
    let guard = pool.fetch(page_id)?;
    let mut page = guard.page_mut();
    page.update_record(slot_id, &after).map_err(|e| match e {
        DbError::PageFull => {
            DbError::Internal("回滚时页已满，无法写回旧版本（数据库状态不可信，请重开）")
        }
        other => other,
    })?;
    if let Some(lsn) = lsn {
        page.set_page_lsn(lsn);
    }
    Ok(true)
}
