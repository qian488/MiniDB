//! WAL 记录编解码（DESIGN §5.1）。
//!
//! 一条记录的字节布局：
//! ```text
//! 0     4     8      12    14        16        16+n   20+n
//! +-----+-----+------+-----+---------+---------+------+
//! | lsn | txn | prev | typ | pay_len | payload | crc  |
//! +-----+-----+------+-----+---------+---------+------+
//! ```
//!
//! 三条容易写错的约定，改动前先读一遍：
//!
//! 1. **lsn 是记录在 WAL 文件中的起始字节偏移**，不是序号。这样 `flush_until(lsn)`
//!    翻译成「把文件写到 offset 即可」，且天然单调（只要不截断 WAL 前半段）。
//! 2. **crc 覆盖 0..16+n，即包含头部**。若只覆盖 payload，头被改坏（例如 type 错位）
//!    会静默地把一条 INSERT 解释成 DELETE。
//! 3. **redo 幂等只依赖 `page.page_lsn < record.lsn`**，所以每条 payload 必须自带
//!    足够信息重放到「某一时刻的槽位内容」，不能依赖「记录顺序之外」的上下文。

use crate::common::consts::PAGE_SIZE;
use crate::common::crc32c::Crc32c;
use crate::common::error::{DbError, Result};

/// 定长头：lsn(4) + txn_id(4) + prev_lsn(4) + type(2) + payload_len(2)
pub const RECORD_HEADER_SIZE: usize = 16;
/// 尾部 crc32c。
pub const RECORD_TRAILER_SIZE: usize = 4;
/// 单条 payload 上限由 `payload_len: u16` 决定。
pub const MAX_PAYLOAD_SIZE: usize = u16::MAX as usize;

/// 错误场景下用于「页号未知」。
const UNKNOWN_PAGE: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u16)]
pub enum RecordType {
    Begin = 1,
    Commit = 2,
    Abort = 3,
    Insert = 4,
    Update = 5,
    Delete = 6,
    Clr = 7,
    CheckpointBegin = 8,
    CheckpointEnd = 9,
    NewPage = 10,
    UpdateMeta = 11,
    /// 修改堆表页链指针（`page.next_page`）。没有这条记录，崩溃后会丢失整条页链。
    SetNextPage = 12,
    /// B+Tree 节点在指定槽位插入一条条目（叶子条目或内部节点条目）。
    ///
    /// 为什么是「按位置插入」而不是「按 key 插入」：重放必须与首次执行**逐字节同构**，
    /// 位置在写日志前就已经由二分查找确定，记位置就是记结果；若记 key 让重放再去二分，
    /// 一旦页内状态有偏差就会插到别处，两侧从此永久分叉。
    BtreeInsert = 13,
    /// B+Tree 节点删除指定槽位。
    BtreeDelete = 14,
    /// 整页镜像：`VACUUM` 压缩页后把结果页整页写进日志。
    ///
    /// 为什么这里可以破例用 full-page-image（ADR 7 明确拒绝它做 DML 日志）：
    /// 页压缩的结果不是「若干条可重放的逻辑改动」，而是「一堆记录的重新排布」——
    /// 记逻辑改动等于把整页重算一遍，槽位腾挪的顺序稍有偏差就会与首次执行分叉。
    /// 这是低频维护操作，4KB 一条记录换来的是「重放就是把字节盖上」这种确定性。
    PageImage = 15,
}

impl RecordType {
    pub fn from_u16(v: u16) -> Option<Self> {
        match v {
            1 => Some(RecordType::Begin),
            2 => Some(RecordType::Commit),
            3 => Some(RecordType::Abort),
            4 => Some(RecordType::Insert),
            5 => Some(RecordType::Update),
            6 => Some(RecordType::Delete),
            7 => Some(RecordType::Clr),
            8 => Some(RecordType::CheckpointBegin),
            9 => Some(RecordType::CheckpointEnd),
            10 => Some(RecordType::NewPage),
            11 => Some(RecordType::UpdateMeta),
            12 => Some(RecordType::SetNextPage),
            13 => Some(RecordType::BtreeInsert),
            14 => Some(RecordType::BtreeDelete),
            15 => Some(RecordType::PageImage),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            RecordType::Begin => "BEGIN",
            RecordType::Commit => "COMMIT",
            RecordType::Abort => "ABORT",
            RecordType::Insert => "INSERT",
            RecordType::Update => "UPDATE",
            RecordType::Delete => "DELETE",
            RecordType::Clr => "CLR",
            RecordType::CheckpointBegin => "CHECKPOINT_BEGIN",
            RecordType::CheckpointEnd => "CHECKPOINT_END",
            RecordType::NewPage => "NEW_PAGE",
            RecordType::UpdateMeta => "UPDATE_META",
            RecordType::SetNextPage => "SET_NEXT_PAGE",
            RecordType::BtreeInsert => "BTREE_INSERT",
            RecordType::BtreeDelete => "BTREE_DELETE",
            RecordType::PageImage => "PAGE_IMAGE",
        }
    }

    /// 需要重放（redo）的记录类型。
    pub fn is_redoable(self) -> bool {
        matches!(
            self,
            RecordType::Insert
                | RecordType::Update
                | RecordType::Delete
                | RecordType::NewPage
                | RecordType::UpdateMeta
                | RecordType::SetNextPage
                | RecordType::BtreeInsert
                | RecordType::BtreeDelete
                | RecordType::PageImage
        )
    }
}

/// META 页的完整快照。`UPDATE_META` 每条都带全量，重放时后写覆盖先写，
/// 因此天然幂等，不需要 diff。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MetaImage {
    pub page_count: u32,
    pub free_list_head: u32,
    pub catalog_root: u32,
    pub next_txn_id: u32,
    pub next_ts: u64,
    pub checkpoint_lsn: u32,
    pub meta_lsn: u32,
}

impl MetaImage {
    pub const ENCODED_SIZE: usize = 4 + 4 + 4 + 4 + 8 + 4 + 4;

    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.page_count.to_le_bytes());
        out.extend_from_slice(&self.free_list_head.to_le_bytes());
        out.extend_from_slice(&self.catalog_root.to_le_bytes());
        out.extend_from_slice(&self.next_txn_id.to_le_bytes());
        out.extend_from_slice(&self.next_ts.to_le_bytes());
        out.extend_from_slice(&self.checkpoint_lsn.to_le_bytes());
        out.extend_from_slice(&self.meta_lsn.to_le_bytes());
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() != Self::ENCODED_SIZE {
            return Err(DbError::Corruption {
                page_id: UNKNOWN_PAGE,
                reason: "UPDATE_META payload 长度不对",
            });
        }
        Ok(MetaImage {
            page_count: rd_u32(bytes, 0),
            free_list_head: rd_u32(bytes, 4),
            catalog_root: rd_u32(bytes, 8),
            next_txn_id: rd_u32(bytes, 12),
            next_ts: rd_u64(bytes, 16),
            checkpoint_lsn: rd_u32(bytes, 24),
            meta_lsn: rd_u32(bytes, 28),
        })
    }
}

/// 记录负载。类型与 `RecordType` 一一对应，由 `record_type()` 决定。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Payload {
    Empty,
    Insert {
        page_id: u32,
        slot_id: u16,
        tuple: Vec<u8>,
    },
    /// `before` 现在只用于 v4 的 undo；v3 的 redo 只消费 `after`。
    Update {
        page_id: u32,
        slot_id: u16,
        before: Vec<u8>,
        after: Vec<u8>,
    },
    Delete {
        page_id: u32,
        slot_id: u16,
        before: Vec<u8>,
    },
    NewPage {
        page_id: u32,
        page_type: u8,
    },
    SetNextPage {
        page_id: u32,
        next_page: u32,
    },
    /// 在节点的第 `pos` 个槽插入一条完整条目（叶子条目 / 内部节点条目）。
    ///
    /// `index_id` 是给 undo 用的：节点页不知道自己属于哪棵树，而 undo 要按
    /// (key, RID) 做逻辑删除，必须先找到锚点页。
    BtreeInsert {
        index_id: i64,
        page_id: u32,
        pos: u16,
        entry: Vec<u8>,
    },
    /// 删除节点的第 `pos` 个槽。
    ///
    /// `entry` 是被删条目的原始字节：redo 用不上（它按位置重放），但 undo 必须
    /// 靠它知道删掉的是哪个 (key, RID)。
    BtreeDelete {
        index_id: i64,
        page_id: u32,
        pos: u16,
        entry: Vec<u8>,
    },
    /// 整页镜像（仅 `VACUUM` 使用）：`image` 是压缩后的完整 4096 字节。
    ///
    /// 重放时不再「按位置改几个槽」，而是把字节整体盖上去，再把 `page_lsn`
    /// 打成记录自身的 lsn——这让重放天然幂等，也让「压缩到一半崩溃」只有
    /// 「全有」或「全无」两种结果。
    PageImage {
        page_id: u32,
        image: Vec<u8>,
    },
    /// 一条 PAGE_IMAGE 记录原子重放 B+Tree 的多个结构页。目标页 0 是保留标记，
    /// 后接若干 `page_id u32 | image [u8; PAGE_SIZE]`，旧读取器会因 META 目标报错。
    /// 结构变化不参与逻辑 undo。
    BtreeStructure {
        pages: Vec<(u32, Vec<u8>)>,
    },
    UpdateMeta(MetaImage),
    Clr {
        undo_next_lsn: u32,
        page_id: u32,
        slot_id: u16,
    },
}

impl Payload {
    pub fn record_type(&self) -> RecordType {
        match self {
            Payload::Empty => RecordType::CheckpointEnd,
            Payload::Insert { .. } => RecordType::Insert,
            Payload::Update { .. } => RecordType::Update,
            Payload::Delete { .. } => RecordType::Delete,
            Payload::NewPage { .. } => RecordType::NewPage,
            Payload::SetNextPage { .. } => RecordType::SetNextPage,
            Payload::BtreeInsert { .. } => RecordType::BtreeInsert,
            Payload::BtreeDelete { .. } => RecordType::BtreeDelete,
            Payload::PageImage { .. } | Payload::BtreeStructure { .. } => RecordType::PageImage,
            Payload::UpdateMeta(_) => RecordType::UpdateMeta,
            Payload::Clr { .. } => RecordType::Clr,
        }
    }

    fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Payload::Empty => {}
            Payload::Insert {
                page_id,
                slot_id,
                tuple,
            } => {
                out.extend_from_slice(&page_id.to_le_bytes());
                out.extend_from_slice(&slot_id.to_le_bytes());
                out.extend_from_slice(tuple);
            }
            Payload::Update {
                page_id,
                slot_id,
                before,
                after,
            } => {
                out.extend_from_slice(&page_id.to_le_bytes());
                out.extend_from_slice(&slot_id.to_le_bytes());
                put_bytes_u16(out, before);
                put_bytes_u16(out, after);
            }
            Payload::Delete {
                page_id,
                slot_id,
                before,
            } => {
                out.extend_from_slice(&page_id.to_le_bytes());
                out.extend_from_slice(&slot_id.to_le_bytes());
                put_bytes_u16(out, before);
            }
            Payload::NewPage { page_id, page_type } => {
                out.extend_from_slice(&page_id.to_le_bytes());
                out.push(*page_type);
            }
            Payload::SetNextPage { page_id, next_page } => {
                out.extend_from_slice(&page_id.to_le_bytes());
                out.extend_from_slice(&next_page.to_le_bytes());
            }
            Payload::BtreeInsert {
                index_id,
                page_id,
                pos,
                entry,
            } => {
                out.extend_from_slice(&index_id.to_le_bytes());
                out.extend_from_slice(&page_id.to_le_bytes());
                out.extend_from_slice(&pos.to_le_bytes());
                out.extend_from_slice(entry);
            }
            Payload::BtreeDelete {
                index_id,
                page_id,
                pos,
                entry,
            } => {
                out.extend_from_slice(&index_id.to_le_bytes());
                out.extend_from_slice(&page_id.to_le_bytes());
                out.extend_from_slice(&pos.to_le_bytes());
                out.extend_from_slice(entry);
            }
            Payload::PageImage { page_id, image } => {
                out.extend_from_slice(&page_id.to_le_bytes());
                out.extend_from_slice(image);
            }
            Payload::BtreeStructure { pages } => {
                out.extend_from_slice(&0u32.to_le_bytes());
                for (page_id, image) in pages {
                    out.extend_from_slice(&page_id.to_le_bytes());
                    out.extend_from_slice(image);
                }
            }
            Payload::UpdateMeta(meta) => meta.encode(out),
            Payload::Clr {
                undo_next_lsn,
                page_id,
                slot_id,
            } => {
                out.extend_from_slice(&undo_next_lsn.to_le_bytes());
                out.extend_from_slice(&page_id.to_le_bytes());
                out.extend_from_slice(&slot_id.to_le_bytes());
            }
        }
    }

    fn decode(kind: RecordType, bytes: &[u8]) -> Result<Self> {
        let mut cur = Cursor::new(bytes);
        let payload = match kind {
            RecordType::Begin
            | RecordType::Commit
            | RecordType::Abort
            | RecordType::CheckpointBegin
            | RecordType::CheckpointEnd => Payload::Empty,
            RecordType::Insert => {
                let page_id = cur.u32()?;
                let slot_id = cur.u16()?;
                Payload::Insert {
                    page_id,
                    slot_id,
                    tuple: cur.rest().to_vec(),
                }
            }
            RecordType::Update => {
                let page_id = cur.u32()?;
                let slot_id = cur.u16()?;
                let before = cur.bytes_u16()?.to_vec();
                let after = cur.bytes_u16()?.to_vec();
                Payload::Update {
                    page_id,
                    slot_id,
                    before,
                    after,
                }
            }
            RecordType::Delete => {
                let page_id = cur.u32()?;
                let slot_id = cur.u16()?;
                Payload::Delete {
                    page_id,
                    slot_id,
                    before: cur.bytes_u16()?.to_vec(),
                }
            }
            RecordType::NewPage => {
                let page_id = cur.u32()?;
                let page_type = cur.u8()?;
                Payload::NewPage { page_id, page_type }
            }
            RecordType::SetNextPage => {
                let page_id = cur.u32()?;
                let next_page = cur.u32()?;
                Payload::SetNextPage { page_id, next_page }
            }
            RecordType::BtreeInsert => {
                let index_id = cur.i64()?;
                let page_id = cur.u32()?;
                let pos = cur.u16()?;
                Payload::BtreeInsert {
                    index_id,
                    page_id,
                    pos,
                    entry: cur.rest().to_vec(),
                }
            }
            RecordType::BtreeDelete => {
                let index_id = cur.i64()?;
                let page_id = cur.u32()?;
                let pos = cur.u16()?;
                Payload::BtreeDelete {
                    index_id,
                    page_id,
                    pos,
                    entry: cur.rest().to_vec(),
                }
            }
            RecordType::PageImage => {
                let page_id = cur.u32()?;
                if page_id != 0 {
                    Payload::PageImage {
                        page_id,
                        image: cur.rest().to_vec(),
                    }
                } else {
                    let raw = cur.rest();
                    let (chunks, tail) = raw.as_chunks::<{ 4 + PAGE_SIZE }>();
                    if chunks.is_empty() || !tail.is_empty() {
                        return Err(DbError::Corruption {
                            page_id,
                            reason: "B+Tree 结构镜像记录长度不合法",
                        });
                    }
                    let mut pages = Vec::new();
                    for chunk in chunks {
                        let id = rd_u32(chunk, 0);
                        if id == 0 || pages.iter().any(|(p, _)| *p == id) {
                            return Err(DbError::Corruption {
                                page_id: id,
                                reason: "B+Tree 结构镜像页号非法或重复",
                            });
                        }
                        pages.push((id, chunk[4..].to_vec()));
                    }
                    Payload::BtreeStructure { pages }
                }
            }
            RecordType::UpdateMeta => Payload::UpdateMeta(MetaImage::decode(bytes)?),
            RecordType::Clr => {
                let undo_next_lsn = cur.u32()?;
                let page_id = cur.u32()?;
                let slot_id = cur.u16()?;
                Payload::Clr {
                    undo_next_lsn,
                    page_id,
                    slot_id,
                }
            }
        };
        // 严格消费：多出来的字节视为格式错误，避免「解析少读一段」被静默接受。
        if !matches!(
            kind,
            RecordType::Insert
                | RecordType::UpdateMeta
                | RecordType::BtreeInsert
                | RecordType::PageImage
        ) && !cur.is_empty()
        {
            return Err(DbError::Corruption {
                page_id: UNKNOWN_PAGE,
                reason: "WAL 记录 payload 有多余字节",
            });
        }
        Ok(payload)
    }

    /// redo 需要的目标页号（纯逻辑记录返回 None）。
    pub fn page_id(&self) -> Option<u32> {
        match self {
            Payload::Insert { page_id, .. }
            | Payload::Update { page_id, .. }
            | Payload::Delete { page_id, .. }
            | Payload::NewPage { page_id, .. }
            | Payload::SetNextPage { page_id, .. }
            | Payload::BtreeInsert { page_id, .. }
            | Payload::BtreeDelete { page_id, .. }
            | Payload::PageImage { page_id, .. }
            | Payload::Clr { page_id, .. } => Some(*page_id),
            Payload::Empty | Payload::UpdateMeta(_) | Payload::BtreeStructure { .. } => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub lsn: u32,
    pub txn_id: u32,
    pub prev_lsn: u32,
    pub kind: RecordType,
    pub payload: Payload,
}

impl Record {
    pub fn new(lsn: u32, txn_id: u32, prev_lsn: u32, payload: Payload) -> Self {
        let kind = payload.record_type();
        Record::with_kind(lsn, txn_id, prev_lsn, kind, payload)
    }

    /// 显式指定类型。BEGIN/COMMIT/ABORT/CHECKPOINT 的 payload 都是空，
    /// 只能靠调用方给出类型，否则会被 `Payload::Empty` 误认成 CHECKPOINT_END。
    pub fn with_kind(
        lsn: u32,
        txn_id: u32,
        prev_lsn: u32,
        kind: RecordType,
        payload: Payload,
    ) -> Self {
        Record {
            lsn,
            txn_id,
            prev_lsn,
            kind,
            payload,
        }
    }

    pub fn encoded_len(&self) -> usize {
        let mut tmp = Vec::new();
        self.payload.encode(&mut tmp);
        RECORD_HEADER_SIZE + tmp.len() + RECORD_TRAILER_SIZE
    }

    /// 编码成完整记录（含头部与 crc）。
    pub fn encode(&self) -> Result<Vec<u8>> {
        if let Payload::BtreeStructure { pages } = &self.payload {
            if pages.is_empty()
                || pages.iter().enumerate().any(|(i, (id, image))| {
                    *id == 0 || image.len() != PAGE_SIZE || pages[..i].iter().any(|(p, _)| p == id)
                })
            {
                return Err(DbError::Internal("B+Tree 结构镜像无效"));
            }
        }
        let mut payload = Vec::new();
        self.payload.encode(&mut payload);
        if payload.len() > MAX_PAYLOAD_SIZE {
            return Err(DbError::Unsupported(format!(
                "WAL 单条记录 payload {} 字节超过上限 {MAX_PAYLOAD_SIZE}",
                payload.len()
            )));
        }
        let mut out = Vec::with_capacity(RECORD_HEADER_SIZE + payload.len() + RECORD_TRAILER_SIZE);
        out.extend_from_slice(&self.lsn.to_le_bytes());
        out.extend_from_slice(&self.txn_id.to_le_bytes());
        out.extend_from_slice(&self.prev_lsn.to_le_bytes());
        out.extend_from_slice(&(self.kind as u16).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        out.extend_from_slice(&payload);

        let mut crc = Crc32c::new();
        crc.update(&out);
        out.extend_from_slice(&crc.finish().to_le_bytes());
        Ok(out)
    }

    /// 从字节流解析一条记录，返回 `(record, 消耗的字节数)`。
    ///
    /// `expect_lsn` 是这条记录在文件中的偏移，必须与头部里的 lsn 一致——
    /// 否则说明文件被拼接/错位，继续重放会把日志语义彻底搞乱。
    pub fn decode(buf: &[u8], expect_lsn: u32) -> Result<(Self, usize)> {
        if buf.len() < RECORD_HEADER_SIZE + RECORD_TRAILER_SIZE {
            return Err(DbError::Corruption {
                page_id: UNKNOWN_PAGE,
                reason: "WAL 记录长度不足",
            });
        }
        let lsn = rd_u32(buf, 0);
        if lsn != expect_lsn {
            return Err(DbError::Corruption {
                page_id: UNKNOWN_PAGE,
                reason: "WAL 记录 lsn 与文件偏移不一致",
            });
        }
        let txn_id = rd_u32(buf, 4);
        let prev_lsn = rd_u32(buf, 8);
        let type_raw = rd_u16(buf, 12);
        let kind = RecordType::from_u16(type_raw).ok_or(DbError::Corruption {
            page_id: UNKNOWN_PAGE,
            reason: "未知的 WAL 记录类型",
        })?;
        let payload_len = rd_u16(buf, 14) as usize;
        let total = RECORD_HEADER_SIZE + payload_len + RECORD_TRAILER_SIZE;
        if buf.len() < total {
            return Err(DbError::Corruption {
                page_id: UNKNOWN_PAGE,
                reason: "WAL 记录被截断",
            });
        }

        let mut crc = Crc32c::new();
        crc.update(&buf[..RECORD_HEADER_SIZE + payload_len]);
        let expected = crc.finish();
        let stored = rd_u32(buf, RECORD_HEADER_SIZE + payload_len);
        if expected != stored {
            return Err(DbError::Corruption {
                page_id: UNKNOWN_PAGE,
                reason: "WAL 记录 crc 校验失败",
            });
        }

        let payload = Payload::decode(
            kind,
            &buf[RECORD_HEADER_SIZE..RECORD_HEADER_SIZE + payload_len],
        )?;
        Ok((
            Record {
                lsn,
                txn_id,
                prev_lsn,
                kind,
                payload,
            },
            total,
        ))
    }
}

// ---------- 小工具 ----------

fn put_bytes_u16(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(bytes);
}

fn rd_u16(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn rd_u32(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn rd_u64(buf: &[u8], off: usize) -> u64 {
    let mut b = [0u8; 8];
    b.copy_from_slice(&buf[off..off + 8]);
    u64::from_le_bytes(b)
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Cursor { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(n).ok_or(DbError::Corruption {
            page_id: UNKNOWN_PAGE,
            reason: "WAL payload 读取越界",
        })?;
        if end > self.buf.len() {
            return Err(DbError::Corruption {
                page_id: UNKNOWN_PAGE,
                reason: "WAL payload 被截断",
            });
        }
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn i64(&mut self) -> Result<i64> {
        let b = self.take(8)?;
        Ok(i64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn bytes_u16(&mut self) -> Result<&'a [u8]> {
        let n = self.u16()? as usize;
        self.take(n)
    }

    fn rest(&mut self) -> &'a [u8] {
        let out = &self.buf[self.pos..];
        self.pos = self.buf.len();
        out
    }

    fn is_empty(&self) -> bool {
        self.pos >= self.buf.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(kind: Payload, lsn: u32) -> Record {
        Record::new(lsn, 7, 3, kind)
    }

    #[test]
    fn roundtrip_all_payloads() {
        let cases = vec![
            Payload::Empty,
            Payload::Insert {
                page_id: 12,
                slot_id: 3,
                tuple: b"hello".to_vec(),
            },
            Payload::Update {
                page_id: 1,
                slot_id: 0,
                before: b"old".to_vec(),
                after: b"new-longer".to_vec(),
            },
            Payload::Delete {
                page_id: 9,
                slot_id: 4,
                before: b"gone".to_vec(),
            },
            Payload::NewPage {
                page_id: 5,
                page_type: 2,
            },
            Payload::SetNextPage {
                page_id: 5,
                next_page: 6,
            },
            Payload::UpdateMeta(MetaImage {
                page_count: 42,
                free_list_head: 3,
                catalog_root: 7,
                next_txn_id: 9,
                next_ts: 1 << 40,
                checkpoint_lsn: 1234,
                meta_lsn: 1230,
            }),
            Payload::Clr {
                undo_next_lsn: 11,
                page_id: 2,
                slot_id: 1,
            },
        ];
        for payload in cases {
            let rec = sample(payload.clone(), 100);
            let bytes = rec.encode().unwrap();
            assert_eq!(bytes.len(), rec.encoded_len());
            let (back, used) = Record::decode(&bytes, 100).unwrap();
            assert_eq!(used, bytes.len());
            assert_eq!(back, rec, "payload {payload:?} 未能往返");
            assert_eq!(back.kind, payload.record_type());
        }
    }

    #[test]
    fn header_layout_is_pinned() {
        let rec = Record::new(
            0x11223344,
            0x55667788,
            0x99AABBCC,
            Payload::Insert {
                page_id: 1,
                slot_id: 2,
                tuple: b"xy".to_vec(),
            },
        );
        let bytes = rec.encode().unwrap();
        assert_eq!(&bytes[0..4], &0x11223344u32.to_le_bytes());
        assert_eq!(&bytes[4..8], &0x55667788u32.to_le_bytes());
        assert_eq!(&bytes[8..12], &0x99AABBCCu32.to_le_bytes());
        assert_eq!(&bytes[12..14], &(RecordType::Insert as u16).to_le_bytes());
        assert_eq!(
            &bytes[14..16],
            &8u16.to_le_bytes(),
            "4+2+2 = 8 字节 payload"
        );
        assert_eq!(bytes.len(), 16 + 8 + 4);
    }

    #[test]
    fn crc_covers_header() {
        let rec = sample(
            Payload::Insert {
                page_id: 1,
                slot_id: 0,
                tuple: b"data".to_vec(),
            },
            50,
        );
        let mut bytes = rec.encode().unwrap();
        // 只改头部（把 INSERT 改成 DELETE），crc 必须失配
        bytes[12..14].copy_from_slice(&(RecordType::Delete as u16).to_le_bytes());
        match Record::decode(&bytes, 50) {
            Err(DbError::Corruption { reason, .. }) => assert!(reason.contains("crc")),
            other => panic!("期望 crc 失败，实际 {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn lsn_mismatch_is_rejected() {
        let rec = sample(Payload::Empty, 77);
        let bytes = rec.encode().unwrap();
        assert!(Record::decode(&bytes, 78).is_err());
    }

    #[test]
    fn truncated_record_is_rejected() {
        let rec = sample(
            Payload::Insert {
                page_id: 1,
                slot_id: 0,
                tuple: vec![7u8; 40],
            },
            0,
        );
        let bytes = rec.encode().unwrap();
        for cut in [0, 1, 15, 16, 20, bytes.len() - 1] {
            assert!(
                Record::decode(&bytes[..cut], 0).is_err(),
                "截断到 {cut} 字节时不应解析成功"
            );
        }
    }

    #[test]
    fn payload_length_is_bounded() {
        let rec = sample(
            Payload::Insert {
                page_id: 1,
                slot_id: 0,
                tuple: vec![0u8; MAX_PAYLOAD_SIZE],
            },
            0,
        );
        assert!(matches!(rec.encode(), Err(DbError::Unsupported(_))));
    }

    #[test]
    fn random_bytes_never_panic() {
        let mut seed = 0xDEAD_BEEFu64;
        for _ in 0..2000 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let len = (seed >> 33) as usize % 64;
            let buf: Vec<u8> = (0..len).map(|i| (seed >> (i % 8 * 8)) as u8).collect();
            let _ = Record::decode(&buf, 0);
        }
    }

    #[test]
    fn extra_payload_bytes_are_rejected() {
        let rec = Record::new(
            0,
            1,
            0,
            Payload::NewPage {
                page_id: 1,
                page_type: 2,
            },
        );
        // 手工构造一条 NEW_PAGE 但 payload 多 1 字节的记录
        let mut payload = Vec::new();
        payload.extend_from_slice(&1u32.to_le_bytes());
        payload.push(2);
        payload.push(0xFF);
        let mut out = Vec::new();
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&(RecordType::NewPage as u16).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u16).to_le_bytes());
        out.extend_from_slice(&payload);
        let mut crc = Crc32c::new();
        crc.update(&out);
        out.extend_from_slice(&crc.finish().to_le_bytes());

        assert!(Record::decode(&out, 0).is_err());
        // 正常版本仍然可以解
        let ok = rec.encode().unwrap();
        assert!(Record::decode(&ok, 0).is_ok());
    }
}
