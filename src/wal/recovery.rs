//! 崩溃恢复：单趟 redo（DESIGN §5.4）。
//!
//! 为什么把 Analysis 和 Redo 合并成一趟：
//! ARIES 的三阶段里，Analysis 的目的是算出「脏页表最小 rec_lsn」来缩小 redo 起点。
//! 检查点只会回收已经持久化的数据对应的 WAL，redo 可从文件头后的第一条记录开始，
//! 而 `page_lsn < record.lsn` 的判据会让已经落盘的记录被整条跳过。
//! 于是少一趟扫描、少一份需要维护的脏页表，正确性不依赖任何统计信息。
//!
//! 仍然保留 Analysis 的**副产品**：事务表。它用来区分「已提交」与 loser，
//! 崩溃统计和（v4 的）undo 都要用。
//!
//! 三件必须记住的事：
//! 1. redo 阶段**不区分事务归属**，loser 的记录也要重放（ARIES 的正确性依赖这点）。
//! 2. 本函数不做 undo：loser 的撤销在 `Database::open` 里做（需要 catalog 才能重建索引）。
//!    这里只负责把「谁没提交、它的链尾在哪」算出来。
//! 3. 尾部「撕裂记录」只能截断，不能修补。中间出现空洞则视为真实损坏并报错。

use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use crate::common::consts::PAGE_SIZE;
use crate::common::crc32c::crc32c;
use crate::common::error::{DbError, Result};
use crate::storage::page::{Page, PageType};
use crate::storage::pager::{Meta, Pager};
use crate::wal::log::{end_lsn, read_header, WAL_HEADER_SIZE};
use crate::wal::record::{
    MetaImage, Payload, Record, MAX_PAYLOAD_SIZE, RECORD_HEADER_SIZE, RECORD_TRAILER_SIZE,
};

/// 恢复阶段同时缓存的页数上限。超过就整体写回，避免大库恢复时吃满内存。
const PAGE_CACHE_LIMIT: usize = 2048;
const MIN_RECORD_SIZE: usize = RECORD_HEADER_SIZE + RECORD_TRAILER_SIZE;
const MAX_RECORD_SIZE: usize = MIN_RECORD_SIZE + MAX_PAYLOAD_SIZE;

/// 一个「崩溃时还在跑」的事务。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Loser {
    pub txn_id: u32,
    /// 它的最后一条日志记录的 lsn。
    pub last_lsn: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryOutcome {
    /// 恢复后 WAL 的下一条记录 lsn（= 有效字节长度）。
    pub next_lsn: u32,
    pub records: u64,
    pub redone: u64,
    pub skipped: u64,
    pub meta_updates: u64,
    /// 尾部被截断的字节数（>0 说明崩溃时正在写一条记录）。
    pub truncated_bytes: u64,
    /// 已提交事务数（含 txn_id = 0 的自动提交记录）。
    pub committed_txns: u32,
    /// 崩溃时仍未提交的事务。`last_lsn` 是它在日志里的最后一条记录，
    /// 恢复阶段靠它把事务「接回」日志链再回滚。
    pub losers: Vec<Loser>,
    /// 日志里明确写过 ABORT 的事务号（回滚过的）。启动时据此重建事务状态表，
    /// 保证「已中止事务写下的行」即使 undo 没做完也永远不可见。
    pub aborted_txns: Vec<u32>,
    pub max_txn_id: u32,
}

/// 对 `pager` 执行恢复。返回时：所有重放页已落盘并 fsync，META 已更新，
/// WAL 文件已截断到最后一个完整记录。
pub fn recover(pager: &mut Pager, wal_path: &Path) -> Result<RecoveryOutcome> {
    let mut outcome = RecoveryOutcome::default();
    let (mut file, file_len) = match File::open(wal_path) {
        Ok(file) => {
            let len = file.metadata()?.len();
            (Some(file), len)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (None, 0),
        Err(err) => return Err(err.into()),
    };
    if file_len < u64::from(WAL_HEADER_SIZE) {
        // 已初始化的数据库需要原日志的 LSN 基准，否则页上的旧 LSN 会挡住未来重放。
        if *pager.meta() != Meta::default() {
            return Err(DbError::Corruption {
                page_id: u32::MAX,
                reason: "已有数据库的 WAL 缺失或文件头不完整",
            });
        }
        if file_len > 0 {
            outcome.truncated_bytes = file_len;
            let f = std::fs::OpenOptions::new().write(true).open(wal_path)?;
            f.set_len(0)?;
            f.sync_data()?;
        }
        return Ok(outcome);
    }
    let mut file = file.take().expect("至少已读到一个完整文件头");
    let base = read_header(&mut file)?;
    end_lsn(base, file_len)?;

    let on_disk_meta = *pager.meta();
    let mut reader = RecordReader::new(file, file_len, base);
    let mut txns: HashMap<u32, TxnState> = HashMap::new();
    // 每个事务的最后一条记录（loser 回滚要从这里逆序走 prev_lsn 链）
    let mut last_lsn: HashMap<u32, u32> = HashMap::new();
    let mut pages = RedoPages::new(pager);

    while let Some(rec) = reader.next()? {
        outcome.records += 1;
        outcome.max_txn_id = outcome.max_txn_id.max(rec.txn_id);
        if rec.txn_id != 0 {
            last_lsn.insert(rec.txn_id, rec.lsn);
        }

        match rec.kind {
            crate::wal::record::RecordType::Begin => {
                txns.insert(rec.txn_id, TxnState::Active);
            }
            crate::wal::record::RecordType::Commit => {
                txns.insert(rec.txn_id, TxnState::Committed);
            }
            crate::wal::record::RecordType::Abort => {
                txns.insert(rec.txn_id, TxnState::Aborted);
            }
            _ => {}
        }

        if apply(&mut pages, &rec, &mut outcome)? {
            outcome.redone += 1;
        } else if rec.kind.is_redoable() {
            outcome.skipped += 1;
        }
    }

    let valid_end = reader.pos;
    outcome.next_lsn = end_lsn(base, valid_end)?;
    if on_disk_meta.meta_lsn >= outcome.next_lsn {
        return Err(DbError::Corruption {
            page_id: u32::MAX,
            reason: "数据文件的 META LSN 超出有效 WAL 范围",
        });
    }
    pages.flush_all()?;
    drop(pages);

    // META 页在 redo 里只更新了内存副本，这里落盘。
    if *pager.meta() != on_disk_meta {
        pager.persist_meta_now()?;
    }
    pager.flush()?;

    // 截断撕裂尾部：这是「部分写」唯一合法的处理方式（DESIGN §5.4）。
    if valid_end < file_len {
        outcome.truncated_bytes = file_len - valid_end;
        let f = std::fs::OpenOptions::new().write(true).open(wal_path)?;
        f.set_len(valid_end)?;
        f.sync_data()?;
    }

    outcome.committed_txns = txns
        .values()
        .filter(|s| matches!(s, TxnState::Committed))
        .count() as u32;
    outcome.losers = {
        let mut v: Vec<Loser> = txns
            .iter()
            .filter(|(id, s)| **id != 0 && matches!(s, TxnState::Active))
            .map(|(id, _)| Loser {
                txn_id: *id,
                last_lsn: last_lsn.get(id).copied().unwrap_or(0),
            })
            .collect();
        v.sort_unstable_by_key(|l| l.txn_id);
        v
    };
    outcome.aborted_txns = {
        let mut v: Vec<u32> = txns
            .iter()
            .filter(|(id, s)| **id != 0 && matches!(s, TxnState::Aborted))
            .map(|(id, _)| *id)
            .collect();
        v.sort_unstable();
        v
    };
    Ok(outcome)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TxnState {
    Active,
    Committed,
    Aborted,
}

/// 重放一条记录。返回 true 表示真的修改了页（用于统计）。
fn apply(pages: &mut RedoPages<'_>, rec: &Record, outcome: &mut RecoveryOutcome) -> Result<bool> {
    match &rec.payload {
        Payload::NewPage { page_id, page_type } => {
            let ty = PageType::from_u8(*page_type).ok_or(DbError::Corruption {
                page_id: *page_id,
                reason: "NEW_PAGE 记录里的页类型非法",
            })?;
            pages.with_page(*page_id, |page| {
                if page.page_lsn() >= rec.lsn {
                    return Ok(false);
                }
                page.init(ty);
                page.set_page_lsn(rec.lsn);
                Ok(true)
            })
        }
        Payload::Insert {
            page_id,
            slot_id,
            tuple,
        } => pages.with_page(*page_id, |page| {
            if page.page_lsn() >= rec.lsn {
                return Ok(false);
            }
            page.put_record_at(*slot_id, tuple)?;
            page.set_page_lsn(rec.lsn);
            Ok(true)
        }),
        Payload::Update {
            page_id,
            slot_id,
            after,
            ..
        } => pages.with_page(*page_id, |page| {
            if page.page_lsn() >= rec.lsn {
                return Ok(false);
            }
            page.put_record_at(*slot_id, after)?;
            page.set_page_lsn(rec.lsn);
            Ok(true)
        }),
        Payload::Delete {
            page_id, slot_id, ..
        } => pages.with_page(*page_id, |page| {
            if page.page_lsn() >= rec.lsn {
                return Ok(false);
            }
            if *slot_id >= page.slot_count() {
                return Err(DbError::Corruption {
                    page_id: *page_id,
                    reason: "DELETE 重放时槽位不存在",
                });
            }
            page.delete_record(*slot_id)?;
            page.set_page_lsn(rec.lsn);
            Ok(true)
        }),
        Payload::BtreeInsert {
            page_id,
            pos,
            entry,
            ..
        } => pages.with_page(*page_id, |page| {
            if page.page_lsn() >= rec.lsn {
                return Ok(false);
            }
            page.insert_record_at(*pos, entry)?;
            page.set_page_lsn(rec.lsn);
            Ok(true)
        }),
        Payload::BtreeDelete { page_id, pos, .. } => pages.with_page(*page_id, |page| {
            if page.page_lsn() >= rec.lsn {
                return Ok(false);
            }
            page.remove_record_at(*pos)?;
            page.set_page_lsn(rec.lsn);
            Ok(true)
        }),
        Payload::SetNextPage { page_id, next_page } => pages.with_page(*page_id, |page| {
            if page.page_lsn() >= rec.lsn {
                return Ok(false);
            }
            page.set_next_page(*next_page);
            page.set_page_lsn(rec.lsn);
            Ok(true)
        }),
        Payload::PageImage { page_id, image } => pages.with_page(*page_id, |page| {
            if page.page_lsn() >= rec.lsn {
                return Ok(false);
            }
            if image.len() != PAGE_SIZE {
                return Err(DbError::Corruption {
                    page_id: *page_id,
                    reason: "PAGE_IMAGE 长度不是 4096 字节",
                });
            }
            // 整页覆盖：镜像里的 lsn 是压缩当时的值，统一打成记录自身的 lsn，
            // 让「重放一次」与「重放两次」得到同一页（幂等判据靠的就是它）。
            page.raw_bytes_mut().copy_from_slice(image);
            page.set_page_lsn(rec.lsn);
            page.reseal();
            Ok(true)
        }),
        Payload::BtreeStructure { pages: images } => {
            // 一次分裂涉及多个页。完整 WAL 记录才可进入本分支；逐页的 LSN
            // 判据允许恢复中途再次崩溃，并保护已经写入后续记录的页。
            let mut redone = false;
            for (page_id, image) in images {
                // 镜像来自普通 B+Tree 页，不允许修改 META、HEAP 或 FREE 页。
                let mut replacement = Page::from_bytes(*page_id, image)?;
                if !replacement.page_type()?.is_btree() {
                    return Err(DbError::Corruption {
                        page_id: *page_id,
                        reason: "B+Tree 结构镜像页类型非法",
                    });
                }
                redone |= pages.with_page(*page_id, |page| {
                    if page.page_lsn() >= rec.lsn {
                        return Ok(false);
                    }
                    replacement.set_page_lsn(rec.lsn);
                    *page = replacement;
                    Ok(true)
                })?;
            }
            Ok(redone)
        }
        Payload::UpdateMeta(img) => {
            outcome.meta_updates += 1;
            // 幂等判据用记录自身的 lsn（写入时 `MetaImage::meta_lsn` 已打成同一个值）。
            if rec.lsn <= pages.meta_lsn() {
                return Ok(false);
            }
            debug_assert_eq!(img.meta_lsn, rec.lsn, "META 快照的生效戳必须等于记录 lsn");
            // `page_count` 是**高水位**，重放时只能升不能降：日志开头那些「只有 2 页」
            // 的历史快照一旦被应用，就会把已经存在于文件里的页判成越界，随后的
            // BTREE_INSERT 直接报 Corruption。真正安全的做法是取最大值——
            // 页数在日志的生命周期里从不减少，这是它区别于 free_list_head 的地方。
            let mut next = meta_from_image(img);
            next.page_count = next.page_count.max(pages.page_count());
            *pages.meta_mut() = next;
            Ok(true)
        }
        // 事务控制、CLR、checkpoint 标记：本阶段不产生页修改
        Payload::Empty | Payload::Clr { .. } => Ok(false),
    }
}

fn meta_from_image(img: &MetaImage) -> Meta {
    Meta {
        page_count: img.page_count,
        free_list_head: img.free_list_head,
        catalog_root: img.catalog_root,
        next_txn_id: img.next_txn_id,
        next_ts: img.next_ts,
        checkpoint_lsn: img.checkpoint_lsn,
        meta_lsn: img.meta_lsn,
    }
}

// ---------- WAL 读取 ----------

struct RecordReader {
    file: BufReader<File>,
    bytes: Vec<u8>,
    file_len: u64,
    pos: u64,
    /// lsn 基准：偏移 `off` 处的记录 lsn = `base + off`
    base: u32,
}

impl RecordReader {
    fn new(file: File, file_len: u64, base: u32) -> Self {
        RecordReader {
            file: BufReader::with_capacity(64 * 1024, file),
            bytes: Vec::new(),
            file_len,
            // 调用方已经读取文件头，文件游标位于第一条记录。
            pos: u64::from(WAL_HEADER_SIZE),
            base,
        }
    }

    /// 取下一条记录。返回 None 表示到达有效尾部（可能是干净结尾，也可能是撕裂记录）。
    fn next(&mut self) -> Result<Option<Record>> {
        if self.pos + MIN_RECORD_SIZE as u64 > self.file_len {
            return Ok(None);
        }

        let mut header = [0u8; RECORD_HEADER_SIZE];
        self.file.read_exact(&mut header)?;
        let payload_len = u16::from_le_bytes([header[14], header[15]]) as usize;
        let total = MIN_RECORD_SIZE + payload_len;

        if self.pos + total as u64 > self.file_len {
            // payload_len 声称的长度超过文件剩余长度。可能是撕裂尾，也可能是头被写坏
            // 导致长度字段是垃圾——必须区分，否则会把「中间空洞」当尾部静默截断。
            return self.check_tail();
        }

        self.bytes.resize(total, 0);
        self.bytes[..RECORD_HEADER_SIZE].copy_from_slice(&header);
        self.file
            .read_exact(&mut self.bytes[RECORD_HEADER_SIZE..])?;

        match Record::decode(&self.bytes, self.base + self.pos as u32) {
            Ok((rec, used)) => {
                debug_assert_eq!(used, total);
                self.pos += total as u64;
                Ok(Some(rec))
            }
            Err(err) => {
                // 完整且 checksum 正确的记录属于格式错误，不能作为撕裂尾静默删除。
                let crc_at = total - RECORD_TRAILER_SIZE;
                let stored = u32::from_le_bytes(self.bytes[crc_at..].try_into().unwrap());
                if crc32c(&self.bytes[..crc_at]) == stored {
                    return Err(err);
                }
                self.check_tail()
            }
        }
    }

    /// 在下一条记录可能开始的范围内寻找有效记录，读取窗口须容纳记录的完整内容。
    fn check_tail(&mut self) -> Result<Option<Record>> {
        let start = self.pos + 1;
        let bytes = (self.file_len - start).min((2 * MAX_RECORD_SIZE - 1) as u64) as usize;
        self.bytes.resize(bytes, 0);
        self.file.seek(SeekFrom::Start(start))?;
        self.file.read_exact(&mut self.bytes)?;

        for (offset, prefix) in self.bytes.windows(4).take(MAX_RECORD_SIZE).enumerate() {
            let expected = self.base + start as u32 + offset as u32;
            if prefix == expected.to_le_bytes()
                && Record::decode(&self.bytes[offset..], expected).is_ok()
            {
                return Err(DbError::Corruption {
                    page_id: u32::MAX,
                    reason: "WAL 中间存在损坏记录（其后仍有合法记录），拒绝继续恢复",
                });
            }
        }
        Ok(None)
    }
}

// ---------- redo 页缓存 ----------

struct RedoPages<'a> {
    pager: &'a mut Pager,
    cache: HashMap<u32, (Page, bool)>,
    applied: u64,
}

impl<'a> RedoPages<'a> {
    fn new(pager: &'a mut Pager) -> Self {
        RedoPages {
            pager,
            cache: HashMap::new(),
            applied: 0,
        }
    }

    fn meta_lsn(&self) -> u32 {
        self.pager.meta().meta_lsn
    }

    fn meta_mut(&mut self) -> &mut Meta {
        self.pager.meta_mut()
    }

    fn page_count(&self) -> u32 {
        self.pager.meta().page_count
    }

    fn with_page(
        &mut self,
        page_id: u32,
        f: impl FnOnce(&mut Page) -> Result<bool>,
    ) -> Result<bool> {
        // 0 号页是 META，只能通过 UPDATE_META 逻辑记录更新。
        // 若日志里出现指向 0 号页的页级记录，那是数据损坏，绝不能把它当普通页写回去。
        if page_id == 0 {
            return Err(DbError::Corruption {
                page_id: 0,
                reason: "WAL 中出现指向 META 页的页级记录",
            });
        }
        if !self.cache.contains_key(&page_id) {
            // 先按上限腾地方再插入，否则 flush 会把刚插进来的页也清掉
            if self.cache.len() >= PAGE_CACHE_LIMIT {
                self.flush_all()?;
            }
            let loaded = match self.pager.read_page_opt(page_id)? {
                Some(page) => page,
                // 文件里还没有这一页（崩溃发生在扩展文件之前）：先造一个空页，
                // 随后的 NEW_PAGE 记录会把它初始化成正确类型。
                None => Page::new(PageType::Free),
            };
            self.cache.insert(page_id, (loaded, false));
        }
        let (page, dirty) = self.cache.get_mut(&page_id).expect("刚插入");
        let changed = f(page)?;
        *dirty |= changed;
        Ok(changed)
    }

    fn flush_all(&mut self) -> Result<()> {
        if self.cache.is_empty() {
            return Ok(());
        }
        // 按页号顺序写回，减少随机 IO
        let mut dirty: Vec<_> = self
            .cache
            .drain()
            .filter_map(|(id, (page, dirty))| dirty.then_some((id, page)))
            .collect();
        dirty.sort_unstable_by_key(|(id, _)| *id);
        for (id, page) in dirty {
            self.pager.write_page_at(id, &page)?;
            self.applied += 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::consts::PAGE_SIZE;

    fn temp_path(tag: &str) -> std::path::PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "minidb_rec_{tag}_{}_{}.db",
            std::process::id(),
            nanos
        ))
    }

    #[test]
    fn empty_wal_is_noop() {
        let path = temp_path("empty");
        let mut pager = Pager::open_or_create(&path).unwrap();
        let out = recover(&mut pager, &path.with_extension("nope")).unwrap();
        assert_eq!(out.records, 0);
        assert_eq!(out.next_lsn, 0);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn page_cache_flushes_beyond_limit() {
        let path = temp_path("cache");
        let mut pager = Pager::open_or_create(&path).unwrap();
        for i in 1..=(PAGE_CACHE_LIMIT as u32 + 10) {
            pager.allocate_page(PageType::Heap).unwrap();
            debug_assert!(i > 0);
        }
        let mut pages = RedoPages::new(&mut pager);
        for i in 1..=(PAGE_CACHE_LIMIT as u32 + 10) {
            pages
                .with_page(i, |p| {
                    p.insert_record(b"x")?;
                    Ok(true)
                })
                .unwrap();
        }
        pages.flush_all().unwrap();
        assert!(pages.cache.is_empty());
        let pager = pages.pager;
        for i in 1..=(PAGE_CACHE_LIMIT as u32 + 10) {
            let page = pager.read_page(i).unwrap();
            assert_eq!(page.get_record(0).unwrap(), b"x");
        }
        let _ = std::fs::remove_file(&path);
        let _ = PAGE_SIZE;
    }

    #[test]
    fn recovery_does_not_rewrite_pages_that_are_already_current() {
        let path = temp_path("clean_cache");
        let mut pager = Pager::open_or_create(&path).unwrap();
        let (id, _) = pager.allocate_page(PageType::Heap).unwrap();
        let mut pages = RedoPages::new(&mut pager);
        assert!(!pages.with_page(id, |_| Ok(false)).unwrap());
        pages.flush_all().unwrap();
        assert_eq!(pages.applied, 0);
        drop(pages);
        drop(pager);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn corruption_before_maximum_length_record_is_detected() {
        let path = temp_path("long_record");
        let make_record = |lsn| {
            Record::new(
                lsn,
                0,
                0,
                Payload::Insert {
                    page_id: 1,
                    slot_id: 0,
                    tuple: vec![42; MAX_PAYLOAD_SIZE - 6],
                },
            )
            .encode()
            .unwrap()
        };
        let mut first = make_record(WAL_HEADER_SIZE);
        let second = make_record(WAL_HEADER_SIZE + first.len() as u32);
        first[RECORD_HEADER_SIZE + 10] ^= 1;
        let mut bytes = vec![0; WAL_HEADER_SIZE as usize];
        bytes.extend(first);
        bytes.extend(second);
        std::fs::write(&path, &bytes).unwrap();
        let mut file = File::open(&path).unwrap();
        file.seek(SeekFrom::Start(WAL_HEADER_SIZE.into())).unwrap();
        let mut reader = RecordReader::new(file, bytes.len() as u64, 0);
        assert!(matches!(reader.next(), Err(DbError::Corruption { .. })));
        drop(reader);
        let _ = std::fs::remove_file(path);
    }
}
