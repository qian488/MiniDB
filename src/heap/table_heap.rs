//! 堆表：无序行集合，页通过 `next_page` 串成单链表（DESIGN §2、§7.4）。
//!
//! 插入策略：优先链尾页；页满则先在链中间找一页放得下的（`free_hint`），
//! 都放不下才分配新页挂在链尾。**物理回收由 `vacuum` 负责**（M9）。
//!
//! 并发约定：所有方法取 `&BufferPool`（内部 `RefCell`），单线程模型。
//! `scan` 的回调里可以安全地访问**其它页**（记录在回调前已拷出页帧），但不要
//! 对**当前页**做写操作——那需要同一帧的 `borrow_mut`，会 panic。见 `scan` 实现说明。

use crate::common::consts::MAX_ROW_SIZE;
use crate::common::error::{DbError, Result};
use crate::common::rid::Rid;
use crate::record::format::{row_header, set_row_xmax, XMAX_NONE, XMAX_NO_TXN};
use crate::storage::buffer_pool::{BufferPool, PageGuard};
use crate::storage::page::{Page, PageType};
use crate::txn::{Snapshot, TxnManager, TxnStatus};
use crate::wal::record::Payload;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TableHeap {
    first_page: u32,
    last_page: u32,
    /// 「链中间还有地方塞一行」的探测起点，`0` 表示没有（M9）。
    ///
    /// 不持久化：它只是「从哪开始找」的提示，`open()` 走一遍链就能重算出来。
    /// 没有它，`vacuum` 腾出来的空间对插入毫无用处——因为插入只会看链尾。
    free_hint: u32,
}

/// 链中间某页至少要有这么多空闲字节，才值得把它记为探测起点。
///
/// 门槛太低会让 `free_hint` 指向「只够塞 3 个字节」的页，之后每次插入都要
/// 白跑一次 `can_fit` 才继续往后走；64 字节约等于一行小记录（8B 版本头 + 地址）。
const REUSE_MIN_FREE: usize = 64;

/// `VACUUM` 的产出，直接进 notice。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VacuumStats {
    /// 真正被压缩过的页数（有回收才计）
    pub pages: u32,
    /// 物理回收的行版本数
    pub rows: u32,
    /// 回收的字节数
    pub bytes: usize,
}

/// 记录 `page_lsn`。`None` 表示当前库没接 WAL（测试/临时库），此时不要改动
/// `page_lsn`——否则页会声称自己「已包含某条根本不存在的日志」，重放时整页被跳过。
///
/// 注意不能用 `lsn == 0` 表示「无日志」：lsn 0 就是 WAL 第一条记录的偏移。
fn apply_lsn(page: &mut Page, lsn: Option<u32>) {
    if let Some(lsn) = lsn {
        page.set_page_lsn(lsn);
    }
}

/// 删除者事务号：`0` 归一成 `XMAX_NO_TXN`（见 `XMAX_NO_TXN` 的注释）。
fn deleter_txn(by_txn: u32) -> u32 {
    if by_txn == 0 {
        XMAX_NO_TXN
    } else {
        by_txn
    }
}

/// 这一版行是否「对任何快照都不可见」，可以被 `vacuum` 物理回收。
///
/// 两种死法：写它的事务中止了（插入被回滚），或删它的事务提交了。
/// 未提交的写/删一律不动——单写者下它们只可能属于当前事务。
fn reclaimable(bytes: &[u8], txns: &TxnManager, active: Option<u32>) -> bool {
    let Some((xmin, xmax)) = row_header(bytes) else {
        return false;
    };
    if matches!(txns.status(xmin, active), TxnStatus::Aborted) {
        return true;
    }
    xmax != XMAX_NONE && matches!(txns.status(xmax, active), TxnStatus::Committed)
}

/// 「没被逻辑删除」——`xmax == 0`。头不足 8 字节的行按不可见处理。
fn is_live(bytes: &[u8]) -> bool {
    matches!(row_header(bytes), Some((_, XMAX_NONE)))
}

/// 在指定页追加一条记录：先写日志（需要 slot_id），再改页。
///
/// slot_id 在写入前就确定，是因为 `insert_record` 永远追加到 `slot_count`，
/// 而 `can_fit` 已经确认这次追加不会失败。日志里带槽号，重放才能「让第 N 格等于
/// 这些字节」，而不是依赖重放时的页状态去猜。
fn append_logged(pool: &BufferPool, page_id: u32, record: &[u8]) -> Result<Rid> {
    let slot_id = {
        let guard = pool.fetch(page_id)?;
        let page = guard.page();
        page.slot_count()
    };
    let lsn = pool.log(Payload::Insert {
        page_id,
        slot_id,
        tuple: record.to_vec(),
    })?;

    let guard = pool.fetch(page_id)?;
    let mut page = guard.page_mut();
    let got = page.insert_record(record)?;
    debug_assert_eq!(got, slot_id, "预判槽号与实际分配不一致");
    apply_lsn(&mut page, lsn);
    Ok(Rid { page_id, slot_id })
}

/// 取一个**必须是 HEAP 页**的 RID 对应页。
///
/// 审计 S11：`delete`/`update` 原先直接用 RID 操作页，若 RID 指向 META(0) 或
/// B+Tree 页，会把 META 页标脏写回、污染页头。所有写路径统一走这里做类型防御。
fn fetch_heap_page(pool: &BufferPool, rid: Rid) -> Result<PageGuard> {
    if rid.page_id == 0 {
        return Err(DbError::Corruption {
            page_id: 0,
            reason: "RID 指向 META 页",
        });
    }
    let guard = pool.fetch(rid.page_id)?;
    let page_type = guard.page().page_type()?;
    if page_type != PageType::Heap {
        return Err(DbError::Corruption {
            page_id: rid.page_id,
            reason: "RID 指向非 HEAP 页",
        });
    }
    Ok(guard)
}

impl TableHeap {
    /// 建表：分配首页。页码需由调用方写入 catalog（M5）。
    pub fn create(pool: &BufferPool) -> Result<Self> {
        let (page_id, guard) = pool.new_page(PageType::Heap)?;
        drop(guard);
        Ok(TableHeap {
            first_page: page_id,
            last_page: page_id,
            free_hint: 0,
        })
    }

    /// 重新打开已有堆表：沿链走到尾页，避免后续插入每次 O(n) 遍历。
    pub fn open(pool: &BufferPool, first_page: u32) -> Result<Self> {
        if first_page == 0 {
            return Err(DbError::Internal("堆表首页不能为 0"));
        }
        let mut last = first_page;
        let mut hint = 0u32;
        let mut hops = 0usize;
        loop {
            hops += 1;
            if hops > pool.page_count() as usize + 1 {
                return Err(DbError::Corruption {
                    page_id: last,
                    reason: "堆表页链出现环",
                });
            }
            let next = {
                let guard = pool.fetch(last)?;
                let page = guard.page();
                if page.page_type()? != PageType::Heap {
                    return Err(DbError::Corruption {
                        page_id: last,
                        reason: "堆表页链中出现了非 HEAP 页",
                    });
                }
                // 顺便记下第一页「还塞得下一行」的页：重开之后 `vacuum` 腾出的空间
                // 也能被复用，而不只是当次会话有效。
                if hint == 0 && page.free_bytes() >= REUSE_MIN_FREE {
                    hint = last;
                }
                page.next_page()
            };
            if next == 0 {
                break;
            }
            last = next;
        }
        Ok(TableHeap {
            first_page,
            last_page: last,
            free_hint: hint,
        })
    }

    pub fn first_page(&self) -> u32 {
        self.first_page
    }

    pub fn last_page(&self) -> u32 {
        self.last_page
    }

    /// 插入一条已编码的记录，返回其 RID。
    pub fn insert(&mut self, pool: &BufferPool, record: &[u8]) -> Result<Rid> {
        if record.is_empty() {
            return Err(DbError::Internal("不能插入空记录"));
        }
        // 审计 S8：单行上限必须在入口强制，不能只依赖「空页装不下」兜底，
        // 否则 1025..4056B 的记录会被静默接受，与 DESIGN §3.6 的契约不符。
        if record.len() > MAX_ROW_SIZE {
            return Err(DbError::RowTooLarge(record.len()));
        }

        loop {
            let page_id = self.last_page;
            // 先判定能否放下，再写日志，最后改页：日志里必须已经知道 slot_id。
            let fits = {
                let guard = pool.fetch(page_id)?;
                let page = guard.page();
                page.can_fit(record.len())
            };
            if fits {
                return append_logged(pool, page_id, record);
            }

            // 链尾放不下：先看链中间有没有 `vacuum` 腾出来的空间。
            // 这一步只在 `free_hint != 0` 时才发生，所以「从来没 vacuum 过」的表
            // 一次额外页读都不会多。
            if self.free_hint != 0 {
                if let Some(page_id) = self.probe_free_page(pool, record.len())? {
                    return append_logged(pool, page_id, record);
                }
                self.free_hint = 0;
            }

            let next = {
                let guard = pool.fetch(self.last_page)?;
                let page = guard.page();
                page.next_page()
            };
            if next != 0 {
                self.last_page = next;
                continue;
            }

            // 链尾已满：分配新页 → 插入 → 挂到链尾
            let (new_page, guard) = pool.new_page(PageType::Heap)?;
            // 新页一定是空的，槽号必然是 0
            let lsn = pool.log(Payload::Insert {
                page_id: new_page,
                slot_id: 0,
                tuple: record.to_vec(),
            })?;
            let outcome = {
                let mut page = guard.page_mut();
                match page.insert_record(record) {
                    Ok(slot) => {
                        apply_lsn(&mut page, lsn);
                        Ok(slot)
                    }
                    Err(err) => Err(err),
                }
            };
            drop(guard);

            let slot_id = match outcome {
                Ok(slot) => slot,
                Err(DbError::PageFull) => {
                    // 空页都装不下，说明单行超过一页容量（DESIGN §3.6 上限 1024B）
                    let _ = pool.free_page(new_page);
                    return Err(DbError::RowTooLarge(record.len()));
                }
                Err(err) => {
                    let _ = pool.free_page(new_page);
                    return Err(err);
                }
            };

            // 挂链：先写日志再改页。若这一步失败，**不要**回收 new_page——
            // SET_NEXT_PAGE 记录已经在日志里，恢复时会重新把它挂上去，
            // 回收反而会让日志指向一个 FREE 页。调用方应关闭并重开数据库。
            let lsn = pool.log(Payload::SetNextPage {
                page_id: self.last_page,
                next_page: new_page,
            })?;
            {
                let guard = pool.fetch(self.last_page)?;
                let mut page = guard.page_mut();
                page.set_next_page(new_page);
                apply_lsn(&mut page, lsn);
            }
            self.last_page = new_page;
            return Ok(Rid {
                page_id: new_page,
                slot_id,
            });
        }
    }

    /// 按 RID 读原始记录（不过滤 tombstone，MVCC 可见性由上层判断）。
    pub fn get(&self, pool: &BufferPool, rid: Rid) -> Result<Option<Vec<u8>>> {
        let guard = fetch_heap_page(pool, rid)?;
        let page = guard.page();
        Ok(page.get_record(rid.slot_id).map(|bytes| bytes.to_vec()))
    }

    /// 逻辑删除：把行头的 `xmax` 写成 `by_txn`（DESIGN §7.4）。
    ///
    /// 为什么不再打物理 tombstone：tombstone 是不可逆的——回滚一个 DELETE 需要把
    /// 行原样恢复，而恢复需要「行内容 + 槽位」都还在。写 `xmax` 只改 4 个字节、
    /// 行长不变、一定能原地覆盖，undo 只需把 `before` 镜像写回，幂等且不会失败。
    ///
    /// `by_txn = 0` 表示「不属于任何事务的删除」（堆表直写、测试），落成 `XMAX_NO_TXN`。
    pub fn delete(&self, pool: &BufferPool, rid: Rid, by_txn: u32) -> Result<bool> {
        let (before, xmax) = {
            let guard = fetch_heap_page(pool, rid)?;
            let page = guard.page();
            match page.get_record(rid.slot_id) {
                Some(bytes) if !page.is_deleted(rid.slot_id) => {
                    let (_, xmax) = row_header(bytes).ok_or(DbError::Corruption {
                        page_id: rid.page_id,
                        reason: "行头不足 8 字节",
                    })?;
                    (bytes.to_vec(), xmax)
                }
                _ => return Ok(false),
            }
        };
        if xmax != XMAX_NONE {
            return Ok(false);
        }
        let after = {
            let mut bytes = before.clone();
            set_row_xmax(&mut bytes, deleter_txn(by_txn));
            bytes
        };

        let guard = fetch_heap_page(pool, rid)?;
        let lsn = pool.log(Payload::Update {
            page_id: rid.page_id,
            slot_id: rid.slot_id,
            before,
            after: after.clone(),
        })?;
        let mut page = guard.page_mut();
        page.update_record(rid.slot_id, &after)?;
        apply_lsn(&mut page, lsn);
        Ok(true)
    }

    /// 更新记录。能原地放下则 RID 不变；否则「先插入新版本、成功后再标记旧版本」，
    /// 返回新的 RID —— **调用方必须同步更新所有二级索引**。
    ///
    /// 顺序很关键（审计 S1）：早期实现是「先 delete 再 insert」，一旦 insert 失败
    /// （超长、帧全被 pin），旧行已被标 tombstone，等于一次失败的 UPDATE 把行删了。
    ///
    /// `by_txn` 只影响「换槽位」这条路径：旧版本要标成「被谁删除」，否则它
    /// 会永远可见（新版本插进去、旧版本还在，一次 UPDATE 变成两行）。
    pub fn update(
        &mut self,
        pool: &BufferPool,
        rid: Rid,
        record: &[u8],
        by_txn: u32,
    ) -> Result<Rid> {
        if record.is_empty() {
            return Err(DbError::Internal("不能写入空记录"));
        }
        if record.len() > MAX_ROW_SIZE {
            return Err(DbError::RowTooLarge(record.len()));
        }

        {
            let guard = fetch_heap_page(pool, rid)?;
            let before = {
                let page = guard.page();
                // 审计 S7：tombstone 槽的字节还在，但行对任何快照都不可见，
                // 直接原地改写会得到「写成功但永远查不到」的幽灵行。
                if page.is_deleted(rid.slot_id) {
                    return Err(DbError::NotFound(format!("行已删除: {rid}")));
                }
                match page.get_record(rid.slot_id) {
                    Some(bytes) => {
                        let (_, xmax) = row_header(bytes).ok_or(DbError::Corruption {
                            page_id: rid.page_id,
                            reason: "行头不足 8 字节",
                        })?;
                        if xmax != XMAX_NONE {
                            return Err(DbError::NotFound(format!("行已删除: {rid}")));
                        }
                        bytes.to_vec()
                    }
                    None => return Err(DbError::NotFound(format!("行不存在: {rid}"))),
                }
            };

            // 只有「变短或等长」才能保证原地覆盖成功，也才敢先写日志。
            // 变长走下面的 delete + insert（两条记录各自独立可重放），
            // 否则一旦日志里留下一条永远重放失败的 UPDATE，恢复阶段就会报损坏。
            if before.len() >= record.len() {
                let lsn = pool.log(Payload::Update {
                    page_id: rid.page_id,
                    slot_id: rid.slot_id,
                    before,
                    after: record.to_vec(),
                })?;
                let mut page = guard.page_mut();
                page.update_record(rid.slot_id, record)?;
                apply_lsn(&mut page, lsn);
                return Ok(rid);
            }
        }

        // 原地放不下：先插入新版本，成功后才标记旧版本
        let new_rid = self.insert(pool, record)?;
        if let Err(err) = self.delete(pool, rid, by_txn) {
            // 回滚：把刚插入的新版本也标记掉，保持「要么全成要么全不成」。
            // 回滚本身再失败说明底层已经不健康，此时数据库状态不可信，只能要求重开。
            if self.delete(pool, new_rid, by_txn).is_err() {
                return Err(DbError::Internal(
                    "UPDATE 回滚失败（新版本无法标记删除），数据库状态不可信，请重开",
                ));
            }
            return Err(err);
        }
        Ok(new_rid)
    }

    /// 从 `free_hint` 起沿链找一页放得下 `len` 字节的页，找到就把提示推进到那里。
    ///
    /// 走完整条链都没找到时返回 `None`，调用方据此把提示清零——否则每次插入都会
    /// 白走一遍全表，尾部追加反而被这段「无用功」拖慢。
    fn probe_free_page(&mut self, pool: &BufferPool, len: usize) -> Result<Option<u32>> {
        let mut page_id = self.free_hint;
        let mut hops = 0usize;
        while page_id != 0 {
            hops += 1;
            if hops > pool.page_count() as usize + 1 {
                return Err(DbError::Corruption {
                    page_id,
                    reason: "堆表页链出现环",
                });
            }
            let (fits, next) = {
                let guard = pool.fetch(page_id)?;
                let page = guard.page();
                if page.page_type()? != PageType::Heap {
                    return Err(DbError::Corruption {
                        page_id,
                        reason: "堆表页链中出现了非 HEAP 页",
                    });
                }
                (page.can_fit(len), page.next_page())
            };
            if fits {
                self.free_hint = page_id;
                return Ok(Some(page_id));
            }
            page_id = next;
        }
        Ok(None)
    }

    /// 物理回收（M9）：把「对任何快照都不可能再可见」的行版本真正删掉，并压缩页内布局。
    ///
    /// # 三条边界
    ///
    /// 1. **只回收已终结的版本**：写它的事务已中止，或删它的事务已提交。未提交的一律
    ///    不碰——否则回滚时要读的 `before` 镜像已经被压掉了。
    /// 2. **槽位序号不变**（`Page::compact` 的契约），所以 RID 原地有效，索引条目不需要
    ///    重写；被回收掉的那些 RID 会留下陈旧索引条目，回表时读不到行自然跳过。
    /// 3. **每页一条整页镜像日志**（ADR 36）：压缩不是「几条逻辑改动」，而是「整个页
    ///    重新排布」，记镜像才可能重放出逐字节相同的结果。
    ///
    /// 调用方必须保证此刻没有活动事务（`Database::vacuum` 会拒绝），否则第 1 条的前
    /// 提不成立。
    pub fn vacuum(
        &mut self,
        pool: &BufferPool,
        txns: &TxnManager,
        active: Option<u32>,
    ) -> Result<VacuumStats> {
        let mut stats = VacuumStats::default();
        for page_id in self.page_ids(pool)? {
            // 第一步只读：先把「哪些槽可以压掉」数清楚
            let dead: Vec<u16> = {
                let guard = pool.fetch(page_id)?;
                let page = guard.page();
                page.records()
                    .into_iter()
                    .filter(|(slot, bytes)| {
                        !page.is_deleted(*slot) && reclaimable(bytes, txns, active)
                    })
                    .map(|(slot, _)| slot)
                    .collect()
            };
            if dead.is_empty() {
                continue;
            }

            // 第二步：在一份副本上压缩，得到「结果页」的字节。真正写日志之前
            // 绝不碰原页——WAL 规则要求日志先落盘。
            let (image, freed) = {
                let guard = pool.fetch(page_id)?;
                let mut copy = guard.page().clone();
                for slot in &dead {
                    copy.delete_record(*slot)?;
                }
                let freed = copy.reclaim_tombstones()?;
                copy.compact()?;
                (copy.as_bytes().to_vec(), freed)
            };

            let lsn = pool.log(Payload::PageImage {
                page_id,
                image: image.clone(),
            })?;
            {
                let guard = pool.fetch(page_id)?;
                let mut page = guard.page_mut();
                page.raw_bytes_mut().copy_from_slice(&image);
                apply_lsn(&mut page, lsn);
                page.reseal();
            }

            stats.pages += 1;
            stats.rows += dead.len() as u32;
            stats.bytes += freed;
        }
        if stats.pages > 0 {
            // 压缩之后链中间确实有空间了，让后续插入从首页开始找
            self.free_hint = self.first_page;
        }
        Ok(stats)
    }

    /// 全表扫描（跳过 tombstone）。返回回调调用次数。
    ///
    /// 记录在调用回调前已从页帧拷出（一页最多 4KB），因此回调里可以安全地访问
    /// buffer pool 的其它页；但不要写**当前页**（同一帧 borrow_mut 会 panic）。
    pub fn scan<F>(&self, pool: &BufferPool, mut f: F) -> Result<usize>
    where
        F: FnMut(Rid, &[u8]) -> Result<()>,
    {
        let mut visited = 0usize;
        let mut page_id = self.first_page;
        let mut hops = 0usize;

        while page_id != 0 {
            hops += 1;
            if hops > pool.page_count() as usize + 1 {
                return Err(DbError::Corruption {
                    page_id,
                    reason: "堆表页链出现环",
                });
            }

            // 先把本页有效记录全部拷出并释放页帧，再回调
            let (next, records) = {
                let guard = pool.fetch(page_id)?;
                let page = guard.page();
                if page.page_type()? != PageType::Heap {
                    return Err(DbError::Corruption {
                        page_id,
                        reason: "堆表页链中出现了非 HEAP 页",
                    });
                }
                let mut records: Vec<(u16, Vec<u8>)> = Vec::new();
                for (slot_id, bytes) in page.records() {
                    // 逻辑删除的版本留在页里（undo 要能恢复），但对扫描不可见
                    if page.is_deleted(slot_id) || !is_live(bytes) {
                        continue;
                    }
                    records.push((slot_id, bytes.to_vec()));
                }
                (page.next_page(), records)
            };

            let current = page_id;
            for (slot_id, bytes) in &records {
                f(
                    Rid {
                        page_id: current,
                        slot_id: *slot_id,
                    },
                    bytes,
                )?;
                visited += 1;
            }
            page_id = next;
        }
        Ok(visited)
    }

    /// 按快照可见性扫描（MVCC 版本，DESIGN §7.2）。
    ///
    /// 与 `scan` 的区别只有一条：`scan` 只过滤「已删除」，这个还要过滤
    /// 「写它的 / 删它的事务还没提交」以及「写它的事务已中止」。
    /// 语句执行路径一律用这个；catalog 引导与测试用 `scan`。
    pub fn scan_visible<F>(&self, pool: &BufferPool, vis: &Snapshot<'_>, mut f: F) -> Result<usize>
    where
        F: FnMut(Rid, &[u8]) -> Result<()>,
    {
        let mut visited = 0usize;
        let mut page_id = self.first_page;
        let mut hops = 0usize;

        while page_id != 0 {
            hops += 1;
            if hops > pool.page_count() as usize + 1 {
                return Err(DbError::Corruption {
                    page_id,
                    reason: "堆表页链出现环",
                });
            }
            let (next, records) = {
                let guard = pool.fetch(page_id)?;
                let page = guard.page();
                if page.page_type()? != PageType::Heap {
                    return Err(DbError::Corruption {
                        page_id,
                        reason: "堆表页链中出现了非 HEAP 页",
                    });
                }
                let mut records: Vec<(u16, Vec<u8>)> = Vec::new();
                for (slot_id, bytes) in page.records() {
                    if page.is_deleted(slot_id) || !vis.visible_bytes(bytes) {
                        continue;
                    }
                    records.push((slot_id, bytes.to_vec()));
                }
                (page.next_page(), records)
            };
            let current = page_id;
            for (slot_id, bytes) in &records {
                f(
                    Rid {
                        page_id: current,
                        slot_id: *slot_id,
                    },
                    bytes,
                )?;
                visited += 1;
            }
            page_id = next;
        }
        Ok(visited)
    }

    /// 数可见行，**不解码**：`COUNT(*)` 只需要「有多少条」，逐行 `Tuple::decode`
    /// 纯属浪费（M8）。
    ///
    /// 只数页里的槽位，因此比 `scan_visible` 快一个数量级，但也只能回答「几条」。
    pub fn count_visible(&self, pool: &BufferPool, vis: &Snapshot<'_>) -> Result<usize> {
        let mut n = 0usize;
        let mut page_id = self.first_page;
        let mut hops = 0usize;
        while page_id != 0 {
            hops += 1;
            if hops > pool.page_count() as usize + 1 {
                return Err(DbError::Corruption {
                    page_id,
                    reason: "堆表页链出现环",
                });
            }
            let next = {
                let guard = pool.fetch(page_id)?;
                let page = guard.page();
                if page.page_type()? != PageType::Heap {
                    return Err(DbError::Corruption {
                        page_id,
                        reason: "堆表页链中出现了非 HEAP 页",
                    });
                }
                for (slot_id, bytes) in page.records() {
                    if !page.is_deleted(slot_id) && vis.visible_bytes(bytes) {
                        n += 1;
                    }
                }
                page.next_page()
            };
            page_id = next;
        }
        Ok(n)
    }

    /// 开一个可暂停的游标（M8）。语义与 `scan_visible` 完全一致，只是能停。
    pub fn cursor(&self) -> HeapCursor {
        HeapCursor {
            next_page: self.first_page,
            page_id: 0,
            records: Vec::new(),
            pos: 0,
            hops: 0,
        }
    }

    /// 页链长度（调试与测试用）。
    pub fn page_chain_len(&self, pool: &BufferPool) -> Result<u32> {
        let mut count = 0u32;
        let mut page_id = self.first_page;
        while page_id != 0 {
            count += 1;
            if count > pool.page_count() + 1 {
                return Err(DbError::Corruption {
                    page_id,
                    reason: "堆表页链出现环",
                });
            }
            let next = {
                let guard = pool.fetch(page_id)?;
                let next = guard.page().next_page();
                next
            };
            page_id = next;
        }
        Ok(count)
    }

    /// 收集页链上的所有页号（`DROP TABLE` 用）。
    ///
    /// 只读：先把链走完再交给调用方统一释放。边遍历边 `free_page` 会把
    /// 尚未访问的页重写成 FREE 页，`next_page` 指针随之丢失。
    pub fn page_ids(&self, pool: &BufferPool) -> Result<Vec<u32>> {
        let mut out = Vec::new();
        let mut page_id = self.first_page;
        while page_id != 0 {
            out.push(page_id);
            if out.len() > pool.page_count() as usize + 1 {
                return Err(DbError::Corruption {
                    page_id,
                    reason: "堆表页链出现环",
                });
            }
            let next = {
                let guard = pool.fetch(page_id)?;
                let page = guard.page();
                if page.page_type()? != PageType::Heap {
                    return Err(DbError::Corruption {
                        page_id,
                        reason: "堆表页链中出现了非 HEAP 页",
                    });
                }
                page.next_page()
            };
            page_id = next;
        }
        Ok(out)
    }
}

// ---------- 游标（M8） ----------

/// 堆表游标：顺序遍历可见行，**一次只缓冲一页**。
///
/// # 为什么需要它
///
/// `scan_visible` 是回调式的，一旦开始就必须跑完——调用方没有地方「喊停」，
/// 于是只能先把整个结果集物化再交给上层。`SELECT * FROM t LIMIT 1` 因此在
/// 10 万行的表上也要读完全表（M7 的基准里 SeqScan 是 1.26M 行/秒，
/// 25 万行就是 200ms 白等）。
///
/// 游标把「读一页 → 逐条产出」拆成两步，`LIMIT`/`COUNT` 一短路，剩下 99.99%
/// 的页根本不会被 `fetch`。
///
/// # 位置为什么是 (page_id, 页内下标) 而不是 RID
///
/// 堆表页链**只追加**，插入不会移动已有行；语句执行期间又是单写者，没有并发
/// 结构变更。所以「停在第 N 页的第 k 个槽位」在整个语句内是稳定的。
/// 反过来说：游标不能跨越一次写操作使用——DML 路径（`collect_rid_rows`）
/// 仍然一次性收集，它在遍历中会改页。
pub struct HeapCursor {
    /// 下次要读的页号，0 表示已经走到链尾
    next_page: u32,
    /// 当前这批记录来自哪一页
    page_id: u32,
    /// 当前页里通过可见性检查的记录（已从页帧拷出，页帧随即释放）
    records: Vec<(u16, Vec<u8>)>,
    pos: usize,
    hops: usize,
}

impl HeapCursor {
    /// 取下一行。返回的字节是**行格式**（前 8 字节为 xmin/xmax），由上层解码。
    pub fn next<'s>(
        &'s mut self,
        pool: &BufferPool,
        vis: &Snapshot<'_>,
    ) -> Result<Option<(Rid, &'s [u8])>> {
        loop {
            if self.pos < self.records.len() {
                let slot_id = self.records[self.pos].0;
                self.pos += 1;
                return Ok(Some((
                    Rid {
                        page_id: self.page_id,
                        slot_id,
                    },
                    &self.records[self.pos - 1].1,
                )));
            }
            if !self.load(pool, vis)? {
                return Ok(None);
            }
        }
    }

    /// 装下一页。跳过整页都不可见的页（逻辑删除、未提交），返回 `false` 表示走完。
    fn load(&mut self, pool: &BufferPool, vis: &Snapshot<'_>) -> Result<bool> {
        while self.next_page != 0 {
            self.hops += 1;
            if self.hops > pool.page_count() as usize + 1 {
                return Err(DbError::Corruption {
                    page_id: self.next_page,
                    reason: "堆表页链出现环",
                });
            }
            let page_id = self.next_page;
            let (next, records) = {
                let guard = pool.fetch(page_id)?;
                let page = guard.page();
                if page.page_type()? != PageType::Heap {
                    return Err(DbError::Corruption {
                        page_id,
                        reason: "堆表页链中出现了非 HEAP 页",
                    });
                }
                let mut records: Vec<(u16, Vec<u8>)> = Vec::new();
                for (slot_id, bytes) in page.records() {
                    if page.is_deleted(slot_id) || !vis.visible_bytes(bytes) {
                        continue;
                    }
                    records.push((slot_id, bytes.to_vec()));
                }
                (page.next_page(), records)
            };
            self.page_id = page_id;
            self.next_page = next;
            self.records = records;
            self.pos = 0;
            if !self.records.is_empty() {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::pager::Pager;
    use std::path::{Path, PathBuf};

    fn temp_path(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "minidb_heap_{tag}_{}_{}.db",
            std::process::id(),
            nanos
        ))
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_file(path);
    }

    fn open_pool(path: &Path, frames: usize) -> BufferPool {
        BufferPool::new(Pager::open_or_create(path).unwrap(), frames).unwrap()
    }

    /// 造一条「合法头 + 填充」的行：前 8 字节是 xmin/xmax，必须为 0。
    fn filled(len: usize, byte: u8) -> Vec<u8> {
        let mut out = vec![0u8; 8];
        out.resize(len, byte);
        out
    }

    fn row(i: usize) -> Vec<u8> {
        let text = format!("row-{i:06}");
        let mut out = Vec::with_capacity(40);
        out.extend_from_slice(&(i as i64).to_le_bytes());
        out.push(text.len() as u8);
        out.extend_from_slice(text.as_bytes());
        out
    }

    #[test]
    fn insert_and_get_roundtrip() {
        let path = temp_path("basic");
        let pool = open_pool(&path, 8);
        let mut heap = TableHeap::create(&pool).unwrap();

        let mut rids = Vec::new();
        for i in 0..200 {
            rids.push(heap.insert(&pool, &row(i)).unwrap());
        }
        for (i, rid) in rids.iter().enumerate() {
            assert_eq!(heap.get(&pool, *rid).unwrap().unwrap(), row(i));
        }
        // 每行约 27 字节（8B id + 1B len + 10B text + 8B slot），200 行放不进单页
        let pages = heap.page_chain_len(&pool).unwrap();
        assert!(
            (2..=3).contains(&pages),
            "200 条小记录应占 2~3 页，实际 {pages}"
        );
        assert_eq!(heap.scan(&pool, |_, _| Ok(())).unwrap(), 200);
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn records_spill_to_multiple_pages() {
        let path = temp_path("spill");
        let pool = open_pool(&path, 8);
        let mut heap = TableHeap::create(&pool).unwrap();

        // 每条 900 字节，约 4 条占一页 → 40 条约 10 页。
        // 前 8 字节是版本头（xmin/xmax），必须留 0，否则会被当成「已删除」。
        let big: Vec<u8> = filled(900, 0x11);
        for _ in 0..40 {
            heap.insert(&pool, &big).unwrap();
        }
        let pages = heap.page_chain_len(&pool).unwrap();
        assert!(pages >= 8, "应跨多页，实际 {pages} 页");

        let count = heap
            .scan(&pool, |_, bytes| {
                assert_eq!(bytes.len(), 900);
                Ok(())
            })
            .unwrap();
        assert_eq!(count, 40);
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn scan_returns_everything_in_physical_order() {
        let path = temp_path("scan");
        let pool = open_pool(&path, 8);
        let mut heap = TableHeap::create(&pool).unwrap();

        let n = 300usize;
        let mut rids = Vec::new();
        for i in 0..n {
            rids.push(heap.insert(&pool, &row(i)).unwrap());
        }

        let mut seen = Vec::new();
        let count = heap
            .scan(&pool, |rid, bytes| {
                seen.push((rid, bytes.to_vec()));
                Ok(())
            })
            .unwrap();

        assert_eq!(count, n);
        assert_eq!(seen.len(), n);
        // 物理顺序应与插入顺序一致（页内槽位递增、页链递增）
        for (i, (rid, bytes)) in seen.iter().enumerate() {
            assert_eq!(*rid, rids[i]);
            assert_eq!(bytes, &row(i));
        }
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn delete_marks_tombstone_and_scan_skips_it() {
        let path = temp_path("delete");
        let pool = open_pool(&path, 8);
        let mut heap = TableHeap::create(&pool).unwrap();

        let mut rids = Vec::new();
        for i in 0..10 {
            rids.push(heap.insert(&pool, &row(i)).unwrap());
        }
        assert!(heap.delete(&pool, rids[3], 0).unwrap());
        assert!(
            !heap.delete(&pool, rids[3], 0).unwrap(),
            "重复删除应返回 false"
        );

        let mut left = Vec::new();
        let count = heap
            .scan(&pool, |_, bytes| {
                left.push(bytes.to_vec());
                Ok(())
            })
            .unwrap();
        assert_eq!(count, 9);
        assert!(!left.contains(&row(3)));

        // 原始字节仍在（MVCC 旧版本可能仍可见）
        assert!(heap.get(&pool, rids[3]).unwrap().is_some());
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn update_in_place_keeps_rid() {
        let path = temp_path("update");
        let pool = open_pool(&path, 8);
        let mut heap = TableHeap::create(&pool).unwrap();

        let rid = heap.insert(&pool, &row(1)).unwrap();
        let new_rid = heap.update(&pool, rid, &row(2), 0).unwrap();
        assert_eq!(new_rid, rid, "等长更新应原地完成");
        assert_eq!(heap.get(&pool, rid).unwrap().unwrap(), row(2));
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn update_to_larger_record_may_move_rid() {
        let path = temp_path("update_grow");
        let pool = open_pool(&path, 8);
        let mut heap = TableHeap::create(&pool).unwrap();

        let small = [0u8; 8]
            .iter()
            .copied()
            .chain(*b"small")
            .collect::<Vec<u8>>();
        let rid = heap.insert(&pool, &small).unwrap();
        let big = filled(900, 0xAA);
        let new_rid = heap.update(&pool, rid, &big, 0).unwrap();
        assert_eq!(heap.get(&pool, new_rid).unwrap().unwrap(), big);
        // 旧槽被标记删除，不再出现在扫描结果里
        let count = heap.scan(&pool, |_, _| Ok(())).unwrap();
        assert_eq!(count, 1);
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn reopen_finds_last_page_and_keeps_data() {
        let path = temp_path("reopen");
        let first_page;
        {
            let pool = open_pool(&path, 8);
            let mut heap = TableHeap::create(&pool).unwrap();
            first_page = heap.first_page();
            let big = filled(800, 0x5A);
            for _ in 0..20 {
                heap.insert(&pool, &big).unwrap();
            }
            assert!(heap.page_chain_len(&pool).unwrap() > 1);
        }

        let pool = open_pool(&path, 8);
        let mut heap = TableHeap::open(&pool, first_page).unwrap();
        let count = heap.scan(&pool, |_, _| Ok(())).unwrap();
        assert_eq!(count, 20);

        // 重新打开后仍能继续插入，且落在链尾
        heap.insert(&pool, &filled(100, 0x11)).unwrap();
        assert_eq!(heap.scan(&pool, |_, _| Ok(())).unwrap(), 21);
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn oversized_record_is_rejected() {
        let path = temp_path("toobig");
        let pool = open_pool(&path, 8);
        let mut heap = TableHeap::create(&pool).unwrap();
        let huge = vec![0u8; 4096];
        match heap.insert(&pool, &huge) {
            Err(DbError::RowTooLarge(_)) => {}
            other => panic!("期望 RowTooLarge，实际 {:?}", other.map(|_| ())),
        }
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn callback_error_propagates() {
        let path = temp_path("cberr");
        let pool = open_pool(&path, 8);
        let mut heap = TableHeap::create(&pool).unwrap();
        for i in 0..5 {
            heap.insert(&pool, &row(i)).unwrap();
        }
        let err = heap
            .scan(&pool, |_, _| Err(DbError::Unsupported("stop".into())))
            .unwrap_err();
        assert!(matches!(err, DbError::Unsupported(_)));
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn cursor_yields_the_same_rows_as_scan_visible() {
        let path = temp_path("cursor");
        let pool = open_pool(&path, 8);
        let mut heap = TableHeap::create(&pool).unwrap();

        // 跨页 + 中间有删除：游标要跳过被逻辑删除的行，且顺序完全一致
        let mut rids = Vec::new();
        for i in 0..300 {
            rids.push(heap.insert(&pool, &row(i)).unwrap());
        }
        for i in [3usize, 100, 101, 250] {
            heap.delete(&pool, rids[i], 0).unwrap();
        }

        let txns = crate::txn::TxnManager::default();
        let vis = Snapshot::new(None, &txns);
        let mut want: Vec<Rid> = Vec::new();
        heap.scan_visible(&pool, &vis, |rid, bytes| {
            want.push(rid);
            assert_eq!(bytes.len(), row(0).len());
            Ok(())
        })
        .unwrap();

        let mut cursor = heap.cursor();
        let mut got: Vec<Rid> = Vec::new();
        while let Some((rid, bytes)) = cursor.next(&pool, &vis).unwrap() {
            got.push(rid);
            assert_eq!(bytes.len(), row(0).len());
        }
        assert_eq!(got, want, "游标与回调式扫描必须给出同一批行、同一个顺序");
        assert_eq!(got.len(), 296);
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn cursor_can_stop_early_and_resume() {
        let path = temp_path("cursor_stop");
        let pool = open_pool(&path, 8);
        let mut heap = TableHeap::create(&pool).unwrap();
        for i in 0..50 {
            heap.insert(&pool, &row(i)).unwrap();
        }
        let txns = crate::txn::TxnManager::default();
        let vis = Snapshot::new(None, &txns);

        // 「停下来又接着读」是游标存在的全部理由：前 3 条 + 后续 47 条 = 全部
        let mut cursor = heap.cursor();
        let mut n = 0;
        for _ in 0..3 {
            assert!(cursor.next(&pool, &vis).unwrap().is_some());
            n += 1;
        }
        while cursor.next(&pool, &vis).unwrap().is_some() {
            n += 1;
        }
        assert_eq!(n, 50);

        // 走完之后必须稳定返回 None（不能重新开始）
        assert!(cursor.next(&pool, &vis).unwrap().is_none());
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn count_visible_matches_cursor() {
        let path = temp_path("count_visible");
        let pool = open_pool(&path, 8);
        let mut heap = TableHeap::create(&pool).unwrap();
        let mut rids = Vec::new();
        for i in 0..200 {
            rids.push(heap.insert(&pool, &row(i)).unwrap());
        }
        for r in rids.iter().step_by(7) {
            heap.delete(&pool, *r, 0).unwrap();
        }
        let txns = crate::txn::TxnManager::default();
        let vis = Snapshot::new(None, &txns);
        assert_eq!(
            heap.count_visible(&pool, &vis).unwrap(),
            200 - 200usize.div_ceil(7)
        );
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn empty_table_scans_to_zero() {
        let path = temp_path("empty");
        let pool = open_pool(&path, 8);
        let heap = TableHeap::create(&pool).unwrap();
        assert_eq!(heap.scan(&pool, |_, _| Ok(())).unwrap(), 0);
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn open_rejects_zero_first_page() {
        let path = temp_path("zero");
        let pool = open_pool(&path, 8);
        assert!(TableHeap::open(&pool, 0).is_err());
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn insert_enforces_max_row_size() {
        let path = temp_path("maxrow");
        let pool = open_pool(&path, 8);
        let mut heap = TableHeap::create(&pool).unwrap();
        // 1025..4056 之前是「空页装得下」所以被静默接受，与 §3.6 契约不符
        let too_big = vec![0u8; crate::common::consts::MAX_ROW_SIZE + 1];
        match heap.insert(&pool, &too_big) {
            Err(DbError::RowTooLarge(n)) => assert_eq!(n, too_big.len()),
            other => panic!("期望 RowTooLarge，实际 {:?}", other.map(|_| ())),
        }
        assert_eq!(heap.scan(&pool, |_, _| Ok(())).unwrap(), 0);
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn failed_update_keeps_original_row() {
        let path = temp_path("update_fail");
        let pool = open_pool(&path, 8);
        let mut heap = TableHeap::create(&pool).unwrap();

        let rid = heap.insert(&pool, &row(1)).unwrap();
        // 超长更新必须在改动任何数据之前失败（审计 S1）
        let too_big = vec![0u8; crate::common::consts::MAX_ROW_SIZE + 10];
        assert!(heap.update(&pool, rid, &too_big, 0).is_err());

        assert_eq!(heap.get(&pool, rid).unwrap().unwrap(), row(1));
        assert_eq!(
            heap.scan(&pool, |_, _| Ok(())).unwrap(),
            1,
            "原行不能被吞掉"
        );
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn update_on_deleted_row_is_rejected() {
        let path = temp_path("update_deleted");
        let pool = open_pool(&path, 8);
        let mut heap = TableHeap::create(&pool).unwrap();

        let rid = heap.insert(&pool, &row(1)).unwrap();
        heap.delete(&pool, rid, 0).unwrap();
        match heap.update(&pool, rid, &row(2), 0) {
            Err(DbError::NotFound(_)) => {}
            other => panic!("期望 NotFound，实际 {:?}", other.map(|_| ())),
        }
        // 幽灵行检查：既不能读到新值，也不能被扫描到
        assert_eq!(heap.scan(&pool, |_, _| Ok(())).unwrap(), 0);
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn scan_callback_may_read_same_table() {
        let path = temp_path("scan_reenter");
        let pool = open_pool(&path, 8);
        let mut heap = TableHeap::create(&pool).unwrap();

        let mut rids = Vec::new();
        for i in 0..50 {
            rids.push(heap.insert(&pool, &row(i)).unwrap());
        }

        let mut seen = 0usize;
        heap.scan(&pool, |rid, bytes| {
            // 回调里回表读同一张表：修复前这里会因页帧 Ref 未释放而 panic
            let again = heap.get(&pool, rid)?.expect("回表读失败");
            assert_eq!(again, bytes);
            seen += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(seen, 50);
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn page_chain_cycle_is_detected() {
        let path = temp_path("cycle");
        let pool = open_pool(&path, 8);
        let mut heap = TableHeap::create(&pool).unwrap();
        let big = vec![0x33u8; 900];
        for _ in 0..10 {
            heap.insert(&pool, &big).unwrap();
        }
        let first = heap.first_page();
        {
            let guard = pool.fetch(first).unwrap();
            guard.page_mut().set_next_page(first); // 人为造环
        }
        assert!(
            heap.page_chain_len(&pool).is_err(),
            "page_chain_len 必须检测环"
        );
        assert!(TableHeap::open(&pool, first).is_err(), "open 必须检测环");
        assert!(heap.scan(&pool, |_, _| Ok(())).is_err(), "scan 必须检测环");
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn non_heap_page_is_rejected() {
        let path = temp_path("wrongtype");
        let pool = open_pool(&path, 8);
        let heap = TableHeap::create(&pool).unwrap();
        let (btree_page, guard) = pool.new_page(PageType::BtreeLeaf).unwrap();
        drop(guard);

        let bad = Rid::new(btree_page, 0);
        assert!(heap.get(&pool, bad).is_err());
        assert!(heap.delete(&pool, bad, 0).is_err());
        // META 页同样必须拒绝（否则会污染页头）
        assert!(heap.get(&pool, Rid::new(0, 0)).is_err());
        drop(pool);
        cleanup(&path);
    }
}
