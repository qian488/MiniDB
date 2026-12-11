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
//! # 分裂的写顺序（崩溃安全的关键）
//!
//! 一次分裂跨两个页，本身不可能原子。选顺序的目标是：**任何中间状态都不能丢条目**。
//!
//! ```text
//! 1. 分配右页，把右半条目「复制」过去（左页原样保留）
//! 2. 叶子：右页 next = 左页 next；左页 next = 右页
//! 3. 把分隔键 + 右页页号插入父节点        ← 此刻右页才真正可达
//! 4. 把左页被复制走的那部分删掉
//! ```
//!
//! 于是任意时刻中断，条目最多「重复」，绝不会「丢失」：
//!
//! - 1~2 之间中断：右页是孤儿（泄漏几页空间），左页完整。
//! - 3 之后、4 之前中断：父节点已把 `>= 分隔键` 的路由指向右页，右页内容齐全；
//!   左页残留的副本只会在**叶子链顺序扫描**里被多看到一次，点查不受影响。
//!
//! 这里假设的是「页级操作随时可能中断」，而不是「语句会被整体撤销」——M6 的 undo
//! 通过重放 `BtreeInsert/BtreeDelete` 的**逆操作**把逻辑状态改回去（§7.4），
//! 所以撤销索引插入时是「按 (key,RID) 循环删干净」，而不是按位置删一格：
//! 位置在 undo 时早已失效，副本数量也可能因为分裂中途崩溃而多于一份。
//! 交换步骤顺序（先删左页再插父节点）会造成「条目丢失」，是绝对不能做的方向。

use std::cmp::Ordering;

use crate::btree::node;
use crate::common::error::{DbError, Result};
use crate::common::rid::Rid;
use crate::storage::buffer_pool::BufferPool;
use crate::storage::page::PageType;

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

/// 一次分裂的结果。`right` 与 `sep` 交给父节点，`keep` 用于随后裁剪左页。
struct Split {
    /// 分隔条目的原始字节（可能是叶子条目，也可能是内部条目）。
    /// 只用于和待插条目做前缀比较，不要拿 `decode_entry` 去解它。
    sep: Vec<u8>,
    sep_key: Vec<u8>,
    sep_rid: Rid,
    right: u32,
    keep: u16,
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
        let mut bytes = Vec::with_capacity(ANCHOR_RECORD_LEN);
        bytes.extend_from_slice(&root.to_le_bytes());
        bytes.extend_from_slice(&height.to_le_bytes());
        node::replace_entry(pool, self.anchor, 0, &bytes)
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
            let split = self.split_copy(pool, root)?;
            let (new_root, guard) = pool.new_page(PageType::BtreeInternal)?;
            drop(guard);
            let leftmost = node::encode_internal(b"", node::MIN_RID, root)?;
            node::insert_entry_at(pool, self.index_id, new_root, 0, &leftmost)?;
            let sep_entry = node::encode_internal(&split.sep_key, split.sep_rid, split.right)?;
            node::insert_entry_at(pool, self.index_id, new_root, 1, &sep_entry)?;
            // 锚点必须在新根**两个子节点都就位之后**才改：在此之前新根不可达，
            // 崩溃只会留下一个孤儿页；反过来则会让树暂时少一半条目。
            self.write_anchor(pool, new_root, height + 1)?;
            self.trim(pool, root, split.keep)?;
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

            let split = self.split_copy(pool, child)?;
            let sep_entry = node::encode_internal(&split.sep_key, split.sep_rid, split.right)?;
            // 当前节点的空间由「下降前的那次判断」保证：它要么是刚分裂过的根，
            // 要么进入它时 free_bytes >= NODE_RESERVE。
            node::insert_entry_at(pool, self.index_id, page_id, idx + 1, &sep_entry)?;
            self.trim(pool, child, split.keep)?;
            page_id = if node::cmp_entry(&entry, &split.sep) == Ordering::Less {
                child
            } else {
                split.right
            };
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
        let (root, mut height) = self.read_anchor(pool)?;
        let (found, _) = self.delete_rec(pool, root, &entry)?;
        if !found {
            return Ok(false);
        }

        // 根塌缩：根只剩一个孩子时降高，根空了就换回空叶子。
        // 不做这一步的话，反复插入/删除会让树高只增不减。
        loop {
            let (ty, count, child0) = {
                let guard = pool.fetch(root)?;
                let page = guard.page();
                let ty = page.page_type()?;
                let count = page.slot_count();
                let child0 = if ty == PageType::BtreeInternal && count > 0 {
                    node::child_at(&page, 0)?
                } else {
                    0
                };
                (ty, count, child0)
            };
            match ty {
                PageType::BtreeInternal if count == 0 => {
                    let (leaf, guard) = pool.new_page(PageType::BtreeLeaf)?;
                    drop(guard);
                    self.write_anchor(pool, leaf, 1)?;
                    pool.free_page(root)?;
                    break;
                }
                PageType::BtreeInternal if count == 1 => {
                    if height <= 1 {
                        return Err(DbError::Corruption {
                            page_id: root,
                            reason: "树高与节点类型不一致",
                        });
                    }
                    self.write_anchor(pool, child0, height - 1)?;
                    pool.free_page(root)?;
                    height -= 1;
                    if height == 1 {
                        break;
                    }
                }
                _ => break,
            }
        }
        Ok(true)
    }

    fn delete_rec(&self, pool: &BufferPool, page_id: u32, entry: &[u8]) -> Result<(bool, bool)> {
        let ty = {
            let guard = pool.fetch(page_id)?;
            let page = guard.page();
            page.page_type()?
        };
        if ty == PageType::BtreeLeaf {
            let (pos, exact) = {
                let guard = pool.fetch(page_id)?;
                let page = guard.page();
                node::leaf_lower_bound(&page, entry)?
            };
            if !exact {
                return Ok((false, false));
            }
            node::remove_entry_at(pool, self.index_id, page_id, pos)?;
            let count = {
                let guard = pool.fetch(page_id)?;
                let page = guard.page();
                page.slot_count()
            };
            return Ok((true, count == 0));
        }
        if ty != PageType::BtreeInternal {
            return Err(self.bad_page(page_id));
        }

        let (idx, child) = {
            let guard = pool.fetch(page_id)?;
            let page = guard.page();
            let idx = node::find_child(&page, entry)?;
            (idx, node::child_at(&page, idx)?)
        };
        let (found, empty) = self.delete_rec(pool, child, entry)?;
        if !found {
            return Ok((false, false));
        }
        if !empty {
            return Ok((true, false));
        }

        // 子节点空了就摘掉它的指针。**不做借位/合并**：节点占用率下降只是空间浪费，
        // 而少写一套借位逻辑就少一整类「兄弟指针写错导致整片子树不可达」的 bug。
        node::remove_entry_at(pool, self.index_id, page_id, idx)?;
        let count = {
            let guard = pool.fetch(page_id)?;
            let page = guard.page();
            page.slot_count()
        };
        Ok((true, count == 0))
    }

    /// 精确查找某个 key 的全部 RID（按 RID 升序）。
    pub fn get(&self, pool: &BufferPool, key: &[u8]) -> Result<Vec<Rid>> {
        let probe = node::encode_entry(key, node::MIN_RID)?;
        let mut page_id = self.find_leaf(pool, &probe)?;
        let mut out = Vec::new();
        let mut hops = 0usize;
        loop {
            let (entries, next) = self.read_leaf(pool, page_id)?;
            for bytes in &entries {
                let (k, rid) = node::decode_entry(bytes)?;
                match k.cmp(key) {
                    Ordering::Less => continue,
                    Ordering::Equal => out.push(rid),
                    Ordering::Greater => return Ok(out),
                }
            }
            // 同一 key 的条目可能被分裂切到相邻两个叶子（分隔键带 rid，恰好把一个 key
            // 的条目分到了两侧），所以本页没看到更大的 key 就必须继续沿链找。
            if next == 0 {
                return Ok(out);
            }
            hops += 1;
            if hops > MAX_HEIGHT as usize * 4096 {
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
            let (entries, next) = self.read_leaf(pool, page_id)?;
            for bytes in &entries {
                let (k, rid) = node::decode_entry(bytes)?;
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
            if next == 0 {
                break;
            }
            hops += 1;
            if hops > MAX_HEIGHT as usize * 4096 {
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

    fn read_leaf(&self, pool: &BufferPool, page_id: u32) -> Result<(Vec<Vec<u8>>, u32)> {
        let guard = pool.fetch(page_id)?;
        let page = guard.page();
        node::expect_type(&page, PageType::BtreeLeaf, page_id)?;
        let mut entries = Vec::with_capacity(page.slot_count() as usize);
        for i in 0..page.slot_count() {
            entries.push(node::entry_at(&page, i)?.to_vec());
        }
        Ok((entries, page.next_page()))
    }

    /// 把 `page_id` 的右半「复制」到新页并建立叶子链，返回分隔条目。
    ///
    /// 注意：调用方必须在把 `right` 挂进父节点之后才调用 `trim`，否则会出现
    /// 「条目被搬走、父节点还不知道」的丢条目窗口。
    fn split_copy(&self, pool: &BufferPool, page_id: u32) -> Result<Split> {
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
        let keep = entries.len() / 2;
        let new_ty = match ty {
            PageType::BtreeLeaf => PageType::BtreeLeaf,
            PageType::BtreeInternal => PageType::BtreeInternal,
            _ => return Err(self.bad_page(page_id)),
        };
        let (right, guard) = pool.new_page(new_ty)?;
        drop(guard);
        for bytes in &entries[keep..] {
            node::append_entry(pool, self.index_id, right, bytes)?;
        }
        if new_ty == PageType::BtreeLeaf {
            node::set_next_page(pool, right, next)?;
            node::set_next_page(pool, page_id, right)?;
        }
        let (sep_key, sep_rid) = node::entry_head(&entries[keep])?;
        Ok(Split {
            sep: entries[keep].clone(),
            sep_key: sep_key.to_vec(),
            sep_rid,
            right,
            keep: keep as u16,
        })
    }

    fn trim(&self, pool: &BufferPool, page_id: u32, keep: u16) -> Result<()> {
        loop {
            let count = {
                let guard = pool.fetch(page_id)?;
                let page = guard.page();
                page.slot_count()
            };
            if count <= keep {
                return Ok(());
            }
            node::remove_entry_at(pool, self.index_id, page_id, count - 1)?;
        }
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
        let (root, height) = self.read_anchor(pool)?;
        let mut pages = Vec::new();
        self.collect_pages(pool, root, height, &mut pages)?;
        pages.push(self.anchor);
        for page_id in &pages {
            pool.free_page(*page_id)?;
        }
        Ok(pages.len())
    }

    fn collect_pages(
        &self,
        pool: &BufferPool,
        page_id: u32,
        height: u16,
        out: &mut Vec<u32>,
    ) -> Result<()> {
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
                self.collect_pages(pool, child, height - 1, out)?;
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
        self.validate_node(pool, root, height, root, &mut leaves, &mut stats)?;

        // 叶子链必须与中序遍历顺序一致，否则范围扫描会漏行或乱序
        let mut chain = Vec::new();
        let mut cursor = leaves.first().copied().unwrap_or(0);
        let mut hops = 0usize;
        while cursor != 0 {
            chain.push(cursor);
            let (_, next) = self.read_leaf(pool, cursor)?;
            cursor = next;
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

    /// 返回本子树的最小条目（供父节点校验分隔键）。
    fn validate_node(
        &self,
        pool: &BufferPool,
        page_id: u32,
        level: u16,
        root: u32,
        leaves: &mut Vec<u32>,
        stats: &mut TreeStats,
    ) -> Result<Vec<u8>> {
        stats.pages += 1;
        let guard = pool.fetch(page_id)?;
        let page = guard.page();
        let count = page.slot_count();
        let mut prev: Option<Vec<u8>> = None;
        for i in 0..count {
            let cur = node::entry_at(&page, i)?.to_vec();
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
            if count == 0 {
                // 只有「整棵树空了」的根叶子允许为空；其它空叶子说明摘除链路漏了
                if page_id == root {
                    return Ok(Vec::new());
                }
                return Err(DbError::Corruption {
                    page_id,
                    reason: "叶子为空（删除时应已摘除）",
                });
            }
            return Ok(node::entry_at(&page, 0)?.to_vec());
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
            let child_min = self.validate_node(pool, *child, level - 1, root, leaves, stats)?;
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
        Ok(subtree_min.expect("至少一个子节点"))
    }
}
