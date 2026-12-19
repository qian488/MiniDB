//! WAL 写入器（DESIGN §5.2、§5.3）。
//!
//! 三条不变量在本模块里是这样落地的：
//!
//! | 不变量 | 落地点 |
//! | --- | --- |
//! | Log before data | `flush_until(lsn)`：页刷盘前必须先调用（入口在 buffer pool） |
//! | Commit durability | `commit()` 追加 COMMIT 后**无条件** `sync_data` 才返回 |
//! | Redo 幂等 | 由 `page_lsn` 保证，本模块只负责让 lsn 单调且等于文件偏移 |
//!
//! 为什么 lsn 用「文件字节偏移 + base」而不是纯自增序号：
//! - `flush_until(lsn)` 直接变成「确保文件长度 ≥ lsn - base + 记录长度」，无需维护映射表；
//! - 恢复阶段截断撕裂尾部时，偏移天然就是下一条记录的 lsn，不会与历史 lsn 冲突；
//! - 代价是要多存一个 `base_lsn`，收益是 checkpoint 后可以换新文件（M10）：
//!   `base` 前移到原日志末尾，旧记录整个丢掉，而 lsn 仍然单调。若不换文件，
//!   日志只增不减，恢复时间随历史线性增长，上限 4GB。

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::common::error::{DbError, Result};
use crate::wal::record::{Payload, Record, RecordType};

/// WAL 文件头（4 字节）。
///
/// 存在的唯一目的：**让 lsn 0 永不出现**。页头里的 `page_lsn == 0` 必须能无歧义地表示
/// 「这一页从未写过日志」，而 lsn 又是文件字节偏移——不占掉前 4 字节，第一条记录的 lsn
/// 就会是 0，于是「还没重放过」和「已重放过第一条记录」在 `page_lsn < lsn` 这个闸门上
/// 无法区分，首条 NEW_PAGE 会被静默跳过。
pub const WAL_MAGIC: [u8; 4] = *b"MDW1";
/// 头部长度 = 第一条记录的起始偏移（lsn 的下限）。
///
/// M10 起头部从 4 字节扩到 12：`magic(4) ‖ base_lsn(4) ‖ reserved(4)`。
/// `base_lsn` 让 lsn 与「文件偏移」解耦——`lsn = base + offset`——这样 checkpoint
/// 后可以把日志前半段整个丢掉（换一个新文件、base 前移），而 lsn 仍然单调递增。
/// 这是「WAL 只增不减、上限 4GB」这个限制的解法，也是 `page_lsn` 闸门继续成立的前提。
pub const WAL_HEADER_SIZE: u32 = 12;

pub(crate) fn read_header(file: &mut impl Read) -> Result<u32> {
    let mut head = [0u8; WAL_HEADER_SIZE as usize];
    file.read_exact(&mut head)?;
    if head[..4] != WAL_MAGIC {
        return Err(DbError::Corruption {
            page_id: u32::MAX,
            reason: "WAL 文件头不匹配（不是 MiniDB 的日志文件）",
        });
    }
    if head[8..] != [0; 4] {
        return Err(DbError::Corruption {
            page_id: u32::MAX,
            reason: "WAL 文件头的保留字段非零（版本不匹配？）",
        });
    }
    Ok(u32::from_le_bytes([head[4], head[5], head[6], head[7]]))
}

pub(crate) fn end_lsn(base: u32, len: u64) -> Result<u32> {
    u32::try_from(len)
        .ok()
        .and_then(|len| base.checked_add(len))
        .ok_or(DbError::Corruption {
            page_id: u32::MAX,
            reason: "WAL 的逻辑长度超出 LSN 范围",
        })
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WalStats {
    pub appends: u64,
    pub flushes: u64,
    pub bytes_written: u64,
    pub commits: u64,
    pub begins: u64,
    /// checkpoint 换掉日志文件的次数（M10）
    pub truncations: u64,
}

struct ActiveTxn {
    id: u32,
    last_lsn: u32,
}

pub struct Wal {
    file: File,
    path: PathBuf,
    /// lsn 与文件偏移的基准：文件里偏移 `off` 处的记录 lsn = `base + off`。
    /// 新库为 0；每次 checkpoint 换新文件时前移到当时的 `next_lsn`。
    base: u32,
    /// 尚未 write 到文件的记录（group commit 的载体）。
    buf: Vec<u8>,
    /// 下一条记录的 lsn（= 当前文件逻辑长度）。
    next_lsn: u32,
    /// 已 fsync 的逻辑末尾，严格大于最后一条持久记录的起始 LSN。
    durable_end: u32,
    /// 最后一条已追加记录的 lsn。
    last_lsn: u32,
    txn: Option<ActiveTxn>,
    next_txn_id: u32,
    /// COMMIT 时是否 fsync。**关掉就等于放弃持久性**，只允许基准测试使用。
    sync_on_commit: bool,
    /// 写盘/fsync 失败后置位：此后任何追加都必须失败。
    ///
    /// 为什么不能「重试就行」：`commit` 里 COMMIT 记录已经进了缓冲区，若 flush 失败却
    /// 仍把 txn 置空，这条 COMMIT 会留在缓冲里，被下一次 flush 连带写出——事务在没被
    /// 确认的情况下就算提交了。宁可让库进入只读错误态，也不制造这种幽灵提交。
    poisoned: bool,
    abandoned: bool,
    stats: WalStats,
}

impl Wal {
    /// 打开（或创建）WAL 文件，从 `start_lsn` 处继续写。
    ///
    /// 调用约定：
    /// - 新库（文件不存在或为空）：`start_lsn` 必须为 0，本函数写文件头并 fsync；
    /// - 已有日志：`start_lsn` 必须等于 `base + 文件长度`（恢复流程已把撕裂尾截掉），
    ///   否则报错。
    pub fn open(path: impl AsRef<Path>, start_lsn: u32) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        let mut len = file.metadata()?.len();
        let base;
        if len == 0 {
            // 新库：先写文件头并 fsync，否则下次打开会读到半截 magic
            if start_lsn != 0 {
                return Err(DbError::Internal("新建 WAL 时 start_lsn 必须为 0"));
            }
            file.write_all(&WAL_MAGIC)?;
            file.write_all(&0u32.to_le_bytes())?;
            file.write_all(&0u32.to_le_bytes())?;
            file.sync_data()?;
            #[cfg(unix)]
            sync_parent_dir(&path)?;
            base = 0;
            len = WAL_HEADER_SIZE as u64;
        } else {
            base = read_header(&mut file)?;
            if end_lsn(base, len)? != start_lsn {
                // 调用方与磁盘不一致：说明恢复阶段没有正确截断，或 base 读错了
                return Err(DbError::Corruption {
                    page_id: u32::MAX,
                    reason: "WAL 长度与恢复阶段报告的下一条 lsn 不一致",
                });
            }
        }
        // 文件里已有的字节都是上一次运行 fsync 过的（恢复阶段刚截断到记录边界）
        let durable_end = end_lsn(base, len)?;
        file.seek(SeekFrom::End(0))?;
        Ok(Wal {
            file,
            path,
            base,
            buf: Vec::new(),
            next_lsn: durable_end,
            durable_end,
            last_lsn: 0,
            txn: None,
            next_txn_id: 1,
            sync_on_commit: true,
            poisoned: false,
            abandoned: false,
            stats: WalStats::default(),
        })
    }

    /// 日志基准 lsn（文件偏移 0 对应的逻辑位置）。
    pub fn base_lsn(&self) -> u32 {
        self.base
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn next_lsn(&self) -> u32 {
        self.next_lsn
    }

    /// 已落盘的字节水位；等于 `next_lsn()` 表示日志全部 durable。
    pub fn durable_end(&self) -> u32 {
        self.durable_end
    }

    pub fn is_fully_durable(&self) -> bool {
        self.durable_end >= self.next_lsn
    }

    pub fn last_lsn(&self) -> u32 {
        self.last_lsn
    }

    /// 当前事务在日志里的最后一条记录的 lsn（回滚要从这里逆序走链）。
    ///
    /// 不能用 `last_lsn()`：那是**全局**最后追加的位置，而 `Wal::open` 之后
    /// 它是 0——恢复阶段正是靠这个值区分「还没写过」和「上一条在 0 号位置」。
    pub fn txn_last_lsn(&self) -> Option<u32> {
        self.txn.as_ref().map(|t| t.last_lsn)
    }

    /// 把当前事务「重新激活」到日志链上，用于崩溃后的回滚。
    ///
    /// 回滚要写新的日志记录（撤销动作本身也必须能重放），这些记录必须挂在
    /// 原事务的链尾，否则下一次崩溃就找不到它们。**不写 BEGIN 记录**：
    /// 原 BEGIN 已经在日志里了，再写一条会让恢复阶段看到两个同名事务。
    pub fn resume_for_rollback(&mut self, txn_id: u32, last_lsn: u32) {
        self.txn = Some(ActiveTxn {
            id: txn_id,
            last_lsn,
        });
    }

    /// 从文件里按 lsn 读一条记录（回滚时逆序走 `prev_lsn` 链）。
    ///
    /// 不走缓冲区：调用方必须先 `flush_all`，此时链上的记录都已经落盘。
    /// 自己开 `File` 而不是复用句柄，是为了不和写句柄的 seek 位置互相干扰。
    pub fn read_record_at(path: &Path, base: u32, lsn: u32) -> Result<Record> {
        Self::read_record_from(&mut File::open(path)?, base, lsn, &mut Vec::new())
    }

    pub(crate) fn read_record_from(
        file: &mut File,
        base: u32,
        lsn: u32,
        buf: &mut Vec<u8>,
    ) -> Result<Record> {
        let off = lsn.checked_sub(base).ok_or(DbError::Internal(
            "记录 lsn 早于 WAL 基准（日志已被 checkpoint 截断？）",
        ))?;
        if off < WAL_HEADER_SIZE {
            return Err(DbError::Corruption {
                page_id: u32::MAX,
                reason: "事务日志链指向 WAL 文件头",
            });
        }
        file.seek(SeekFrom::Start(off as u64))?;
        let mut header = [0u8; crate::wal::record::RECORD_HEADER_SIZE];
        file.read_exact(&mut header)?;
        let payload_len = u16::from_le_bytes([header[14], header[15]]) as usize;
        let total = crate::wal::record::RECORD_HEADER_SIZE
            + payload_len
            + crate::wal::record::RECORD_TRAILER_SIZE;
        buf.resize(total, 0);
        buf[..header.len()].copy_from_slice(&header);
        file.read_exact(&mut buf[header.len()..])?;
        let (rec, _used) = Record::decode(buf, lsn)?;
        Ok(rec)
    }

    pub fn stats(&self) -> WalStats {
        self.stats
    }

    /// 未落盘的日志字节数（用于诊断「日志积压」）。
    pub fn buffered_bytes(&self) -> usize {
        self.buf.len()
    }

    pub fn current_txn(&self) -> Option<u32> {
        self.txn.as_ref().map(|t| t.id)
    }

    /// 关闭 COMMIT 时的 fsync。
    ///
    /// 一旦关闭，`COMMIT` 返回后数据可能只在内核页缓存里，进程崩溃就能丢掉已提交事务。
    /// 仅用于基准测试里排除 fsync 噪声；**任何正确性测试都不允许打开**。
    pub fn set_sync_on_commit(&mut self, on: bool) {
        self.sync_on_commit = on;
    }

    pub fn sync_on_commit(&self) -> bool {
        self.sync_on_commit
    }

    /// 恢复阶段用来把 txn_id 推到历史最大值之后。
    pub fn seed_txn_id(&mut self, next: u32) {
        self.next_txn_id = next.max(1);
    }

    pub fn next_txn_id(&self) -> u32 {
        self.next_txn_id
    }

    // ---------- 事务 ----------

    pub fn begin(&mut self) -> Result<u32> {
        if self.txn.is_some() {
            return Err(DbError::Internal("已有活动事务（单写者模型不支持嵌套）"));
        }
        let id = self.next_txn_id;
        let next_id = id.checked_add(1).ok_or(DbError::TransactionIdExhausted)?;
        self.txn = Some(ActiveTxn { id, last_lsn: 0 });
        if let Err(err) = self.append_inner(RecordType::Begin, Payload::Empty) {
            self.txn = None;
            return Err(err);
        }
        self.next_txn_id = next_id;
        self.stats.begins += 1;
        Ok(id)
    }

    /// 提交：追加 COMMIT 后**必须** fsync 才返回（DESIGN §5.2 规则 2）。
    pub fn commit(&mut self, txn_id: u32) -> Result<()> {
        self.require_active(txn_id)?;
        self.append_inner(RecordType::Commit, Payload::Empty)?;
        if self.sync_on_commit {
            self.flush_all()?;
        } else {
            // 基准模式：只把字节交给内核，不做 fsync
            self.write_buffer()?;
        }
        self.txn = None;
        self.stats.commits += 1;
        Ok(())
    }

    /// 中止：只写 ABORT 记录并 fsync，**不做 undo**。
    ///
    /// undo 由 `txn::undo::rollback_txn` 在写这条记录**之前**完成——顺序不能反：
    /// 一旦 ABORT 落盘，恢复阶段就会把这个事务当成「已结束」，不再撤销它，
    /// 于是「撤销做了一半」的状态会被永久固化。
    pub fn abort(&mut self, txn_id: u32) -> Result<()> {
        self.require_active(txn_id)?;
        self.append_inner(RecordType::Abort, Payload::Empty)?;
        self.flush_all()?;
        self.txn = None;
        Ok(())
    }

    fn require_active(&self, txn_id: u32) -> Result<()> {
        match &self.txn {
            Some(t) if t.id == txn_id => Ok(()),
            Some(_t) => Err(DbError::Internal("提交/中止的事务号与当前活动事务不一致")),
            None => Err(DbError::Internal("没有活动事务")),
        }
    }

    // ---------- 日志追加 ----------

    /// 追加一条数据记录，返回其 lsn。记录自动挂到当前事务的 `prev_lsn` 链上。
    pub fn append(&mut self, payload: Payload) -> Result<u32> {
        let kind = payload.record_type();
        self.append_inner(kind, payload)
    }

    pub fn checkpoint_begin(&mut self) -> Result<u32> {
        self.append_inner(RecordType::CheckpointBegin, Payload::Empty)
    }

    pub fn checkpoint_end(&mut self) -> Result<u32> {
        self.append_inner(RecordType::CheckpointEnd, Payload::Empty)
    }

    fn append_inner(&mut self, kind: RecordType, payload: Payload) -> Result<u32> {
        self.require_healthy()?;
        let lsn = self.next_lsn;
        let (txn_id, prev_lsn) = match &self.txn {
            Some(t) => (t.id, t.last_lsn),
            // txn_id == 0 表示「无显式事务」的自动提交记录：恢复时一律视为已提交。
            None => (0, 0),
        };
        // META 快照的「生效戳」必须是**记录自身**的 lsn。
        // 若沿用上一条快照的 lsn，恢复时 `img.meta_lsn <= 已生效` 会把最新的一条
        // 也判成「已应用」而跳过——page_count 会静默回退，页变成不可达。
        let payload = match payload {
            Payload::UpdateMeta(mut img) => {
                img.meta_lsn = lsn;
                Payload::UpdateMeta(img)
            }
            other => other,
        };
        let record = Record::with_kind(lsn, txn_id, prev_lsn, kind, payload);
        let bytes = record.encode()?;
        let len = bytes.len() as u32;
        self.next_lsn = lsn
            .checked_add(len)
            .ok_or_else(|| DbError::Unsupported("WAL 的 32 位 LSN 已耗尽".into()))?;

        self.buf.extend_from_slice(&bytes);
        self.last_lsn = lsn;
        if let Some(t) = &mut self.txn {
            t.last_lsn = lsn;
        }
        self.stats.appends += 1;
        Ok(lsn)
    }

    // ---------- 持久化 ----------

    /// 确保 lsn 对应的记录（及其之前的全部记录）已经落盘并 fsync。
    ///
    /// 页刷盘前必须调用它（DESIGN §5.2 规则 1）。实现上总是把整个缓冲区刷掉——
    /// 这比「精确刷到某个 lsn」多做一点 IO，但单写者 + 页淘汰触发的场景下，
    /// 这点多余写入换来的是「不可能算错边界」。
    pub fn flush_until(&mut self, lsn: u32) -> Result<()> {
        // 记录从 lsn 开始、至少占 1 字节，所以「水位越过 lsn」等价于「这条记录已完整落盘」。
        if self.durable_end > lsn {
            return Ok(());
        }
        if lsn >= self.next_lsn {
            return Err(DbError::Internal("页的 LSN 未对应已追加的 WAL 记录"));
        }
        self.flush_all()
    }

    /// 把缓冲区写入文件并 fsync（group commit 的唯一实现点）。
    pub fn flush_all(&mut self) -> Result<()> {
        self.write_buffer()?;
        if self.durable_end < self.next_lsn {
            if let Err(err) = self.file.sync_data() {
                self.poisoned = true;
                return Err(DbError::Io(err));
            }
            self.stats.flushes += 1;
            self.durable_end = self.next_lsn;
        }
        Ok(())
    }

    /// 只把缓冲区写进文件（不 fsync）。
    fn write_buffer(&mut self) -> Result<()> {
        self.require_healthy()?;
        if !self.buf.is_empty() {
            if let Err(err) = self.file.write_all(&self.buf) {
                // 短写后由恢复截断；继续写无法确认之前的 COMMIT 是否已经生效。
                self.poisoned = true;
                return Err(DbError::Io(err));
            }
            self.stats.bytes_written += self.buf.len() as u64;
            self.buf.clear();
        }
        Ok(())
    }

    fn require_healthy(&self) -> Result<()> {
        if self.poisoned {
            return Err(DbError::Internal(
                "WAL 写盘失败后已进入错误态，必须重开数据库",
            ));
        }
        Ok(())
    }

    /// checkpoint 之后重写日志：丢掉此前的全部记录（M10，DESIGN §5.5）。
    ///
    /// 前提由 `BufferPool::checkpoint` 保证：所有脏页与 META 都已 fsync，且没有活动
    /// 事务（有就原样返回——否则会把它尚未提交的 BEGIN/INSERT 一起丢掉）。
    ///
    /// 实现是「写新文件再 rename 覆盖」而不是原地截断：原地截断会在「头写了一半」
    /// 的窗口里留下无法解析的文件，rename 是原子的，最坏情况是换了个空日志。
    /// 换文件后 `base` 前移到原来的 `next_lsn`，所以后续 lsn 仍然单调——
    /// 页里的 `page_lsn`（都小于新 base）不会与新记录冲突。
    pub fn truncate_at_checkpoint(&mut self) -> Result<()> {
        if self.txn.is_some() {
            return Ok(());
        }
        self.flush_all()?;
        let base = self.next_lsn;
        if base == self.base + WAL_HEADER_SIZE {
            return Ok(()); // 已经是空日志，不必再换一次文件
        }
        let next_lsn = base
            .checked_add(WAL_HEADER_SIZE)
            .ok_or_else(|| DbError::Unsupported("WAL 的 32 位 LSN 已耗尽".into()))?;

        let tmp = self.path.with_extension("wal.new");
        let mut replacement = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&tmp)?;
        replacement.write_all(&WAL_MAGIC)?;
        replacement.write_all(&base.to_le_bytes())?;
        replacement.write_all(&0u32.to_le_bytes())?;
        replacement.sync_data()?;
        std::fs::rename(&tmp, &self.path)?;

        // 保留位置已在文件末尾的句柄。rename 成功后无需再次打开文件。
        self.file = replacement;
        self.base = base;
        self.next_lsn = next_lsn;
        self.durable_end = self.next_lsn;
        self.last_lsn = 0;
        self.buf.clear();
        self.stats.truncations += 1;
        #[cfg(unix)]
        if let Err(err) = sync_parent_dir(&self.path) {
            self.poisoned = true;
            return Err(DbError::Io(err));
        }
        Ok(())
    }

    /// 模拟进程崩溃：丢弃未落盘的日志缓冲，且析构时不再刷。
    ///
    /// 语义上等价于 `kill -9`——已 `write` 到 OS 的字节保留，进程内缓冲丢失。
    pub fn abandon(&mut self) {
        self.buf.clear();
        self.abandoned = true;
    }

    pub fn is_abandoned(&self) -> bool {
        self.abandoned
    }

    pub fn is_poisoned(&self) -> bool {
        self.poisoned
    }
}

#[cfg(unix)]
fn sync_parent_dir(path: &Path) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    File::open(parent)?.sync_all()
}

impl Drop for Wal {
    fn drop(&mut self) {
        if self.abandoned || self.poisoned {
            return;
        }
        // 尽力刷日志；失败无法上报，调用方应显式 checkpoint。
        let _ = self.flush_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn temp_path(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "minidb_wal_{tag}_{}_{}.wal",
            std::process::id(),
            nanos
        ))
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_file(path);
    }

    fn insert(page_id: u32, slot_id: u16, bytes: &[u8]) -> Payload {
        Payload::Insert {
            page_id,
            slot_id,
            tuple: bytes.to_vec(),
        }
    }

    #[test]
    fn lsn_equals_byte_offset() {
        let path = temp_path("lsn");
        let mut wal = Wal::open(&path, 0).unwrap();
        let l1 = wal.append(insert(1, 0, b"aaa")).unwrap();
        let l2 = wal.append(insert(1, 1, b"bbbb")).unwrap();
        assert_eq!(l1, WAL_HEADER_SIZE, "第一条记录紧跟 4 字节文件头");
        assert_eq!(
            l2 as usize,
            WAL_HEADER_SIZE as usize + 16 + 4 + 2 + 3 + 4,
            "lsn 必须是字节偏移"
        );
        assert_eq!(wal.next_lsn(), l2 + 16 + 4 + 2 + 4 + 4);
        drop(wal);
        cleanup(&path);
    }

    #[test]
    fn transaction_id_exhaustion_is_explicit() {
        let path = temp_path("txn_exhaustion");
        let mut wal = Wal::open(&path, 0).unwrap();
        wal.seed_txn_id(u32::MAX - 1);
        let id = wal.begin().unwrap();
        assert_eq!(id, u32::MAX - 1);
        wal.commit(id).unwrap();
        assert!(matches!(wal.begin(), Err(DbError::TransactionIdExhausted)));
        assert_eq!(wal.current_txn(), None);
        drop(wal);
        cleanup(&path);
    }

    #[test]
    fn checkpoint_truncation_keeps_lsn_monotonic() {
        let path = temp_path("trunc");
        let mut wal = Wal::open(&path, 0).unwrap();
        let t = wal.begin().unwrap();
        wal.append(insert(1, 0, b"before")).unwrap();
        wal.commit(t).unwrap();
        let before = wal.next_lsn();

        wal.truncate_at_checkpoint().unwrap();
        assert_eq!(wal.base_lsn(), before, "base 应前移到原来的日志末尾");
        assert_eq!(wal.next_lsn(), before + WAL_HEADER_SIZE);
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            WAL_HEADER_SIZE as u64,
            "换文件后只剩头部"
        );

        // 换文件之后，lsn 必须继续单调递增（否则页里的 page_lsn 会把新记录挡掉）
        let t = wal.begin().unwrap();
        let lsn = wal.append(insert(1, 1, b"after")).unwrap();
        wal.commit(t).unwrap();
        assert!(lsn > before, "新记录的 lsn 必须大于旧日志的任何记录");

        let base = wal.base_lsn();
        let next = wal.next_lsn();
        drop(wal);

        let wal = Wal::open(&path, next).unwrap();
        assert_eq!(wal.base_lsn(), base);
        let rec = Wal::read_record_at(&path, base, lsn).unwrap();
        assert_eq!(rec.lsn, lsn);
        drop(wal);
        cleanup(&path);
        cleanup(&path.with_extension("wal.new"));
    }

    #[test]
    fn truncation_waits_for_open_transaction() {
        let path = temp_path("trunc_txn");
        let mut wal = Wal::open(&path, 0).unwrap();
        let _t = wal.begin().unwrap();
        wal.append(insert(1, 0, b"uncommitted")).unwrap();
        let len = std::fs::metadata(&path).unwrap().len();
        wal.truncate_at_checkpoint().unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            len,
            "有活动事务时不能丢掉它的日志"
        );
        drop(wal);
        cleanup(&path);
    }

    #[test]
    fn flush_until_writes_bytes() {
        let path = temp_path("flush");
        let mut wal = Wal::open(&path, 0).unwrap();
        let lsn = wal.append(insert(3, 0, b"payload")).unwrap();
        assert!(!wal.is_fully_durable(), "追加不落盘");
        wal.flush_until(lsn).unwrap();
        assert_eq!(
            wal.durable_end(),
            wal.next_lsn(),
            "flush_until 必须把整条记录刷到磁盘"
        );

        let mut f = File::open(&path).unwrap();
        let mut all = Vec::new();
        f.read_to_end(&mut all).unwrap();
        assert_eq!(all.len(), wal.next_lsn() as usize);
        drop(wal);
        cleanup(&path);
    }

    #[test]
    fn flush_until_is_monotonic_and_cheap() {
        let path = temp_path("mono");
        let mut wal = Wal::open(&path, 0).unwrap();
        let l1 = wal.append(insert(1, 0, b"a")).unwrap();
        let l2 = wal.append(insert(1, 1, b"b")).unwrap();
        wal.flush_until(l2).unwrap();
        let flushes = wal.stats().flushes;
        // 更小的 lsn 不应再触发 fsync
        wal.flush_until(l1).unwrap();
        wal.flush_until(0).unwrap();
        assert_eq!(
            wal.stats().flushes,
            flushes,
            "已经 durable 的 lsn 不该重复 fsync"
        );
        drop(wal);
        cleanup(&path);
    }

    #[test]
    fn commit_flushes_and_clears_txn() {
        let path = temp_path("commit");
        let mut wal = Wal::open(&path, 0).unwrap();
        let txn = wal.begin().unwrap();
        wal.append(insert(2, 0, b"row")).unwrap();
        assert_eq!(wal.current_txn(), Some(txn));
        wal.commit(txn).unwrap();
        assert_eq!(wal.current_txn(), None);
        assert_eq!(wal.durable_end(), wal.next_lsn(), "COMMIT 必须 fsync");
        assert_eq!(wal.stats().commits, 1);
        drop(wal);
        cleanup(&path);
    }

    #[test]
    fn prev_lsn_chain_is_built() {
        let path = temp_path("chain");
        let mut wal = Wal::open(&path, 0).unwrap();
        let txn = wal.begin().unwrap();
        let a = wal.append(insert(1, 0, b"a")).unwrap();
        let b = wal.append(insert(1, 1, b"b")).unwrap();
        wal.flush_all().unwrap();

        let mut f = File::open(&path).unwrap();
        let mut all = Vec::new();
        f.read_to_end(&mut all).unwrap();

        // 记录顺序：BEGIN(txn, prev=0) → a(prev=BEGIN) → b(prev=a)
        // lsn == 文件偏移，所以可以直接用 lsn 当切片下标
        let (begin, _) = Record::decode(&all[WAL_HEADER_SIZE as usize..], WAL_HEADER_SIZE).unwrap();
        assert_eq!(begin.kind, RecordType::Begin);
        assert_eq!(begin.txn_id, txn);
        assert_eq!(begin.prev_lsn, 0);

        let (ra, _) = Record::decode(&all[a as usize..], a).unwrap();
        assert_eq!(ra.lsn, a);
        assert_eq!(
            ra.prev_lsn, WAL_HEADER_SIZE,
            "事务首条数据记录串在 BEGIN 之后"
        );

        let (rb, _) = Record::decode(&all[b as usize..], b).unwrap();
        assert_eq!(rb.lsn, b);
        assert_eq!(rb.prev_lsn, a);
        drop(wal);
        cleanup(&path);
    }

    #[test]
    fn replay_after_reopen_continues_lsn() {
        let path = temp_path("reopen");
        let end = {
            let mut wal = Wal::open(&path, 0).unwrap();
            let txn = wal.begin().unwrap();
            wal.append(insert(1, 0, b"x")).unwrap();
            wal.commit(txn).unwrap();
            wal.next_lsn()
        };
        // 从头开始会把 lsn 撞车，必须拒绝
        assert!(Wal::open(&path, 0).is_err());

        let mut wal = Wal::open(&path, end).unwrap();
        let lsn = wal.append(insert(1, 1, b"y")).unwrap();
        assert_eq!(lsn, end);
        drop(wal);
        cleanup(&path);
    }

    #[test]
    fn abandoned_wal_keeps_only_written_bytes() {
        let path = temp_path("abandon");
        let mut wal = Wal::open(&path, 0).unwrap();
        let txn = wal.begin().unwrap();
        wal.append(insert(1, 0, b"durable")).unwrap();
        wal.commit(txn).unwrap();
        let synced_len = wal.next_lsn();

        // 未提交的写入只留在缓冲里，崩溃后应消失
        let _txn2 = wal.begin().unwrap();
        wal.append(insert(1, 1, b"lost")).unwrap();
        assert!(wal.buffered_bytes() > 0);
        wal.abandon();
        assert_eq!(wal.buffered_bytes(), 0);
        drop(wal);

        assert_eq!(std::fs::metadata(&path).unwrap().len(), synced_len as u64);
        cleanup(&path);
    }

    #[test]
    fn commit_requires_matching_txn() {
        let path = temp_path("txnmatch");
        let mut wal = Wal::open(&path, 0).unwrap();
        assert!(wal.commit(1).is_err(), "没有活动事务时提交必须失败");
        let txn = wal.begin().unwrap();
        assert!(wal.begin().is_err(), "不支持嵌套事务");
        assert!(wal.commit(txn + 99).is_err());
        wal.commit(txn).unwrap();
        drop(wal);
        cleanup(&path);
    }

    #[test]
    fn transactions_are_numbered_monotonically() {
        let path = temp_path("txnid");
        let mut wal = Wal::open(&path, 0).unwrap();
        let a = wal.begin().unwrap();
        wal.commit(a).unwrap();
        let b = wal.begin().unwrap();
        wal.commit(b).unwrap();
        assert_eq!(b, a + 1);
        drop(wal);
        cleanup(&path);
    }
}
