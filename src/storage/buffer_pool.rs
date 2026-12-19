//! Buffer pool：页缓存、pin 计数、CLOCK 淘汰（DESIGN §4）。
//!
//! 设计取舍（与 DESIGN §4 原始签名略有调整，已同步文档）：
//! - 帧数据用 `Rc<Frame>` 持有，`fetch` 返回的 `PageGuard` 只克隆这个 `Rc`。
//!   好处是**可以同时持有多个 guard**（B+Tree 分裂需要父页 + 子页同时可见），
//!   且不需要 unsafe。代价是 `BufferPool` 不是 `Send`——本库 M6 之前是单线程模型，
//!   真要并发读写时再换 `Arc<Mutex<Frame>>` 并重做 latch 协议。
//! - 所有方法取 `&self`，内部用 `RefCell` 做可变性；不用 `Mutex` 是因为它只会在
//!   单线程里制造死锁，不会带来任何安全收益。
//!
//! 淘汰规则：CLOCK，只淘汰 `pin_count == 0` 的帧；脏页必须先落盘。
//! M3 起脏页写回前**必须先 `wal.flush_until(page_lsn)`**（DESIGN §5.2 规则 1），
//! 唯一实现点是 `persist_page()`——所有「内存页 -> 文件」的路径都必须经过它，
//! 否则就会产生「数据页比日志新」这种恢复时无法修补的状态。

use std::cell::{Cell, Ref, RefCell, RefMut};
use std::collections::HashMap;
use std::path::PathBuf;
use std::rc::Rc;

use crate::common::consts::MIN_BUFFER_FRAMES;
use crate::common::error::{DbError, Result};
use crate::storage::page::{Page, PageType};
use crate::storage::pager::{Meta, Pager};
use crate::wal::log::Wal;
use crate::wal::record::Payload;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BufferPoolStats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub writes: u64,
    pub reads: u64,
}

struct Frame {
    page: RefCell<Option<(u32, Page)>>,
    pin_count: Cell<usize>,
    dirty: Cell<bool>,
    ref_bit: Cell<bool>,
}

impl Frame {
    fn empty() -> Self {
        Frame {
            page: RefCell::new(None),
            pin_count: Cell::new(0),
            dirty: Cell::new(false),
            ref_bit: Cell::new(false),
        }
    }

    fn install(&self, page_id: u32, page: Page, dirty: bool) {
        *self.page.borrow_mut() = Some((page_id, page));
        self.pin_count.set(1);
        self.dirty.set(dirty);
        self.ref_bit.set(true);
    }

    fn clear(&self) {
        *self.page.borrow_mut() = None;
        self.dirty.set(false);
        self.ref_bit.set(false);
    }
}

struct Inner {
    pager: Pager,
    frames: Vec<Rc<Frame>>,
    empty_frames: Vec<usize>,
    page_table: HashMap<u32, usize>,
    clock: usize,
    stats: BufferPoolStats,
}

pub struct BufferPool {
    inner: RefCell<Inner>,
    /// 与 `Pager` 共享同一个 `Wal`（同一个 `Rc<RefCell<_>>`）。
    /// 放在 `Inner` 外面，`log()` 就不必借用 `inner`——否则在持有 `page_mut()`
    /// 的时候写日志会撞上 RefCell 借用冲突。
    wal: Option<Rc<RefCell<Wal>>>,
    /// 崩溃模拟：置位后 `Drop` 不刷脏页。
    abandoned: Cell<bool>,
}

/// 页句柄。`Drop` 时自动减少 pin 计数；通过 `page_mut()` 修改会自动标脏。
pub struct PageGuard {
    frame: Rc<Frame>,
    page_id: u32,
}

impl PageGuard {
    pub fn page_id(&self) -> u32 {
        self.page_id
    }

    pub fn page(&self) -> Ref<'_, Page> {
        Ref::map(self.frame.page.borrow(), |page| {
            &page.as_ref().expect("pin 期间不可淘汰").1
        })
    }

    /// 取得可变引用并标脏。注意：持有返回值期间不要再对本 guard 调用 `page()`。
    pub fn page_mut(&self) -> RefMut<'_, Page> {
        let page = self.frame.page.borrow_mut();
        self.mark_dirty();
        RefMut::map(page, |page| &mut page.as_mut().expect("pin 期间不可淘汰").1)
    }

    /// 只标脏不取引用（例如整页由 WAL 重放写入后）。
    pub fn mark_dirty(&self) {
        self.frame.dirty.set(true);
    }

    pub fn is_dirty(&self) -> bool {
        self.frame.dirty.get()
    }
}

impl std::fmt::Debug for PageGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PageGuard")
            .field("page_id", &self.page_id)
            .field("dirty", &self.is_dirty())
            .finish()
    }
}

impl Drop for PageGuard {
    fn drop(&mut self) {
        self.frame.pin_count.set(self.frame.pin_count.get() - 1);
    }
}

impl BufferPool {
    pub fn new(pager: Pager, frames: usize) -> Result<Self> {
        if frames < MIN_BUFFER_FRAMES {
            return Err(DbError::Unsupported(format!(
                "buffer pool 至少需要 {MIN_BUFFER_FRAMES} 帧（当前 {frames}）"
            )));
        }
        // WAL 句柄由 Pager 持有，这里只克隆 Rc，保证全库只有一份 Wal。
        let wal = pager.wal();
        let inner = Inner {
            pager,
            frames: (0..frames).map(|_| Rc::new(Frame::empty())).collect(),
            empty_frames: (0..frames).rev().collect(),
            page_table: HashMap::with_capacity(frames),
            clock: 0,
            stats: BufferPoolStats::default(),
        };
        Ok(BufferPool {
            inner: RefCell::new(inner),
            wal,
            abandoned: Cell::new(false),
        })
    }

    /// 当前接的 WAL（未接时为 `None`，等价于「无持久性保证」的临时库）。
    pub fn wal(&self) -> Option<Rc<RefCell<Wal>>> {
        self.wal.clone()
    }

    /// 追加一条日志，返回 lsn；未接 WAL 时返回 `None`（调用方据此跳过 `set_page_lsn`）。
    pub fn log(&self, payload: Payload) -> Result<Option<u32>> {
        match &self.wal {
            Some(handle) => {
                let mut wal = handle
                    .try_borrow_mut()
                    .map_err(|_| DbError::Internal("WAL 正被占用，不能重入写日志"))?;
                wal.append(payload).map(Some)
            }
            None => Ok(None),
        }
    }

    /// 模拟崩溃：丢弃内存脏页与未落盘的日志，且 `Drop` 时不再刷。
    ///
    /// 语义等价于 `kill -9`：已经 `write` 到操作系统的字节仍在，进程内缓冲全部丢失。
    pub fn abandon(&self) {
        self.abandoned.set(true);
        if let Some(handle) = &self.wal {
            if let Ok(mut wal) = handle.try_borrow_mut() {
                wal.abandon();
            }
        }
    }

    pub fn is_abandoned(&self) -> bool {
        self.abandoned.get()
    }

    /// 取页（pin 住）。重复取同一页命中缓存。
    pub fn fetch(&self, page_id: u32) -> Result<PageGuard> {
        let idx = self.acquire(page_id)?;
        let frame = self.inner.borrow().frames[idx].clone();
        Ok(PageGuard { frame, page_id })
    }

    /// 分配新页并 pin 住（初始即标脏，保证最终落盘）。
    pub fn new_page(&self, page_type: PageType) -> Result<(u32, PageGuard)> {
        let mut inner = self.inner.borrow_mut();
        let idx = take_frame(&mut inner, self.wal.as_ref())?;
        let (page_id, page) = match inner.pager.allocate_page(page_type) {
            Ok(allocated) => allocated,
            Err(err) => {
                inner.empty_frames.push(idx);
                return Err(err);
            }
        };
        let frame = inner.frames[idx].clone();
        frame.install(page_id, page, true);
        inner.page_table.insert(page_id, idx);
        Ok((page_id, PageGuard { frame, page_id }))
    }

    /// 释放页并使缓存失效。页若被 pin 住则报错。
    pub fn free_page(&self, page_id: u32) -> Result<()> {
        let mut inner = self.inner.borrow_mut();
        let idx = inner.page_table.get(&page_id).copied();
        if idx.is_some_and(|idx| inner.frames[idx].pin_count.get() > 0) {
            return Err(DbError::Internal("释放仍被 pin 住的页"));
        }
        let page_type = match idx {
            Some(idx) => inner.frames[idx]
                .page
                .borrow()
                .as_ref()
                .expect("缓存帧存在")
                .1
                .page_type()?,
            None => inner.pager.read_page(page_id)?.page_type()?,
        };
        if page_type == PageType::Free {
            return Err(DbError::Internal("不能重复释放空闲页"));
        }
        inner.pager.free_page(page_id)?;
        if let Some(idx) = idx {
            inner.page_table.remove(&page_id);
            inner.frames[idx].clear();
            inner.empty_frames.push(idx);
        }
        Ok(())
    }

    /// 把所有脏页写回并 fsync。
    ///
    /// 两条健壮性约定（审计 S2/S3 的修法）：
    /// 1. **写成功后才清 dirty**。否则一旦中途 IO 失败，未写出的页会被误标为干净，
    ///    后续 flush 不再重写它们，内存修改永久丢失。
    /// 2. 遇到仍被 `page()`/`page_mut()` 借用的帧时返回 `Err` 而不是 `borrow_mut()` panic——
    ///    这个函数会在 `Drop` 里被调用，Drop 中 panic 会直接 abort 进程。
    pub fn flush_all(&self) -> Result<()> {
        let mut inner = self.inner.borrow_mut();
        write_dirty_pages(&mut inner, self.wal.as_ref())?;
        inner.pager.flush()
    }

    pub fn page_count(&self) -> u32 {
        self.inner.borrow().pager.page_count()
    }

    pub fn meta(&self) -> Meta {
        *self.inner.borrow().pager.meta()
    }

    /// 检查点：WAL → 脏页 → META → fsync，顺序不可调换。
    ///
    /// META 是唯一「绕过 buffer pool 直接写盘」的页，所以必须在这里保证它落盘时
    /// `meta_lsn` 已经持久（`Pager::persist_meta` 里有断言兜底）。
    /// 事务号一并写进去：否则重启后从 1 开始，与日志里历史事务的 lsn 链撞车。
    pub fn checkpoint(&self, next_txn_id: Option<u32>) -> Result<()> {
        if let Some(handle) = &self.wal {
            let mut wal = handle
                .try_borrow_mut()
                .map_err(|_| DbError::Internal("WAL 正被占用，无法 checkpoint"))?;
            wal.flush_all()?;
        }
        let mut inner = self.inner.borrow_mut();
        write_dirty_pages(&mut inner, self.wal.as_ref())?;
        if let Some(next) = next_txn_id {
            if inner.pager.meta().next_txn_id != next {
                inner.pager.meta_mut().next_txn_id = next;
            }
        }
        inner.pager.persist_meta_now()?;
        inner.pager.flush()?;
        drop(inner);

        // M10：所有页与 META 都已 fsync，检查点之前的日志不再需要。
        // 这一步必须放在刷页之后——顺序反过来，掉电就丢掉「已刷页」的唯一重放来源。
        if let Some(handle) = &self.wal {
            let mut wal = handle
                .try_borrow_mut()
                .map_err(|_| DbError::Internal("WAL 正被占用，无法截断"))?;
            wal.truncate_at_checkpoint()?;
        }
        Ok(())
    }

    /// 只更新 META 里的事务号并落盘（等价于一次轻量 checkpoint）。
    pub fn set_next_txn_id(&self, next: u32) -> Result<()> {
        self.checkpoint(Some(next))
    }

    /// 引导阶段写 `catalog_root`（原因见 `Pager::set_catalog_root`）。
    pub fn set_catalog_root(&self, root: u32) -> Result<()> {
        let mut inner = self.inner.borrow_mut();
        inner.pager.set_catalog_root(root)
    }

    pub fn stats(&self) -> BufferPoolStats {
        self.inner.borrow().stats
    }

    pub fn path(&self) -> PathBuf {
        self.inner.borrow().pager.path().to_path_buf()
    }

    /// 缓存中的帧数（含空帧）。
    pub fn frame_count(&self) -> usize {
        self.inner.borrow().frames.len()
    }

    /// 当前已被 pin 的帧数，用于自检与测试。
    pub fn pinned_frames(&self) -> usize {
        self.inner
            .borrow()
            .frames
            .iter()
            .filter(|f| f.pin_count.get() > 0)
            .count()
    }

    fn acquire(&self, page_id: u32) -> Result<usize> {
        let mut inner = self.inner.borrow_mut();

        if let Some(&idx) = inner.page_table.get(&page_id) {
            inner.stats.hits += 1;
            let f = &inner.frames[idx];
            f.ref_bit.set(true);
            f.pin_count.set(f.pin_count.get() + 1);
            return Ok(idx);
        }

        inner.stats.misses += 1;
        let page = inner.pager.read_page(page_id)?;
        inner.stats.reads += 1;

        let idx = take_frame(&mut inner, self.wal.as_ref())?;
        inner.frames[idx].install(page_id, page, false);
        inner.page_table.insert(page_id, idx);
        Ok(idx)
    }
}

impl Drop for BufferPool {
    fn drop(&mut self) {
        if self.abandoned.get() {
            return;
        }
        // 尽力刷盘；失败也无法在 Drop 里上报，调用方应显式 `flush_all()`。
        let _ = self.flush_all();
    }
}

/// 把一个内存页写回文件，**写之前先确保它的 `page_lsn` 已在 WAL 里落盘**。
///
/// 这是 DESIGN §5.2 规则 1（log before data）的唯一实现点。
/// 反例（曾经写错过的版本）：先 `write_page` 再 flush WAL——如果两次之间崩溃，
/// 磁盘上的页就比日志新，恢复时既无法重做（日志里没有这条记录）也无法撤销。
fn persist_page(
    wal: Option<&Rc<RefCell<Wal>>>,
    pager: &mut Pager,
    page_id: u32,
    page: &Page,
) -> Result<()> {
    if let Some(handle) = wal {
        let mut wal = handle
            .try_borrow_mut()
            .map_err(|_| DbError::Internal("写回页时需要刷新 WAL，但 WAL 正被借用"))?;
        wal.flush_until(page.page_lsn())?;
    }
    pager.write_page(page_id, page)
}

fn write_dirty_pages(inner: &mut Inner, wal: Option<&Rc<RefCell<Wal>>>) -> Result<()> {
    // 先检查借用状态，再写页；按页号顺序写可以减少文件扩展时的填洞。
    let mut dirty = Vec::new();
    for frame in &inner.frames {
        let page = frame
            .page
            .try_borrow()
            .map_err(|_| DbError::Internal("写回期间存在活跃的页借用（请先释放 page_mut()）"))?;
        if frame.dirty.get() {
            if let Some((page_id, _)) = page.as_ref() {
                dirty.push((*page_id, page, frame));
            }
        }
    }
    dirty.sort_unstable_by_key(|(page_id, _, _)| *page_id);
    for (page_id, page, frame) in dirty {
        persist_page(
            wal,
            &mut inner.pager,
            page_id,
            &page.as_ref().expect("已检查脏页存在").1,
        )?;
        inner.stats.writes += 1;
        frame.dirty.set(false);
    }
    Ok(())
}

fn take_frame(inner: &mut Inner, wal: Option<&Rc<RefCell<Wal>>>) -> Result<usize> {
    match inner.empty_frames.pop() {
        Some(idx) => Ok(idx),
        None => evict_one(inner, wal),
    }
}

/// CLOCK 淘汰：扫描最多两圈，跳过被 pin 的帧，第二圈清引用位后重扫。
fn evict_one(inner: &mut Inner, wal: Option<&Rc<RefCell<Wal>>>) -> Result<usize> {
    let n = inner.frames.len();
    for _ in 0..(n * 2) {
        let idx = inner.clock;
        inner.clock = (idx + 1) % n;

        let frame = &inner.frames[idx];
        if frame.pin_count.get() > 0 {
            continue;
        }
        if frame.ref_bit.replace(false) {
            continue;
        }

        let page_id = {
            let cached = frame.page.borrow();
            let (page_id, page) = cached.as_ref().expect("空帧由 empty_frames 提供");
            if frame.dirty.get() {
                persist_page(wal, &mut inner.pager, *page_id, page)?;
                inner.stats.writes += 1;
            }
            *page_id
        };
        inner.page_table.remove(&page_id);
        inner.stats.evictions += 1;
        frame.clear();
        return Ok(idx);
    }
    Err(DbError::Internal(
        "buffer pool 的所有帧都被 pin 住，无法淘汰（请检查是否有 guard 未释放）",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn temp_path(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "minidb_bp_{tag}_{}_{}.db",
            std::process::id(),
            nanos
        ))
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_file(path);
    }

    fn open_pool(path: &Path, frames: usize) -> BufferPool {
        let pager = Pager::open_or_create(path).unwrap();
        BufferPool::new(pager, frames).unwrap()
    }

    fn payload(n: usize, seed: u8) -> Vec<u8> {
        (0..n).map(|i| seed.wrapping_add(i as u8)).collect()
    }

    #[test]
    fn second_fetch_hits_cache() {
        let path = temp_path("hit");
        let pool = open_pool(&path, 8);
        let (pid, guard) = pool.new_page(PageType::Heap).unwrap();
        guard.page_mut().insert_record(b"abc").unwrap();
        drop(guard);

        {
            let g = pool.fetch(pid).unwrap();
            assert_eq!(g.page().get_record(0).unwrap(), b"abc");
        }
        let stats = pool.stats();
        assert!(stats.hits >= 1, "同一页二次访问应命中: {stats:?}");
        assert_eq!(pool.pinned_frames(), 0, "guard 释放后不应残留 pin");
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn eviction_keeps_all_pages_readable() {
        let path = temp_path("evict");
        let pool = open_pool(&path, 8);
        let mut ids = Vec::new();
        for i in 0..40u8 {
            let (pid, g) = pool.new_page(PageType::Heap).unwrap();
            g.page_mut().insert_record(&payload(100, i)).unwrap();
            ids.push((pid, i));
        }
        assert_eq!(pool.pinned_frames(), 0);
        assert!(pool.stats().evictions > 0, "8 帧装 40 页必然发生淘汰");

        for (pid, seed) in ids {
            let g = pool.fetch(pid).unwrap();
            assert_eq!(g.page().get_record(0).unwrap(), &payload(100, seed)[..]);
        }
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn dirty_page_survives_eviction() {
        let path = temp_path("flush");
        {
            let pool = open_pool(&path, 8);
            let (pid, g) = pool.new_page(PageType::Heap).unwrap();
            g.page_mut().insert_record(b"durable").unwrap();
            drop(g);
            // 不显式 flush，靠 Drop 里的 flush_all
            assert_eq!(pid, 1);
        }

        let pager = Pager::open_or_create(&path).unwrap();
        let mut pager = pager;
        let page = pager.read_page(1).unwrap();
        assert_eq!(page.get_record(0).unwrap(), b"durable");
        cleanup(&path);
    }

    #[test]
    fn pinned_page_is_not_evicted() {
        let path = temp_path("pin");
        let pool = open_pool(&path, 8);
        let (keep, g) = pool.new_page(PageType::Heap).unwrap();
        g.page_mut().insert_record(b"keeper").unwrap();
        drop(g);

        let guard = pool.fetch(keep).unwrap();
        // 制造 20 页压力，keep 处于 pin 状态，必须幸存
        for i in 0..20u8 {
            let (_, g) = pool.new_page(PageType::Heap).unwrap();
            g.page_mut().insert_record(&payload(50, i)).unwrap();
        }
        assert_eq!(guard.page().get_record(0).unwrap(), b"keeper");
        drop(guard);
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn free_page_invalidates_cache_entry() {
        let path = temp_path("free");
        let pool = open_pool(&path, 8);
        let (pid, g) = pool.new_page(PageType::Heap).unwrap();
        drop(g);

        pool.free_page(pid).unwrap();
        let (reused, _g) = pool.new_page(PageType::Heap).unwrap();
        assert_eq!(reused, pid, "释放的页应被复用");

        let g = pool.fetch(reused).unwrap();
        assert_eq!(g.page().slot_count(), 0, "复用后应是干净的新页");
        drop(g);
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn freeing_pinned_page_is_rejected() {
        let path = temp_path("freepin");
        let pool = open_pool(&path, 8);
        let (pid, guard) = pool.new_page(PageType::Heap).unwrap();
        assert!(pool.free_page(pid).is_err());
        drop(guard);
        pool.free_page(pid).unwrap();
        assert!(pool.free_page(pid).is_err(), "重复释放不能产生空闲链环");
        let (reused, guard) = pool.new_page(PageType::Heap).unwrap();
        assert_eq!(reused, pid);
        drop(guard);
        let (next, guard) = pool.new_page(PageType::Heap).unwrap();
        assert_ne!(next, pid);
        drop(guard);
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn all_frames_pinned_reports_error() {
        let path = temp_path("allpin");
        let pool = open_pool(&path, 8);
        let mut guards = Vec::new();
        for _ in 0..8 {
            let (_, g) = pool.new_page(PageType::Heap).unwrap();
            guards.push(g);
        }
        assert_eq!(pool.pinned_frames(), 8);

        // 第 9 页无法装入（全部帧被 pin），应报错而不是死循环/panic
        let err = pool.new_page(PageType::Heap).unwrap_err();
        assert!(matches!(err, DbError::Internal(_)));

        guards.clear();
        assert_eq!(pool.pinned_frames(), 0);
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn too_few_frames_rejected() {
        let path = temp_path("few");
        let pager = Pager::open_or_create(&path).unwrap();
        assert!(BufferPool::new(pager, 4).is_err());
        cleanup(&path);
    }

    #[test]
    fn flush_all_with_active_borrow_returns_error_instead_of_panicking() {
        let path = temp_path("flush_borrow");
        let pool = open_pool(&path, 8);
        let (_pid, guard) = pool.new_page(PageType::Heap).unwrap();

        let borrow = guard.page_mut();
        // 修复前这里会 borrow_mut panic；在 Drop 链上 panic 会直接 abort 进程
        assert!(pool.flush_all().is_err());
        drop(borrow);

        pool.flush_all().unwrap();
        drop(guard);
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn flush_all_clears_dirty_only_after_writing() {
        let path = temp_path("flush_idem");
        let pool = open_pool(&path, 8);
        let (_pid, guard) = pool.new_page(PageType::Heap).unwrap();
        guard.page_mut().insert_record(b"once").unwrap();
        drop(guard);

        pool.flush_all().unwrap();
        let writes_after_first = pool.stats().writes;
        assert!(writes_after_first > 0);

        // 已写过的页不该被重复写（dirty 已清）
        pool.flush_all().unwrap();
        assert_eq!(pool.stats().writes, writes_after_first);
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn concurrent_guards_on_different_pages() {
        let path = temp_path("multi");
        let pool = open_pool(&path, 8);
        let (a, ga) = pool.new_page(PageType::BtreeInternal).unwrap();
        ga.page_mut().insert_record(b"parent").unwrap();
        let (b, gb) = pool.new_page(PageType::BtreeLeaf).unwrap();
        gb.page_mut().insert_record(b"child").unwrap();

        // 同时持有两个 guard —— 这是 B+Tree 分裂的前提
        assert_eq!(ga.page().get_record(0).unwrap(), b"parent");
        assert_eq!(gb.page().get_record(0).unwrap(), b"child");
        assert_eq!(ga.page_id(), a);
        assert_eq!(gb.page_id(), b);

        drop(ga);
        drop(gb);
        drop(pool);
        cleanup(&path);
    }

    #[test]
    fn dropping_second_guard_during_mutable_borrow_releases_pin() {
        let path = temp_path("shared_pin");
        let pool = open_pool(&path, 8);
        let (id, guard) = pool.new_page(PageType::Heap).unwrap();
        let second = pool.fetch(id).unwrap();
        let mut page = guard.page_mut();
        drop(second);
        page.insert_record(b"hello").unwrap();
        drop(page);
        drop(guard);
        assert_eq!(pool.pinned_frames(), 0);
        pool.free_page(id).unwrap();
        drop(pool);
        cleanup(&path);
    }
}
