//! B+Tree 主体：查询、插入（自顶向下分裂）、删除（摘空节点）、范围扫描。
//!
//! # 为什么不走「先插爆再分裂」
//!
//! 插入时沿路径下降，**在进入某个子节点之前**就判断它是否装不下：
//!
//! - 叶子：`!can_fit(entry)`
//! - 内部：`free_bytes < NODE_RESERVE`
//!
//! 装不下就先分裂它、把分隔键插回当前节点，再决定往哪边走。这样「把分隔键插回父节点」
//! 永远不会失败，不需要「临时超页再补救」的分支，也就不存在那一刻的页内布局不合法。
//!
//! # 分裂与崩溃恢复
//! 分裂先分配新页，再准备左页、右页、父节点（根分裂还包含锚点页）的完整镜像，
//! 用一条 WAL 记录提交结构变化。这样恢复时不会出现部分分裂，事务 undo 也只撤销
//! 逻辑插入/删除，避免把拆分时搬运的已提交条目误认为新插入。

use std::cmp::Ordering;
use std::collections::HashSet;

use crate::btree::node;
use crate::common::consts::SLOT_SIZE;
use crate::common::error::{DbError, Result};
use crate::common::rid::Rid;
use crate::storage::buffer_pool::BufferPool;
use crate::storage::page::{Page, PageType};
use crate::wal::record::Payload;

/// 树高上限。超过它只可能是页链成环或分隔键写坏，直接报错比死循环好。
pub const MAX_HEIGHT: u16 = 16;

/// 锚点页里唯一一条记录：`root_page u32 ‖ height u16`。
const ANCHOR_RECORD_LEN: usize = 6;

#[derive(Clone, Copy, Debug)]
pub struct BTree {
    anchor: u32,
    /// 这棵树服务的索引号。写进每条节点日志记录，undo 才能凭它找到锚点页
    /// 把「插入过又回滚掉的条目」按逻辑删掉。
    index_id: i64,
}

/// 尚未写回的分裂结果。
struct Split {
    separator: Vec<u8>,
    right: u32,
    left_page: Page,
    right_page: Page,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TreeStats {
    pub height: u16,
    pub entries: u64,
    pub pages: u64,
    pub leaves: u64,
}

impl BTree {
    /// 建一棵空树：一个锚点页 + 一个空叶子。`index_id` 由 catalog 分配。
    pub fn create(pool: &BufferPool, index_id: i64) -> Result<Self> {
        let (anchor, guard) = pool.new_page(PageType::BtreeRoot)?;
        drop(guard);
        let (root, guard) = pool.new_page(PageType::BtreeLeaf)?;
        drop(guard);
        let tree = BTree { anchor, index_id };
        tree.write_anchor(pool, root, 1)?;
        Ok(tree)
    }

    /// 打开已有树。锚点页号必须由调用方（catalog）持久化。
    pub fn open(pool: &BufferPool, index_id: i64, anchor: u32) -> Result<Self> {
        let tree = BTree { anchor, index_id };
        tree.read_anchor(pool)?;
        Ok(tree)
    }

    pub fn anchor_page(&self) -> u32 {
        self.anchor
    }

    fn read_anchor(&self, pool: &BufferPool) -> Result<(u32, u16)> {
        let guard = pool.fetch(self.anchor)?;
        let page = guard.page();
        node::expect_type(&page, PageType::BtreeRoot, self.anchor)?;
        let bytes = page
            .get_record(0)
            .ok_or(DbError::Internal("锚点页为空（树没有根）"))?;
        if bytes.len() != ANCHOR_RECORD_LEN {
            return Err(DbError::Corruption {
                page_id: self.anchor,
                reason: "锚点记录长度不对",
            });
        }
        let root = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let height = u16::from_le_bytes([bytes[4], bytes[5]]);
        if root == 0 || height == 0 || height > MAX_HEIGHT {
            return Err(DbError::Corruption {
                page_id: self.anchor,
                reason: "锚点内容非法",
            });
        }
        Ok((root, height))
    }

    fn write_anchor(&self, pool: &BufferPool, root: u32, height: u16) -> Result<()> {
        node::replace_entry(pool, self.anchor, 0, &Self::anchor_bytes(root, height))
    }

    fn anchor_bytes(root: u32, height: u16) -> [u8; ANCHOR_RECORD_LEN] {
        let mut bytes = [0; ANCHOR_RECORD_LEN];
        bytes[..4].copy_from_slice(&root.to_le_bytes());
        bytes[4..].copy_from_slice(&height.to_le_bytes());
        bytes
    }

    pub fn height(&self, pool: &BufferPool) -> Result<u16> {
        Ok(self.read_anchor(pool)?.1)
    }

    /// 插入一条索引条目。已存在完全相同的 `(key, rid)` 时返回 `false`。
    pub fn insert(&self, pool: &BufferPool, key: &[u8], rid: Rid) -> Result<bool> {
        let entry = node::encode_entry(key, rid)?;
        let (mut root, mut height) = self.read_anchor(pool)?;

        // 根满则先长高。叶子根看「这条能不能放下」，内部根看「还留得住一个分隔键」。
        let root_needs_split = {
            let guard = pool.fetch(root)?;
            let page = guard.page();
            match page.page_type()? {
                PageType::BtreeLeaf => !page.can_fit(entry.len()),
                PageType::BtreeInternal => page.free_bytes() < node::NODE_RESERVE,
                _ => return Err(self.bad_page(root)),
            }
        };
        if root_needs_split {
            if height == MAX_HEIGHT {
                return Err(DbError::Unsupported("B+Tree 达到树高上限".into()));
            }
            let split = self.split_node(pool, root)?;
            let (new_root, guard) = pool.new_page(PageType::BtreeInternal)?;
            drop(guard);
            let leftmost = node::encode_internal(b"", node::MIN_RID, root)?;
            let mut root_page = Page::new(PageType::BtreeInternal);
            root_page.insert_record(&leftmost)?;
            root_page.insert_record(&split.separator)?;
            let mut anchor_page = self.copy_page(pool, self.anchor)?;
            anchor_page.put_record_at(0, &Self::anchor_bytes(new_root, height + 1))?;
            self.apply_structure(
                pool,
                vec![
                    (root, split.left_page),
                    (split.right, split.right_page),
                    (new_root, root_page),
                    (self.anchor, anchor_page),
                ],
            )?;
            root = new_root;
            height += 1;
        }

        // 自顶向下下降，遇到装不下的子节点就地分裂
        let mut page_id = root;
        let mut remaining = height;
        for _ in 0..MAX_HEIGHT {
            if remaining == 0 {
                return Err(DbError::Corruption {
                    page_id,
                    reason: "下降层数超过锚点记录的高度",
                });
            }
            remaining -= 1;
            let (idx, child) = {
                let guard = pool.fetch(page_id)?;
                let page = guard.page();
                let ty = page.page_type()?;
                if ty == PageType::BtreeLeaf {
                    break;
                }
                if ty != PageType::BtreeInternal {
                    return Err(self.bad_page(page_id));
                }
                let idx = node::find_child(&page, &entry)?;
                (idx, node::child_at(&page, idx)?)
            };

            let needs_split = {
                let guard = pool.fetch(child)?;
                let page = guard.page();
                match page.page_type()? {
                    PageType::BtreeLeaf => !page.can_fit(entry.len()),
                    PageType::BtreeInternal => page.free_bytes() < node::NODE_RESERVE,
                    _ => return Err(self.bad_page(child)),
                }
            };
            if !needs_split {
                page_id = child;
                continue;
            }

            let split = self.split_node(pool, child)?;
            // 当前节点的空间由「下降前的那次判断」保证：它要么是刚分裂过的根，
            // 要么进入它时 free_bytes >= NODE_RESERVE。
            let mut parent_page = self.copy_page(pool, page_id)?;
            parent_page.insert_record_at(idx + 1, &split.separator)?;
            let next = if node::cmp_entry(&entry, &split.separator) == Ordering::Less {
                child
            } else {
                split.right
            };
            self.apply_structure(
                pool,
                vec![
                    (child, split.left_page),
                    (split.right, split.right_page),
                    (page_id, parent_page),
                ],
            )?;
            page_id = next;
        }

        // 叶子里必然放得下：下降时已经把装不下的叶子都拆了
        let (pos, exact) = {
            let guard = pool.fetch(page_id)?;
            let page = guard.page();
            node::expect_type(&page, PageType::BtreeLeaf, page_id)?;
            node::leaf_lower_bound(&page, &entry)?
        };
        if exact {
            return Ok(false);
        }
        node::insert_entry_at(pool, self.index_id, page_id, pos, &entry)?;
        Ok(true)
    }

    /// 删除一条精确匹配的 `(key, rid)`。不存在时返回 `false`。
    pub fn delete(&self, pool: &BufferPool, key: &[u8], rid: Rid) -> Result<bool> {
        let entry = node::encode_entry(key, rid)?;
        let (root, height) = self.read_anchor(pool)?;
        let mut leaf = root;
        let mut path = Vec::with_capacity(height.saturating_sub(1) as usize);
        for _ in 1..height {
            let guard = pool.fetch(leaf)?;
            let page = guard.page();
            node::expect_type(&page, PageType::BtreeInternal, leaf)?;
            let idx = node::find_child(&page, &entry)?;
            path.push((leaf, idx, page.slot_count()));
            leaf = node::child_at(&page, idx)?;
        }
        let (pos, exact, count, next) = {
            let guard = pool.fetch(leaf)?;
            let page = guard.page();
            node::expect_type(&page, PageType::BtreeLeaf, leaf)?;
            let (pos, exact) = node::leaf_lower_bound(&page, &entry)?;
            (pos, exact, page.slot_count(), page.next_page())
        };
        if !exact {
            return Ok(false);
        }
        node::remove_entry_at(pool, self.index_id, leaf, pos)?;
        if count == 1 && !path.is_empty() {
            self.prune_empty_leaf(pool, leaf, next, &path)?;
        }
        Ok(true)
    }

    /// 摘除空子树时同时更新父节点和叶子前驱链。分裂与摘除的镜像均不参与 undo。
    /// 先删除逻辑条目，骤停在结构维护之前时，留下的空叶仍可正常查询、插入。
    fn prune_empty_leaf(
        &self,
        pool: &BufferPool,
        leaf: u32,
        next: u32,
        path: &[(u32, u16, u16)],
    ) -> Result<()> {
        let mut images = Vec::new();
        let mut retired = Vec::new();
        let branch = path.iter().rposition(|(_, _, count)| *count > 1);
        if let Some(branch) = branch {
            let (parent, idx, _) = path[branch];
            let mut page = self.copy_page(pool, parent)?;
            let removed = node::entry_at(&page, idx)?.to_vec();
            page.remove_record_at(idx)?;
            // 最左子节点继承被摘除节点的下界，未来较小的键仍能正确路由。
            if idx == 0 {
                let (key, rid) = node::entry_head(&removed)?;
                let child = node::child_at(&page, 0)?;
                page.remove_record_at(0)?;
                page.insert_record_at(0, &node::encode_internal(key, rid, child)?)?;
            }
            if branch == 0 && page.slot_count() == 1 {
                // 根只剩一个子节点，沿单子节点链继续降高。
                let mut child = node::child_at(&page, 0)?;
                let mut height = path.len() as u16;
                retired.push(parent);
                while height > 1 {
                    let page = self.copy_page(pool, child)?;
                    node::expect_type(&page, PageType::BtreeInternal, child)?;
                    if page.slot_count() != 1 {
                        break;
                    }
                    retired.push(child);
                    child = node::child_at(&page, 0)?;
                    height -= 1;
                }
                let mut anchor = self.copy_page(pool, self.anchor)?;
                anchor.put_record_at(0, &Self::anchor_bytes(child, height))?;
                images.push((self.anchor, anchor));
            } else {
                images.push((parent, page));
            }
            // 向上找最近拥有左兄弟的祖先，再向下取该子树的最右叶子。
            if let Some(at) = path.iter().rposition(|(_, idx, _)| *idx > 0) {
                let (parent, idx, _) = path[at];
                let mut prev = node::child_at(&self.copy_page(pool, parent)?, idx - 1)?;
                for _ in at + 1..path.len() {
                    let page = self.copy_page(pool, prev)?;
                    node::expect_type(&page, PageType::BtreeInternal, prev)?;
                    let last = page
                        .slot_count()
                        .checked_sub(1)
                        .ok_or(DbError::Corruption {
                            page_id: prev,
                            reason: "内部节点没有子节点",
                        })?;
                    prev = node::child_at(&page, last)?;
                }
                let mut predecessor = self.copy_page(pool, prev)?;
                node::expect_type(&predecessor, PageType::BtreeLeaf, prev)?;
                predecessor.set_next_page(next);
                images.push((prev, predecessor));
            }
            retired.extend(path[branch + 1..].iter().map(|(id, _, _)| *id));
            retired.push(leaf);
        } else {
            // 整棵树只剩这片空叶，直接将其作为根，回收原内部链路。
            let mut anchor = self.copy_page(pool, self.anchor)?;
            anchor.put_record_at(0, &Self::anchor_bytes(leaf, 1))?;
            images.push((self.anchor, anchor));
            retired.extend(path.iter().map(|(id, _, _)| *id));
        }
        self.apply_structure(pool, images)?;
        for id in retired {
            pool.free_page(id)?;
        }
        Ok(())
    }

    /// 精确查找某个 key 的全部 RID（按 RID 升序）。
    pub fn get(&self, pool: &BufferPool, key: &[u8]) -> Result<Vec<Rid>> {
        let probe = node::encode_entry(key, node::MIN_RID)?;
        let mut page_id = self.find_leaf(pool, &probe)?;
        let mut out = Vec::new();
        let mut hops = 0usize;
        loop {
            let guard = pool.fetch(page_id)?;
            let page = guard.page();
            node::expect_type(&page, PageType::BtreeLeaf, page_id)?;
            let start = if hops == 0 {
                node::leaf_lower_bound(&page, &probe)?.0
            } else {
                0
            };
            for pos in start..page.slot_count() {
                let (k, rid) = node::decode_entry(node::entry_at(&page, pos)?)?;
                match k.cmp(key) {
                    Ordering::Less => continue,
                    Ordering::Equal => out.push(rid),
                    Ordering::Greater => return Ok(out),
                }
            }
            // 同一 key 的条目可能被分裂切到相邻两个叶子（分隔键带 rid，恰好把一个 key
            // 的条目分到了两侧），所以本页没看到更大的 key 就必须继续沿链找。
            let next = page.next_page();
            if next == 0 {
                return Ok(out);
            }
            hops += 1;
            if hops >= pool.page_count() as usize {
                return Err(DbError::Corruption {
                    page_id,
                    reason: "叶子链成环",
                });
            }
            page_id = next;
        }
    }

    /// 范围扫描：`lower` 闭区间下界，`upper` 闭区间上界（`None` 表示无界）。
    ///
    /// 回调拿到 `(&key, rid)`。页帧在回调前就被释放，回调里可以安全地访问其它页
    /// （例如回表读堆页）——这是 M5 执行器「边走索引回表」的前提。
    pub fn scan<F>(
        &self,
        pool: &BufferPool,
        lower: Option<&[u8]>,
        upper: Option<&[u8]>,
        f: F,
    ) -> Result<usize>
    where
        F: FnMut(&[u8], Rid) -> Result<()>,
    {
        self.scan_impl(pool, lower, true, upper, true, f)
    }

    /// 半开区间扫描 `[lower, upper)`：上界**不含**。
    ///
    /// 为什么需要单独一个方法：执行器把「等值前缀」翻译成 `[整除前缀, 前缀的后继)`，
    /// 而「前缀的后继」本身可以是一个合法的键（例如 `Int(1)` 编码的后继就是
    /// `Int(2)` 的编码），闭区间上界会把下一段的第一条条目多放进来一行。
    pub fn scan_half_open<F>(
        &self,
        pool: &BufferPool,
        lower: Option<&[u8]>,
        upper: Option<&[u8]>,
        f: F,
    ) -> Result<usize>
    where
        F: FnMut(&[u8], Rid) -> Result<()>,
    {
        self.scan_impl(pool, lower, true, upper, false, f)
    }

    fn scan_impl<F>(
        &self,
        pool: &BufferPool,
        lower: Option<&[u8]>,
        lower_inc: bool,
        upper: Option<&[u8]>,
        upper_inc: bool,
        mut f: F,
    ) -> Result<usize>
    where
        F: FnMut(&[u8], Rid) -> Result<()>,
    {
        let probe = match lower {
            Some(k) => node::encode_entry(k, node::MIN_RID)?,
            None => node::encode_entry(b"", node::MIN_RID)?,
        };
        let mut page_id = self.find_leaf(pool, &probe)?;
        let mut visited = 0usize;
        let mut hops = 0usize;
        'outer: loop {
            // 一次复制 4KB 页，而非为每个索引键分配内存。回调执行时页帧已释放。
            let page = self.read_leaf(pool, page_id)?;
            let start = if hops == 0 {
                node::leaf_lower_bound(&page, &probe)?.0
            } else {
                0
            };
            for pos in start..page.slot_count() {
                let (k, rid) = node::decode_entry(node::entry_at(&page, pos)?)?;
                if let Some(lo) = lower {
                    if k < lo || (!lower_inc && k == lo) {
                        continue;
                    }
                }
                if let Some(hi) = upper {
                    if k > hi || (!upper_inc && k == hi) {
                        break 'outer;
                    }
                }
                f(k, rid)?;
                visited += 1;
            }
            let next = page.next_page();
            if next == 0 {
                break;
            }
            hops += 1;
            if hops >= pool.page_count() as usize {
                return Err(DbError::Corruption {
                    page_id,
                    reason: "叶子链成环",
                });
            }
            page_id = next;
        }
        Ok(visited)
    }

    fn find_leaf(&self, pool: &BufferPool, probe: &[u8]) -> Result<u32> {
        let (root, height) = self.read_anchor(pool)?;
        let mut page_id = root;
        for _ in 0..height {
            let child = {
                let guard = pool.fetch(page_id)?;
                let page = guard.page();
                let ty = page.page_type()?;
                if ty == PageType::BtreeLeaf {
                    return Ok(page_id);
                }
                if ty != PageType::BtreeInternal {
                    return Err(self.bad_page(page_id));
                }
                let idx = node::find_child(&page, probe)?;
                node::child_at(&page, idx)?
            };
            page_id = child;
        }
        Err(DbError::Corruption {
            page_id,
            reason: "下降层数超过锚点记录的高度",
        })
    }

    fn read_leaf(&self, pool: &BufferPool, page_id: u32) -> Result<Page> {
        let page = self.copy_page(pool, page_id)?;
        node::expect_type(&page, PageType::BtreeLeaf, page_id)?;
        Ok(page)
    }

    fn copy_page(&self, pool: &BufferPool, page_id: u32) -> Result<Page> {
        let guard = pool.fetch(page_id)?;
        let page = guard.page().clone();
        Ok(page)
    }

    /// 在所有目标页准备完成且 pin 住之后追加结构日志，再一次性更新内存页。
    fn apply_structure(&self, pool: &BufferPool, images: Vec<(u32, Page)>) -> Result<()> {
        let guards = images
            .iter()
            .map(|(id, _)| pool.fetch(*id))
            .collect::<Result<Vec<_>>>()?;
        let lsn = pool.log(Payload::BtreeStructure {
            pages: images
                .iter()
                .map(|(id, page)| (*id, page.as_bytes().to_vec()))
                .collect(),
        })?;
        for (guard, (_, mut image)) in guards.iter().zip(images) {
            if let Some(lsn) = lsn {
                image.set_page_lsn(lsn);
            }
            *guard.page_mut() = image;
        }
        Ok(())
    }

    /// 按字节数分裂，避免长短不等的键让一个分裂结果仍放不下新条目。
    fn split_node(&self, pool: &BufferPool, page_id: u32) -> Result<Split> {
        let (ty, entries, next) = {
            let guard = pool.fetch(page_id)?;
            let page = guard.page();
            let ty = page.page_type()?;
            let mut entries = Vec::with_capacity(page.slot_count() as usize);
            for i in 0..page.slot_count() {
                entries.push(node::entry_at(&page, i)?.to_vec());
            }
            (ty, entries, page.next_page())
        };
        if entries.len() < 2 {
            return Err(DbError::Internal("节点条目太少，无法分裂"));
        }
        let total: usize = entries.iter().map(|entry| entry.len() + SLOT_SIZE).sum();
        let mut used = 0;
        let mut keep = 0;
        while used < total / 2 && keep < entries.len() - 1 {
            used += entries[keep].len() + SLOT_SIZE;
            keep += 1;
        }
        let new_ty = match ty {
            PageType::BtreeLeaf => PageType::BtreeLeaf,
            PageType::BtreeInternal => PageType::BtreeInternal,
            _ => return Err(self.bad_page(page_id)),
        };
        let mut left_page = Page::new(new_ty);
        let mut right_page = Page::new(new_ty);
        for bytes in &entries[..keep] {
            left_page.insert_record(bytes)?;
        }
        for bytes in &entries[keep..] {
            right_page.insert_record(bytes)?;
        }
        let (right, guard) = pool.new_page(new_ty)?;
        drop(guard);
        if new_ty == PageType::BtreeLeaf {
            right_page.set_next_page(next);
            left_page.set_next_page(right);
        }
        let (sep_key, sep_rid) = node::entry_head(&entries[keep])?;
        Ok(Split {
            separator: node::encode_internal(sep_key, sep_rid, right)?,
            right,
            left_page,
            right_page,
        })
    }

    fn bad_page(&self, page_id: u32) -> DbError {
        DbError::Corruption {
            page_id,
            reason: "B+Tree 节点的页类型不符",
        }
    }

    // ---------- 释放整棵树 ----------

    /// 释放整棵树占用的所有页（`DROP INDEX` / `DROP TABLE` 用）。返回释放页数。
    ///
    /// 必须先**收集完再释放**：`free_page` 会把页重写成 FREE 页并挂进空闲链表，
    /// 边遍历边释放会让尚未访问的兄弟节点从父页的 child 指针里读到一个空页。
    pub fn free_all_pages(&self, pool: &BufferPool) -> Result<usize> {
        let pages = self.page_ids(pool)?;
        for page_id in &pages {
            pool.free_page(*page_id)?;
        }
        Ok(pages.len())
    }

    pub(crate) fn page_ids(&self, pool: &BufferPool) -> Result<Vec<u32>> {
        let (root, height) = self.read_anchor(pool)?;
        let mut pages = Vec::new();
        let mut visited = HashSet::from([self.anchor]);
        self.collect_pages(pool, root, height, &mut pages, &mut visited)?;
        pages.push(self.anchor);
        Ok(pages)
    }

    fn collect_pages(
        &self,
        pool: &BufferPool,
        page_id: u32,
        height: u16,
        out: &mut Vec<u32>,
        visited: &mut HashSet<u32>,
    ) -> Result<()> {
        if !visited.insert(page_id) {
            return Err(DbError::Corruption {
                page_id,
                reason: "B+Tree 存在重复引用的节点",
            });
        }
        out.push(page_id);
        if height > 1 {
            let children: Vec<u32> = {
                let guard = pool.fetch(page_id)?;
                let page = guard.page();
                node::expect_type(&page, PageType::BtreeInternal, page_id)?;
                let n = page.slot_count();
                let mut v = Vec::with_capacity(n as usize);
                for idx in 0..n {
                    v.push(node::child_at(&page, idx)?);
                }
                v
            };
            for child in children {
                self.collect_pages(pool, child, height - 1, out, visited)?;
            }
        } else {
            let guard = pool.fetch(page_id)?;
            node::expect_type(&guard.page(), PageType::BtreeLeaf, page_id)?;
        }
        Ok(())
    }

    // ---------- 结构自检（测试与诊断用） ----------

    /// 全量校验，返回统计。**只在测试/诊断里调用**，复杂度 O(整棵树)。
    pub fn validate(&self, pool: &BufferPool) -> Result<TreeStats> {
        let (root, height) = self.read_anchor(pool)?;
        let mut stats = TreeStats {
            height,
            ..Default::default()
        };
        let mut leaves = Vec::new();
        self.validate_node(pool, root, height, &mut leaves, &mut stats)?;

        // 叶子链必须与中序遍历顺序一致，否则范围扫描会漏行或乱序
        let mut chain = Vec::new();
        let mut cursor = leaves.first().copied().unwrap_or(0);
        let mut hops = 0usize;
        while cursor != 0 {
            chain.push(cursor);
            cursor = self.read_leaf(pool, cursor)?.next_page();
            hops += 1;
            if hops > leaves.len() + 1 {
                return Err(DbError::Corruption {
                    page_id: root,
                    reason: "叶子链成环或与树结构不一致",
                });
            }
        }
        if chain != leaves {
            return Err(DbError::Corruption {
                page_id: root,
                reason: "叶子链顺序与树的中序不一致",
            });
        }
        Ok(stats)
    }

    /// 返回本子树的最小条目（供父节点校验分隔键）。叶子可能在结构摘除前崩溃而为空。
    fn validate_node(
        &self,
        pool: &BufferPool,
        page_id: u32,
        level: u16,
        leaves: &mut Vec<u32>,
        stats: &mut TreeStats,
    ) -> Result<Option<Vec<u8>>> {
        stats.pages += 1;
        let guard = pool.fetch(page_id)?;
        let page = guard.page();
        let count = page.slot_count();
        let mut prev: Option<Vec<u8>> = None;
        for i in 0..count {
            let cur = node::entry_at(&page, i)?.to_vec();
            if level == 1 {
                node::decode_entry(&cur)?;
            } else {
                node::decode_internal(&cur)?;
            }
            if let Some(p) = &prev {
                if node::cmp_entry(p, &cur) != Ordering::Less {
                    return Err(DbError::Corruption {
                        page_id,
                        reason: "节点内条目未严格升序",
                    });
                }
            }
            prev = Some(cur);
        }

        if level == 1 {
            node::expect_type(&page, PageType::BtreeLeaf, page_id)?;
            stats.leaves += 1;
            stats.entries += count as u64;
            leaves.push(page_id);
            return if count == 0 {
                Ok(None)
            } else {
                Ok(Some(node::entry_at(&page, 0)?.to_vec()))
            };
        }

        node::expect_type(&page, PageType::BtreeInternal, page_id)?;
        if count == 0 {
            return Err(DbError::Corruption {
                page_id,
                reason: "内部节点没有子节点",
            });
        }
        let mut children = Vec::with_capacity(count as usize);
        for i in 0..count {
            children.push((
                node::separator_at(&page, i)?.to_vec(),
                node::child_at(&page, i)?,
            ));
        }
        drop(page);
        drop(guard);

        let mut subtree_min: Option<Vec<u8>> = None;
        for (sep, child) in &children {
            let Some(child_min) = self.validate_node(pool, *child, level - 1, leaves, stats)?
            else {
                continue;
            };
            // 分隔键是「松下界」：允许小于子树的真实最小条目，但绝不允许大于它，
            // 否则路由会把本该进这棵子树的条目送到别处 → 点查漏行。
            if node::cmp_entry(sep, &child_min) == Ordering::Greater {
                return Err(DbError::Corruption {
                    page_id: *child,
                    reason: "子节点最小条目小于父节点分隔键",
                });
            }
            if subtree_min.is_none() {
                subtree_min = Some(child_min);
            }
        }
        Ok(subtree_min)
    }
}
