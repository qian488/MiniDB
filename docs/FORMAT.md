# MiniDB 磁盘格式速查表

> 权威定义在 `docs/DESIGN.md` §3，本文件只是实现时贴在旁边的对照表。
> **两者冲突时以 DESIGN.md 为准，并立即修正本文件。**

全局约定：所有整数**小端序**；B+Tree 的索引键编码是唯一例外（§键编码）。

## 页（4096 字节）

```
0        32                                    4096
+---------+----------------------+-------+------+
| Header  | slot[0..n]  (8B/个)  | free  | recs |
+---------+----------------------+-------+------+
```

### 页头 32B

| 偏移 | 大小 | 字段 | 备注 |
| --- | --- | --- | --- |
| 0 | 1 | page_type | 1 META / 2 HEAP / 3 BTREE_INTERNAL / 4 BTREE_LEAF / 5 FREE / 6 BTREE_ROOT |
| 1 | 1 | flags | 保留 |
| 2 | 2 | slot_count | |
| 4 | 2 | slot_array_end | 恒等于 `32 + slot_count*8` |
| 6 | 2 | free_bytes | `min_record_offset - slot_array_end` |
| 8 | 4 | page_lsn | 最后修改此页的 WAL LSN |
| 12 | 4 | checksum | CRC32C(page[0..12] ‖ 0u32 ‖ page[16..4096]) |
| 16 | 4 | next_page | 兄弟页 / 空闲链后继 / 0 |
| 20 | 12 | reserved | 全 0 |

### 槽 8B

| 偏移 | 大小 | 字段 |
| --- | --- | --- |
| 0 | 2 | offset（记录起始） |
| 2 | 2 | len（=0 表示空位） |
| 4 | 2 | flags（bit0 = tombstone） |
| 6 | 2 | reserved |

## 行（tuple）

| 偏移 | 大小 | 字段 |
| --- | --- | --- |
| 0 | 4 | xmin（创建事务号，0 = 事务外写入） |
| 4 | 4 | xmax（删除事务号，0 = 未删除，`0xFFFFFFFF` = 事务外删除或已撤销的插入） |
| 8 | 2 | null_bitmap_len |
| 10 | 2 | col_count |
| 12 | 4 | undo_lsn（0 = 无） |
| 16 | n | null_bitmap |
| 16+n | var | 列数据：INT/REAL i64/f64 小端，TEXT = u16 len + utf8，BOOL = u8 |

单行上限 1024B（`MAX_ROW_SIZE`）。

## META 页（page 0）

| 偏移 | 大小 | 字段 |
| --- | --- | --- |
| 32 | 8 | magic `MINIDB01` |
| 40 | 2 | format_version = 3 |
| 42 | 4 | page_count |
| 46 | 4 | free_list_head |
| 50 | 4 | catalog_root |
| 54 | 4 | next_txn_id |
| 58 | 8 | next_ts |
| 66 | 4 | checkpoint_lsn |
| 70 | 4 | meta_lsn（最后生效的 `UPDATE_META` 记录 lsn） |

v2 相对 v1 只增加了 `meta_lsn`：恢复时用它跳过已经生效的 META 快照，
否则「从 0 重放」会把内存里的 page_count 反复写回旧值。版本不匹配直接拒绝打开。

## WAL 文件（`<db>.wal`）

| 偏移 | 大小 | 内容 |
| --- | --- | --- |
| 0 | 4 | magic `MDW1` |
| 4 | 4 | base_lsn：文件偏移 0 对应的逻辑 lsn |
| 8 | 4 | 保留，必须为 0 |
| 12 | … | 记录连续拼接 |

`lsn = base_lsn + 文件偏移`，因此**第一条记录的 lsn 是 base_lsn + 12**（新库 base 为 0，
即 12）。v2 及更早的库头部只有 4 字节，`FORMAT_VERSION` 升到 3 后旧库会被直接拒绝。

为什么要 `base_lsn`（M10）：checkpoint 之后可以把检查点之前的日志整个丢掉，
做法是换一个新文件、`base_lsn` 前移到原来的日志末尾。这样 lsn 仍然单调递增，
页头的 `page_lsn` 闸门继续成立——如果沿用「lsn 恒等于偏移」，换文件就等于让 lsn
回退，所有旧页都会把新记录判成「已经重放过」。

头部还承担另一个职责：让 lsn 0 永不出现。页头的 `page_lsn == 0` 必须能无歧义地表示
「这一页从未写过日志」。若首条记录 lsn 为 0，「还没重放过」与「已重放第一条」在
`page_lsn < lsn` 这个闸门上无法区分，首条 NEW_PAGE 会被静默跳过。

checkpoint 换文件的顺序（掉电安全）：刷脏页 → 持久化 META → fsync 数据文件 →
写 `wal.new`（新头 + 新 base）并 fsync → rename 覆盖 → 旧记录作废。任一步之前掉电，
旧日志仍然完整；rename 之后掉电，数据页已经 durable，空日志也无妨。

### 记录

| 偏移 | 大小 | 字段 |
| --- | --- | --- |
| 0 | 4 | lsn（= base_lsn + 记录起始偏移，读时必须与之一致） |
| 4 | 4 | txn_id（0 = 无显式事务的自动提交记录） |
| 8 | 4 | prev_lsn（同一事务上一条，0 = 首条） |
| 12 | 2 | type |
| 14 | 2 | payload_len |
| 16 | n | payload |
| 16+n | 4 | crc32c（覆盖 0..16+n，**包含头部**） |

`type`：`BEGIN=1 COMMIT=2 ABORT=3 INSERT=4 UPDATE=5 DELETE=6 CLR=7
CHECKPOINT_BEGIN=8 CHECKPOINT_END=9 NEW_PAGE=10 UPDATE_META=11 SET_NEXT_PAGE=12
BTREE_INSERT=13 BTREE_DELETE=14 PAGE_IMAGE=15`

### payload

| 类型 | 布局 |
| --- | --- |
| BEGIN / COMMIT / ABORT / CHECKPOINT_* | 空 |
| INSERT | `page_id u32 ‖ slot_id u16 ‖ tuple bytes`（剩余全部） |
| UPDATE | `page_id u32 ‖ slot_id u16 ‖ before(u16+bytes) ‖ after(u16+bytes)` |
| DELETE | `page_id u32 ‖ slot_id u16 ‖ before(u16+bytes)` |
| NEW_PAGE | `page_id u32 ‖ page_type u8`（也用于「释放页」，type=FREE） |
| SET_NEXT_PAGE | `page_id u32 ‖ next_page u32` |
| UPDATE_META | 28B 全量快照 `page_count ‖ free_head ‖ catalog_root ‖ next_txn ‖ next_ts ‖ checkpoint_lsn ‖ meta_lsn` |
| CLR | `undo_next_lsn u32 ‖ page_id u32 ‖ slot_id u16` |
| BTREE_INSERT | `index_id i64 ‖ page_id u32 ‖ pos u16 ‖ entry bytes`（剩余全部） |
| BTREE_DELETE | 同上；`entry` redo 不用，undo 要靠它把条目原样插回去 |
| PAGE_IMAGE | `page_id u32 ‖ 4096 字节整页镜像`（VACUUM）或 `0u32 ‖ (page_id u32 ‖ 4096 字节镜像)...`（B+Tree 结构修改） |

**META 用全量快照而不是 diff**：重放时后写覆盖先写即天然幂等，不需要维护字段级版本。

**PAGE_IMAGE 的重放**：不做「按槽改几个字节」，而是整页覆盖 → `page_lsn = rec.lsn`
→ 重新 seal。镜像里带的是压缩那一刻的旧 CRC，而 `seal` 的校验覆盖整页，所以**重放后
必须重封页**，否则下次打开会报 Corruption。

`page_id = 0` 是 B+Tree 多页结构镜像的标记，每个后续页号必须非零且唯一。一次分裂或摘除
相关的全部页镜像共用一条记录的 LSN 和 CRC。恢复逐页比较 LSN，undo 跳过结构镜像，单条叶子
键的插入或删除仍按 `BTREE_INSERT` / `BTREE_DELETE` 逻辑撤销。新版本兼容读取旧 v3 文件，
旧版本遇到多页镜像会拒绝恢复，因为页号 0 只允许通过 `UPDATE_META` 修改。

## 恢复的判定顺序

```
1. 逐条读记录，crc / lsn 校验失败 → 认为到达有效尾部
2. CRC 正确但格式非法，或在后续一个最大记录长度的范围内找到合法记录 → 报 Corruption 拒绝启动
3. 有效尾部之后的字节一律截断（这是「部分写」唯一合法的处理）
4. 重放：NEW_PAGE 先初始化类型，再按 lsn 顺序 INSERT/UPDATE/DELETE/SET_NEXT_PAGE
5. 每条都过 page_lsn < record.lsn 的幂等闸门
```

## 写页前必查（DESIGN §5.2）

1. 对应 WAL 记录已追加到日志**并 fsync**（唯一入口 `BufferPool::persist_page`）。
2. `page.page_lsn = record.lsn`，且 `page_lsn` 与页内容必须同步更新。
3. 重放时 `page.page_lsn < record.lsn` 才应用。
4. `page_lsn == 0` 表示该页从未写过 WAL，第一条合法记录的 LSN 至少为 12。

## 改格式的流程

1. 改 DESIGN.md §3 / §5 并升 `FORMAT_VERSION`。
2. 改本文件。
3. 全量回归：`cargo test`（含 1000 页重开、位翻转校验、200 次随机崩溃）。

## 索引条目

| 偏移 | 大小 | 字段 |
| --- | --- | --- |
| 0 | 2 | key_len |
| 2 | k | key_bytes（多列保序编码） |
| 2+k | 4 | rid_page |
| 6+k | 2 | rid_slot |

### 多列键编码（memcmp 保序）

| 类型 | 字节 |
| --- | --- |
| NULL | `00` |
| INT | `01` + u64_be(v ^ 0x8000_0000_0000_0000) |
| REAL | `02` + IEEE754 保序变换后的 8B |
| BOOL | `03` + `00/01` |
| TEXT | `04` + 转义内容（`00` → `00 FF`）+ `00` |

**禁止 TEXT 用长度前缀**——会破坏 memcmp 保序性。

## 改格式的流程

1. 改 DESIGN.md §3 / §5 并升 `FORMAT_VERSION`。
2. 改本文件。
3. 全量回归：`cargo test`（含 1000 页重开、位翻转校验、200 次随机崩溃）。
