//! 文件与页的映射层：文件打开、页读写、页分配与空闲链表（DESIGN §3.1、§5）。
//!
//! M3 起这里承担「页分配也要写日志」的责任：分配/释放会先追加 `NEW_PAGE` +
//! `UPDATE_META` 两条记录，再改文件。理由见 `allocate_page` 的注释——
//! 顺序一旦反过来，崩溃后会出现「磁盘上是空页、日志里还在往里插旧行」的错乱。
//!
//! 上层**不要**绕过本模块直接做文件 IO。`write_page_at` / `read_page_opt` 只给
//! 恢复流程用，它们故意绕过 `page_count` 边界检查。

use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::common::consts::{FORMAT_VERSION, MAGIC, META_PAGE_ID, PAGE_SIZE};
use crate::common::error::{DbError, Result};
use crate::storage::page::{Page, PageType};
use crate::wal::log::Wal;
use crate::wal::record::{MetaImage, Payload};

const META_DATA_OFF: usize = 32;
const OFF_MAGIC: usize = META_DATA_OFF;
const OFF_VERSION: usize = META_DATA_OFF + 8;
const OFF_PAGE_COUNT: usize = META_DATA_OFF + 10;
const OFF_FREE_HEAD: usize = META_DATA_OFF + 14;
const OFF_CATALOG_ROOT: usize = META_DATA_OFF + 18;
const OFF_NEXT_TXN: usize = META_DATA_OFF + 22;
const OFF_NEXT_TS: usize = META_DATA_OFF + 26;
const OFF_CHECKPOINT: usize = META_DATA_OFF + 34;
const OFF_META_LSN: usize = META_DATA_OFF + 38;

const HDR_PAGE_LSN_OFF: usize = 8;

/// META 页承载的全局状态。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Meta {
    pub page_count: u32,
    pub free_list_head: u32,
    pub catalog_root: u32,
    pub next_txn_id: u32,
    pub next_ts: u64,
    pub checkpoint_lsn: u32,
    /// 最后一次生效并落盘的 `UPDATE_META` 记录 lsn。恢复时用来跳过已生效的快照。
    pub meta_lsn: u32,
}

impl Default for Meta {
    fn default() -> Self {
        Meta {
            page_count: 1, // 只有 META 页
            free_list_head: 0,
            catalog_root: 0,
            next_txn_id: 1,
            next_ts: 1,
            checkpoint_lsn: 0,
            meta_lsn: 0,
        }
    }
}

impl Meta {
    pub fn to_image(self) -> MetaImage {
        MetaImage {
            page_count: self.page_count,
            free_list_head: self.free_list_head,
            catalog_root: self.catalog_root,
            next_txn_id: self.next_txn_id,
            next_ts: self.next_ts,
            checkpoint_lsn: self.checkpoint_lsn,
            meta_lsn: self.meta_lsn,
        }
    }
}

pub struct Pager {
    file: File,
    path: PathBuf,
    meta: Meta,
    wal: Option<Rc<RefCell<Wal>>>,
}

impl Pager {
    /// 打开已有库，或按 META 页格式初始化一个新库。
    ///
    /// 打开即取**排他锁**（整库级，`File::try_lock`），生命周期内一直持有。
    /// 没有它，两个进程同时打开同一个文件会各自缓存页、各自刷盘，最后把库写坏——
    /// 而这种损坏是静默的，等到 checksum 报错时早就不是第一现场了。
    /// 锁随 `File` 关闭自动释放（进程崩溃时由内核释放，不会留下死锁）。
    pub fn open_or_create(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;

        // Windows 上是 LockFileEx，Unix 上是 flock：两者都是「同一进程的第二个句柄
        // 同样受限」，所以同进程重复打开也能被这条挡住（测试正是这么用的）。
        match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(DbError::Locked(path.display().to_string()));
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(DbError::Io(e)),
        }

        let len = file.metadata()?.len();
        if len == 0 {
            let mut pager = Pager {
                file,
                path,
                meta: Meta::default(),
                wal: None,
            };
            pager.persist_meta()?;
            pager.file.sync_data()?;
            return Ok(pager);
        }

        if len % PAGE_SIZE as u64 != 0 {
            return Err(DbError::Corruption {
                page_id: UNKNOWN_META,
                reason: "文件长度不是页大小的整数倍",
            });
        }

        let mut pager = Pager {
            file,
            path,
            meta: Meta::default(),
            wal: None,
        };
        let page = pager.read_page_raw(META_PAGE_ID)?;
        pager.meta = Self::decode_meta(&page)?;

        let file_pages = (len / PAGE_SIZE as u64) as u32;
        if file_pages < pager.meta.page_count {
            // 崩溃发生在「META 写盘」与「页扩展」之间：缺口一律补成 FREE 空页。
            // 真正的类型与内容由 WAL 的 NEW_PAGE / INSERT 记录重放补齐。
            pager.extend_with_free_pages()?;
        } else if file_pages > pager.meta.page_count {
            // 崩溃发生在「扩展文件」与「更新 META」之间：先信任文件，恢复流程会用
            // UPDATE_META 记录把 page_count 修正回日志里的值。
            pager.meta.page_count = file_pages;
            pager.persist_meta()?;
        }
        Ok(pager)
    }

    /// 接上 WAL。接上之后所有页分配/释放都会先写日志；`None` 表示不使用日志
    /// （仅测试与临时库，崩溃后无法保证任何持久性）。
    pub fn attach_wal(&mut self, wal: Rc<RefCell<Wal>>) {
        self.wal = Some(wal);
    }

    pub fn wal(&self) -> Option<Rc<RefCell<Wal>>> {
        self.wal.clone()
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn meta(&self) -> &Meta {
        &self.meta
    }

    pub fn meta_mut(&mut self) -> &mut Meta {
        &mut self.meta
    }

    pub fn page_count(&self) -> u32 {
        self.meta.page_count
    }

    /// 文件实际包含的页数（可能小于 `page_count`，见 `open_or_create`）。
    pub fn file_page_count(&mut self) -> Result<u32> {
        Ok((self.file.metadata()?.len() / PAGE_SIZE as u64) as u32)
    }

    /// 读取并校验一页。
    pub fn read_page(&mut self, page_id: u32) -> Result<Page> {
        self.read_page_raw(page_id)
    }

    /// 读取一页；页号超出文件长度时返回 `None`（恢复流程专用）。
    pub fn read_page_opt(&mut self, page_id: u32) -> Result<Option<Page>> {
        if page_id as u64 >= self.file.metadata()?.len() / PAGE_SIZE as u64 {
            return Ok(None);
        }
        self.read_page_raw(page_id).map(Some)
    }

    /// 写入一页（调用方负责先写 WAL）。
    pub fn write_page(&mut self, page_id: u32, page: &Page) -> Result<()> {
        if page_id >= self.meta.page_count {
            return Err(DbError::Internal("写入超出 page_count 的页"));
        }
        self.write_page_raw(page_id, page)
    }

    /// 直接写页，允许越过当前 `page_count`（恢复流程专用：此时 meta 还没重放完）。
    pub fn write_page_at(&mut self, page_id: u32, page: &Page) -> Result<()> {
        self.write_page_raw(page_id, page)
    }

    /// 分配一页：优先复用空闲链表，否则追加到文件末尾。
    ///
    /// 顺序（不可调换）：
    /// 1. 在内存里定下 page_id；
    /// 2. 追加 `NEW_PAGE` + `UPDATE_META` 到 WAL 缓冲；
    /// 3. 才写页与 META 到文件（不带 fsync，属于「提前落盘」的优化，正确性由日志保证）。
    ///
    /// 如果先写页再写日志，崩溃后可能出现「页已被重置、日志里却还有指向旧内容的记录」，
    /// 重放时旧行会复活到别人的页里。
    pub fn allocate_page(&mut self, page_type: PageType) -> Result<(u32, Page)> {
        let reuse = self.meta.free_list_head != 0;
        let page_id = if reuse {
            let head = self.meta.free_list_head;
            let recycled = self.read_page_raw(head)?;
            if recycled.page_type()? != PageType::Free
                || recycled.next_page() == head
                || recycled.next_page() >= self.meta.page_count
            {
                return Err(DbError::Corruption {
                    page_id: head,
                    reason: "空闲页链非法",
                });
            }
            self.meta.free_list_head = recycled.next_page();
            head
        } else {
            let pid = self.meta.page_count;
            self.meta.page_count = self
                .meta
                .page_count
                .checked_add(1)
                .ok_or(DbError::Unsupported("页号耗尽（4G 页上限）".into()))?;
            pid
        };

        let mut page = Page::new(page_type);

        if self.wal.is_none() {
            // 没有日志可依赖：分配即落盘，保证文件自洽（临时库/单测走这条路）
            self.write_page_raw(page_id, &page)?;
            self.persist_meta()?;
            return Ok((page_id, page));
        }

        // 复用时先从空闲链表移除该页，再重置页内容。若日志恰好在两条记录之间撕裂，
        // 最多泄漏一个页，不会让空闲链表指向已经被其他用途占用的页。
        if reuse {
            self.log_meta_snapshot()?;
        }
        if let Some(lsn) = self.log(Payload::NewPage {
            page_id,
            page_type: page_type as u8,
        })? {
            page.set_page_lsn(lsn);
        }
        if !reuse {
            self.log_meta_snapshot()?;
        }

        // **不写页、也不写 META**。原因有两条：
        // 1. 此刻日志还在缓冲区里，页的 page_lsn 超过了「已持久的日志末尾」。
        //    崩溃后 WAL 尾部被截断，lsn 回退，这一页之后的重放会被 `page_lsn < lsn`
        //    永久跳过——比丢掉这一页严重得多。
        // 2. 页本身还 pin 在 buffer pool 里，它淘汰时必经 `persist_page`，
        //    那里会先 flush WAL 再写页。提前写一遍纯属浪费。
        Ok((page_id, page))
    }

    /// 释放一页，挂入空闲链表（不缩文件）。
    pub fn free_page(&mut self, page_id: u32) -> Result<()> {
        if page_id == META_PAGE_ID || page_id >= self.meta.page_count {
            return Err(DbError::Internal("非法释放页号"));
        }
        let old_head = self.meta.free_list_head;
        let mut page = Page::new(PageType::Free);

        if self.wal.is_none() {
            page.set_next_page(old_head);
            self.write_page_raw(page_id, &page)?;
            self.meta.free_list_head = page_id;
            return self.persist_meta();
        }

        // 空闲链表是「页内指针链」，两件事都要记：
        // NEW_PAGE(Free) 把页重置（next_page 归零），SET_NEXT_PAGE 再把 old_head 接上。
        // 只记前者的话，重放时整条链会在这一页断掉，之前释放的页全部丢失。
        let mut last_lsn = None;
        if let Some(lsn) = self.log(Payload::NewPage {
            page_id,
            page_type: PageType::Free as u8,
        })? {
            last_lsn = Some(lsn);
        }
        if let Some(lsn) = self.log(Payload::SetNextPage {
            page_id,
            next_page: old_head,
        })? {
            last_lsn = Some(lsn);
        }
        page.set_next_page(old_head);
        if let Some(lsn) = last_lsn {
            page.set_page_lsn(lsn);
        }

        self.meta.free_list_head = page_id;
        self.log_meta_snapshot()?;

        // 这一页马上就离开 buffer pool 了，没人会替它落盘，只能当场写。
        // 写之前必须让日志持久，否则页的 page_lsn 会跑在 WAL 持久末尾之前（见上面 allocate 注释）。
        self.flush_wal()?;
        self.write_page_raw(page_id, &page)?;
        self.persist_meta()
    }

    /// 把文件缓冲刷到磁盘。
    pub fn flush(&mut self) -> Result<()> {
        self.file.sync_data()?;
        Ok(())
    }

    /// 立即写 META 页（不 fsync）。恢复流程在重放完 `UPDATE_META` 后调用。
    pub fn persist_meta_now(&mut self) -> Result<()> {
        self.persist_meta()
    }

    /// 引导阶段写 `catalog_root`：先记 `UPDATE_META` 再落盘，保证崩溃后
    /// 「META 指向的根页」与「根页上的系统表」要么都成立、要么都不成立。
    pub fn set_catalog_root(&mut self, root: u32) -> Result<()> {
        if self.meta.catalog_root == root {
            return Ok(());
        }
        self.meta.catalog_root = root;
        if self.wal.is_some() {
            self.log_meta_snapshot()?;
            // META 直接写盘、绕过 buffer pool，所以日志必须先持久（同理见 free_page）
            self.flush_wal()?;
        }
        self.persist_meta()?;
        self.file.sync_data()?;
        Ok(())
    }

    // ---------- 内部 ----------

    /// 追加一条日志。`None` 表示当前库没接 WAL（页的 `page_lsn` 保持 0）。
    ///
    /// 刻意不返回 `0` 表示「无日志」：lsn 0 是合法的第一条记录偏移，
    /// 用同值表达两种含义会让「页是否已带日志」的判定永远错下去。
    fn log(&mut self, payload: Payload) -> Result<Option<u32>> {
        match self.wal.clone() {
            Some(handle) => {
                let mut wal = handle
                    .try_borrow_mut()
                    .map_err(|_| DbError::Internal("WAL 正在被其它调用方借用，不能重入写日志"))?;
                wal.append(payload).map(Some)
            }
            None => Ok(None),
        }
    }

    fn log_meta_snapshot(&mut self) -> Result<()> {
        let image = self.meta.to_image();
        if let Some(lsn) = self.log(Payload::UpdateMeta(image))? {
            self.meta.meta_lsn = lsn;
        }
        Ok(())
    }

    fn extend_with_free_pages(&mut self) -> Result<()> {
        let target = self.meta.page_count;
        let mut pid = self.file_page_count()?;
        while pid < target {
            let page = Page::new(PageType::Free);
            self.write_page_raw(pid, &page)?;
            pid += 1;
        }
        Ok(())
    }

    fn read_page_raw(&mut self, page_id: u32) -> Result<Page> {
        if page_id >= self.meta.page_count {
            return Err(DbError::Corruption {
                page_id,
                reason: "页号超出 page_count",
            });
        }
        let mut buf = [0u8; PAGE_SIZE];
        self.file
            .seek(SeekFrom::Start(page_id as u64 * PAGE_SIZE as u64))?;
        self.file.read_exact(&mut buf)?;
        Page::from_bytes(page_id, &buf)
    }

    fn write_page_raw(&mut self, page_id: u32, page: &Page) -> Result<()> {
        // log-before-data 的兜底断言：任何页的 page_lsn 都不允许超过已 fsync 的日志末尾。
        // 一旦超过，崩溃后 WAL 会截断到更小的偏移，lsn 回退，这一页的后续重放就被永久跳过。
        if let Some(handle) = &self.wal {
            if let Ok(wal) = handle.try_borrow() {
                if page.page_lsn() > wal.durable_end() {
                    return Err(DbError::Internal(
                        "页的 page_lsn 超过已持久化的日志末尾（违反 log-before-data）",
                    ));
                }
            }
        }
        // 页是乱序写盘的（buffer pool 按 CLOCK 顺序淘汰），所以「写第 10 页」时
        // 第 9 页很可能还从没写过。直接 seek 过去会留下一个全零洞，而 0 号页类型非法，
        // 之后任何一次读都会报「非法的页类型」——恢复直接变成拒绝启动。
        // 统一在这里用 FREE 页填洞，保证**文件里出现的每一页都是合法页**。
        let file_pages = self.file_page_count()?;
        if page_id > file_pages {
            let filler = Page::new(PageType::Free);
            for pid in file_pages..page_id {
                self.file
                    .seek(SeekFrom::Start(pid as u64 * PAGE_SIZE as u64))?;
                self.file.write_all(filler.as_bytes())?;
            }
        }
        self.file
            .seek(SeekFrom::Start(page_id as u64 * PAGE_SIZE as u64))?;
        self.file.write_all(page.as_bytes())?;
        Ok(())
    }

    /// 立刻把 WAL 缓冲区刷到磁盘（含 fsync）。只在「即将绕过 buffer pool 直接写页」时使用。
    fn flush_wal(&self) -> Result<()> {
        if let Some(handle) = &self.wal {
            let mut wal = handle
                .try_borrow_mut()
                .map_err(|_| DbError::Internal("WAL 正被占用，无法刷新"))?;
            wal.flush_all()?;
        }
        Ok(())
    }

    fn persist_meta(&mut self) -> Result<()> {
        if let Some(handle) = &self.wal {
            if let Ok(wal) = handle.try_borrow() {
                if self.meta.meta_lsn > wal.durable_end() {
                    return Err(DbError::Internal(
                        "META 的 meta_lsn 超过已持久化的日志末尾（恢复时会跳过未生效的快照）",
                    ));
                }
            }
        }
        let page = Self::encode_meta(&self.meta)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(page.as_bytes())?;
        Ok(())
    }

    fn encode_meta(meta: &Meta) -> Result<Page> {
        let mut page = Page::new(PageType::Meta);
        let buf = page.raw_bytes_mut();
        buf[OFF_MAGIC..OFF_MAGIC + 8].copy_from_slice(&MAGIC);
        buf[OFF_VERSION..OFF_VERSION + 2].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
        buf[OFF_PAGE_COUNT..OFF_PAGE_COUNT + 4].copy_from_slice(&meta.page_count.to_le_bytes());
        buf[OFF_FREE_HEAD..OFF_FREE_HEAD + 4].copy_from_slice(&meta.free_list_head.to_le_bytes());
        buf[OFF_CATALOG_ROOT..OFF_CATALOG_ROOT + 4]
            .copy_from_slice(&meta.catalog_root.to_le_bytes());
        buf[OFF_NEXT_TXN..OFF_NEXT_TXN + 4].copy_from_slice(&meta.next_txn_id.to_le_bytes());
        buf[OFF_NEXT_TS..OFF_NEXT_TS + 8].copy_from_slice(&meta.next_ts.to_le_bytes());
        buf[OFF_CHECKPOINT..OFF_CHECKPOINT + 4].copy_from_slice(&meta.checkpoint_lsn.to_le_bytes());
        buf[OFF_META_LSN..OFF_META_LSN + 4].copy_from_slice(&meta.meta_lsn.to_le_bytes());
        buf[HDR_PAGE_LSN_OFF..HDR_PAGE_LSN_OFF + 4].copy_from_slice(&meta.meta_lsn.to_le_bytes());
        page.reseal();
        Ok(page)
    }

    fn decode_meta(page: &Page) -> Result<Meta> {
        if page.page_type()? != PageType::Meta {
            return Err(DbError::Corruption {
                page_id: META_PAGE_ID,
                reason: "0 号页不是 META 页",
            });
        }
        let buf = page.as_bytes();
        if buf[OFF_MAGIC..OFF_MAGIC + 8] != MAGIC {
            return Err(DbError::Corruption {
                page_id: META_PAGE_ID,
                reason: "魔数不匹配，不是 MiniDB 文件",
            });
        }
        let version = u16::from_le_bytes([buf[OFF_VERSION], buf[OFF_VERSION + 1]]);
        if version != FORMAT_VERSION {
            return Err(DbError::Unsupported(format!(
                "磁盘格式版本 {version}，本程序支持 {FORMAT_VERSION}"
            )));
        }
        Ok(Meta {
            page_count: read_u32(buf, OFF_PAGE_COUNT),
            free_list_head: read_u32(buf, OFF_FREE_HEAD),
            catalog_root: read_u32(buf, OFF_CATALOG_ROOT),
            next_txn_id: read_u32(buf, OFF_NEXT_TXN),
            next_ts: read_u64(buf, OFF_NEXT_TS),
            checkpoint_lsn: read_u32(buf, OFF_CHECKPOINT),
            meta_lsn: read_u32(buf, OFF_META_LSN),
        })
    }
}

const UNKNOWN_META: u32 = u32::MAX;

fn read_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_u64(buf: &[u8], off: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&buf[off..off + 8]);
    u64::from_le_bytes(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_path(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("minidb_{tag}_{}_{}.db", std::process::id(), nanos))
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_file(path);
    }

    fn payload(n: u32) -> Vec<u8> {
        (0..n)
            .map(|i| ((i.wrapping_mul(31).wrapping_add(7)) % 251) as u8 | 0x40)
            .collect()
    }

    #[test]
    fn thousand_pages_survive_reopen() {
        let path = temp_path("reopen");
        {
            let mut pager = Pager::open_or_create(&path).unwrap();
            assert_eq!(pager.page_count(), 1);
            for i in 0..1000u32 {
                let (pid, mut page) = pager.allocate_page(PageType::Heap).unwrap();
                assert_eq!(pid, i + 1);
                page.insert_record(&payload(64)).unwrap();
                pager.write_page(pid, &page).unwrap();
            }
            assert_eq!(pager.page_count(), 1001);
            pager.flush().unwrap();
        }

        let mut pager = Pager::open_or_create(&path).unwrap();
        assert_eq!(pager.page_count(), 1001);
        for pid in 1..=1000u32 {
            let page = pager.read_page(pid).unwrap();
            assert_eq!(page.page_type().unwrap(), PageType::Heap);
            assert_eq!(page.get_record(0).unwrap(), &payload(64)[..], "page {pid}");
        }
        cleanup(&path);
    }

    #[test]
    fn bitflip_is_detected_on_read() {
        let path = temp_path("bitflip");
        {
            let mut pager = Pager::open_or_create(&path).unwrap();
            for _ in 0..5 {
                let (pid, mut page) = pager.allocate_page(PageType::Heap).unwrap();
                page.insert_record(b"sensitive payload").unwrap();
                pager.write_page(pid, &page).unwrap();
            }
            pager.flush().unwrap();
        }

        {
            let mut f = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&path)
                .unwrap();
            f.seek(SeekFrom::Start(3 * PAGE_SIZE as u64 + 200)).unwrap();
            let mut b = [0u8; 1];
            f.read_exact(&mut b).unwrap();
            b[0] ^= 0xFF;
            f.seek(SeekFrom::Start(3 * PAGE_SIZE as u64 + 200)).unwrap();
            f.write_all(&b).unwrap();
            f.sync_data().unwrap();
        }

        let mut pager = Pager::open_or_create(&path).unwrap();
        match pager.read_page(3) {
            Err(DbError::Corruption { page_id, .. }) => assert_eq!(page_id, 3),
            other => panic!("期望 Corruption，实际 {:?}", other.map(|_| ())),
        }
        // 其他页仍可正常读取
        pager.read_page(2).unwrap();
        cleanup(&path);
    }

    #[test]
    fn freed_page_is_reused() {
        let path = temp_path("freelist");
        let mut pager = Pager::open_or_create(&path).unwrap();
        let (a, _) = pager.allocate_page(PageType::Heap).unwrap();
        let (b, _) = pager.allocate_page(PageType::Heap).unwrap();
        let (c, _) = pager.allocate_page(PageType::Heap).unwrap();
        assert_eq!((a, b, c), (1, 2, 3));

        pager.free_page(b).unwrap();
        assert_eq!(pager.meta().free_list_head, b);
        let count_before = pager.page_count();

        let (reused, page) = pager.allocate_page(PageType::BtreeLeaf).unwrap();
        assert_eq!(reused, b);
        assert_eq!(pager.page_count(), count_before, "复用不应扩展文件");
        assert_eq!(page.page_type().unwrap(), PageType::BtreeLeaf);

        // 再分配一次应继续追加
        let (next, _) = pager.allocate_page(PageType::Heap).unwrap();
        assert_eq!(next, 4);
        cleanup(&path);
    }

    #[test]
    fn meta_roundtrip() {
        let path = temp_path("meta");
        {
            let mut pager = Pager::open_or_create(&path).unwrap();
            let mut meta = *pager.meta();
            meta.catalog_root = 42;
            meta.next_ts = 9_999_999_999;
            meta.checkpoint_lsn = 12345;
            meta.next_txn_id = 77;
            meta.meta_lsn = 999;
            pager.meta = meta;
            pager.persist_meta().unwrap();
            pager.flush().unwrap();
        }
        let pager = Pager::open_or_create(&path).unwrap();
        assert_eq!(pager.meta().catalog_root, 42);
        assert_eq!(pager.meta().next_ts, 9_999_999_999);
        assert_eq!(pager.meta().checkpoint_lsn, 12345);
        assert_eq!(pager.meta().next_txn_id, 77);
        assert_eq!(pager.meta().meta_lsn, 999);
        cleanup(&path);
    }

    #[test]
    fn truncated_file_is_rejected() {
        let path = temp_path("truncated");
        {
            let mut f = File::create(&path).unwrap();
            f.write_all(&[7u8; 100]).unwrap();
        }
        match Pager::open_or_create(&path) {
            Err(DbError::Corruption { .. }) => {}
            other => panic!("期望 Corruption，实际 {:?}", other.map(|_| ())),
        }
        cleanup(&path);
    }

    #[test]
    fn meta_page_id_is_never_allocated() {
        let path = temp_path("metaid");
        let mut pager = Pager::open_or_create(&path).unwrap();
        for _ in 0..10 {
            let (pid, _) = pager.allocate_page(PageType::Heap).unwrap();
            assert_ne!(pid, META_PAGE_ID);
        }
        assert!(pager.free_page(META_PAGE_ID).is_err());
        cleanup(&path);
    }

    #[test]
    fn missing_tail_pages_are_extended_instead_of_failing() {
        // 模拟「META 已落盘、页还没写」的崩溃：把文件截短一页
        let path = temp_path("shortfile");
        {
            let mut pager = Pager::open_or_create(&path).unwrap();
            for _ in 0..3 {
                pager.allocate_page(PageType::Heap).unwrap();
            }
            pager.flush().unwrap();
        }
        let expected = std::fs::metadata(&path).unwrap().len() - PAGE_SIZE as u64;
        let f = OpenOptions::new().write(true).open(&path).unwrap();
        f.set_len(expected).unwrap();
        f.sync_data().unwrap();
        drop(f);

        let mut pager = Pager::open_or_create(&path).unwrap();
        assert_eq!(pager.page_count(), 4);
        assert_eq!(pager.file_page_count().unwrap(), 4, "缺口必须被补成空页");
        // 补出来的页是可读的 FREE 页，而不是校验失败
        let page = pager.read_page(3).unwrap();
        assert_eq!(page.page_type().unwrap(), PageType::Free);
        cleanup(&path);
    }

    #[test]
    fn allocate_logs_new_page_before_touching_file() {
        let path = temp_path("alloclog");
        let wal_path = path.with_extension("wal");
        let mut pager = Pager::open_or_create(&path).unwrap();
        let wal = Wal::open(&wal_path, 0).unwrap();
        let handle = Rc::new(RefCell::new(wal));
        pager.attach_wal(handle.clone());

        let (pid1, page1) = pager.allocate_page(PageType::Heap).unwrap();
        let first_meta_lsn = pager.meta().meta_lsn;
        let (pid2, page2) = pager.allocate_page(PageType::Heap).unwrap();

        // 第一条 NEW_PAGE 的 lsn 就是文件头之后的第一偏移（M10 起头是 12 字节）。
        // page_lsn 0 因此可以被安全地用作「这一页从未写过日志」。
        assert_eq!(page1.page_lsn(), crate::wal::log::WAL_HEADER_SIZE);
        assert!(page2.page_lsn() > page1.page_lsn());
        assert!(
            first_meta_lsn > page1.page_lsn(),
            "UPDATE_META 排在 NEW_PAGE 之后"
        );
        assert!(
            pager.meta().meta_lsn > first_meta_lsn,
            "每次分配都要刷新 META 快照"
        );

        handle.borrow_mut().flush_all().unwrap();
        let bytes = std::fs::read(&wal_path).unwrap();

        // 记录顺序：NEW_PAGE(1) → UPDATE_META → NEW_PAGE(2) → UPDATE_META
        let hdr = crate::wal::log::WAL_HEADER_SIZE as usize;
        let (r0, n0) = crate::wal::record::Record::decode(&bytes[hdr..], hdr as u32).unwrap();
        assert_eq!(r0.lsn, page1.page_lsn());
        match r0.payload {
            Payload::NewPage { page_id, page_type } => {
                assert_eq!(page_id, pid1);
                assert_eq!(page_type, PageType::Heap as u8);
            }
            other => panic!("第一条记录应是 NEW_PAGE，实际 {other:?}"),
        }
        let off1 = r0.lsn as usize + n0;
        let (r1, n1) = crate::wal::record::Record::decode(&bytes[off1..], off1 as u32).unwrap();
        assert_eq!(r1.lsn, first_meta_lsn);
        assert!(matches!(r1.payload, Payload::UpdateMeta(_)));

        let off2 = off1 + n1;
        let (r2, _) = crate::wal::record::Record::decode(&bytes[off2..], off2 as u32).unwrap();
        assert_eq!(
            r2.lsn,
            page2.page_lsn(),
            "页 2 的 page_lsn 必须等于它的 NEW_PAGE lsn"
        );
        assert!(matches!(
            r2.payload,
            Payload::NewPage { page_id, .. } if page_id == pid2
        ));

        drop(pager);
        cleanup(&path);
        cleanup(&wal_path);
    }
}
