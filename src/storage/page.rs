//! 页结构与 slotted page 管理（DESIGN §3.3–§3.5）。
//!
//! 布局：
//! ```text
//! 0                                                            4096
//! +------------------+---------------------+--------------------+
//! | Page Header 32B  | slot[0..n] (8B/个)  | free |  records ↓  |
//! +------------------+---------------------+--------------------+
//! ```
//!
//! 不变量（每次 `seal()` 重新计算并写入，`verify()` 校验）：
//! 1. `slot_array_end == 32 + slot_count * 8`
//! 2. `free_bytes == min_record_offset - slot_array_end`
//! 3. 每个非空槽满足 `32 <= offset` 且 `offset + len <= 4096`
//! 4. `checksum == CRC32C(page[0..12] ‖ 0u32 ‖ page[16..])`
//!
//! 硬约束：`compact()` **绝不改变 slot 序号**。RID = (page_id, slot_id) 是二级索引
//! 的唯一锚点，一旦搬移了 slot 语义，所有索引条目立即失效。

use crate::common::consts::{PAGE_HEADER_SIZE, PAGE_SIZE, SLOT_SIZE};
use crate::common::crc32c::Crc32c;
use crate::common::error::{DbError, Result};

pub const HDR_TYPE: usize = 0;
pub const HDR_FLAGS: usize = 1;
pub const HDR_SLOT_COUNT: usize = 2;
pub const HDR_SLOT_END: usize = 4;
pub const HDR_FREE_BYTES: usize = 6;
pub const HDR_PAGE_LSN: usize = 8;
pub const HDR_CHECKSUM: usize = 12;
pub const HDR_NEXT_PAGE: usize = 16;

/// 用于「页号未知」的错误场景（如从裸字节解析时）。
pub const UNKNOWN_PAGE: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum PageType {
    Meta = 1,
    Heap = 2,
    BtreeInternal = 3,
    BtreeLeaf = 4,
    Free = 5,
    /// B+Tree 的锚点页：只有一条记录 `root_page u32 ‖ height u16`。
    ///
    /// 存在的理由：root 会在分裂时改变，而「root 是谁」本身必须原子地持久化。
    /// 塞进 META 需要改 META 布局（且 META 只有一份，多索引就冲突）；独立锚点页
    /// 让「换根」退化成一次定长记录覆盖，单条 WAL 记录即可。
    BtreeRoot = 6,
}

impl PageType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            1 => Some(PageType::Meta),
            2 => Some(PageType::Heap),
            3 => Some(PageType::BtreeInternal),
            4 => Some(PageType::BtreeLeaf),
            5 => Some(PageType::Free),
            6 => Some(PageType::BtreeRoot),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            PageType::Meta => "META",
            PageType::Heap => "HEAP",
            PageType::BtreeInternal => "BTREE_INTERNAL",
            PageType::BtreeLeaf => "BTREE_LEAF",
            PageType::Free => "FREE",
            PageType::BtreeRoot => "BTREE_ROOT",
        }
    }

    pub fn is_btree(self) -> bool {
        matches!(
            self,
            PageType::BtreeLeaf | PageType::BtreeInternal | PageType::BtreeRoot
        )
    }
}

/// 槽描述（8 字节，DESIGN §3.5）。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Slot {
    pub offset: u16,
    pub len: u16,
    pub flags: u16,
}

impl Slot {
    pub const FLAG_DELETED: u16 = 0x0001;

    pub fn is_deleted(self) -> bool {
        self.flags & Self::FLAG_DELETED != 0
    }

    pub fn is_empty(self) -> bool {
        self.len == 0
    }
}

pub struct Page {
    data: Box<[u8; PAGE_SIZE]>,
}

/// 整页克隆（4KB 拷贝）。写回脏页与「先取副本再操作」的场景使用。
impl Clone for Page {
    fn clone(&self) -> Self {
        Page {
            data: self.data.clone(),
        }
    }
}

impl std::fmt::Debug for Page {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Page")
            .field("type", &PageType::from_u8(self.data[HDR_TYPE]))
            .field("slot_count", &self.slot_count())
            .field("free_bytes", &self.free_bytes())
            .field("page_lsn", &self.page_lsn())
            .field("next_page", &self.next_page())
            .finish()
    }
}

impl Page {
    /// 新建一个已初始化的页（页头 + 校验和就绪）。
    pub fn new(page_type: PageType) -> Self {
        let mut page = Page {
            data: Box::new([0u8; PAGE_SIZE]),
        };
        page.init(page_type);
        page
    }

    /// 就地重置为指定类型（回收空闲页时复用）。
    pub fn init(&mut self, page_type: PageType) {
        self.data.fill(0);
        self.data[HDR_TYPE] = page_type as u8;
        self.put_u16(HDR_SLOT_COUNT, 0);
        self.put_u32(HDR_PAGE_LSN, 0);
        self.put_u32(HDR_NEXT_PAGE, 0);
        self.seal();
    }

    /// 从裸字节解析并校验。任何结构问题都返回 `Corruption`，不做静默修复。
    pub fn from_bytes(page_id: u32, bytes: &[u8]) -> Result<Self> {
        if bytes.len() != PAGE_SIZE {
            return Err(DbError::Corruption {
                page_id,
                reason: "页长度不是 4096 字节",
            });
        }
        let mut data = Box::new([0u8; PAGE_SIZE]);
        data.copy_from_slice(bytes);
        let page = Page { data };
        page.verify(page_id)?;
        Ok(page)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.data[..]
    }

    /// 直接访问底层字节。仅限 `pager` 组装 META 页与 WAL 重放使用。
    /// 调用方修改后**必须**调用 `reseal()`。
    pub fn raw_bytes_mut(&mut self) -> &mut [u8] {
        &mut self.data[..]
    }

    /// 重算 `slot_array_end` / `free_bytes` / `checksum` 并写回。
    pub fn reseal(&mut self) {
        self.seal();
    }

    // ---------- 页头访问 ----------

    pub fn page_type(&self) -> Result<PageType> {
        PageType::from_u8(self.data[HDR_TYPE]).ok_or(DbError::Corruption {
            page_id: UNKNOWN_PAGE,
            reason: "非法的页类型",
        })
    }

    pub fn set_page_type(&mut self, page_type: PageType) {
        self.data[HDR_TYPE] = page_type as u8;
        self.seal();
    }

    pub fn slot_count(&self) -> u16 {
        self.get_u16(HDR_SLOT_COUNT)
    }

    pub fn free_bytes(&self) -> usize {
        self.get_u16(HDR_FREE_BYTES) as usize
    }

    pub fn page_lsn(&self) -> u32 {
        self.get_u32(HDR_PAGE_LSN)
    }

    /// 修改 LSN 会改变校验和，必须重新 seal（DESIGN §5.2 规则 3 依赖此字段）。
    pub fn set_page_lsn(&mut self, lsn: u32) {
        self.put_u32(HDR_PAGE_LSN, lsn);
        self.seal();
    }

    pub fn next_page(&self) -> u32 {
        self.get_u32(HDR_NEXT_PAGE)
    }

    pub fn set_next_page(&mut self, pid: u32) {
        self.put_u32(HDR_NEXT_PAGE, pid);
        self.seal();
    }

    pub fn checksum(&self) -> u32 {
        self.get_u32(HDR_CHECKSUM)
    }

    // ---------- 记录访问 ----------

    pub fn slot(&self, slot_id: u16) -> Slot {
        let base = PAGE_HEADER_SIZE + slot_id as usize * SLOT_SIZE;
        Slot {
            offset: self.get_u16(base),
            len: self.get_u16(base + 2),
            flags: self.get_u16(base + 4),
        }
    }

    pub fn get_record(&self, slot_id: u16) -> Option<&[u8]> {
        if slot_id >= self.slot_count() {
            return None;
        }
        let slot = self.slot(slot_id);
        if slot.is_empty() {
            return None;
        }
        let start = slot.offset as usize;
        let end = start + slot.len as usize;
        if end > PAGE_SIZE {
            return None;
        }
        Some(&self.data[start..end])
    }

    /// 遍历所有非空槽（含已删除标记的记录，MVCC 下它们对旧快照仍可见）。
    pub fn records(&self) -> Vec<(u16, &[u8])> {
        let mut out = Vec::with_capacity(self.slot_count() as usize);
        for i in 0..self.slot_count() {
            if let Some(rec) = self.get_record(i) {
                out.push((i, rec));
            }
        }
        out
    }

    pub fn is_deleted(&self, slot_id: u16) -> bool {
        slot_id < self.slot_count() && self.slot(slot_id).is_deleted()
    }

    /// 这条记录能否放进本页（不改变任何字节）。
    ///
    /// 存在意义：WAL 要求「先写日志再改页」，而日志里必须带 slot_id。
    /// 上层先用 `can_fit` 判定，再 `slot_count()` 得到将要分配的槽号，
    /// 于是「记录 -> 槽号」在真正写入之前就是确定的。
    pub fn can_fit(&self, len: usize) -> bool {
        if len == 0 {
            return false;
        }
        let need = len + SLOT_SIZE;
        if self.free_bytes() < need {
            return false;
        }
        let min_off = self.min_record_offset();
        let slot_end_after = PAGE_HEADER_SIZE + (self.slot_count() as usize + 1) * SLOT_SIZE;
        min_off >= slot_end_after + len
    }

    /// 追加一条记录，返回 slot_id。空间不足返回 `PageFull`（由 heap 层决定换页或分裂）。
    pub fn insert_record(&mut self, record: &[u8]) -> Result<u16> {
        if record.is_empty() {
            return Err(DbError::Internal("记录不能为空"));
        }
        if !self.can_fit(record.len()) {
            return Err(DbError::PageFull);
        }

        let slot_id = self.slot_count();
        let min_off = self.min_record_offset();
        let offset = min_off - record.len();
        self.data[offset..offset + record.len()].copy_from_slice(record);
        self.write_slot(
            slot_id,
            Slot {
                offset: offset as u16,
                len: record.len() as u16,
                flags: 0,
            },
        );
        self.put_u16(HDR_SLOT_COUNT, slot_id + 1);
        self.seal();
        Ok(slot_id)
    }

    /// 在**任意槽位**插入一条记录（B+Tree 节点必须保持有序，只能这样插）。
    ///
    /// 记录体仍然放在页尾（物理顺序无关紧要），只有槽数组需要整体后移一格。
    /// 槽序号在这里会被重新编号，所以**这个方法只能用于 B+Tree 页**——
    /// 堆表的 RID=(page_id, slot_id) 是二级索引锚点，禁止这样搬动。
    pub fn insert_record_at(&mut self, pos: u16, record: &[u8]) -> Result<()> {
        if record.is_empty() {
            return Err(DbError::Internal("记录不能为空"));
        }
        let count = self.slot_count();
        if pos > count {
            return Err(DbError::Internal("插入位置超过 slot_count"));
        }
        if !self.can_fit(record.len()) {
            return Err(DbError::PageFull);
        }

        // **先放记录，再挪槽**。
        //
        // 反过来会有一个隐蔽的坑：槽数组后移一格后，原来最后一格的槽会落在
        // 索引 `count` 处，而 `min_record_offset()` 只扫 `0..slot_count`（此时
        // 计数还没加 1），于是它算出的「最小记录偏移」会把那条最靠左的记录漏掉，
        // 新记录随即被写到那条记录头上——整页数据静默损坏，checksum 还是合法的。
        let offset = self.min_record_offset() - record.len();
        self.data[offset..offset + record.len()].copy_from_slice(record);

        // 把 [pos, count) 的槽整体后移一格。`can_fit` 已保证这一格不会盖到记录区。
        let slot_start = PAGE_HEADER_SIZE + pos as usize * SLOT_SIZE;
        let moved = (count - pos) as usize * SLOT_SIZE;
        if moved > 0 {
            self.data
                .copy_within(slot_start..slot_start + moved, slot_start + SLOT_SIZE);
        }

        self.write_slot(
            pos,
            Slot {
                offset: offset as u16,
                len: record.len() as u16,
                flags: 0,
            },
        );
        self.put_u16(HDR_SLOT_COUNT, count + 1);
        self.seal();
        Ok(())
    }

    /// 删除**任意槽位**（连同其记录体），后续槽前移一格。
    ///
    /// 与 `delete_record` 的区别：这里是物理删除 + 立即压缩回收，B+Tree 用得到；
    /// 堆表的删除必须保留 tombstone 供 MVCC 使用，绝不能调用这个方法。
    pub fn remove_record_at(&mut self, pos: u16) -> Result<()> {
        let count = self.slot_count();
        if pos >= count {
            return Err(DbError::Internal("删除位置越界"));
        }
        let slot_start = PAGE_HEADER_SIZE + pos as usize * SLOT_SIZE;
        let moved = (count - pos - 1) as usize * SLOT_SIZE;
        if moved > 0 {
            self.data.copy_within(
                slot_start + SLOT_SIZE..slot_start + SLOT_SIZE + moved,
                slot_start,
            );
        }
        let last = PAGE_HEADER_SIZE + (count as usize - 1) * SLOT_SIZE;
        self.data[last..last + SLOT_SIZE].fill(0);
        self.put_u16(HDR_SLOT_COUNT, count - 1);
        // 不压缩的话，删掉的记录体会永久占位，页会比实际需要更早「满」。
        self.compact()
    }

    /// 把记录写到指定槽位，供 WAL redo 使用。
    ///
    /// 语义：「让 slot_id 这一格的内容等于 record」。三种情况都覆盖：
    /// - `slot_id == slot_count`：追加（与正常插入路径一致，正常重放走的就是这条）；
    /// - 槽存在且为空（曾被 `reclaim_tombstones` 清空）：直接放到页尾；
    /// - 槽存在且有内容：原地覆盖或搬移。
    ///
    /// 之所以不能直接用 `insert_record`：重放时页可能已经包含该槽（页写回了一部分
    /// 但 page_lsn 落后的极端情况），追加会造成槽号错位，RID 全部失效。
    pub fn put_record_at(&mut self, slot_id: u16, record: &[u8]) -> Result<()> {
        if record.is_empty() {
            return Err(DbError::Internal("记录不能为空"));
        }
        let count = self.slot_count();
        if slot_id > count {
            return Err(DbError::Corruption {
                page_id: UNKNOWN_PAGE,
                reason: "redo 目标槽号超过 slot_count",
            });
        }
        if slot_id == count {
            let got = self.insert_record(record)?;
            debug_assert_eq!(got, slot_id);
            return Ok(());
        }

        let slot = self.slot(slot_id);
        if !slot.is_empty() {
            return self.update_record(slot_id, record);
        }

        // 空槽：镜像 insert_record 的放置逻辑，但不再检查槽数组增长（槽已存在）
        if self.free_bytes() < record.len() {
            return Err(DbError::PageFull);
        }
        let min_off = self.min_record_offset();
        let slot_end = PAGE_HEADER_SIZE + count as usize * SLOT_SIZE;
        if min_off < slot_end + record.len() {
            return Err(DbError::PageFull);
        }
        let offset = min_off - record.len();
        self.data[offset..offset + record.len()].copy_from_slice(record);
        self.write_slot(
            slot_id,
            Slot {
                offset: offset as u16,
                len: record.len() as u16,
                flags: slot.flags,
            },
        );
        self.seal();
        Ok(())
    }

    /// 原地覆盖或搬移到页尾。slot_id 保持不变（RID 稳定性）。
    pub fn update_record(&mut self, slot_id: u16, record: &[u8]) -> Result<()> {
        if record.is_empty() {
            return Err(DbError::Internal("记录不能为空"));
        }
        if slot_id >= self.slot_count() {
            return Err(DbError::Internal("slot_id 越界"));
        }

        let old = self.slot(slot_id);
        if old.len as usize >= record.len() {
            let offset = old.offset as usize;
            self.data[offset..offset + record.len()].copy_from_slice(record);
            self.data[offset + record.len()..offset + old.len as usize].fill(0);
            self.write_slot(
                slot_id,
                Slot {
                    offset: old.offset,
                    len: record.len() as u16,
                    flags: old.flags,
                },
            );
            self.seal();
            return Ok(());
        }

        // 变长扩容：先压缩回收碎片，再尝试放到页尾。
        self.compact()?;
        let old = self.slot(slot_id);
        self.write_slot(
            slot_id,
            Slot {
                offset: 0,
                len: 0,
                flags: old.flags,
            },
        );
        self.seal();

        if self.free_bytes() < record.len() {
            // 回滚到「保留原记录」的状态，交由上层换页处理。
            self.write_slot(slot_id, old);
            self.seal();
            return Err(DbError::PageFull);
        }

        let offset = self.min_record_offset() - record.len();
        self.data[offset..offset + record.len()].copy_from_slice(record);
        self.write_slot(
            slot_id,
            Slot {
                offset: offset as u16,
                len: record.len() as u16,
                flags: old.flags,
            },
        );
        self.seal();
        Ok(())
    }

    /// 打删除标记（tombstone），不回收空间——旧版本可能仍对快照可见。
    pub fn delete_record(&mut self, slot_id: u16) -> Result<()> {
        if slot_id >= self.slot_count() {
            return Err(DbError::Internal("slot_id 越界"));
        }
        let mut slot = self.slot(slot_id);
        slot.flags |= Slot::FLAG_DELETED;
        self.write_slot(slot_id, slot);
        self.seal();
        Ok(())
    }

    /// 物理回收所有 tombstone 的空间（调用方必须保证无快照需要这些版本，
    /// 且对应的二级索引条目已被删除）。槽位保留为空位，序号不变。
    pub fn reclaim_tombstones(&mut self) -> Result<usize> {
        let mut reclaimed = 0usize;
        for i in 0..self.slot_count() {
            let slot = self.slot(i);
            if slot.is_deleted() && !slot.is_empty() {
                reclaimed += slot.len as usize;
                self.write_slot(
                    i,
                    Slot {
                        offset: 0,
                        len: 0,
                        flags: slot.flags,
                    },
                );
            }
        }
        if reclaimed > 0 {
            self.seal();
        }
        Ok(reclaimed)
    }

    /// 页内压缩：把记录紧密排到页尾，回收碎片。**slot 序号绝对不变。**
    pub fn compact(&mut self) -> Result<()> {
        let count = self.slot_count() as usize;
        let mut copies: Vec<(usize, Vec<u8>, Slot)> = Vec::with_capacity(count);
        for i in 0..count {
            let slot = self.slot(i as u16);
            if slot.is_empty() {
                copies.push((i, Vec::new(), slot));
                continue;
            }
            let start = slot.offset as usize;
            let end = start + slot.len as usize;
            if start < PAGE_HEADER_SIZE || end > PAGE_SIZE {
                return Err(DbError::Corruption {
                    page_id: UNKNOWN_PAGE,
                    reason: "槽指向的区域越界",
                });
            }
            copies.push((i, self.data[start..end].to_vec(), slot));
        }

        // 槽数组与记录区一起清零，随后按原序号重建。
        self.data[PAGE_HEADER_SIZE..].fill(0);
        let mut cursor = PAGE_SIZE;
        for (i, bytes, slot) in copies {
            if bytes.is_empty() {
                self.write_slot(
                    i as u16,
                    Slot {
                        offset: 0,
                        len: 0,
                        flags: slot.flags,
                    },
                );
                continue;
            }
            cursor -= bytes.len();
            self.data[cursor..cursor + bytes.len()].copy_from_slice(&bytes);
            self.write_slot(
                i as u16,
                Slot {
                    offset: cursor as u16,
                    len: bytes.len() as u16,
                    flags: slot.flags,
                },
            );
        }
        self.seal();
        Ok(())
    }

    // ---------- 校验 ----------

    pub fn verify(&self, page_id: u32) -> Result<()> {
        if PageType::from_u8(self.data[HDR_TYPE]).is_none() {
            return Err(DbError::Corruption {
                page_id,
                reason: "非法的页类型",
            });
        }

        let expected = Self::calc_checksum(&self.data[..]);
        let stored = self.get_u32(HDR_CHECKSUM);
        if expected != stored {
            return Err(DbError::Corruption {
                page_id,
                reason: "校验和不匹配（页内容已被破坏）",
            });
        }

        let slot_count = self.slot_count();
        let slot_end = self.get_u16(HDR_SLOT_END) as usize;
        let expect_end = PAGE_HEADER_SIZE + slot_count as usize * SLOT_SIZE;
        if slot_end != expect_end || expect_end > PAGE_SIZE {
            return Err(DbError::Corruption {
                page_id,
                reason: "slot_array_end 与 slot_count 不一致",
            });
        }

        for i in 0..slot_count {
            let slot = self.slot(i);
            if slot.is_empty() {
                continue;
            }
            let start = slot.offset as usize;
            let end = start + slot.len as usize;
            if start < slot_end || end > PAGE_SIZE {
                return Err(DbError::Corruption {
                    page_id,
                    reason: "槽指向的区域越界或与槽数组重叠",
                });
            }
        }
        Ok(())
    }

    // ---------- 内部工具 ----------

    fn seal(&mut self) {
        let slot_count = self.slot_count() as usize;
        let slot_end = PAGE_HEADER_SIZE + slot_count * SLOT_SIZE;
        self.put_u16(HDR_SLOT_END, slot_end as u16);

        let min_off = self.min_record_offset();
        self.put_u16(HDR_FREE_BYTES, (min_off - slot_end) as u16);

        let checksum = Self::calc_checksum(&self.data[..]);
        self.put_u32(HDR_CHECKSUM, checksum);
    }

    fn calc_checksum(data: &[u8]) -> u32 {
        let mut c = Crc32c::new();
        c.update(&data[..HDR_CHECKSUM]);
        c.update(&[0u8; 4]);
        c.update(&data[HDR_NEXT_PAGE..]);
        c.finish()
    }

    /// 最小的记录起始偏移；无记录时返回 PAGE_SIZE。
    fn min_record_offset(&self) -> usize {
        let mut min = PAGE_SIZE;
        for i in 0..self.slot_count() {
            let slot = self.slot(i);
            if slot.is_empty() {
                continue;
            }
            let off = slot.offset as usize;
            if off < min {
                min = off;
            }
        }
        min
    }

    fn write_slot(&mut self, slot_id: u16, slot: Slot) {
        let base = PAGE_HEADER_SIZE + slot_id as usize * SLOT_SIZE;
        self.put_u16(base, slot.offset);
        self.put_u16(base + 2, slot.len);
        self.put_u16(base + 4, slot.flags);
        // base+6 保留位保持 0
    }

    fn get_u16(&self, offset: usize) -> u16 {
        u16::from_le_bytes([self.data[offset], self.data[offset + 1]])
    }

    fn put_u16(&mut self, offset: usize, value: u16) {
        self.data[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn get_u32(&self, offset: usize) -> u32 {
        u32::from_le_bytes([
            self.data[offset],
            self.data[offset + 1],
            self.data[offset + 2],
            self.data[offset + 3],
        ])
    }

    fn put_u32(&mut self, offset: usize, value: u32) {
        self.data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(n: usize) -> Vec<u8> {
        (0..n).map(|i| (i % 251) as u8 | 0x40).collect()
    }

    #[test]
    fn new_page_header_is_consistent() {
        let page = Page::new(PageType::Heap);
        assert_eq!(page.page_type().unwrap(), PageType::Heap);
        assert_eq!(page.slot_count(), 0);
        assert_eq!(page.free_bytes(), PAGE_SIZE - PAGE_HEADER_SIZE);
        page.verify(1).unwrap();
    }

    #[test]
    fn insert_and_read_back() {
        let mut page = Page::new(PageType::Heap);
        let a = page.insert_record(b"hello").unwrap();
        let b = page.insert_record(b"world!!").unwrap();
        assert_eq!(a, 0);
        assert_eq!(b, 1);
        assert_eq!(page.get_record(a).unwrap(), b"hello");
        assert_eq!(page.get_record(b).unwrap(), b"world!!");
        assert_eq!(
            page.free_bytes(),
            PAGE_SIZE - PAGE_HEADER_SIZE - 2 * SLOT_SIZE - 12
        );
        page.verify(1).unwrap();
    }

    #[test]
    fn update_smaller_in_place_keeps_offset() {
        let mut page = Page::new(PageType::Heap);
        let s = page.insert_record(&rec(100)).unwrap();
        let before = page.slot(s).offset;
        page.update_record(s, &rec(60)).unwrap();
        assert_eq!(page.slot(s).offset, before);
        assert_eq!(page.get_record(s).unwrap(), &rec(60)[..]);
        page.verify(1).unwrap();
    }

    #[test]
    fn update_larger_relocates_but_keeps_slot_id() {
        let mut page = Page::new(PageType::Heap);
        let s0 = page.insert_record(&rec(50)).unwrap();
        let s1 = page.insert_record(&rec(100)).unwrap();
        page.update_record(s0, &rec(120)).unwrap();
        assert_eq!(page.slot_count(), 2);
        assert_eq!(page.get_record(s0).unwrap(), &rec(120)[..]);
        assert_eq!(page.get_record(s1).unwrap(), &rec(100)[..]);
        page.verify(1).unwrap();
    }

    #[test]
    fn slot_ids_survive_compaction() {
        let mut page = Page::new(PageType::Heap);
        let mut ids = Vec::new();
        for n in [10usize, 200, 33, 500, 64] {
            ids.push((page.insert_record(&rec(n)).unwrap(), n));
        }
        // 制造碎片：删除中间两条，然后压缩
        page.delete_record(ids[1].0).unwrap();
        page.delete_record(ids[3].0).unwrap();
        page.compact().unwrap();
        for (id, n) in &ids {
            if *id == ids[1].0 || *id == ids[3].0 {
                continue;
            }
            assert_eq!(page.get_record(*id).unwrap(), &rec(*n)[..], "slot {id}");
        }
        assert!(page.is_deleted(ids[1].0));
        page.verify(1).unwrap();
    }

    #[test]
    fn reclaim_tombstones_frees_space() {
        let mut page = Page::new(PageType::Heap);
        let a = page.insert_record(&rec(300)).unwrap();
        let _b = page.insert_record(&rec(300)).unwrap();
        let free_before = page.free_bytes();
        page.delete_record(a).unwrap();
        page.reclaim_tombstones().unwrap();
        page.compact().unwrap();
        assert!(page.free_bytes() > free_before);
        assert!(page.get_record(a).is_none());
        page.verify(1).unwrap();
    }

    #[test]
    fn page_full_is_reported() {
        let mut page = Page::new(PageType::Heap);
        let chunk = rec(1000);
        let mut count = 0;
        loop {
            match page.insert_record(&chunk) {
                Ok(_) => count += 1,
                Err(DbError::PageFull) => break,
                Err(e) => panic!("意外错误: {e}"),
            }
            assert!(count < 10, "填充循环异常");
        }
        assert!(
            count >= 3,
            "4096 页应至少容纳 3 条 1000B 记录，实际 {count}"
        );
        page.verify(1).unwrap();
    }

    #[test]
    fn corrupted_checksum_is_detected() {
        let mut page = Page::new(PageType::Heap);
        page.insert_record(b"important data").unwrap();
        let mut bytes = page.as_bytes().to_vec();
        bytes[100] ^= 0xFF;
        let err = Page::from_bytes(7, &bytes).unwrap_err();
        match err {
            DbError::Corruption { page_id, .. } => assert_eq!(page_id, 7),
            other => panic!("期望 Corruption，实际 {other}"),
        }
    }

    #[test]
    fn wrong_length_is_rejected() {
        assert!(Page::from_bytes(1, &[0u8; 100]).is_err());
    }

    #[test]
    fn lsn_roundtrip_keeps_page_valid() {
        let mut page = Page::new(PageType::BtreeLeaf);
        page.set_page_lsn(0xDEAD_BEEF);
        assert_eq!(page.page_lsn(), 0xDEAD_BEEF);
        page.verify(1).unwrap();
        let bytes = page.as_bytes().to_vec();
        let parsed = Page::from_bytes(1, &bytes).unwrap();
        assert_eq!(parsed.page_lsn(), 0xDEAD_BEEF);
    }

    #[test]
    fn empty_record_rejected() {
        let mut page = Page::new(PageType::Heap);
        assert!(page.insert_record(b"").is_err());
    }
}
