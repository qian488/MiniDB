//! 全局常量。凡是「一改就全库返工」的数字都集中在这里（DESIGN §3）。

/// 页大小：固定 4096 字节。改它需要重算所有偏移常量与填充因子。
pub const PAGE_SIZE: usize = 4096;

/// 页头固定 32 字节（DESIGN §3.3）。
pub const PAGE_HEADER_SIZE: usize = 32;

/// 槽（slot）大小，8 字节（DESIGN §3.5）。
pub const SLOT_SIZE: usize = 8;

/// META 页固定为 0 号页，永不释放。
pub const META_PAGE_ID: u32 = 0;

/// 文件魔数，占 8 字节。
pub const MAGIC: [u8; 8] = *b"MINIDB01";

/// 磁盘格式版本。
///
/// v2：META 页新增 `meta_lsn` 字段（M3 的 WAL 恢复需要它跳过已生效的 META 快照）。
/// v3：WAL 文件头从 4 字节扩到 12 字节（magic ‖ base_lsn ‖ 保留），支持 checkpoint
///     后换新日志文件而不让 lsn 回退（M10）。
/// 版本不匹配时**拒绝打开**而不是尝试迁移——省下的兼容代码远不如数据可信重要。
pub const FORMAT_VERSION: u16 = 3;

/// Buffer pool 默认帧数（256 帧 = 1MB）。
pub const DEFAULT_BUFFER_FRAMES: usize = 256;

/// Buffer pool 最少帧数，低于此值淘汰会频繁抖动，无法验证正确性。
pub const MIN_BUFFER_FRAMES: usize = 8;

/// 单行最大字节数 = PAGE_SIZE / 4（DESIGN §3.6）。
pub const MAX_ROW_SIZE: usize = PAGE_SIZE / 4;
