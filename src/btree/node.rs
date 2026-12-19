//! B+Tree 的**节点层**：条目编解码、页内二分、以及带日志的原地修改。
//!
//! # 两种节点
//!
//! 叶子节点：槽 0..n 按 `(key, rid)` 严格升序排列，条目：
//!
//! ```text
//! key_len u16 ‖ key ‖ rid_page u32 ‖ rid_slot u16
//! ```
//!
//! 内部节点：每个槽是「一个子节点的下界 + 子节点页号」，同样升序：
//!
//! ```text
//! key_len u16 ‖ key ‖ rid_page u32 ‖ rid_slot u16 ‖ child u32
//! ```
//!
//! 最左子节点的条目用**空 key + rid(0,0)** 作为 `-∞` 哨兵（`rid.page_id` 从 1 起，
//! 所以 (0,0) 不可能与真实条目重名）。
//!
//! # 一条关键设计：分隔键是「松下界」，永远不需要维护
//!
//! 分隔条目取自「右子树当时的最小条目」的副本，但它只被当作**下界**使用：
//! 路由规则是「找最后一个 `K_i <= target` 的子节点」。这条规则对松下界是安全的：
//!
//! - 下界偏小（子树最小条目被删了）：`K_i <= target` 仍成立，路由不变；
//!   新插入的条目只会落在 `[K_i, K_{i+1})` 内，顺序不破。
//! - 下界偏大**不可能发生**：插入永远选择 `K_i <= target` 的子树，且因为选的是
//!   **最后一个**满足该条件的条目，必然有 `target < K_{i+1}`。
//!
//! 所以删除条目（包括删掉被当作分隔键的那一条）之后，**不需要沿路径回改父节点**。
//! 这是本实现敢把「删除 + 空节点摘除」写得这么短的原因；代价是树可能略微矮胖不均，
//! 属于性能问题而非正确性问题。
//!
//! 顺带解决了重复键：分隔键带 rid，天然唯一，`(5, rid=7)` 和 `(5, rid=9)` 的先后
//! 关系是确定的。只存 key 的话，重复键会在分裂点两侧「平分」，点查必然漏行。

use std::cmp::Ordering;

use crate::common::consts::SLOT_SIZE;
use crate::common::error::{DbError, Result};
use crate::common::rid::Rid;
use crate::storage::buffer_pool::BufferPool;
use crate::storage::page::{Page, PageType};
use crate::wal::record::Payload;

/// 单列/多列键的总长度上限。TEXT 最坏情况每列 `2n+2` 字节，512B 已能覆盖
/// 约 100 字符的两列键，足够 v3 用；超限在 `encode_entry` 处就报错，不会写入磁盘。
pub const MAX_KEY_SIZE: usize = 512;
/// 叶子条目上限。
pub const ENTRY_MAX: usize = 2 + MAX_KEY_SIZE + 6;
/// 内部节点条目上限（多一个 4 字节子页号）。
pub const INTERNAL_ENTRY_MAX: usize = ENTRY_MAX + 4;
/// 节点「预留空间」：保证上层还能塞进一个分隔条目 + 它的槽。
///
/// 自顶向下分裂依赖这个数：下降到某个内部节点前先确认它 `free_bytes >= NODE_RESERVE`，
/// 于是「子节点分裂后把分隔键插回来」绝不会失败，也就不需要「先插爆再分裂」的补丁。
pub const NODE_RESERVE: usize = INTERNAL_ENTRY_MAX + SLOT_SIZE;

/// 空 key 的 `-∞` 条目使用的 RID。
pub const MIN_RID: Rid = Rid {
    page_id: 0,
    slot_id: 0,
};

pub fn encode_entry(key: &[u8], rid: Rid) -> Result<Vec<u8>> {
    if key.len() > MAX_KEY_SIZE {
        return Err(DbError::RowTooLarge(key.len()));
    }
    let mut out = Vec::with_capacity(2 + key.len() + 6);
    out.extend_from_slice(&(key.len() as u16).to_le_bytes());
    out.extend_from_slice(key);
    out.extend_from_slice(&rid.page_id.to_le_bytes());
    out.extend_from_slice(&rid.slot_id.to_le_bytes());
    Ok(out)
}

pub fn encode_internal(key: &[u8], rid: Rid, child: u32) -> Result<Vec<u8>> {
    let mut out = encode_entry(key, rid)?;
    out.extend_from_slice(&child.to_le_bytes());
    Ok(out)
}

fn split_entry(bytes: &[u8]) -> Result<(&[u8], Rid, &[u8])> {
    if bytes.len() < 2 {
        return Err(corrupt("条目太短"));
    }
    let key_len = u16::from_le_bytes([bytes[0], bytes[1]]) as usize;
    if key_len > MAX_KEY_SIZE {
        return Err(corrupt("条目键长度超过上限"));
    }
    let key_end = 2 + key_len;
    if bytes.len() < key_end + 6 {
        return Err(corrupt("条目长度不足"));
    }
    let key = &bytes[2..key_end];
    let rid = Rid {
        page_id: u32::from_le_bytes([
            bytes[key_end],
            bytes[key_end + 1],
            bytes[key_end + 2],
            bytes[key_end + 3],
        ]),
        slot_id: u16::from_le_bytes([bytes[key_end + 4], bytes[key_end + 5]]),
    };
    Ok((key, rid, &bytes[key_end + 6..]))
}

pub fn decode_entry(bytes: &[u8]) -> Result<(&[u8], Rid)> {
    let (key, rid, rest) = split_entry(bytes)?;
    if !rest.is_empty() {
        return Err(corrupt("叶子条目尾部有多余字节"));
    }
    Ok((key, rid))
}

/// 尝试把条目解释成**叶子条目**：尾部恰好是 6 字节 `(rid_page, rid_slot)` 才算。
///
/// undo 用它从日志里的原始字节反推「这条记录动的是哪个 (key, RID)」。
/// 内部条目尾部是 4 字节子页号，长度不同，天然区分开，不需要额外标记位。
pub fn decode_leaf_entry(bytes: &[u8]) -> Option<(Vec<u8>, Rid)> {
    let (key, rid, rest) = split_entry(bytes).ok()?;
    if rest.is_empty() {
        Some((key.to_vec(), rid))
    } else {
        None
    }
}

/// 只取条目头部的 `(key, rid)`，忽略内部节点条目尾部多出来的 4 字节子页号。
///
/// 分裂内部节点时，被提升的分隔条目本身是**内部条目**，直接拿 `decode_entry` 解
/// 会因为它多 4 字节而报「尾部有多余字节」。路由比较用的是前缀，所以这里必须容忍。
pub fn entry_head(bytes: &[u8]) -> Result<(&[u8], Rid)> {
    let (key, rid, _) = split_entry(bytes)?;
    Ok((key, rid))
}

pub fn decode_internal(bytes: &[u8]) -> Result<(&[u8], Rid, u32)> {
    let (key, rid, rest) = split_entry(bytes)?;
    if rest.len() != 4 {
        return Err(corrupt("内部条目长度不对"));
    }
    let child = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]);
    Ok((key, rid, child))
}

/// 条目比较：先比 key 字节（`memcmp` 语义），再比 RID。
///
/// 叶子条目与内部条目前缀相同，所以这个函数对两者都适用——路由时正是拿
/// 内部条目（分隔键）和待查条目直接比较。
pub fn cmp_entry(a: &[u8], b: &[u8]) -> Ordering {
    let (ka, ra, _) = match split_entry(a) {
        Ok(v) => v,
        Err(_) => return Ordering::Equal,
    };
    let (kb, rb, _) = match split_entry(b) {
        Ok(v) => v,
        Err(_) => return Ordering::Equal,
    };
    ka.cmp(kb).then_with(|| ra.cmp(&rb))
}

fn corrupt(reason: &'static str) -> DbError {
    DbError::Corruption {
        page_id: u32::MAX,
        reason,
    }
}

// ---------- 页内查询 ----------

pub fn entry_at(page: &Page, idx: u16) -> Result<&[u8]> {
    page.get_record(idx).ok_or_else(|| corrupt("槽为空"))
}

/// 叶子二分：返回第一个 `>= entry` 的位置，以及该位置是否正好相等。
pub fn leaf_lower_bound(page: &Page, entry: &[u8]) -> Result<(u16, bool)> {
    let (key, rid) = decode_entry(entry)?;
    let cmp_at = |pos| -> Result<Ordering> {
        let (other_key, other_rid) = decode_entry(entry_at(page, pos)?)?;
        Ok(other_key.cmp(key).then_with(|| other_rid.cmp(&rid)))
    };
    let mut lo = 0u16;
    let mut hi = page.slot_count();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match cmp_at(mid)? {
            Ordering::Less => lo = mid + 1,
            _ => hi = mid,
        }
    }
    let exact = lo < page.slot_count() && cmp_at(lo)? == Ordering::Equal;
    Ok((lo, exact))
}

/// 内部节点路由：返回「最后一个 `分隔键 <= target` 的子节点槽号」。
///
/// 找不到（target 比第一个分隔键还小）时返回 0，即最左子节点。
pub fn find_child(page: &Page, entry: &[u8]) -> Result<u16> {
    let (key, rid) = decode_entry(entry)?;
    let count = page.slot_count();
    if count == 0 {
        return Err(corrupt("内部节点没有任何子节点"));
    }
    let mut lo = 0u16;
    let mut hi = count;
    // 二分找「第一个 > entry」的位置，答案就是它左边那一格
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let (other_key, other_rid, _) = decode_internal(entry_at(page, mid)?)?;
        match other_key.cmp(key).then_with(|| other_rid.cmp(&rid)) {
            Ordering::Greater => hi = mid,
            _ => lo = mid + 1,
        }
    }
    Ok(lo.saturating_sub(1))
}

pub fn child_at(page: &Page, idx: u16) -> Result<u32> {
    let (_, _, child) = decode_internal(entry_at(page, idx)?)?;
    if child == 0 {
        return Err(corrupt("内部条目指向 META 页"));
    }
    Ok(child)
}

pub fn separator_at(page: &Page, idx: u16) -> Result<&[u8]> {
    entry_at(page, idx)
}

// ---------- 带日志的修改 ----------
//
// 顺序永远是「先写日志，再改页」：lsn 由 `pool.log` 返回，改完页立刻把 page_lsn
// 设成它。漏掉这一步，重放时 `page_lsn < rec.lsn` 判据会跳过本该应用的记录。

fn apply_lsn(page: &mut Page, lsn: Option<u32>) {
    if let Some(lsn) = lsn {
        page.set_page_lsn(lsn);
    }
}

pub fn insert_entry_at(
    pool: &BufferPool,
    index_id: i64,
    page_id: u32,
    pos: u16,
    entry: &[u8],
) -> Result<()> {
    let lsn = pool.log(Payload::BtreeInsert {
        index_id,
        page_id,
        pos,
        entry: entry.to_vec(),
    })?;
    let guard = pool.fetch(page_id)?;
    let mut page = guard.page_mut();
    page.insert_record_at(pos, entry)?;
    apply_lsn(&mut page, lsn);
    Ok(())
}

pub fn append_entry(pool: &BufferPool, index_id: i64, page_id: u32, entry: &[u8]) -> Result<()> {
    let pos = {
        let guard = pool.fetch(page_id)?;
        let page = guard.page();
        page.slot_count()
    };
    insert_entry_at(pool, index_id, page_id, pos, entry)
}

/// 删除第 `pos` 个条目。
///
/// 日志里带上被删条目的**字节**（`entry`）：redo 只用 `pos`，但 undo 需要知道
/// 「删掉的是哪个 (key, RID)」才能把它插回去。位置在 undo 时早就失效了——
/// 后续的插入/分裂会让同一个位置变成别的条目——所以只有内容是可用的线索。
pub fn remove_entry_at(pool: &BufferPool, index_id: i64, page_id: u32, pos: u16) -> Result<()> {
    let entry = {
        let guard = pool.fetch(page_id)?;
        let page = guard.page();
        page.get_record(pos).map(|b| b.to_vec()).unwrap_or_default()
    };
    let lsn = pool.log(Payload::BtreeDelete {
        index_id,
        page_id,
        pos,
        entry,
    })?;
    let guard = pool.fetch(page_id)?;
    let mut page = guard.page_mut();
    page.remove_record_at(pos)?;
    apply_lsn(&mut page, lsn);
    Ok(())
}

pub fn set_next_page(pool: &BufferPool, page_id: u32, next_page: u32) -> Result<()> {
    let lsn = pool.log(Payload::SetNextPage { page_id, next_page })?;
    let guard = pool.fetch(page_id)?;
    let mut page = guard.page_mut();
    page.set_next_page(next_page);
    apply_lsn(&mut page, lsn);
    Ok(())
}

/// 覆盖写一个已存在的槽（锚点页换根用）。
///
/// 走 `Payload::Insert` 而不是 delete+insert：换根必须是**一条**日志记录，
/// 否则「删了旧的、还没写新的」之间崩溃会让锚点变成空页，整棵树失去入口。
pub fn replace_entry(pool: &BufferPool, page_id: u32, slot: u16, entry: &[u8]) -> Result<()> {
    let lsn = pool.log(Payload::Insert {
        page_id,
        slot_id: slot,
        tuple: entry.to_vec(),
    })?;
    let guard = pool.fetch(page_id)?;
    let mut page = guard.page_mut();
    page.put_record_at(slot, entry)?;
    apply_lsn(&mut page, lsn);
    Ok(())
}

/// 校验页类型，避免 RID/页号串页（审计 S11 的同类防御）。
pub fn expect_type(page: &Page, want: PageType, page_id: u32) -> Result<()> {
    let got = page.page_type()?;
    if got != want {
        return Err(DbError::Corruption {
            page_id,
            reason: "B+Tree 节点的页类型不符",
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::page::PageType;

    fn rid(p: u32, s: u16) -> Rid {
        Rid {
            page_id: p,
            slot_id: s,
        }
    }

    #[test]
    fn entry_roundtrip() {
        let bytes = encode_entry(b"\x01abcd", rid(7, 3)).unwrap();
        assert_eq!(bytes.len(), 2 + 5 + 6);
        let (key, got) = decode_entry(&bytes).unwrap();
        assert_eq!(key, b"\x01abcd");
        assert_eq!(got, rid(7, 3));
    }

    #[test]
    fn internal_entry_roundtrip() {
        let bytes = encode_internal(b"\x04hi\x00", rid(2, 1), 99).unwrap();
        let (key, got, child) = decode_internal(&bytes).unwrap();
        assert_eq!(key, b"\x04hi\x00");
        assert_eq!(got, rid(2, 1));
        assert_eq!(child, 99);
    }

    #[test]
    fn truncated_entries_are_rejected() {
        let bytes = encode_entry(b"key", rid(1, 2)).unwrap();
        for cut in 0..bytes.len() {
            assert!(decode_entry(&bytes[..cut]).is_err(), "截断 {cut} 应报错");
        }
    }

    #[test]
    fn ordering_is_key_then_rid() {
        let a = encode_entry(b"aa", rid(1, 1)).unwrap();
        let b = encode_entry(b"aa", rid(1, 2)).unwrap();
        let c = encode_entry(b"ab", rid(1, 1)).unwrap();
        assert_eq!(cmp_entry(&a, &b), Ordering::Less);
        assert_eq!(cmp_entry(&b, &c), Ordering::Less);
        assert_eq!(cmp_entry(&a, &a), Ordering::Equal);
    }

    #[test]
    fn lower_bound_and_find_child() {
        let mut page = Page::new(PageType::BtreeLeaf);
        for (i, key) in [b"a", b"c", b"e"].iter().enumerate() {
            let e = encode_entry(*key, rid(1, i as u16)).unwrap();
            page.insert_record_at(i as u16, &e).unwrap();
        }
        assert_eq!(
            leaf_lower_bound(&page, &encode_entry(b"a", rid(1, 0)).unwrap())
                .unwrap()
                .0,
            0
        );
        let (pos, exact) =
            leaf_lower_bound(&page, &encode_entry(b"d", rid(1, 0)).unwrap()).unwrap();
        assert_eq!((pos, exact), (2, false));
        let (pos, exact) =
            leaf_lower_bound(&page, &encode_entry(b"e", rid(1, 2)).unwrap()).unwrap();
        assert_eq!((pos, exact), (2, true));

        let mut internal = Page::new(PageType::BtreeInternal);
        internal
            .insert_record_at(0, &encode_internal(b"", MIN_RID, 10).unwrap())
            .unwrap();
        internal
            .insert_record_at(1, &encode_internal(b"c", rid(1, 0), 20).unwrap())
            .unwrap();
        internal
            .insert_record_at(2, &encode_internal(b"f", rid(1, 0), 30).unwrap())
            .unwrap();

        // 用 (key, MIN_RID) 探测 = 「这个 key 的最早一条可能在哪」。
        // 分隔键是 (c, rid(1,0))，比 (c, MIN) 大，所以 key=c 的探测要落到左子节点。
        let probe = |k: &[u8]| find_child(&internal, &encode_entry(k, MIN_RID).unwrap()).unwrap();
        assert_eq!(probe(b"a"), 0);
        assert_eq!(probe(b"c"), 0);
        assert_eq!(probe(b"d"), 1);
        assert_eq!(probe(b"z"), 2);
        // 带 rid 的精确条目：(c, rid 1,5) 已经越过分隔键 (c, rid 1,0)，应去右子节点
        let exact = encode_entry(b"c", rid(1, 5)).unwrap();
        assert_eq!(find_child(&internal, &exact).unwrap(), 1);
        assert_eq!(child_at(&internal, 2).unwrap(), 30);
    }

    #[test]
    fn insert_and_remove_at_keep_order() {
        let mut page = Page::new(PageType::BtreeLeaf);
        for (i, key) in [b"b", b"d", b"f"].iter().enumerate() {
            page.insert_record_at(i as u16, &encode_entry(*key, rid(1, 0)).unwrap())
                .unwrap();
        }
        page.insert_record_at(1, &encode_entry(b"c", rid(1, 0)).unwrap())
            .unwrap();
        let keys: Vec<Vec<u8>> = (0..page.slot_count())
            .map(|i| {
                decode_entry(page.get_record(i).unwrap())
                    .unwrap()
                    .0
                    .to_vec()
            })
            .collect();
        assert_eq!(
            keys,
            vec![b"b".to_vec(), b"c".to_vec(), b"d".to_vec(), b"f".to_vec()]
        );

        page.remove_record_at(1).unwrap();
        let keys: Vec<Vec<u8>> = (0..page.slot_count())
            .map(|i| {
                decode_entry(page.get_record(i).unwrap())
                    .unwrap()
                    .0
                    .to_vec()
            })
            .collect();
        assert_eq!(keys, vec![b"b".to_vec(), b"d".to_vec(), b"f".to_vec()]);
        // 删除后必须回收空间，否则页会提前「满」（3 条 9B 条目 + 3 个 8B 槽 = 51B）
        assert_eq!(page.free_bytes(), 4096 - 32 - 51);
    }
}
