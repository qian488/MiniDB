# MiniDB 设计文档

| 项 | 值 |
| --- | --- |
| 版本 | v0.1（待评审，未冻结） |
| 日期 | 2026-12-01 |
| 定位 | 单机嵌入式关系型数据库，教学级完整度（SQLite 的骨架，不是它的规模） |
| 实现语言 | Rust（edition 2021，rustc 1.100.1） |
| 运行时依赖 | 无（零第三方 crate） |

---

## 1. 目标与非目标

### 1.1 目标

1. **ACID 的最小子集**：事务提交/回滚语义真实有效；进程被 `kill -9` 后重启能恢复到一致状态。
2. **单写者 + 多读者快照隔离（SI）**：读不阻塞写，写写冲突检测并 abort。
3. **SQL 子集**：`CREATE TABLE` / `DROP TABLE` / `CREATE INDEX` / `INSERT` / `SELECT`（WHERE、JOIN、ORDER BY、LIMIT）/ `BEGIN`、`COMMIT`、`ROLLBACK`。
4. **单文件**：`minidb.db`（页数据）+ `minidb.wal`（预写日志）。
5. **零运行时依赖**：CRC32C、变长整数、REPL 全部自己实现——这是学习项目，依赖越少越暴露原理。

### 1.2 非目标（明确不做，防止范围失控）

- 分布式、复制、分片、多节点一致性。
- 并行查询、向量化执行、JIT 编译。
- 完整 SQL：子查询、视图、触发器、外键、`ALTER TABLE`、窗口函数、聚合（除 `COUNT(*)`）。
- 大对象（BLOB / 超过一页 1/4 的字段）。超长值直接报错，不做溢出页链。
- 在线 DDL、页压缩、加密（`VACUUM` 原列在这里，M9 已作为「缺口补齐」实现，见 §7.7）。
- 性能对标商业库。目标只是「同一数量级不荒谬」。

### 1.3 成功判据（验收的唯一标准）

1. **功能**：`tests/sql/*.sql` 全部脚本的输入输出快照与预期一致。
2. **持久性**：往 100 万行数据里持续混合读写的同时随机 `kill -9` 进程 200 次；每次重启后执行完整性校验（页 checksum 全通过、每表行数与 WAL 逻辑重放结果一致、索引条目数等于表行数、B+Tree 中序遍历严格有序）全部通过。
   **M10 补齐**：`tests/durability_1m.rs`（`#[ignore]`，release 下约 6 分钟）。
   实测：灌 100 万行 102.8s（9.7k 行/秒，带主键 + 二级索引、每批一次事务），
   之后 200 轮「20 条随机 UPDATE → COMMIT → 崩溃 → 重开」，每轮先验行数、
   再抽样点查，每 20 轮做一次全库页校验与「索引区间 vs 全表」对拍，全部通过。
3. **正确性对照**：随机生成 1 万条 DML，执行结果与 SQLite 逐一比对（差分测试）。
   **M10 补齐**：`tests/sqlite_diff.rs`（4 个种子 × 2500 条；本机没有 python+sqlite3
   时跳过并打印原因，不会假装通过）。只生成双方都支持的语法，所有 SELECT 带
   `ORDER BY`，列类型限制在 INT/TEXT——SQLite 的动态类型会让 REAL 的打印形式不稳定。
4. **性能下限**：单线程下 `INSERT` ≥ 20k 行/秒（批量事务内）、`SELECT` 全表扫描 ≥ 500k 行/秒、点查（主键）≤ 50µs。做不到就记录原因，不阻塞交付。
5. **延迟下限**（M8 补）：`SELECT ... LIMIT 10` 的耗时不能随表变大而变——分页要是
   「翻到第一页也得等全表」，前面那条吞吐下限再漂亮也没意义。

   **实测（M8 收尾，`cargo run --release --example bench`）**：

   | 规模 | INSERT | SeqScan | 主键点查 | 范围查询 vs 全表扫描 | `LIMIT 10` |
   | --- | --- | --- | --- | --- | --- |
   | 10 万行 | 23k 行/秒 | 1.55M 行/秒 | 37µs | 0.71ms vs 61ms（**86×**） | **9µs** |
   | 50 万行 | 25k 行/秒 | 1.78M 行/秒 | 36µs | 48ms vs 228ms（**4.7×**） | 约 10µs |

   （数值取同一台机器上多次运行的量级，不追求小数点后两位；`SeqScan` 一列因缓存热度
   波动可达 ±40%。）

   三条有明确数值的下限在两种规模下都达标（第 5 条看最后一列）。范围查询的加速比随表变大而下降，不是因为索引失效：
   索引省掉的是「扫完全表」，省不掉「按 RID 回表那 1% 的随机页读取」，而表越大、
   buffer pool 相对越小，那部分就从页缓存里跌到真实 IO（§20 第 7 条）。
   早期版本写入只有 12k 行/秒，根因是「每次写页都要重算整页 CRC」而不是内存不足——见 §20。

   `LIMIT 10` 那一列是 M8 的直接证据：改之前它要先把整张表读进 `Vec` 再取前 10 行
   （10 万行时 56ms），现在只碰首页，两种规模都是个位数微秒。另外两个配套数字：
   `count(*)` 走「只数槽位」的快路径 4.3M 行/秒（是 `SeqScan` 的 2.8 倍，省掉的正是
   逐行 `Tuple::decode`），`ORDER BY k DESC LIMIT 10` 有界排序 52ms（省掉的是
   「100k 行全部物化 + 全量排序」）。

   **M10 投影裁剪实测**：2 万行 × 5×150B TEXT，`SELECT id` 71ms vs `SELECT *` 73ms（**1.03×**）。
   收益小是诚实的结论：本项目行宽上限 1KB，全表扫描里「取页 + 拷贝行字节」才是主项，
   解码只占一成左右。这条优化的价值是「少读少算、不分配用不到的 String」，
   不是把扫描提速一个数量级；它能被证明生效的地方是 `EXPLAIN` 的 `[proj: ...]`
   与 `Tuple::decode_selected` 的单元测试（跳列后游标必须正好落在下一列上）。

---

## 2. 总体架构

```
        ┌──────────────────────────────────────────────┐
        │  CLI REPL (main.rs)                          │
        └───────────────────┬──────────────────────────┘
                            │ SQL text
        ┌───────────────────▼──────────────────────────┐
        │  sql: lexer → parser → AST                   │
        │  exec: binder → logical plan → rules →       │
        │        physical plan (Volcano executor)      │
        └───────────────────┬──────────────────────────┘
                            │  Tuple stream / DML ops
        ┌───────────────────▼──────────────────────────┐
        │  catalog（系统表） │ txn（MVCC + 可见性）    │
        └───────────────────┬──────────────────────────┘
                            │  RID / 索引 key
        ┌───────────────────▼──────────────────────────┐
        │  heap（堆表）      │ btree（B+Tree 索引）    │
        └───────────────────┬──────────────────────────┘
                            │  PageId + Page
        ┌───────────────────▼──────────────────────────┐
        │  buffer_pool（帧缓存 / CLOCK 淘汰）          │
        └───────────────────┬──────────────────────────┘
                            │  4096B page
        ┌───────────────────▼──────────────────────────┐
        │  pager（文件 IO、页分配、元数据页）          │
        │  wal（追加写 + fsync + 恢复）                │
        └───────────────────┬──────────────────────────┘
                            │
                      minidb.db / minidb.wal
```

关键约束：**上层只能通过下一层的接口访问数据，禁止跨层直接读页**。所有页的修改都必须先写 WAL 再改内存页（见 §5.2）。

---

## 3. 磁盘格式（本项目最重要的契约）

一旦开始写代码，这一节的内容不应再改。所有多字节整数**一律小端序**，显式使用 `to_le_bytes` / `from_le_bytes`，禁止 `transmute`。

### 3.1 文件布局

```
minidb.db   固定 4096B 为一页，页号从 0 连续分配
  page 0      元数据页（META）
  page 1..N   堆表页 / B+Tree 索引页（由 META 中的 free list 与 root 指针管理）

minidb.wal  追加写日志，64MB 一个 segment：wal/00000001.log
```

页号 `u32`，最多 16TB，够用。`page_id = 0` 保留给 META，永不释放。

### 3.2 页类型与标志

| page_type | 含义 |
| --- | --- |
| 1 | META（元数据页） |
| 2 | HEAP（堆表数据页） |
| 3 | BTREE_INTERNAL（B+Tree 内部节点） |
| 4 | BTREE_LEAF（B+Tree 叶子节点） |
| 5 | FREE（已释放，等待复用） |

### 3.3 页头（32 字节，所有页类型共享）

| 偏移 | 大小 | 字段 | 说明 |
| --- | --- | --- | --- |
| 0 | 1 | `page_type` | 见 §3.2 |
| 1 | 1 | `flags` | bit0 保留；bit1 = 页内记录乱序（仅在压缩后置位） |
| 2 | 2 | `slot_count` | 槽数量 |
| 4 | 2 | `slot_array_end` | `= 32 + slot_count * 8` |
| 6 | 2 | `free_bytes` | 空闲空隙字节数（含未对齐碎片） |
| 8 | 4 | `page_lsn` | 最后一次修改此页的 WAL LSN（redo 幂等性依赖它） |
| 12 | 4 | `checksum` | CRC32C 覆盖 `page[0..12] ‖ 0u32 ‖ page[16..4096]` |
| 16 | 4 | `next_page` | 兄弟页/后继页，0 表示无（B+Tree 叶子链用） |
| 20 | 12 | `reserved` | 全 0 |

> `checksum` 自身字段置 0 参与计算。读写页时**必须**校验，失败返回 `DbError::Corruption` 并拒绝继续服务（不做静默修复）。

### 3.4 Slotted page 内部布局

槽数组自低地址向高地址增长，记录自页尾向低地址增长，中间是空闲区：

```
偏移 0     ┌───────────────────────────────┐
           │ Page Header          32B      │
偏移 32    ├───────────────────────────────┤
           │ slot[0]  slot[1] ... slot[n-1]│  ← 8B/个，向上增长
           ├───────────────────────────────┤
           │        free space             │
           ├───────────────────────────────┤
           │ rec[n-1] ... rec[1]  rec[0]   │  ← 变长，向下增长
偏移 4096  └───────────────────────────────┘
```

- 记录长度变化后，若空隙不足以原地扩容：把记录搬到页尾，更新 slot 的 `offset`；碎片累计超过 25% 时做页内压缩（compaction）。
- **RID = (page_id: u32, slot_id: u16)**，compaction 与搬移**不得**改变 slot_id，否则所有二级索引会失效。这是硬约束。

### 3.5 槽结构（8 字节）

| 偏移 | 大小 | 字段 | 说明 |
| --- | --- | --- | --- |
| 0 | 2 | `offset` | 记录起始偏移 |
| 2 | 2 | `len` | 记录长度 |
| 4 | 2 | `flags` | bit0 = 已删除（tombstone，MVCC 下不物理删除） |
| 6 | 2 | `reserved` | 0 |

### 3.6 行（Tuple）格式

| 偏移 | 大小 | 字段 | 说明 |
| --- | --- | --- | --- |
| 0 | 4 | `xmin` | 写出这个版本的事务号（0 = 不属于任何事务的写入） |
| 4 | 4 | `xmax` | 逻辑删除者事务号，0 = 未删除；`0xFFFF_FFFF` = 事务外删除 |
| 8 | 2 | `null_bitmap_len` | 空值位图字节数 = `ceil(col_count/8)` |
| 10 | 2 | `col_count` | 列数（校验用） |
| 12 | 4 | `undo_lsn` | 保留字段，恒 0（本版本用日志里的 before 镜像做 undo，见 §7.4） |
| 16 | var | `null_bitmap` | 1 bit/列，1 = NULL |
| 16+n | var | `col_data` | 定长列按 schema 顺序紧排；`TEXT` 为 `u16 len + bytes`（len=0xFFFF 表示空串以外的… 见下） |

约定：
- `INT` = i64（8B）、`REAL` = f64（8B）、`BOOL` = u8（1B）、`TEXT` = `u16 len + utf8 bytes`，长度上限 4000B。
- NULL 列的 `col_data` 不占空间（靠位图判断），**除 TEXT 例外**：为简化解码，TEXT 列即使为 NULL 也写 `u16 = 0`。
- 单行上限 = `4096/4 = 1024B`，超限报 `DbError::RowTooLarge`。
- **任何写进堆表的字节都必须带这 8 字节版本头**：逻辑删除和可见性判定只看 `xmin/xmax`，
  没有头的行会被当成「已删除」而永远查不到（M6 踩过，见 §19）。

### 3.7 索引条目与多列键编码（B+Tree 叶子项）

| 偏移 | 大小 | 字段 |
| --- | --- | --- |
| 0 | 2 | `key_len` |
| 2 | var | `key_bytes`（多列值的保序编码，见下） |
| 2+k | 4 | `rid_page` |
| 6+k | 2 | `rid_slot` |

`key_bytes` 是索引各列值按 schema 顺序拼接的**保序编码**，排序一律用 `memcmp`（无符号逐字节比较）。首字节为类型标记：

| 类型 | 编码 | 保序来源 |
| --- | --- | --- |
| NULL | `0x00` | 排最前（仅索引排序用，谓词仍走三值逻辑） |
| INT | `0x01 ‖ u64_be((v as i64 as u64) ^ 0x8000_0000_0000_0000)` | 符号位取反 + 大端，负数也能正确排序 |
| REAL | `0x02 ‖ ordered_f64_be(v)` | 正数翻符号位、负数全位取反（IEEE754 保序变换） |
| TEXT | `0x04 ‖ escaped ‖ 0x00` | 内容中的 `0x00` 转义为 `0x00 0xFF`，保证终止符唯一 |
| BOOL | `0x03 ‖ u8` | 0 < 1 |

两条硬约束：

1. **禁止对 TEXT 用长度前缀**（如 LEB128 len + 内容）。长度前缀会破坏 memcmp 保序性——这是本格式最容易写错的一处，代码里必须有一句注释钉住。
2. 多列键不带列数前缀，列数由索引定义决定，长度由 `key_len` 给出；解码按列顺序推进。

多列索引只支持**最左前缀**匹配：`WHERE a=? AND b=?` 走全键，`WHERE a=?` 走前缀，范围条件只能落在紧接等值前缀的那一列。`CREATE UNIQUE INDEX` 在插入前做全键点查校验。

### 3.8 B+Tree 节点（已按实现固化）

叶子与内部节点都复用同一页头与 slotted page，**每个槽就是一条完整条目**：

| 节点 | 槽内容 | 排序 |
| --- | --- | --- |
| 叶子 | `key_len u16 ‖ key ‖ rid_page u32 ‖ rid_slot u16` | 按 `(key, rid)` 严格升序 |
| 内部 | 同上 + `child u32` | 同上 |
| 锚点（`BtreeRoot`） | `root_page u32 ‖ height u16`（只有一个槽） | — |

三个和常见教材不同的决定：

1. **分隔键带 RID**。教材里内部节点只存 key。但重复键（非唯一索引）会让「左子树 < 分隔键」
   不成立：分裂点若落在同一个 key 的一串条目中间，点查必然漏行。存 `(key, rid)` 之后
   条目全序唯一，分隔键可以精确表达「右子树从这一条开始」。
2. **分隔键是「松下界」，删除时永不回改父节点**。路由规则是「找最后一个 `分隔键 <= target`
   的子节点」。下界偏小（子树的最小条目后来被删了）不影响路由；下界偏大**不可能发生**，
   因为插入只会走 `K_i <= target` 且是最后一个满足该条件的子树，必然 `target < K_{i+1}`。
   代价只是树可能略微不均，换来的是删除路径上不需要维护任何父指针。
3. **不做借位/合并，只在节点空了之后摘除**。占用率下降只是空间浪费；少写一套借位逻辑，
   就少一整类「兄弟指针写错导致整片子树不可达」的 bug。这一点在 §6 有说明。

页类型：`BTREE_LEAF`(4) / `BTREE_INTERNAL`(3) / `BTREE_ROOT`(6)。
树高上限 16（防止页链成环或分隔键写坏导致死循环）。

---

## 4. Buffer Pool

- 帧数默认 256（1MB），可通过 `MINIDB_BUFFER_FRAMES` 覆盖；测试用小值（8 帧）逼出淘汰路径。
- 数据结构：`Vec<Rc<RefCell<Frame>>>` + `HashMap<PageId, FrameId>` + CLOCK 指针。
- `Frame { page: Option<Page>, page_id, pin_count: u16, dirty: bool, ref_bit: bool }`。
- 淘汰：从 CLOCK 指针找 `pin_count == 0` 且 `ref_bit == false` 的帧；脏页**必须先保证 `page_lsn` 对应 WAL 已 fsync**，再写回（WAL 规则 1）。
- 并发模型（**已按实现修正**）：M6 之前是单线程模型，所以不用 `Mutex` 而用 `RefCell`。`PageGuard` 内部只持 `Rc<RefCell<Frame>>` 的克隆，因此**允许同时持有多个 guard**——这是 M4 B+Tree 分裂（父页 + 子页）的硬需求。代价是 `BufferPool: !Send`；真要并发读时换 `Arc<Mutex<Frame>>` 并重做 latch 协议（M6）。
- 接口（已实现，`src/storage/buffer_pool.rs`）：

```rust
pub struct BufferPool { /* RefCell<Inner> */ }

impl BufferPool {
    pub fn new(pager: Pager, frames: usize) -> Result<Self>;
    pub fn fetch(&self, page_id: u32) -> Result<PageGuard>;            // pin，命中缓存
    pub fn new_page(&self, ty: PageType) -> Result<(u32, PageGuard)>;  // 分配 + pin + 标脏
    pub fn free_page(&self, page_id: u32) -> Result<()>;               // 拒绝释放 pinned 页
    pub fn flush_all(&self) -> Result<()>;
    pub fn stats(&self) -> BufferPoolStats;                            // hits/misses/evictions/writes/reads
}

impl PageGuard {
    pub fn page(&self) -> Ref<'_, Page>;      // 只读
    pub fn page_mut(&self) -> RefMut<'_, Page>; // 自动标脏
}
```

`PageGuard` 在 `Drop` 时自动 unpin；**不要手工维护 pin 计数**。注意 `page_mut()` 的返回值存活期间不得再对该 guard 调 `page()`（RefCell 会 panic），编译期帮不上忙，靠约定与测试覆盖。

---

## 5. WAL 与崩溃恢复

### 5.1 记录格式（已按实现固化）

`<db>.wal` 前 4 字节是 magic `MDW1`，随后是记录的直接拼接。`lsn` 等于记录在文件中的**字节偏移**
（所以首条记录的 lsn 是 4）。这 4 字节**不是**可有可无的对齐填充：页头的 `page_lsn == 0`
必须能无歧义地表示「从未写过日志」，如果首条记录的 lsn 也是 0，`page_lsn < lsn` 这道
幂等闸门就无法区分「还没重放」和「已重放第一条」——首条 NEW_PAGE 会被静默跳过。
这个 bug 在 M3 的真实测试里出现过一次，代价是整库重建失败。

| 偏移 | 大小 | 字段 |
| --- | --- | --- |
| 0 | 4 | `lsn`（读时必须等于实际偏移，否则视为损坏） |
| 4 | 4 | `txn_id`（0 = 无显式事务的自动提交记录） |
| 8 | 4 | `prev_lsn`（同一事务上一条，0 = 首条） |
| 12 | 2 | `type` |
| 14 | 2 | `payload_len` |
| 16 | var | `payload` |
| 16+n | 4 | `crc32c`（覆盖 **0..16+n，包含头部**） |

`type`：`BEGIN=1` `COMMIT=2` `ABORT=3` `INSERT=4` `UPDATE=5` `DELETE=6` `CLR=7`
`CHECKPOINT_BEGIN=8` `CHECKPOINT_END=9` `NEW_PAGE=10` `UPDATE_META=11` `SET_NEXT_PAGE=12`。

payload：

| 类型 | 布局 |
| --- | --- |
| `INSERT` | `page_id u32 ‖ slot_id u16 ‖ tuple bytes` |
| `UPDATE` | `page_id u32 ‖ slot_id u16 ‖ before(u16+bytes) ‖ after(u16+bytes)`（`before` 供 v4 undo） |
| `DELETE` | `page_id u32 ‖ slot_id u16 ‖ before(u16+bytes)` |
| `NEW_PAGE` | `page_id u32 ‖ page_type u8`（**释放页也走它**，type = FREE） |
| `SET_NEXT_PAGE` | `page_id u32 ‖ next_page u32` |
| `UPDATE_META` | 28B 全量快照 |
| `CLR` | `undo_next_lsn u32 ‖ page_id u32 ‖ slot_id u16` |

三条设计理由：

- **lsn 用偏移而不是自增序号**：`flush_until(lsn)` 退化成「文件长度越过 lsn」，不需要维护
  任何映射表；恢复时截断撕裂尾，新 lsn 天然等于截断后的长度，不会与历史冲突。
  代价是**不能回收日志前半段**（否则 lsn 回退），所以本版本 WAL 上限 4GB。
- **`SET_NEXT_PAGE` 是必需的**：堆表页链指针存在页头里，若只把「把 A 的 next 指向 B」当成
  普通页修改而不记日志，崩溃后这条链断掉，B 里的已提交行会整片变成不可达。
- **`UPDATE_META` 用全量快照**：重放时「后写覆盖先写」即幂等，不必维护字段级版本；
  配合 META 页里的 `meta_lsn`，从 0 重放也不会把 page_count 写回旧值。

### 5.2 三条不变量（写代码时逐条对照）

1. **Log before data**：修改任何页之前，对应 WAL 记录必须已进入 WAL 缓冲；
   页被刷盘前，`page_lsn` 对应的日志必须已 fsync。
   实现上只有一个入口 —— `BufferPool::persist_page()`，它先 `wal.flush_until(page_lsn)` 再写页。
   任何绕过它的页写都会制造「数据页比日志新」的状态，恢复时既不能重做也不能撤销。
2. **Commit durability**：`COMMIT` 返回前必须 `sync_data`。实现见 `Wal::commit`。
3. **Redo 幂等**：仅当 `page.page_lsn < record.lsn` 才应用。因此 `page_lsn` 必须与页内容同步更新——
   漏更新一次，重放就会跳过一个本该应用的记录，静默丢数据。

**两条配套的铁律**：

- **不能用 `page_lsn == 0` 表示「没有日志」**。「无 WAL 的临时库」用 `Option<u32>` 表达。
- **`page_lsn` 永远不允许超过 WAL 的持久末尾（`durable_end`）**。
  这一条比第 1 条更隐蔽：只要有一个页带着「未来的 lsn」落盘，崩溃后 WAL 会截断到更小的偏移，
  lsn 从此回退，而该页的比较结果是「已包含更晚的记录」，于是它之后的所有重放都被永久跳过。
  实现上有两道闸门：`persist_page` 写页前 `flush_until`；`Pager::write_page_raw` / `persist_meta`
  在写盘前直接断言 `page_lsn <= durable_end`。
  推论：**页分配不再「当场落盘」**（日志还在缓冲里就不可能满足这条），改为由 buffer pool
  在淘汰/checkpoint 时写回；META 也只在 checkpoint 落盘。

### 5.3 提交与 group commit

单写者模型下，`COMMIT` 把整个 WAL 缓冲一次 `write_all` + `sync_data` 后返回。
缓冲区里可能已经攒了多个页的修改，一次 fsync 覆盖它们——这就是本实现的 group commit：
**它不是并发优化，而是「页淘汰刷日志」与「事务提交刷日志」共用同一条持久化路径的自然结果**。

`flush_until` 采用「宁可多刷」策略：只要目标 lsn 还没 durable，就刷掉**整个**缓冲区。
精确刷到某条记录会引入边界计算，而算错一次就是数据丢失；多写的这点字节在页淘汰频率下不值得省。

部分写入（磁盘满）失败后，按文件实际长度裁剪缓冲区再返回错误，下一次重试从断点续写。
若不这么做，重试会把整块缓冲区重复追加，lsn 与偏移从此永久错位。

### 5.4 恢复流程（单趟 Analysis + Redo）

```
1. Pager::open_or_create   读 META；file_pages < page_count 时补 FREE 空页，
                           file_pages > page_count 时先信任文件（下面会用日志修正）
2. 从 offset 0 顺序扫描 WAL：
   - crc / lsn / 长度任一不符 → 认为到达有效尾部
   - 但若之后 64KB 内还能找到合法记录 → 判定「中间空洞」，报 Corruption 拒绝启动
3. 边扫边重放（不区分事务归属，loser 的记录也要重放）：
   NEW_PAGE → 初始化页类型；INSERT/UPDATE/DELETE → 写指定槽；SET_NEXT_PAGE → 改链；
   UPDATE_META → 覆盖内存 META（按 meta_lsn 幂等）
4. 写入所有重放过的页 + META，fsync；再把 WAL 截断到最后一个完整记录
```

`UPDATE_META` 的幂等戳就是**记录自身的 lsn**（写入时由 `Wal::append_inner` 打上）。
早期实现用的是「上一条快照的 meta_lsn」，导致磁盘 META 停留在创建时（meta_lsn = 0）时，
最新的快照也满足 `img.meta_lsn <= 已生效` 而被跳过，page_count 停在 1、已分配的页全部不可达。

为什么不做独立的 Analysis 趟：ARIES 的 Analysis 是为了算出「脏页表最小 rec_lsn」来缩小 redo 起点。
本版本 WAL 从不回收，从 0 重放永远安全，而 `page_lsn` 闸门会让已落盘的记录整条跳过。
少一趟扫描、少一份需要维护的统计结构，正确性不依赖任何估计值。

**恢复本身只做 redo**：`recover()` 把 loser 的行也重放（ARIES 的正确性依赖这点），
然后把 loser 列表交给上层。真正的回滚在 `Database::open` 里做——因为 undo 索引需要
catalog（要按 `index_id` 找到锚点页），而 `recover()` 运行在 catalog 之前。
这条分层是 M6 才落下来的：M3 当时只写 ABORT 记录、不撤销，靠 MVCC 的
「未提交不可见」兜底（§7.2 仍然保留这道防线）。

### 5.5 已知边界（明确不做的，避免误以为已经兜住）

| 边界 | 现状 | 后果 |
| --- | --- | --- |
| WAL 回收 | **M10 起** checkpoint 换新日志文件，`base_lsn` 前移（§5.6） | 不再随历史增长；仍受 lsn u32 上限约束（约 4G 条记录的量级） |
| WAL 被删除 | 数据文件非空但日志为空时直接拒绝启动 | 这是唯一能保证不带着错乱时间线继续跑的选择 |
| 页分配落盘时机 | 不提前落盘，由 buffer pool 淘汰/checkpoint 写回 | 分配后立刻崩溃 = 这些页不存在（未提交的工作本来就会丢） |
| 半页写（torn page） | 只有页 checksum 检测，无 full-page-image / 双写缓冲 | 断电导致半页写时只能报 Corruption，无法自愈 |
| 掉电（非进程崩溃） | 依赖 fsync 顺序，但不模拟内核页缓存丢失 | 测试只覆盖 `kill -9` 语义 |
| 并发写 | 单写者 | **M10 起**打开库时取排他锁（`File::try_lock`），第二个打开者拿到 `Locked` 错误；真正的并发事务仍不支持 |
| checkpoint 记录 | 只写标记，无消费者 | 恢复从当前日志的 `base_lsn` 开始重放，不再从 0 |

### 5.6 日志回收：checkpoint 换文件（M10）

`lsn` 不再是「绝对文件偏移」，而是 `base_lsn + 偏移`（见 `FORMAT.md`）。checkpoint 在
「脏页与 META 全部 fsync」之后做三件事：

1. 把 `wal.new` 写成「新头 + 新 base（= 当前 next_lsn）」并 fsync；
2. `rename` 覆盖旧日志（原子操作，Windows/Unix 都成立）；
3. 换文件句柄、把 `next_lsn` 重置为 `base + 12`。

顺序不能反：**先刷页再丢日志**。反过来一旦掉电，页没落盘、日志又没了，已提交的数据
就真的丢了。有活动事务时不做回收（`truncate_at_checkpoint` 直接返回）——那个事务的
BEGIN/INSERT 还只在日志里，丢掉它等于丢掉「崩溃后要撤销什么」的唯一线索。

---

## 6. B+Tree 索引（已实现）

- 索引与堆表**同库不同页链**：根页号与树高存在一个独立的**锚点页**（`BTREE_ROOT`）里，
  锚点页号由 catalog 持有（M5）。多索引因此天然互不干扰，也不必改 META 布局。
- **多列索引**：键为多列保序编码（§3.7），节点内比较走 `memcmp`；只支持最左前缀。
- 查找：从 root 二分下降（`find_child`：最后一个 `分隔键 <= target` 的子节点），叶子内二分。
- **插入走「自顶向下分裂」**：下降到某个子节点之前先判断它装不装得下
  （叶子看 `can_fit(entry)`，内部看 `free_bytes < NODE_RESERVE`），装不下就先分裂它、
  把分隔键插回当前节点，再决定往哪边走。这样「插回父节点」永不失败，也就不存在
  「先插爆再补救」那种页内布局瞬时不合法的时间窗。
- 删除：移除条目；节点空了就把它从父节点摘掉，根只剩一个孩子时降高。**不借位、不合并**。
- 范围扫描：`scan`（闭区间，M4 的 oracle 在用）与 `scan_half_open`（`[lower, upper)`，M7 执行器在用）。
  定位起始叶子后沿 `next_page` 链走，直到 key 越界。
- 并发：v3 单线程；v4 再引入 latch crabbing。

### 6.1 一次分裂的写顺序（崩溃安全的核心）

分裂跨两个页，本身不可能原子。顺序的选择标准是：**任何中间状态都不能让条目不可达**。

```
1. 分配右页，把右半条目「复制」过去（左页原样保留）
2. 叶子：右页 next = 左页 next；左页 next = 右页
3. 把分隔键 + 右页页号插入父节点        ← 此刻右页才真正可达
4. 把左页被复制走的那部分删掉
```

中断点分析：

| 中断位置 | 后果 |
| --- | --- |
| 1~2 之间 | 右页是孤儿（泄漏几页），左页完整，查询无影响 |
| 3 之后、4 之前 | 父节点已把 `>= 分隔键` 路由到右页，右页齐全；左页的残留副本只会在**叶子链顺序扫描**里多看到一次 |
| 全部完成 | 一致 |

即：**最坏是多看一条，绝不少看一条**。这是「没有 undo」的直接后果（§5.4）：崩溃时正在执行
的那条语句会留下半成品。根分裂同样按「先备份、再换根、最后裁剪」的顺序，锚点更新是一条
定长记录覆盖，不会出现「锚点空了」的中间态。

### 6.2 WAL 记录粒度

B+Tree 的日志是**按槽位**的物理记录（`BTREE_INSERT{page, pos, entry}` /
`BTREE_DELETE{page, pos}`），不是「按 key 重做」：位置在写日志前已由二分确定，记位置就是记结果；
若让重放再去二分，一旦页内状态有偏差就会插到别处，两侧永久分叉。

一条 `BTREE_INSERT` 是**一次原子操作**：内部节点插入分隔键与子页号也编码在同一条记录里
（条目前缀相同，尾部多 4 字节子页号）。这条约束来自一次真实的 bug：早期把「插 key」和
「插 child」拆成两条记录，中断后会留下奇偶错位的槽数组——偶数槽里躺着 key，被当成子页号解析。

### 6.3 与堆表的一致性

**索引与堆表的一致性不是自动的**：DML 必须同时维护两者。v3 的取舍是「两个结构各自物理记日志」：
堆表写行记录，索引写节点槽位记录，恢复时两者各自重放到一致状态。真正的「逻辑日志 + 重建索引」
推迟到 M6（那时才有 undo 与事务边界可以依赖）。

---

## 7. 事务与 MVCC

### 7.1 一个必须先说清楚的前提：单写者

MiniDB 只有一个活动事务（`Wal` 里就一个 `txn` 字段）。这让「快照隔离」退化成一个
非常朴素的模型：

```text
一个行版本对当前会话可见  ⇔  写它的 xmin 已提交（或就是我自己）
                      且  删它的 xmax 未提交（或不存在）
```

没有并发读者，也就不需要 `xip` 列表、不需要 commit_ts、不需要「快照区间」判定。
**MVCC 在这里的价值不是隔离性，而是崩溃安全**：

1. 回滚中途崩溃时，loser 写过的行必须立刻对任何人不可见（哪怕 undo 还没做完）；
2. 恢复时 undo 的每一步都要能判断「这行是不是我写的」，否则会误删别人已提交的行。

所以 `xmin/xmax` 存的是**事务号**而不是时间戳：事务状态（提交/中止/在途）由 §7.2 的
状态表给出，不需要在提交时回头改行头（那会让 COMMIT 变成 O(写入量)）。

### 7.2 事务状态表与可见性（`src/txn/manager.rs`）

事务号单调递增且不重用，因此只需要显式记「中止过谁」：

```text
status(id) = Aborted       若 id ∈ aborted
           = InProgress    若 id == 当前活动事务
           = Committed     否则（含 id == 0）
```

```rust
fn visible(xmin, xmax) -> bool {
    match status(xmin) {
        Aborted => return false,
        InProgress if xmin != self => return false,   // 别人未提交的插入
        _ => {}
    }
    if xmax == 0 { return true }
    if xmax == self { return false }                  // 自己删的
    status(xmax) != Committed                          // 别人删的：他中止了我就还活着
}
```

`aborted` 集合在打开库时由 WAL 重建（恢复阶段返回「写过 ABORT 的事务」+「loser」），
所以「中止事务写的行」即使 undo 没做完也永远不可见。这是第一道防线，undo 是第二道。

### 7.3 逻辑删除

`DELETE` 不再打物理 tombstone，而是把 `xmax` 写成删除者的事务号（行长不变，原地 4 字节）：

- 回滚一个 DELETE = 把 `xmax` 写回 0，幂等且不可能失败；
- tombstone 位是不可逆的：回滚时行内容还在、但「已删除」这个事实没法撤销。

页内空间因此只增不减，物理回收交给 `VACUUM`（M9 补齐，§7.7）。

### 7.4 undo：日志驱动的逆向撤销（`src/txn/undo.rs`）

**不做 CLR**，用三条性质换掉整套补偿记录机制：

1. **redo 永远从头重放**（WAL 不回收），页的最终状态由整份日志唯一确定；
2. **undo 只由日志驱动**，不看页上「撤没撤过」这种状态；
3. **每个逆操作幂等**：删不存在的键 = 空操作；把 `before` 写回两次 = 一次。

逆操作表：

| 日志记录 | 逆操作 |
| --- | --- |
| `Insert{page, slot}` | 把该行标成「被本事务删除」（写 `xmax`），行留在页里 |
| `Update/Delete{page, slot, before}` | 把 `before` 整段写回（等长，原地覆盖） |
| `BtreeInsert{index_id, entry}` | 按 `(key, RID)` 逻辑删除该条目 |
| `BtreeDelete{index_id, entry}` | 按 `(key, RID)` 重新插入该条目 |
| `NewPage` / `SetNextPage` / `UpdateMeta` | **不撤销**：页只泄漏不损坏；`page_count` 是只升不降的高水位 |

「崩溃在回滚中途」因此自然收敛：下次恢复先重放全部日志（**包括已写下的撤销动作**），
再对 loser 逆序撤销——先解除已做的撤销、再撤销原动作，净效果与一次做完相同。
代价是重复劳动，收益是少一份需要持久化的状态机。ADR 29 记录了这个取舍。

**内部节点条目（分裂提升的分隔键）不撤销**：分隔键是「松下界」（§3.8），删掉叶子条目后
它仍然成立；而按位置恢复一个已经失效的槽号只会把树写坏。这也是 `BtreeDelete` 必须
在日志里带 `entry` 字节、`BtreeInsert/BtreeDelete` 必须带 `index_id` 的原因——
undo 需要「删的是哪个 (key,RID)」和「去哪棵树里删」。

### 7.5 事务边界与失败语义

| 场景 | 行为 |
| --- | --- |
| 自动提交语句失败 | 整语句撤销 + ABORT（不会留下「前两行已插入」） |
| 显式事务里任一语句失败 | **整个事务回滚**（Postgres 语义），事务结束 |
| `ROLLBACK` | 从日志逆序撤销，再写 ABORT + fsync |
| 崩溃时有活动事务 | 下次打开时对 loser 做同样的撤销，然后 ABORT |
| 退出时未提交 | 同上（checkpoint 只刷页，不代替提交） |
| 显式事务里执行 DDL | 拒绝（`Unsupported`），事务不受影响 |

DDL 不可回滚的原因很具体：`DROP TABLE` 会把页丢进空闲链表并**重置页类型**，页内容被
覆盖后 undo 没有可恢复的来源。与其做半个（会在崩溃后留下「表在、页没了」的库），
不如明确拒绝——这条限制在 `Database::run_stmt` 里写死，并有测试守着。

### 7.6 已知缺口

- 没有并发事务，也就没有写冲突检测（`WriteConflict` 目前打不出来）；M10 的整库排他锁只挡住
  「两个进程同时打开」，是防损坏，不是并发支持；
- 更新走原地覆盖（放不下才换槽），没有旧版本链——单写者下没有读者会需要它；
- ~~没有 VACUUM~~ → M9 补齐（§7.7）。剩下的缺口是「文件不会缩容」：回收只压页内空洞，
  不把空页还给 free list、也不截断文件；
- 事务号耗尽（`u32`）需要 checkpoint + 重置，尚未实现。

### 7.7 物理回收（`VACUUM`，M9）

逻辑删除让行「看不见」，但字节一直躺在页里；回滚掉的插入也一样。`VACUUM` 负责把它们
真正抹掉。要同时兑现两件事，缺一件都不算做完：**空间真的回来了**（后续插入能用上），
**什么都没弄坏**（活行、索引、重开后的数据一字不差）。

**1. 哪些版本能删**（`reclaimable()`）：`xmin` 已中止，或 `xmax != 0` 且删除者已提交。
两个条件都是「对所有快照终局」——未提交的版本一概不碰，否则回滚要读的 `before` 镜像
已经被压掉了。

由此推出一个硬限制：**`VACUUM` 不能在事务里跑**。有活动事务时「对任何快照都不可见」
这个判断会漏掉那条正在跑的读快照，于是可能把别人还要读的版本压掉。`Database::run_stmt`
在解析后立刻拒绝，执行器里再挡一次（走别的入口也进不来）。

**2. 槽位序号不变**：`Page::compact` 只搬字节、重写槽目录里的偏移，**不重排槽号**。
所以 RID 原地有效，索引条目一条都不用改。被回收的 RID 会留下陈旧索引条目——回表读不到
行就跳过，这条防御在执行器里本来就有（回滚掉的索引条目也走同一条路）。

**3. 日志记整页镜像**（ADR 36）：压缩不是「几条逻辑改动」，而是「整个页重新排布」。
逻辑日志得记每个槽的新偏移、还得保证重放结果逐字节相同；整页镜像只有 4KB，重放就是
`copy_from_slice` + `set_page_lsn` + `reseal`。这是全项目唯一破坏「不写整页镜像」原则
的地方，理由写在 ADR 36 里。

顺序仍是 **先日志后改页**：先在副本上压出结果字节 → `pool.log(PageImage)` → 再把镜像
拷回原页。日志没落盘就改页，等于把「不可重放」写进磁盘。

**4. 空间要真被用上**：只压页不改插入路径，文件只是涨得慢一点。`free_hint` 记住「第一个
还塞得下的页」，插入在「链尾放不下 → 追加新页」之前先试它（`REUSE_MIN_FREE = 64` 字节，
太碎的页不值得试）。`VACUUM` 结束后把 `free_hint` 重置到首页，重开时由 `open` 顺带探测。

**5. 不做文件缩容**：空页不回收到 free list、也不截断文件。索引里还留着指向这些页的
RID，回收页会把「索引条目指向不存在的页」从「读不到行、跳过」变成「页号被别处复用、
读到错的行」。要让文件变小，得先做索引重建，那是另一个量级的工作。

产出 `VacuumStats { pages, rows, bytes }` 进 notice：`VACUUM 完成：压缩 N 页，回收 M 行版本（B 字节）`。

---

## 8. SQL 层

### 8.1 词法

手写字符扫描器：标识符（首字符 `is_alphabetic() || '_'`，后续 `is_alphanumeric() || '_'`，**允许中文列名**）、整数与小数、字符串（单引号，`''` 转义）、运算符（`= <> != < <= > >= + - * /`）、标点（`, ( ) ; .`）、`--` 行注释；关键字不区分大小写。**不用正则库、不用 parser generator**。

词法错误一律带 `(行, 列)`：`语法错误 (行 1, 列 18): 不认识的字符 '姓'` 比 `parse error` 有用得多。

### 8.2 语法（EBNF 摘录）

```
stmt        := create_table | create_index | drop_table | drop_index | insert
             | select | update | delete | explain | txn_stmt
create_table:= "CREATE" "TABLE" ident "(" col_def {"," col_def} ")"
col_def     := ident type ["PRIMARY" "KEY"] ["NOT" "NULL"] | ident type ["NOT" "NULL"] ["PRIMARY" "KEY"]
type        := "INT" | "INTEGER" | "TEXT" | "STRING" | "VARCHAR"
             | "REAL" | "DOUBLE" | "FLOAT" | "BOOL" | "BOOLEAN"
create_index:= "CREATE" ["UNIQUE"] "INDEX" ident "ON" ident "(" ident_list ")"
drop_table  := "DROP" "TABLE" ident
drop_index  := "DROP" "INDEX" ident
insert      := "INSERT" "INTO" ident ["(" ident_list ")"] "VALUES"
               "(" expr_list ")" {"," "(" expr_list ")"}
update      := "UPDATE" ident "SET" assign {"," assign} ["WHERE" expr]
assign      := ident "=" expr
delete      := "DELETE" "FROM" ident ["WHERE" expr]
select      := "SELECT" "*" | expr_list ["FROM" from_item {"," from_item}]
               ["WHERE" expr] ["ORDER" "BY" order_item {"," order_item}]
               ["LIMIT" int ["OFFSET" int]]
from_item   := table_ref {"JOIN" table_ref ["ON" expr] | "CROSS" "JOIN" table_ref}
table_ref   := ident [["AS"] ident]        -- 裸别名（`FROM emp e`）与 AS 等价
order_item  := expr ["ASC"|"DESC"]
explain     := "EXPLAIN" (select | insert | update | delete)
expr        := or_expr  (优先级：OR < AND < NOT < 比较 < 加减 < 乘除 < 一元 < 括号/常量/列)
func        := ident "(" ("*" | [expr {"," expr}]) ")"      -- 目前只认 COUNT
txn_stmt    := "BEGIN" | "COMMIT" | "END" | "ROLLBACK"       -- 均可带 "TRANSACTION"
```

实现方式：递归下降 + Pratt 表达式解析（只对二元运算符做优先级爬升），见
`src/sql/{lexer,ast,parser}.rs`（20 个单元测试覆盖优先级、错误位置、中文标识符与「明确拒绝」的语法）。

**相对上一版的扩展**（都是实现时发现必须要的，不是范围蔓延）：

- 补 `DELETE`：§8.3 早就列了 `Delete` 算子，没有语句入口等于算子无法验收。
- 补 `DROP INDEX`：`CREATE INDEX` 的对称操作，测「页回收」时需要。
- `ORDER BY` 支持多键与表达式（单键的语法连 `ORDER BY a, b` 都写不出来）。
- `table_ref` 支持 `AS 别名`：JOIN 自连接时没有别名无法区分两侧。
- 明确拒绝（报 `Unsupported`，不静默忽略）：`DISTINCT`、外连接、`GROUP BY`、
  `t.*`、UPDATE/DELETE 的 JOIN、子查询。

### 8.3 执行模型

Volcano / 迭代器模型，每个算子实现：

```rust
pub trait Executor {
    fn next(&mut self) -> Result<Option<Tuple>>;   // 拉取一行
    fn schema(&self) -> &[ColumnMeta];
}
```

算子集合：`SeqScan` `IndexScan`（点查 + 范围 + 最左前缀）`Filter` `Project` `NestedLoopJoin` `Sort`（内存排序，超限报错）`Limit/Offset` `Count` `Insert` `Update` `Delete` `CreateTable` `CreateIndex` `Begin/Commit/Rollback` `Explain`（把物理计划树打印成缩进文本，不执行）。

`UPDATE` 的物理执行：扫描定位行 → 对每一行调用 `txn.update(rid, new_tuple)`，由 MVCC 层写新版本并更新所有相关索引（旧键删条目、新键插条目）。`OFFSET` 在 `Limit` 算子内实现（丢弃前 N 行），不单独建算子。

M5 实现补充（`src/exec/`）：

- **扫描先物化**：`TableHeap::scan` 是回调式的，没有可恢复游标，所以 `SeqScan`/`IndexScan`
  在第一次 `next()` 时收完结果（ADR 23）。**M8 已改**：`SeqScan` 换成了 `HeapCursor`
  流式拉取，`IndexScan` 保持物化（物化量由区间宽度决定，不是表大小）。
- **DML 单独收集 `(Rid, 行)`**：`Vec<Value>` 里没有 `Rid`，让所有算子都背这个负担不值得；
  binder 保证 UPDATE/DELETE 的输入只可能是「扫描 + 过滤」，用 `collect_rid_rows` 处理。
- **索引双写与唯一性**：INSERT 先查唯一冲突再插堆表，避免「插进去再回滚」；
  UPDATE 先 `heap.update`（可能换 Rid）再删旧键条目、插新条目。

M7 实现补充（`src/exec/range.rs`）：

- **索引谓词被翻译成字节区间**，而不是「一组常量」：`IndexRange { eq, lower, upper }`
  给出「左起连续 n 列等值 + 紧随其后的那一列一个范围」，执行器再把它折成半开区间
  `[lower, upper)`。等值前缀用的是 `[k, succ(k))`——`succ` 是「末尾字节 +1」的后继，
  它把「所有以 k 为前缀的键」和「不以 k 为前缀的键」精确分开。
- **区间宁可放宽，不可收窄**：算宽了只损失性能（残余谓词会再过滤一次），算窄了就是
  丢数据，而且全表扫描永远看不出来。所以 `b > 5 AND b > 9` 只取第一条边界。
- **`col = NULL` 不用索引**：它在 SQL 里恒为 UNKNOWN，拿它去定位只会白扫一段区间，
  也容易被人误读成「能查出 NULL 行」。
- **索引键里的常量先归一成列类型**：`WHERE real_col = 1` 必须把 `1` 转成 `REAL` 再编码，
  否则键里的标签是 `0x01` 而存的是 `0x02`，点查会静默返回 0 行（M7 修的老 bug）。

M8 实现补充（流式扫描与三处早停）：

- **`HeapCursor` 是真正的游标**（`src/heap/table_heap.rs`）：持有「当前页 + 槽位 + 页链
  下一跳」，`next()` 每次只推进一个槽位。页帧在返回行之前就释放，所以回调/游标里可以
  安全地回表读别的页。它和 `scan_visible` 逐行同序（有一个单元测试专门钉这件事）。
- **`LIMIT` 靠「不再问下游要」实现**，不需要任何预算参数：`Exec::Limit` 发够 n 行就
  返回 `None`，上游的 `SeqScan` 自然停在原地（ADR 34）。
- **`ORDER BY ... LIMIT n` 把截断下推给 `Sort`**：`bounded_sort` 只维护 n 行的有序数组，
  新行先和「当前最差」比一次，比不过直接丢。`Project → Sort` 与裸 `Sort` 两种形态都认
  （binder 只会产出这两种）。注意保留的是 `offset + n` 行——前 offset 行会被上层丢掉。
- **`COUNT(*)` 无 `WHERE` 时不解码行**：`TableHeap::count_visible` 只数「页里没被删的
  槽位数」，`visible_bytes` 只看行头的 `xmin/xmax`，不解析列（ADR 33）。
  它比「扫描 + 解码 + count」快 3 倍，因为 `Tuple::decode` 才是那条路径的成本大头。

### 8.4 优化规则（只有这些，不写代价模型）

1. 谓词下推到扫描层（`Filter` 合并进 `SeqScan`/`IndexScan`）——已完成：合取项按
   「只引用单表」判定归属，跨表条件留在 Join 之上。
2. 等值条件命中索引 → `SeqScan` 换 `IndexScan`——已完成。M7 起支持**最左前缀 +
   单列范围**：按「等值列数多者优先，其次有范围者优先」在候选索引里挑一个；
   一条谓词都用不上时仍走全表扫描（顺着叶子链扫完整棵树不比顺序扫堆表便宜）。
3. 常量折叠（`1+2` → `3`）——已完成，在 binder 里自底向上做（不会把「除以 0」折没）。
4. 投影裁剪（只取 SELECT/WHERE/ORDER BY 用到的列）——**M10 已完成**：
   `Tuple::decode_selected` 跳过未选中的列（TEXT 只读长度前缀，不解 UTF-8、不分配），
   未选中的位置填 `NULL`。需要集合由 binder 从「投影项 + 排序键 + 残余谓词」求，
   并且只在单表链路上做（有 JOIN 时列下标是拼接后的全局下标，按单表算集合必错）。
   `EXPLAIN` 会打出 `[proj: 1, 2]`，这也是它的验收方式（ADR 38）。

**明确不做**：join 顺序重排、代价估算、统计信息、子查询解关联。

### 8.5 NULL 与类型

三值逻辑（`NULL = NULL` → `UNKNOWN`，`WHERE` 只放行 `TRUE`）。类型检查在 binder 阶段完成，不做隐式转换（`INT + TEXT` 报错），只允许 `INT` 与 `REAL` 互通。

---

## 9. Catalog（自己存自己）

- `page 0` = META：`magic("MINIDB01") | version | page_count | free_list_head | catalog_root | next_txn_id | next_ts | wal_checkpoint_lsn`，改动需写 `UPDATE_META` WAL 记录。
- `catalog_root` = `__mini_tables` 的**第一页**（不是 B+Tree 锚点：系统表在 M5 只做全表扫描）。
- 系统表三张（普通堆表，结构与用户表完全一致，硬编码 schema 引导）：

| 表 | 列 | 说明 |
| --- | --- | --- |
| `__mini_tables` | `table_id INT, name TEXT, root_page INT, first_page INT, next_row_id INT` | `root_page` 预留给「表自带主键索引」，M5 恒 0；`next_row_id` 预留给自增，恒 1 |
| `__mini_columns` | `table_id INT, col_idx INT, name TEXT, ty INT, not_null INT, is_pk INT` | `ty` 用 `DataType::tag()`（1/2/3/4，**不可改**）；列顺序即编码顺序 |
| `__mini_indexes` | `index_id INT, table_id INT, name TEXT, seq INT, col_idx INT, is_unique INT, root_page INT` | **一个索引列一行**：`seq` 是键内序号，`col_idx` 是表 schema 里的列号；`root_page` 存 B+Tree **锚点页**号 |

> 上一版把 `__mini_columns` 的第 6 列写成 `default_val TEXT`（当时没有 DEFAULT 语法），
> 实现时发现真正缺的是「这一列是不是主键」。改成 `is_pk INT`——列名 `__mini_*`
> 是内部表，格式变更只影响本仓库，不构成兼容性负担。

- 启动流程：读 META → 打开 `__mini_tables` → 扫出另外两张系统表的第一页 →
  用硬编码 schema 打开它们 → 加载到内存 `Catalog { Vec<TableMeta>, HashMap<table_id, TableHeap>, Vec<IndexMeta> }`。
- **自举是幂等的**：每一步「先建页、再登记行」。若在这中间崩溃，下次打开会看到
  「META 有根但登记行缺失」，`Catalog::open` 会补齐缺失的系统表与列定义，而不是报
  `Corruption`。遗留的孤儿页进入空闲链表后被复用，不需要专门清理。
- 系统表对用户**只读可见**（`SELECT * FROM __mini_tables` 能看到 4 行），DDL/DML 一律拒绝：
  调试时能直接看到 catalog 内容，比多写一个 `.dump` 命令划算。
- 禁止在启动后信任内存 catalog 与磁盘不一致的可能（所有 DDL 都在事务内完成）。

## 10. 错误处理

```rust
pub enum DbError {
    Io(std::io::Error),
    Corruption { page_id: PageId, reason: &'static str },
    NotFound(String),
    AlreadyExists(String),
    TypeMismatch { expected: &'static str, got: &'static str },
    RowTooLarge(usize),
    WriteConflict,
    TxnAborted,
    Eval(String),                                  // M5：除以 0、整数溢出等求值期错误
    Constraint(String),                            // M5：NOT NULL 等约束冲突（带列名）
    Parse { line: usize, col: usize, msg: String },
    Unsupported(String),
    Internal(&'static str),
}
pub type Result<T> = std::result::Result<T, DbError>;
```

- `Corruption` 只在页 checksum 失败或结构不合法时出现，**不允许被吞掉**；出现即拒绝启动/拒绝继续写入，避免污染扩散。
- `Internal` 只用于「本不该发生」的不变量违背，调试期直接 `panic!`，发布期转错误返回。
- 用户可见错误信息统一带上下文（表名、SQL 位置）。

---

## 11. 测试策略

| 层次 | 内容 | 位置 |
| --- | --- | --- |
| 单元 | 页头/slot/tuple 编解码 roundtrip；CRC32C 已知向量；B+Tree 分裂合并的确定性用例；可见性矩阵（`xmin/xmax` × 提交/中止/自身，见 `txn::manager::tests`） | `src/**/#[cfg(test)]` |
| 集成 | SQL 脚本 → 输出快照（`tests/sql/NN_xxx.sql` + `NN_xxx.expected`），由 `tests/sql_scripts.rs` 逐条执行并比对渲染结果；`MINIDB_BLESS=1` 重新生成 | `tests/sql/`、`tests/sql_scripts.rs` |
| 差分 | 随机生成 DML/查询，与 SQLite 对比结果集（仅 dev-dependency 使用 `rusqlite`） | `tests/differential.rs` |
| 崩溃注入 | 在 `pager.write_page` / `wal.sync` 前按概率 `std::process::abort()`，子进程重启后校验 §1.3 的四项 | `tests/crash.rs` |
| 模糊 | 随机字节流喂 parser，断言只产生 `Parse` 错误不 panic | `tests/fuzz_parser.rs` |
| 基准 | 手写 `examples/bench.rs`（不用 criterion，避免依赖） | `examples/` |

崩溃注入是最容易被跳过、却最能暴露设计缺陷的一环：**v2 里程碑必须以此为验收**，不能留到后面补。

---

## 12. 里程碑（每个都有可运行的验收）

**进度（2026-12-11）**：M0–M11 已完成，**286 个测试全绿 + 1 个 `#[ignore]` 慢测试**
（`cargo fmt --check` 与 `cargo clippy -- -D warnings` 均零告警）。代码 21.3k 行：
`src/` 16.2k（其中各模块 `#[cfg(test)]` 约 3.4k）、`tests/` 4.8k、`examples/` 0.3k。
另有 `README.md`、`docs/`（2 份）、CI 配置。

M11 的实际收获不是文档本身，而是**发现 `.gitignore` 的 `wal/` 规则把整个 `src/wal/` 模块
排除在版本库之外**——本地测试一直是绿的，但从 GitHub 克隆这份代码根本编译不过（§25 第 1 条）。

- M2 验收：「10 万行 + 8 帧 buffer pool 强制淘汰 + 重开逐字节一致」在 `tests/heap_100k.rs` 通过
  （`evictions=1381, writes=1381, hits=102776`）。
- M3 验收：`tests/wal_recovery.rs` 11 个用例全通过，其中
  `two_hundred_random_crashes_never_lose_committed_data` 对 200 个随机种子分别做「随机步数处崩溃 →
  恢复 → 逐页校验 + 逐行比对」，覆盖 8/16/64 帧三种 buffer pool 规模与「事务中途崩溃」。

- M4 验收：`tests/btree_oracle.rs` 11 个用例全通过，核心是
  `random_operations_match_btreemap`（1.5 万次随机插入/删除 vs `BTreeMap` 逐步对拍，键空间
  只有 300 个值以逼出重复键跨叶子）与 `random_crash_points_never_break_the_tree`
  （20 个随机崩溃点，8 帧 buffer pool，每次重启后校验全树结构不变量）。

- M5 验收：`tests/sql_basic.rs` 15 个用例 + `tests/fuzz_parser.rs` 6 个用例 + SQL 脚本快照全通过。关键几条：
  - `index_is_used_and_maintained`：建索引后回填、`EXPLAIN` 里出现 `IndexScan`、UPDATE 改键后旧键失效；
  - `crash_after_commit_keeps_data_and_catalog`：不 checkpoint 直接 `abandon()`，重开后**行与索引都还在**；
  - `crash_mid_statement_falls_back_to_a_consistent_prefix`：连续 5 次「插入一行 → 崩溃 → 重开」，
    最终行数与内容完全正确（这条同时验证了 catalog 自身的崩溃安全）；
  - `fuzz_parser`：9000+ 组随机/变异/截断输入，只产出 `Parse` 错误，无 panic。

- M6 验收：`tests/txn_mvcc.rs` 12 个用例全通过。关键几条：
  - `rollback_undoes_insert_update_and_delete`：三种 DML 的回滚都要「数据回来了、索引条目也回来了」；
  - `crash_with_open_transaction_leaves_nothing_behind`：200 行未提交 → 崩溃 → 重开后一行不剩；
  - `crash_after_partial_undo_still_converges`：撤销动作**写了一半**就断电（有撤销记录、没有 ABORT），
    恢复后必须收敛到同一状态——这条是「不做 CLR」这个决定的唯一验收依据；
  - `crash_during_create_table_leaves_no_orphan_table`：崩溃时正在 `CREATE TABLE`（catalog 行已写、
    COMMIT 没写），undo 后内存 catalog 必须重新加载，不能留下「磁盘上没有、内存里有」的幽灵表；
  - `failed_statement_rolls_back_the_whole_transaction`：多行 INSERT 第 2 行冲突 → 一行都不留；
  - `randomized_transactions_match_the_model_across_crashes`：48 个种子 × 12 轮
    「随机写 → 随机提交/回滚/崩溃 → 重开」，主键点查、二级索引点查、全表扫描三者与模型对拍。
    它抓到了 M6 最隐蔽的 bug（`txn_last_lsn` vs `last_lsn`，见 §19）。

- M7 验收：`tests/index_range.rs` 11 个用例 + `examples/bench.rs`。关键几条：
  - `randomized_ranges_match_an_in_memory_oracle`：300 行 × 200 条随机区间查询
    （`a = v` / `a >= v` / `a = v AND b >= lo AND b <= hi` …），索引路径必须与「内存里
    自己算一遍」逐行一致，且 `EXPLAIN` 里必须出现 `IndexScan`；
  - `range_after_the_prefix_skips_the_boundary_block`：`a=1 AND b>2` 不能把 `b=2` 的行放进来
    ——这正是「等值前缀 + 范围」最容易差一行的地方；
  - `text_prefixes_do_not_swallow_longer_strings`：`name = 'ab'` 不能命中 `'abc'`；
  - `real_column_accepts_int_literals_in_the_index_range`：`WHERE score = 2` 在 REAL 列上
    必须先归一成 REAL 再编码，否则静默返回 0 行；
  - `examples/bench.rs`：§1.3 的四条性能下限全部达标（见 §1.3 的实测数字）。

- M8 验收：`tests/stream_scan.rs` 11 个用例 + §1.3 的延迟数字。关键几条：
  - `limit_one_only_touches_the_first_page`：`SELECT id FROM t LIMIT 1` 触发的页读
    远小于整表页数——用 `BufferPoolStats.misses` 当证据，不靠计时（毫秒级断言在
    任何共享机器上都会飘）；
  - `limit_zero_reads_no_data_page_at_all`：`LIMIT 0` 连一页都不该读；
  - `count_star_agrees_with_scan_after_deletes_and_rollbacks`：`count(*)` 走的是
    「只数槽位」的快路径，但在删除、回滚之后必须和逐行扫描数出来的一致；
  - `count_star_with_filter_still_filters`：带 `WHERE` 时退回逐行（谓词得求值，省不掉）；
  - `order_by_limit_keeps_only_the_top_rows` 与
    `order_by_with_offset_and_limit_matches_an_in_memory_sort`：有界排序最怕「留下的是
    错的 n 行」，所以要与「全量排序再截断」逐行对拍，`OFFSET` 的情况单独覆盖
    （保留 `offset + n` 行，少留就不够）；
  - `reopened_table_streams_from_the_whole_page_chain`：重开库后游标要能走完整条页链，
    不能只读首页（游标最容易在这里假死）。
  - 解析器另有 `offset_without_limit_is_allowed`：`SELECT ... OFFSET 3` 不带 `LIMIT`
    也合法（M8 顺手修的旧限制）。

- M9 验收：`tests/vacuum.rs` 10 个用例。判据一律用**页数**而不是字节数——页数是可复现的
  整数，而「回收了多少字节」会随填充策略漂。关键几条：
  - `vacuum_reclaims_space_and_the_space_gets_reused`：A/B 对照，同样「灌 2000 行 →
    删 90% → 再插回 2000 行」，唯一变量是有没有 `VACUUM`，前者页数必须少 60 页以上。
    单看一个绝对数字说明不了问题（页数里混着索引页），两组一减才看得清；
  - `randomized_vacuum_never_changes_the_visible_state`：随机写 → 随机 `VACUUM`（可以
    落在任意时刻）→ 行数与分组计数必须与内存模型一致。`VACUUM` 最怕「看起来回收了，
    其实压掉了还有人要读的版本」，只有随机化能覆盖；
  - `vacuum_page_image_is_replayed_after_a_crash`：`VACUUM` 之后不 checkpoint 直接
    `abandon()`，重开后压缩结果必须由 `PageImage` 的 redo 补回来；
  - `crash_without_checkpoint_after_vacuum_keeps_rows_readable_by_index`：压缩后索引
    条目仍在，按索引回表不能读到错行（槽位号不变的直接证据）；
  - `vacuum_inside_a_transaction_is_rejected`：`BEGIN` 之后 `VACUUM` 必须报错，且事务
    本身不受影响（还能继续插、能 `COMMIT`）；
  - `vacuum_removes_versions_left_by_rolled_back_transactions`：回滚掉的插入是
    「`xmin` 已中止」的那一类，也该被回收。

- M10 验收（缺口补齐）：五件事各有独立证据，不靠「跑通了」三个字。
  - **整库排他锁**：`tests/sql_basic.rs::a_second_handle_is_refused_while_the_first_is_open`
    ——第二个句柄必须拿到 `Locked`，且第一个关闭后能重新打开；
  - **投影裁剪**：`tests/projection.rs` 8 个用例。`EXPLAIN` 里出现 `[proj: 1, 2]` 是
    「裁到了」的证据；`order_by_keeps_the_sort_key_even_if_it_is_not_selected` 与
    `pruned_results_match_the_full_row_path` 是「没裁错」的证据（排序键漏收集会静默
    全 NULL，逐行对拍才抓得到）；
  - **WAL 截断与从检查点恢复**：`tests/wal_recovery.rs` 新增 4 个用例——
    `checkpoint_shrinks_the_wal_and_keeps_the_data`（20 万字节 → 只剩 12 字节头，
    重开后 2000 行仍在）、`writes_after_a_checkpoint_are_recovered_from_the_new_log`
    （截断后写的记录必须接在新 base 之后）、`wal_stays_bounded_across_many_checkpoints`
    （10 轮不增长）、`checkpoint_during_a_transaction_does_not_drop_its_log`；
  - **与 SQLite 差分**：`tests/sqlite_diff.rs` 1 万条语句，逐条比对结果集；
  - **百万行 × 200 次崩溃**：`tests/durability_1m.rs`（`#[ignore]`，见 §1.3 第 2 条）。

下一步与全部欠账见 **§24 待办清单**（P0 数据安全 / P1 结构性能力 / P2 性能与表达力 /
P3 运维 / W 明确不做）。其中最紧的是 P0-2 事务号上限检测，下一个里程碑建议 P1-1 并发事务。

| 里程碑 | 产出 | 验收命令 / 判据 | 预估规模 |
| --- | --- | --- | --- |
| **M0 骨架** ✅ | `cargo` 工程、`DbError`、`Config`、REPL 回显 | `cargo test` 通过；`echo "exit" \| cargo run` 正常退出 | ~200 行 |
| **M1 页与 Pager** ✅ | `page.rs` `pager.rs` | 写入 1000 页随机内容 → 关闭 → 重开逐页校验；篡改 1 字节 → 报 `Corruption` | ~500 行 |
| **M2 堆表与记录** ✅ | `record/format.rs` `heap.rs`、`BufferPool` | 插入 10 万行 → 全表扫描行数与内容一致；slot 复用与页内压缩测试通过 | ~800 行 |
| **M3 WAL（redo）** ✅ | `wal/*`、`db.rs`、恢复流程 | 崩溃注入 200 次，重启后四项校验全通过 | ~1300 行 |
| **M4 B+Tree** ✅ | `btree/{key,node,tree}.rs` | 与 `BTreeMap` 逐步对拍；20 个随机崩溃点后结构仍合法 | ~1500 行 |
| **M5 SQL 前端** ✅ | `sql/*` `exec/*` `catalog/*` `database.rs` | SQL 端到端脚本 + 崩溃后行/索引/表结构全在 | ~2400 行 |
| **M6 事务与 MVCC** ✅ | `txn/{manager,undo}.rs`、行版本头、逻辑删除 | `ROLLBACK` 真的撤销（行+索引）；崩溃/退出时未提交事务整体消失；崩溃于回滚中途仍收敛 | ~900 行 |
| **M7 优化器与基准** ✅ | `exec/range.rs`、半开区间 `IndexScan`（最左前缀 + 单列范围）、`examples/bench.rs` | `EXPLAIN` 输出索引被选用；§1.3 性能下限全部达标 | ~400 行 |
| **M8 流式扫描与早停** ✅ | `HeapCursor`、`LIMIT` 早停、有界 `Sort`、`count(*)` 快路径 | `LIMIT 10` 的延迟与表大小无关（9µs，改前 56ms）；`tests/stream_scan.rs` 11 个用例 | ~500 行 |
| **M9 物理回收** ✅ | `Page::compact`、`TableHeap::vacuum`、`free_hint` 复用、WAL `PageImage`、`VACUUM [表]` | 删除 90% 后重插，有 `VACUUM` 比没有少 60+ 页；`tests/vacuum.rs` 10 个用例（含崩溃重放） | ~450 行 |
| **M10 缺口补齐** ✅ | 整库排他锁、`decode_selected` 投影裁剪、WAL `base_lsn` + checkpoint 换文件、SQLite 差分、百万行崩溃验收 | 第二个句柄拿到 `Locked`；`EXPLAIN` 出现 `[proj: ...]`；checkpoint 后 WAL 只剩 12 字节；1 万条语句与 SQLite 一致；1M × 200 崩溃通过 | ~700 行 |
| **M11 工程基建** ✅ | README、GitHub Actions CI、`cargo fmt` + `clippy -D warnings` 全绿、`.gitattributes` 锁定 LF、模块重命名去同名告警 | `cargo fmt --all -- --check` 通过；`cargo clippy --all-targets -- -D warnings` 零告警；GitHub 上 CI 真实跑绿（`build·test·lint` 8 步全绿、`diff` 全绿、`slow` 正确跳过）；README 里的 SQL 与 Rust 示例逐条实测 | ~400 行 |

顺序不可交换：**M3 必须在 M4 之前完成**——B+Tree 一旦开始写，页格式与 LSN 语义就被固化，再回头补 WAL 要重写全部页操作。

---

## 13. 目录结构

下表是**目标结构**，`✅` 标记的部分已由 M0–M11 落地（实际文件与行数以 `ls`/`wc -l` 为准）。

```
MiniDB/
├── Cargo.toml
├── README.md                ✅ 30 秒上手、SQL 子集、架构、性能、测试、边界（M11）
├── .github/workflows/ci.yml ✅ CI：fmt + clippy -D warnings + test + 差分对拍 + 慢验收
├── .gitattributes           # 锁定 LF 换行（M11：Windows 的 autocrlf 会打破快照比对）
├── docs/
│   ├── DESIGN.md            # 本文档
│   └── FORMAT.md            # 字节级对照表（同源，勿各自演化）
├── src/
│   ├── main.rs              ✅ REPL（SQL + .help/.info/.tables/.checkpoint/exit）
│   ├── lib.rs               ✅ 模块导出
│   ├── database.rs          ✅ 会话层：解析 → 绑定 → 执行 + 结果格式化 + 自动提交
│   ├── common/              ✅ error config consts varint crc32c rid
│   ├── storage/             ✅ page pager buffer_pool
│   ├── record/              ✅ format schema
│   ├── heap/                ✅ table_heap（扫描游标 + vacuum 压缩 + free_hint 复用）
│   ├── btree/               ✅ key node tree
│   ├── db.rs                ✅ 打开顺序：pager → recover → wal → pool
│   ├── wal/                 ✅ record log（写入器）recovery
│   ├── catalog/             ✅ tables.rs（三张系统表 + 自举 + 内存元数据）
│   ├── sql/                 ✅ lexer ast parser
│   ├── exec/                ✅ binder plan expr executor range（谓词 → 索引字节区间）
│   └── txn/                 ✅ manager.rs（状态表 + 快照可见性）undo.rs（日志驱动撤销）
├── tests/
│   ├── cli_smoke.rs         ✅ REPL 冒烟
│   ├── heap_100k.rs         ✅ M2 验收（10 万行 × 8 帧）
│   ├── wal_recovery.rs      ✅ M3 验收（200 随机崩溃点）
│   ├── btree_oracle.rs      ✅ M4 验收（vs BTreeMap 对拍）
│   ├── sql_basic.rs         ✅ M5 验收（15 个端到端用例，含中文标识符与崩溃后 catalog 完整性）
│   ├── fuzz_parser.rs       ✅ M5 验收（parser 不 panic）
│   ├── txn_mvcc.rs          ✅ M6 验收（回滚/崩溃/语句原子性/48 种子随机对拍）
│   ├── index_range.rs       ✅ M7 验收（最左前缀/区间边界/200 条随机查询 vs 内存 oracle）
│   ├── stream_scan.rs       ✅ M8 验收（LIMIT 早停数页数、有界排序 vs 全量排序、count(*) 快路径）
│   ├── vacuum.rs            ✅ M9 验收（空间复用 A/B、随机 VACUUM 对拍、压缩后崩溃重放、事务内拒绝）
│   ├── projection.rs        ✅ M10 验收（EXPLAIN 裁剪标记、排序键不被裁、裁剪 vs 全表逐行对拍）
│   ├── sqlite_diff.rs       ✅ M10 验收（1 万条语句 vs SQLite，逐条比结果集）
│   ├── durability_1m.rs     ✅ M10 验收（100 万行 × 200 次崩溃，#[ignore] 慢测试）
│   ├── sql_scripts.rs       ✅ SQL 脚本快照 runner（逐条执行 + 逐字节比对）
│   └── sql/                 ✅ 01_basic / 02_join_index / 03_error_and_txn / 04_rollback（.sql + .expected）
└── examples/                ✅ bench.rs（§1.3 的验收项 + 索引 vs 全表扫描 + LIMIT 首行延迟）
```

---

## 14. 关键决策记录（ADR）

| # | 决策 | 备选 | 理由 |
| --- | --- | --- | --- |
| 1 | B+Tree 而非 LSM | LSM-Tree | LSM 的 compaction 复杂度会吞掉整个项目预算；B+Tree 的范围扫描与页复用的教学价值更直接 |
| 2 | 堆表 + 二级索引，而非聚簇索引 | 聚簇索引（InnoDB 式） | 聚簇索引让所有 DML 都依赖主键存在性判断；堆表让 M2 的验收更早独立 |
| 3 | 4096B 固定页 | 可配置页大小 | 页大小一改，所有偏移常量与填充因子都要重算；先用固定值，配置化留到 v7 |
| 4 | 快照隔离（SI）而非 2PL | 严格两阶段锁 | 2PL 需要死锁检测（图算法 + 超时），SI 用 abort 规避，实现量小一个量级 |
| 5 | 单写者 + 全局 Mutex | 多写者 + 页级 latch | 先保证正确性；页锁在 M6 引入，且只在读路径加读锁 |
| 6 | 零第三方依赖 | 用 `crc32fast`/`nom`/`clap` | 这些是最值得手写的组件（约 150 行），用库等于跳过核心学习点 |
| 7 | WAL 记录行级变化 | 物理页级 full-page-image | full-page-image 会让 WAL 膨胀 ~4×，且掩盖「重放逻辑」这个真正难点 |
| 8 | 索引一致性靠 redo 层重建 | 每条 DML 显式记索引变更 | 后者让 WAL 记录翻倍且容易漏；由恢复层统一推导更不容易出错 |
| 9 | `abort()` 做崩溃注入 | 模拟断电（截断文件） | 两者都做：`abort` 覆盖「内存状态丢失」，文件截断覆盖「部分写」，后者在 M3 后期补 |
| 10 | 不含 `VACUUM`（M1 时的决定） | 实现页回收 | 页释放与 free list 在 M1 就留了接口，压缩推迟到有真实需求时做。**M9 已补**：`Page::compact` + 整页镜像日志 + `free_hint` 复用（§7.7、ADR 36）；仍不做文件缩容 |
| 11 | lsn = 文件字节偏移 | 自增序号 | 让 `flush_until` 变成「文件长度越过 lsn」，无需映射表；代价是日志不能回收前半段（4GB 上限） |
| 12 | 恢复只做单趟 redo，不做独立 Analysis | ARIES 三阶段 | 日志不回收 ⇒ 从 0 重放永远安全，`page_lsn` 闸门负责跳过；少一份需要维护的脏页表 |
| 13 | v3 不做 undo | 现在就实现 undo + CLR | undo 的价值依赖 MVCC 的「未提交不可见」，两者一起做才闭环；单独做 undo 只会得到一套没人能验证的代码 |
| 14 | 页分配也写日志（`NEW_PAGE` + `UPDATE_META`） | 页分配视为元数据、不记日志 | 不记日志时，页复用会让「旧记录指向新页」，恢复时旧行复活到别人的页里 |
| 15 | 「无日志」用 `Option<u32>` 表达 | 用 `lsn == 0` | lsn 0 是合法的首条记录偏移，用它表达「无」会让第一次写日志的页永远不被刷日志保护（已踩过） |
| 16 | 分裂「先裂子、再插父」的自顶向下序 | 自底向上（插完再回溯拆） | 自顶向下时父页永远预留了「多一个条目」的空间，插入路径因此**不会失败**；自底向上要处理「回溯途中父页满 + 已写入的半成品」，回滚点更多 |
| 17 | 文本键用「转义 + 0x00 终止符」而非长度前缀 | 长度前缀 + 原始字节 | 长度前缀会破坏字节序比较（`"b"` 前缀短反而排前），保序编码必须让比较退化为 `memcmp`；转义把 `0x00` 变 `0x00 0xFF`，从而 `0x00` 只在终止符出现 |
| 18 | 删除只摘空节点，不做借位/合并 | B+Tree 标准 rebalance | 合并要改兄弟页与父页三处，且必须与 WAL/崩溃恢复对齐；教学项目里「树退化但正确」比「树平衡但偶发损坏」更可接受，合并列入 backlog |
| 19 | 内部节点的分隔条目复用叶子条目布局 | 内部/叶子各用一套布局 | 复用后同一套 `entry_head`/`decode_entry` 代码可用，代价是内部条目尾部多 4B 子页号（已因误用 `decode_entry` 踩过一次） |
| 20 | 高度/root 存在锚点页，而非编码进 root 页号 | 页号高位存高度 | 页号是 u32 且要参与 WAL/页复用，塞高度会让 `free_page`/`page_count` 语义变脏；锚点页只占一页，读成本可忽略 |
| 21 | 索引与堆表的双写放在执行层（M5）显式完成 | 由 `TableHeap` 内部隐式维护 | 隐式维护会让 heap 依赖 btree 的键类型，且无法表达「同一个事务内的多条 DML」；显式双写让 EXPLAIN 与实际访问路径同源 |
| 22 | 无显式事务时**每条语句自动 BEGIN/COMMIT** | 依赖用户手写 BEGIN/COMMIT | WAL 只在 COMMIT 时 fsync；不自动提交就等于「关掉持久性」，而 catalog 元数据也是日志里的普通记录。这条是崩溃测试逼出来的（先丢的是表结构，不是数据） |
| 23 | 扫描算子首次 `next()` 时物化整表 | 给 `TableHeap` 加可恢复游标 | 现有 `scan` 是回调式 API，改成游标要动 M2 的稳定性；物化只影响这两个算子，10 万行量级内存可接受（ADR 允许 M7 再换）。**M8 已结清**：`SeqScan` 换成 `HeapCursor`，延迟不再随表变大；`IndexScan` 保留物化（量由区间宽度决定，不是表大小） |
| 24 | `IndexScan` 只支持全列等值点查（M5 落地时） | 同时支持范围与最左前缀 | `BTree::scan(lower, upper)` 已有，缺的是「谓词 → 半开区间」的翻译与边界测试；先让 EXPLAIN 能证明「索引真被用上」。**M7 已补齐**：`exec/range.rs` 把「等值前缀 + 单列范围」折成半开区间，前缀用 `[k, succ(k))` 表达 |
| 25 | 隐式主键索引命名 `pk_<table>`，随表删除 | 单独的 `is_implicit` 列 | 名字前缀是自描述的：`.tables`/catalog 里一眼看出哪条是自动生成的，不需要为它改磁盘格式；代价是不能建同名索引（可接受） |
| 26 | 系统表对用户只读可见 | 完全隐藏（如 `sqlite_*`） | 能直接 `SELECT * FROM __mini_tables` 看 catalog 内容，调试与教学价值高于「看起来更干净」；写入一律在 binder 层拒绝 |
| 27 | 单写者 MVCC：`xmin/xmax` 存事务号 + 状态表，不存时间戳 | commit_ts + 快照区间 + `xip` 列表 | 没有并发读者，快照区间带来的是「提交时必须回改所有行头」的 O(写入量) 代价，换不到任何隔离性；事务号方案让 COMMIT 保持 O(1)，且状态表能直接从 WAL 重建 |
| 28 | `DELETE` 写 `xmax`（逻辑删除），不打物理 tombstone | 保留 tombstone 位 | tombstone 只能「置位」不能「清除到未知」：回滚一个 DELETE 需要行内容**和**可见性一起恢复，而页里的 `flags` 没有 before 镜像。写 `xmax` 是等长原地覆盖，undo 幂等且不可能失败。代价是空间只增不减，回收交给 M9 的 `VACUUM`（只能回收「对所有快照终局」的版本，§7.7） |
| 29 | undo 不做 CLR，靠「全量 redo + 幂等逆操作 + 日志驱动」 | ARIES 的 CLR + `undo_next_lsn` | CLR 要持久化「撤销进行到哪了」，是第三份需要维护的状态机；而本项目的 redo 永远从日志头部开始，重放会把已写的撤销动作一起放回去，逆序撤销天然「先解掉再重做」。代价是崩溃后重复劳动，收益是代码少一半、正确性只依赖三条可陈述的性质（§7.4） |
| 30 | `BtreeInsert/BtreeDelete` 记录带 `index_id` 与 `entry` 字节 | undo 时靠 `page_id` 反查树、靠 `pos` 反查条目 | 位置在 undo 时早已失效（后续插入/分裂会改变槽号），节点页也不知道自己属于哪棵树；把「删的是哪个 (key,RID)」和「哪棵树」写进日志，undo 才能重新走一遍**逻辑**插入/删除，顺便让树被分裂过也能正确撤销 |
| 31 | DDL 不允许出现在显式事务里 | 实现 DDL 回滚 | `DROP TABLE` 会把页丢进空闲链表并重置页类型，undo 没有可恢复的来源；做半个（崩溃后「表在页没了」）比明确拒绝更糟。拒绝发生在语句开始前，所以事务本身不受影响 |
| 32 | 显式事务里任一语句失败 = 整个事务回滚 | 语句级 savepoint | savepoint 需要子事务与嵌套 undo，是另一个量级的工作；「错误即回滚」是 Postgres 的语义，用户重新 BEGIN 即可，而且它让「多行 INSERT 插到一半」永远不会留半截 |
| 33 | `COUNT(*)` 无 `WHERE` 时直接数活槽位，不解码行 | 复用 `SeqScan` 数行 | 数行只需要「这行对当前快照可见吗」，而可见性只看行头的 `xmin/xmax`；`Tuple::decode` 把字节变成 `Vec<Value>` 的成本是这条路径的 2/3。实测快 2.8 倍，且这条路径不会有语义分叉——它和 `SeqScan` 用同一个 `visible_bytes` |
| 34 | `LIMIT` 用「不再问下游要」实现早停，不引入预算/批次参数 | 给扫描算子传「最多取 n 行」的上限 | 拉模型里，算子停手就等于整个子树停手，不需要任何跨算子的参数协议；传参数会让每个算子都长出一个 `limit` 字段，且组合（`Limit(Join(Limit(...)))`）时语义纠缠。代价是扫描侧的清理只能靠 `Drop`，这对只读游标恰好够用 |
| 35 | `ORDER BY ... LIMIT n` 用「n 行有序数组 + 二分插入」而不是堆 | 二叉堆 / 全量排序后截断 | 有序数组让「第 n+1 行比最差还差」变成**一次比较**就丢弃——绝大多数行走这条分支；堆要 `sift` 且只能在堆顶看到最差，淘汰成本更高。截断下推放在 `build()` 里做（而不是 plan 层），因为它依赖 `LIMIT` 与 `OFFSET` 的具体数值，属于执行期决策 |
| 36 | `VACUUM` 写整页镜像（`Payload::PageImage`）而非逻辑日志 | 记「压掉了哪些槽、每个槽的新偏移」 | 压缩是**整页重排**：逻辑日志要逐槽记录偏移，体积不比 4KB 小，还得保证重放结果逐字节相同；镜像只有一条记录，重放就是拷字节 + 改 LSN + 重封页，天然幂等。这是全项目唯一写 FPI 的地方（ADR 7 的例外），代价是日志变胖——但 `VACUUM` 是用户显式触发、低频的操作，且只在真的压掉版本时才写 |

| 37 | 打开库时取**整库排他锁**（`File::try_lock`），拿不到就报 `Locked` | 不锁（现状）/ 用锁文件 | 不锁的代价不是「并发读写不一致」，而是**两个进程各自缓存页、各自刷盘**，最后静默写坏——等 checksum 报错时早不是第一现场。锁文件要额外处理「进程崩溃留下陈旧文件」，而 `std` 的文件锁随句柄关闭/进程退出自动释放。零依赖，Windows 是 `LockFileEx`、Unix 是 `flock` |
| 38 | 投影裁剪保留**全宽 `Vec<Value>`**，未选中的列填 `NULL` | 稀疏行 / 变长行 | 全计划树里的表达式都按下标取列（`Expr::Column { idx }`），稀疏行要改这个契约，牵连 Sort/Join/Filter 每一处。填 `NULL` 的代价只是 `Vec` 长度不变（内存本来就按最宽的行分配），收益是解码时可以直接跳过 TEXT 的 UTF-8 校验与 `String` 分配；正确性靠「需要集合 = 整棵树引用集合」保证，未选中的列**永远不会被读到** |
| 39 | WAL 用 `base_lsn` + 文件偏移，checkpoint 换新文件 | 全局自增 lsn / 段文件 / 不回收 | 自增 lsn 需要在恢复时重建映射（多一份状态）；段文件要处理跨段记录与打开顺序；不回收则启动时间随历史线性增长。`base_lsn` 只多 4 字节头字段和一次减法，换来「换文件后 lsn 仍单调」——这是旧页的 `page_lsn` 闸门继续成立的前提 |

---

## 15. 主要风险

| 风险 | 影响 | 缓解 |
| --- | --- | --- |
| 页格式反复调整 | 已写模块全部返工 | §3 冻结后才允许写 M1；任何格式变更必须同步改 `FORMAT.md` 并升版本号 |
| 恢复逻辑隐性依赖内存状态 | 崩溃测试偶发失败、难复现 | 断点测试用固定随机种子；每个 crash case 保留 `minidb.db`/`minidb.wal` 快照 |
| B+Tree 删除合并的边界条件 | 索引损坏且静默 | 用 `BTreeMap` 做 oracle 的对拍测试（M4 验收项） |
| MVCC 版本链内存膨胀 | 长事务拖垮内存 | M6 之外的清理策略先留接口，测试中限制单事务行数 |
| 范围蔓延（想加聚合/子查询） | 里程碑永远到不了 M7 | §1.2 的非目标清单当契约用；新需求一律记入 backlog 而非当期实现 |

---

## 16. 参考

- **CMU 15-445/645 (BusTub)**：页格式、BufferPool、B+Tree latch 的实现范式
- **build-your-own.org/database**：B+Tree 到事务的渐进路线
- **SQLite 官方文档**：`Architecture of SQLite`、`How SQLite Is Tested`、`Database File Format`（§3 的结构参考）
- **ARIES 论文**（Mohan et al., 1992）：§5.4 三阶段恢复的原始定义
- **DDIA 第 3 章**：B-Tree 与 LSM 的对比论证（ADR 1 的依据）

---

## 17. 已确认项（2026-12-01 评审通过）

| # | 问题 | 结论 | 对设计的影响 |
| --- | --- | --- | --- |
| 1 | 是否要 `UPDATE` | **要** | §8.2 增加 grammar；§8.3 增加 `Update` 算子；M6 验收用 UPDATE 验证版本链 |
| 2 | 索引是否只需单列 | **支持多列** | §3.7 改为多列保序键编码（含 NULL/INT/REAL/TEXT/BOOL）；§6 增加最左前缀约束 |
| 3 | 是否需要 `OFFSET` | **要** | `LIMIT n OFFSET m` 由 `Limit` 算子内实现，不新增算子 |
| 4 | 是否保留 `EXPLAIN` | **保留** | M7 用它证明规则优化生效；作为独立算子打印物理计划树 |

---

## 18. M5 踩坑记录（写下来免得 M6 重犯）

| # | 现象 | 根因 | 修法 |
| --- | --- | --- | --- |
| 1 | 打开库即报 `Corruption: 表在 __mini_tables 里存在但没有任何列记录` | 自举时只给三张系统表写了「表行」，忘了写它们自己的「列行」 | `ensure_system_columns()` 幂等补齐；顺带把整个自举改成「缺什么补什么」，半成品状态可自愈 |
| 2 | 插入数据后 `abandon()` 再打开，**表不见了**，而不是数据丢了 | 没有自动提交 ⇒ 没有 COMMIT ⇒ WAL 从不 fsync；catalog 元数据只是普通日志记录 | 会话层默认每条语句一个事务（ADR 22）。测试从「数据丢失」倒推到「表结构丢失」才定位到这一点 |
| 3 | 唯一索引冲突时报错，但表里已经多了一行 | 先插堆表、再插索引，索引报错时堆表的行已经落页 | 唯一性检查提前到 `heap.insert` 之前；索引插入只可能在 IO 层失败 |
| 4 | UPDATE 之后旧键仍能查到行（幽灵索引条目） | `heap.update` 可能把行搬到新 Rid，用旧 Rid 删索引条目删不掉 | 先 `heap.update` 拿到 `new_rid`，再用「旧键 + 旧 Rid」删除、「新键 + 新 Rid」插入 |
| 5 | `SELECT ID FROM t` 的输出列名是大写的 `ID` | 输出标签直接用了用户写的原文 | 无别名且是列引用时，用 schema 里的规范列名；表达式仍用源文本（便于对上 SQL） |

**还没做、但已经知道要做的事**（当时的 M6/M7 输入，现已完成 3 项 —— 留档以免重犯）：

- ~~`ROLLBACK` 没有 undo~~ → M6 补齐（§7.4、ADR 29）；
- ~~范围扫描与最左前缀~~ → M7 补齐（§8.4 规则 2、ADR 24）；
- 投影裁剪、JOIN 顺序、代价估算（§8.4 明确不做，保持无统计信息）；
- ~~堆表的物理空间回收~~ → M9 补齐（`VACUUM`，§7.7、ADR 36）。

---

## 19. M6 踩坑记录

| # | 现象 | 根因 | 修法 |
| --- | --- | --- | --- |
| 1 | 崩溃后 loser 的行全都还在（像没做 undo） | `txn_records` 从 `Wal::last_lsn()` 起逆序走链，而 `Wal::open` 之后这个字段是 0（它表示「全局最后追加位置」） | 新增 `Wal::txn_last_lsn()`（读当前事务自己的链尾）。48 种子随机对拍第一轮就抓到——手工测「回滚刚写完的事务」永远碰不到，因为那条路径上 `last_lsn` 刚好是对的 |
| 2 | M3 的 11 个堆表/恢复测试集体变成「0 行」 | `scan` 现在按 `xmax != 0` 过滤逻辑删除，而老测试的行是裸字节，前 8 字节恰好非零 | 明确「堆表行必须带 8 字节版本头」的契约，测试行统一加 8 个 0 |
| 3 | 事务里一条语句失败后，后续语句「跑到自动提交上」把数据写进去了 | 失败即整事务回滚（ADR 32），但调用方还以为什么都没发生 | 产品侧保持 Postgres 语义；测试侧一旦失败就必须 `break`，这本身也说明「错误后事务已结束」是可观察的 |
| 4 | 回滚 INSERT 之后，同一行的 `page.is_deleted` 检查挡住 UPDATE | 删除语义从 tombstone 改成 `xmax` 后，`update` 里还只查 tombstone | 两处都查：tombstone（历史遗留）与 `xmax != 0`（现行语义） |
| 5 | 索引条目回滚不回来 | `BtreeDelete` 只记 `(page_id, pos)`，undo 时既不知道删的是哪个键，也不知道该往哪棵树里插回去 | 记录里补 `entry` 与 `index_id`（ADR 30） |
| 6 | 崩溃时正在 `CREATE TABLE`，重开后内存 catalog 里有个「磁盘上已被 undo 掉」的幽灵表 | `Catalog::open` 在 undo **之前**跑，装进内存的是崩溃瞬间的半成品元数据；undo 只改了磁盘 | undo 过 loser 之后重新 `Catalog::open`。只在 `losers` 非空时重读，正常启动不多做一次全表扫描 |

**还没做、但已经知道要做的事**（当时的 M9 输入，已完成后两项 —— 留档）：

- ~~VACUUM：逻辑删除的版本、回滚掉的页都还在文件里~~ → M9 补齐（§7.7、ADR 36）；
- ~~投影裁剪~~ → M10 补齐（`decode_selected` + `[proj: ...]`，ADR 38）；
- 并发事务与写冲突检测（目前是单写者，`WriteConflict` 打不出来）——要重做可见性协议，
  不是「加一个检查」能解决的；整库排他锁只挡住「两个进程同时开」，不等于支持并发；
- JOIN 顺序、代价估算（§8.4 明确不做）；
- ~~游标式扫描（ADR 23）~~ → M8 补齐：`HeapCursor` 流式扫描 + `LIMIT` 早停 +
  有界 `Sort` + `COUNT(*)` 只数槽位（§8.3 M8 补充、ADR 33–35）。

> 以上「留档」只是历史输入。**当前欠账与优先级统一维护在 §24**，本文档其余处的
> 「还没做」段落一律不再更新，避免同一条缺口在三个地方写成三种说法。

---

## 20. M7 踩坑记录

| # | 现象 | 根因 | 修法 |
| --- | --- | --- | --- |
| 1 | 基准里 `INSERT` 只有 12k 行/秒，把 buffer pool 从 256 帧加到 4096 帧**一点没变** | 以为是页淘汰触发 fsync，实测 `Page::seal` 的 CRC32C（逐字节表查）单页要 7.5µs；一次插入要改 2~7 个页，于是 15~50µs 全花在校验上 | 改成 slicing-by-8（8 张表、一轮吃 8 字节）：1.7µs/页，写入直接到 25k 行/秒。教训是**先量再猜**——「加内存没用」这个实验把嫌疑从 IO 直接赶到了 CPU |
| 2 | 主键点查 1.3ms/次，远超「≤50µs」 | `needs_autocommit` 把只读语句也包进 `BEGIN...COMMIT`，每次查询一次 fsync | 只有真正改数据的语句才自动提交（`writes_data`）。单写者下没有并发可隔离，读语句开事务纯属自费 |
| 3 | 范围查询在边界上多一行 | `b > 5` 写成开区间下界 `> encode([a,5])`，而形如 `encode([a,5,c])` 的键**以它为前提**、按字节更大，于是 `b=5` 的行全被放进来 | 用「前缀块的**字节后继**」表达下界：`succ(encode([a,5]))`；上界同理。`succ` 尾字节 +1，满 0xFF 进位 |
| 4 | `WHERE real_col = 2` 在 REAL 列上返回 0 行 | 常量按 INT 编码（`0x01`）去和存成 REAL（`0x02`）的键比较，字节永远不相等 | 索引键里的常量先 `coerce` 成列类型。这个 bug 从 M5 的点查就存在，只是没有测试碰过 REAL 列的等值查询 |
| 5 | 只读语句不再开事务后，SQL 快照里的「事务 7」变成「事务 5」，全红 | 事务号是内部单调计数器，谁在前面跑过几条语句都会改变它 | 快照渲染时把「第几次见到的事务号」换成 `事务 #1/#2`：要钉的是「BEGIN 与 COMMIT 是同一个事务」，不是「它恰好是 7 号」 |
| 6 | `EXPLAIN` 的 `[key: (3)]` 表达不了区间 | 计划里只存「一组等值常量」，范围根本没有位置可放 | `Node::IndexScan` 换成 `range: IndexRange { eq, lower, upper }`，EXPLAIN 打印成 `[a = 1 AND b >= 5]`（列名来自索引定义，只在展示时用） |
| 7 | 10 万行时索引范围查询快 80~95×，50 万行只剩 4.7× | 索引省掉的是全表扫描，省不掉「按 RID 回表」——命中 1% 也要读 5000 个随机堆页。表越大、buffer pool 相对越小，这些页就从缓存跌到真实 IO（每个约 10µs），48ms 里几乎全是它 | 不改（这是非聚簇索引的固有代价，聚簇索引能治但会牵动所有 DML 路径）。基准里如实打印两个规模，并写清「比值取决于表大小与 pool 大小」，免得读者以为索引只值 4 倍 |

---

## 21. M8 踩坑记录

| # | 现象 | 根因 | 修法 |
| --- | --- | --- | --- |
| 1 | `SELECT id FROM t LIMIT 10` 在 10 万行表上要 56ms | `SeqScan` 在第一次 `next()` 就把整张表读进 `Vec`（M5 的 ADR 23），`LIMIT` 再怎么早停也只是在**已经物化完**的结果上停 | `TableHeap` 加 `HeapCursor`（页/槽位/下一跳），`Exec::Seq` 改成每次拉一行。改完 9µs 且与表大小无关——这才是「翻页」该有的延迟 |
| 2 | 游标版扫描与 `scan_visible` 的结果顺序一旦对不上，`LIMIT` 的返回值就会悄悄漂移 | 两个实现各走一遍页链，槽位跳过条件（tombstone / `xmax` / 快照不可见）稍有出入就会错位；而这种错位只在有删除或未提交行时才暴露 | 先写单元测试钉住「两者逐行同序」（同一批含删除与未提交行的数据），再改执行器。**先造裁判再改实现**，比事后对比输出可靠得多 |
| 3 | `SELECT ... OFFSET 3` 直接被解析器拒了 | `LIMIT`/`OFFSET` 的解析写成了「`OFFSET` 必须在 `LIMIT` 里面」，是 M5 图省事的产物——标准 SQL 允许单独用 `OFFSET` | 拆成平级的两个可选子句，`OFFSET` 可单独出现，负数仍报错。这是写测试时才发现的：**没人用过的语法和不支持的语法长得一模一样** |
| 4 | `ORDER BY ... LIMIT 0` 直接 panic | `bounded_sort` 里「比不过就丢」的分支写了 `kept.last().expect("cap > 0 且已填满")`，而 `cap = 0` 时它也成立（`0 >= 0`），于是对着空数组取 `last()` | 函数开头 `cap == 0` 直接返回空。**空集与零值是最容易漏的分支**，而它恰好是 `LIMIT` 唯一的边界 |
| 5 | `ORDER BY ... LIMIT 10 OFFSET 5` 只返回 5 行 | 截断下推时只留了 `n` 行，可上面那层 `Limit` 还要先丢掉 5 行 | 下推的容量用 `offset + n`。这个 bug 不 panic、不报错，只是少行——所以测试必须拿「全量排序再截断」逐行对拍，而不是只断言行数 |
| 6 | `count(*)` 的快路径差点把带 `WHERE` 的查询也吞进去 | 选择条件只看了「`star` 且无参」，没看 `input` 是不是**无过滤**的 `SeqScan` | 三个条件同时成立才走 `CountHeap`：`COUNT(*)`、无参、输入是 `filter: None` 的 `SeqScan`。谓词必须求值，省不掉——快路径的前提比它看起来窄 |
| 7 | 单元测试里 `Snapshot::new(None, &TxnManager::default())` 编译不过 | `&TxnManager::default()` 是临时值，`Snapshot` 借用它，临时值在语句结束就析构 | 先 `let txns = TxnManager::default();` 再借用。Rust 里「借一个临时值」几乎总是这个下场 |

---

## 22. M9 踩坑记录

| # | 现象 | 根因 | 修法 |
| --- | --- | --- | --- |
| 1 | 验收脚本一跑就报「不支持 `%`」 | `VACUUM` 测试里想用 `id % 10 = 3` 取样，而解析器的算术只做到四则 | 换成区间谓词（`id >= 200 AND id < 300`）。教训是**验收脚本的语法必须是产品真支持的**，否则失败指向的是测试而不是被测物 |
| 2 | 第一版只断言「压完页数变少了」，结果这个数怎么调都不稳 | 页数里混着主键索引的页，而索引页多少取决于填充因子与插入顺序，噪声大于信号 | 改成 A/B 对照：同一段「灌满 → 删 90% → 再插回」，只差一次 `VACUUM`，两组的差就是回收的效果（`with_vacuum + 60 <= without_vacuum`） |
| 3 | 只调 `Page::compact` 时，页数几乎不降 | `compact` 只搬「非空槽」的字节，而 tombstone 槽的 `len` 还在——死行被原样搬了一次 | 三步走：`delete_record` 打 tombstone → `reclaim_tombstones` 把槽清空（`len = 0`）→ `compact` 收紧布局。**缺中间那步，压缩等于在整理垃圾** |
| 4 | 压出来的空间没人用，重插照样追加新页 | 插入路径只看链尾页，链中间的空洞它压根不知道 | `free_hint` 记住第一个还塞得下的页，插入在「追加新页」之前先试它（`REUSE_MIN_FREE = 64`）。`VACUUM` 后把 hint 重置到首页——**回收与复用是两件事**，只做前者文件照样涨 |
| 5 | 镜像重放若只拷字节，页的 CRC 会是「压缩那一刻」的旧值 | `Page::seal` 的 CRC 覆盖整页，镜像是压缩后立刻取的快照，里面带着当时的校验值；而 `set_page_lsn` 又改了页头 | redo 固定三步：`copy_from_slice` → `set_page_lsn` → `reseal()`。**镜像记的是内容，不记校验值**，重放后必须重新封页 |
| 6 | 索引条目指向「已被回收的空槽」 | 压缩不重排槽号，被回收的 RID 就永远留在索引里 | 不修，靠回表时的「读不到行就跳过」兜住（回滚掉的索引条目本来也走这条路）。若将来允许页复用，这条防御会失效——届时必须先做索引重建，见 §7.7 第 5 点 |

---

## 23. M10 踩坑记录

| # | 现象 | 根因 | 修法 |
| --- | --- | --- | --- |
| 1 | 两个进程同时打开同一个库，各写各的，最后 checksum 报错 | 没有任何互斥：两边各有一份 buffer pool，页的「当前版本」在内存里分叉，刷盘顺序也无从协调 | 打开时 `File::try_lock()` 取整库排他锁，拿不到就返回 `Locked`。锁随句柄释放，进程崩溃时由内核回收，不会留下陈旧锁文件（ADR 37） |
| 2 | 截断 WAL 之后的第一条新记录，把文件头覆盖了 | 换文件后新开的重开后句柄位置是 0，`write_all` 从 0 开始写 | 换句柄后立刻 `seek(End)`；这条 bug 只在「截断 + 继续写」的组合下出现，单看任一步都正常 |
| 3 | 换 `base_lsn` 后一批老测试集体失败（`page1.page_lsn() == 4`、`decode(&bytes[4..], 4)`） | 这些测试把「头 4 字节」「lsn == 偏移」当成了常量 | 一律改成 `WAL_HEADER_SIZE`，并在读记录时用 `base + 偏移`。**格式常量散落在测试里，改格式时它们就是第一批警报**，前提是测试引用常量而不是字面量 |
| 4 | 「砍掉尾部 3 字节」的撕裂尾测试不生效了 | `Db::close()` 现在会 checkpoint → 截断日志，文件里只剩 12 字节的头，没有尾巴可砍 | 测试改成 `flush_all()` + `abandon()`：页落盘、日志保留、析构不 checkpoint。**测试的「崩溃」语义要跟着产品语义一起改**，否则测的是另一件事 |
| 5 | `SELECT a FROM t ORDER BY b` 的排序结果变成插入序 | 只收集了投影项的列，`b` 被裁成 `NULL`，排序键全是 NULL | 需要集合 = 投影项 ∪ 排序键 ∪ 残余谓词。这条不报错、不 panic，只是答错，所以验收必须拿「裁剪路径 vs 全表路径」逐行对拍 |
| 6 | 投影测试里灌 20 行却查出 98 行 | 夹具写的是 `(0..n).step_by(100)`，每批固定插 100 行，`n=20` 也插了 100 行 | 批次末尾 `min(n)`。**夹具的「行数」和测试断言的「行数」不是一回事**，这类错会让断言看起来像产品 bug |

---

## 24. 待办清单（按优先级，2026-12-02）

先划一条线：**「欠账」和「明确不做」是两件事**。欠账是原本该做、现在缺的；明确不做是写在
§1.2 / §8.4 里当契约用的取舍。下面只列欠账和「可能值得做」，W 档单列出来，是为了不再被
反复提起。

优先级按**不做的后果**排，不按做起来爽不爽排：

- **P0**：不修就可能让**已提交的数据永久损坏，或整库不可用**；
- **P1**：结构性能力缺失，缺了就不该叫关系数据库；
- **P2**：能跑，但慢、会退化，或表达力不够；
- **P2**：工程基建，不影响内核正确性，但决定「别人能不能用起来」；
- **P3**：运维与生态，单人嵌入式场景可以长期空着；
- **W**：明确不做（契约档）。

规模按本项目节奏估：**S** ≤ 半天、**M** 1–2 天、**L** 3–5 天、**XL** 一周以上。

### 24.1 P0 — 数据安全

| 编号 | 待办 | 现状（缺什么） | 做完的标志 | 规模 |
| --- | --- | --- | --- | --- |
| P0-1 | 半页写（torn page）自愈 | 只有页 checksum **检测**：读到坏页报 `Corruption`，没有双写缓冲、也没有 FPI。断电正好写坏一页 = 这页永久读不出来 | 模拟「写一半掉电」后能自愈：要么双写缓冲，要么用 M9 已有的 `Payload::PageImage` 在 checkpoint 后给每页留一份基线镜像，坏页从日志重建 | L |
| P0-2 | 事务号 `u32` 耗尽后整库不可写 | `Wal::begin` 用 `checked_add` 分配事务号，**不会静默回绕**（回绕才是灾难：`xmin/xmax` 的大小比较全错，旧版本会重新「可见」）。真正的问题是耗尽时抛 `DbError::Internal`——那是「程序 bug」的语义，用户看不出该怎么办；且 checkpoint **不重置**事务号（`next_txn_id` 持久化在 META 里并只前移），所以库一旦接近上限就再也写不进去 | 接近上限时用一个**面向用户**的错误类型明确拒绝（提示「需导出重建」），并把 `Internal` 换成专门的错误分类；根治是 64 位事务号或 epoch 分段（要改行头宽度，牵动所有格式） | S（错误分类与提示）/ L（根治） |
| P0-3 | 索引与堆不一致时无自救手段 | 测试里有页校验，产品侧没有 `CHECK` / `REINDEX`。M9 的「索引指向已回收槽」是靠回表时跳过兜住的，一旦这条防御失效（例如将来允许页复用），只能人工修 | 提供两个入口：全库「索引 vs 全表」一致性校验、按定义重建单表索引；不一致时报出具体键与 RID | M |

### 24.2 P1 — 结构性能力

| 编号 | 待办 | 现状（缺什么） | 做完的标志 | 规模 |
| --- | --- | --- | --- | --- |
| P1-1 | 并发事务（多写者 MVCC） | 单写者；`DbError::WriteConflict` 定义了但**永远打不出来**；`BufferPool: !Send`；快照只有一个 `xmin` 上界，没有 `xip` 活动集合；整库排他锁只挡「两个进程同时开」，不是并发支持 | 两个线程能同时对同一张表读写；冲突时一方拿到 `WriteConflict` 并整事务回滚；可见性用「快照区间 + `xip` + commit_ts」判定；整库互斥换成页级 latch | XL |
| P1-2 | 聚合 | 只有 `COUNT(*)` / `COUNT(expr)`；`GROUP BY` / `HAVING` / `SUM` / `AVG` / `MIN` / `MAX` 全无（`GROUP`、`HAVING` 只是保留字，遇到直接报错） | `SELECT a, COUNT(*), SUM(b) FROM t GROUP BY a HAVING COUNT(*) > 1` 能跑；空组、全 NULL 组、`GROUP BY` 多列的语义与 SQLite 对拍一致 | L |
| P1-3 | 空页不归还、文件不缩容 | `VACUUM` 只压页内空洞；整页空了也留在链上。`Pager` 的 free list 只有「新建库时预分配」用得上，回收路径没接过它 | 全空的页从链上摘下并归还 free list，文件尾部连续空页可截断。**难点不是摘页，是索引条目还指着它**：要么先做 P0-3 的重建索引，要么只允许「无索引表」缩容 | L |

### 24.3 P2 — 工程基建（对外可用性）

这一档是 2026-12-11 复核时补的：内核已经能用，但**外人拿到手跑不起来、也看不出来它能做什么**。

**这一档 M11 已全部完成（2026-12-11）**：

| 编号 | 待办 | 结果 | 规模 |
| --- | --- | --- | --- |
| P2-0 | README | `README.md`：30 秒上手、支持的 SQL（含明确不支持清单）、库调用示例、架构图、性能表、测试矩阵、现状与边界 | S |
| P2-0b | CI | `.github/workflows/ci.yml`：三个 job——`check`（fmt + clippy -D warnings + build + test + CLI 冒烟）、`diff`（SQLite 差分对拍）、`slow`（百万行 × 200 崩溃，周一 04:17 定时） | S |
| P2-0c | clippy 告警清零 | 7 条全部清零，`cargo clippy --all-targets -- -D warnings` 通过。其中两条是**结构性**的：`catalog/catalog.rs` 与 `wal/wal.rs` 与父模块同名（`module_inception`），已重命名为 `catalog/tables.rs` 与 `wal/log.rs` | S |
| P2-0d | `cargo fmt` 全绿 | 格式化前仓库**从未通过过** `cargo fmt --check`；格式化涉及 40 个文件，改完 286 个测试仍全绿 | S |

### 24.4 P3 — 性能与表达力

| 编号 | 待办 | 现状（缺什么） | 做完的标志 | 规模 |
| --- | --- | --- | --- | --- |
| P2-1 | 索引覆盖扫描（index-only） | 所有索引查询都按 RID 回表。M7 实测 50 万行时范围查询只剩 4.7×，瓶颈正是随机回表（48ms 里几乎全是它） | 当 SELECT/WHERE/ORDER BY 的列全在索引里时不回表；同一基准上 50 万行的比值明显回升 | M |
| P2-2 | B+Tree 删除不合并、不借位（ADR 18） | 删空的节点只从链上摘掉，页数只增不减；反复插删后树变高变稀 | 兄弟借位 + 合并，且与 WAL/恢复对齐（合并要改兄弟页与父页三处，是这块的主要风险，也是它一直没做的原因） | M |
| P2-3 | `DISTINCT` | 解析器显式拒绝：「暂不支持 DISTINCT」 | `SELECT DISTINCT a` 与 `DISTINCT a, b` 都支持，走排序去重（复用 M8 的 `Sort`） | S |
| P2-4 | `IN` / `BETWEEN` / `LIKE` | 全无：`IN` 只能手写一串 `OR`，`LIKE` 连前缀匹配都没有 | 三个谓词都能下推：`IN` 折成索引等值集合，`BETWEEN` 折成闭区间，`LIKE 'abc%'` 折成前缀区间（正好复用 M7 的 `succ`） | S~M |
| P2-5 | 子查询 | 无：`IN (SELECT ...)`、标量子查询、`EXISTS` 都不行 | 至少支持不相关子查询与 `IN (SELECT ...)`；相关子查询可后置。要先定「子查询结果怎么进 `Expr`」 | L |
| P2-6 | `ALTER TABLE` | 无：加列/改类型只能重建表 | `ADD COLUMN`（带默认值）、`RENAME`；`DROP COLUMN` 要考虑索引与旧行解码 | M |
| P2-7 | 类型系统 | 只有 `INT / REAL / BOOL / TEXT`，无 `DATE / TIMESTAMP / DECIMAL / BYTES` | 新类型的**编码**与**比较序**（索引键排序直接依赖它）都要定，且打印形式与 SQLite 对拍一致 | L |

### 24.5 P4 — 运维与生态

| 编号 | 待办 | 现状 | 规模 |
| --- | --- | --- | --- |
| P3-1 | 备份与恢复 | 无，只能停库拷文件；没有「备份到一致点」的手段 | M |
| P3-2 | 指标导出 | `WalStats` / `BufferPoolStats` / `VacuumStats` 都统计好了，但只能在测试里读 | S |
| P3-3 | 查询取消 / 超时 | 扫描是同步循环，长查询无法中断 | S~M |
| P3-4 | `SAVEPOINT` / 部分回滚 | 只有 `BEGIN` / `COMMIT` / `ROLLBACK`；语句失败即整事务回滚（ADR 32） | M |
| P3-5 | 权限 | 无用户/角色，打开即全权 | M |

### 24.6 W — 明确不做（契约档，不是欠账）

| 编号 | 项 | 为什么不做 |
| --- | --- | --- |
| W-1 | 网络协议 / 服务端 | 目标就是嵌入式库；要 C/S 应该在上层套，而不是在存储层里加连接管理 |
| W-2 | JOIN 顺序与代价估算 | §8.4 已定：无统计信息。**真要做得先有 `ANALYZE` 与基数估计，等于推翻那条决定**，不是加个开关 |
| W-3 | 复制 / 分布式 / 列存 / JIT | 与「单机教学内核」的目标直接冲突 |
| W-4 | 外键 / `CHECK` 约束 | 跨表约束检查与级联删除的成本高于收益，教学项目里维护成本会挤掉主线 |

### 24.7 建议路线（2026-12-11 复核并执行 M11 后修订）

复核结论：**内核已经站得住**（286 测试全绿、§1.3 五条判据达标），真正的短板不在内核，
而在两处——「并发」这一块结构性缺失，以及「没人能第一次就跑起来」的工程基建。

- ~~**M11 = 工程基建（P2-0 全部）**~~ → **已完成**：README + CI + clippy 清零 + fmt 全绿。
  做完的最大收获不是文档本身，是**发现了一个会让仓库彻底跑不起来的缺陷**：
  `.gitignore` 里的 `wal/` 规则同时匹配了 `src/wal/`，整个 WAL 模块（4 个文件、2000+ 行）
  从来没进过版本库——从 GitHub 克隆这份代码根本编译不过（§24.8）。
- **然后 M12 = P1-1 并发事务**。它是唯一还属于「结构性缺失」的一块，其余都是能力扩展。
  越晚做越贵：现在 `Snapshot` 只有约 20 处构造点（`executor.rs` 18、`table_heap.rs` 8），
  `BufferPool` 用 `Rc<RefCell<Frame>>`（非 `Send`），改动面还可控。拆成三步走：
  1. `xip` 快照 + `commit_ts`：只改可见性判定，不动写路径；
  2. 写冲突检测：`WriteConflict` 真正打得出来，仍用整库 latch 保底；
  3. 页级 latch + 死锁检测：把整库互斥拆细。
- **M13 建议 P1-2 聚合**：SQL 表达力最明显的一个洞，且它与 `DISTINCT` / `IN` 共享
  「表达式求值上下文」的改造，一起做比分开做省。
- **P3-1 覆盖索引**是性价比最高的性能项：它治的正是 M7 里记录过的、唯一一个「已经量到
  瓶颈却选择不改」的问题。
- **P0-2 保留在「顺手做」的级别**：它不是静默坏数据（`checked_add` 已经挡住了回绕），
  真正的问题只是错误类型不面向用户。改错误分类 + 提示文案，半天内可以搭着别的事做完。

---

## 25. M11 踩坑记录

| # | 现象 | 根因 | 修法 |
| --- | --- | --- | --- |
| 1 | **从 GitHub 克隆后根本编译不过**：`src/wal` 模块不存在 | `.gitignore` 里写了 `wal/`，本意是忽略「运行时产生的 WAL 文件目录」，但这条规则**同时匹配 `src/wal/`**——整个 WAL 模块（`mod.rs` / `record.rs` / `wal.rs` / `recovery.rs`，2000+ 行）从来没进过版本管理。初始提交 `6ce3104` 的 69 个文件里没有它，而本地 `cargo test` 一直是绿的——因为**本地文件在，只是不在 Git 里** | 把规则改成 `/wal/`（前导斜杠锚定到仓库根目录）。教训是：**`.gitignore` 的目录规则必须写前导斜杠**，否则它会命中任意层级的同名目录。而且这类缺陷只有「从零克隆一次」才暴露，本地永远发现不了 |
| 2 | `cargo clippy` 报 `module has the same name as its containing module`（2 条） | `catalog/catalog.rs` 与 `wal/wal.rs` 都与父模块同名 | 重命名为 `catalog/tables.rs` 与 `wal/log.rs`，同步改 8 处 `crate::wal::wal::` 路径。**告警本身是风格问题，但同名模块确实妨碍阅读**——`wal::wal::Wal` 这种路径读起来像绕口令 |
| 3 | `cargo fmt --check` 从来没通过过（40 个文件） | 之前每次改代码都是手工编辑，从没跑过 rustfmt | 一次性 `cargo fmt --all`，改完 286 个测试仍全绿。**大范围格式化是有风险的动作**，必须配一次全量回归才敢提交 |
| 4 | 本地 `fmt --check` 过、Linux CI 上却可能失败 | Windows 的 `core.autocrlf=true` 把工作区文件 checkout 成 CRLF，而 rustfmt 输出 LF；CI 在 Linux 上检出 LF。两边对「什么是规范格式」的判断不一致 | 加 `.gitattributes`：`*.rs text eol=lf`（以及 `*.toml` / `*.yml` / `*.md` / `*.sql` / `*.expected`）。用 `git add --renormalize .` 把索引里的 74 个文件全部规范成 LF。**快照测试（逐字节比对）最怕换行符变化**，这条规则同时保护了它 |
| 5 | `clippy` 清零后冒出**新的**告警（`variable does not need to be mutable`） | 修 `type_complexity` 时把元组改成命名结构体，解构方式跟着变了，`mut acc` 变成多余的 | 再修一轮。**告警清零是收敛过程，不是一遍过**——每修一条都可能暴露下一条 |
| 6 | **CI 在 GitHub 上「0 个 job + 立即失败」**——连 `check` 都没跑起来 | `schedule:` 被我缩进到了 `jobs:` 之下。`jobs` 下的每个键都必须是 job（要有 `runs-on`），多一个没有的键，GitHub **拒绝解析整份工作流** | `schedule` 移到顶层（与 `jobs` 同级）。**教训**：YAML 能被 `yaml.safe_load` 解析不等于 GitHub 会接受——工作流的语义规则（哪些键合法、放在哪层）不在 YAML 语法里。修完用 PyYAML 断言「顶层 `on` 含 `schedule`、`jobs` 恰好三个」，再推上去看真实运行结果 |
| 7 | README 里的示例输出格式写错了 | 我按「表格框线」写了，实际输出是 `id \| name \| age` 的管道格式 | 写完立刻把 README 里的每条 SQL 灌进 CLI 跑一遍，把**库调用示例**也真的建了个 crate 编译运行。**README 里没被执行过的示例等于假文档** |
