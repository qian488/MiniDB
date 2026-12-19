# MiniDB

一个**从零手写的教学级嵌入式关系型数据库**，Rust 实现，**零第三方依赖**。

页管理、buffer pool、B+Tree、WAL 与崩溃恢复、MVCC 事务、SQL 解析与执行、VACUUM 回收——
全部自己实现，包括 CRC32C、变长整数编码和 REPL。

```console
$ cargo run --release -- demo.db
minidb> CREATE TABLE users (id INT PRIMARY KEY, name TEXT, age INT);
minidb> INSERT INTO users VALUES (1, 'ada', 36);
minidb> SELECT * FROM users WHERE id = 1;
id | name | age
---+------+----
1  | ada  | 36
(1 行)
minidb> exit
```

---

## 目录

- [30 秒上手](#30-秒上手)
- [支持的 SQL](#支持的-sql)
- [作为库使用](#作为库使用)
- [架构](#架构)
- [性能](#性能)
- [测试](#测试)
- [现状与边界](#现状与边界)
- [文档](#文档)

---

## 30 秒上手

需要 Rust 1.100+（edition 2021）。没有别的依赖，不需要数据库服务。

```console
$ git clone https://github.com/qian488/MiniDB.git
$ cd MiniDB
$ cargo build --release
$ cargo run --release -- demo.db
```

`demo.db` 会自动创建（同时生成 `demo.db.wal`）。REPL 里可以直接敲 SQL，也可以用点命令：

| 命令 | 作用 |
| --- | --- |
| `.help` | 显示帮助 |
| `.info` | 数据库状态（页数、WAL、恢复统计） |
| `.tables` | 列出用户表 |
| `.checkpoint` | 刷脏页与元数据到磁盘 |
| `exit` | 退出（关闭前会 checkpoint） |

单条语句出错**不会退出**——打印错误后继续读下一行，跟 `sqlite3` 一致。

也可以直接管道输入，适合脚本化：

```console
$ echo "CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1); SELECT * FROM t;" \
    | cargo run --release -- demo.db
```

---

## 支持的 SQL

**DDL**

```sql
CREATE TABLE t (id INT PRIMARY KEY, name TEXT, score REAL, ok BOOL);
CREATE TABLE t (id INT PRIMARY KEY, name TEXT NOT NULL);
DROP TABLE t;
CREATE INDEX idx_name ON t (name);
CREATE UNIQUE INDEX idx_id ON t (id);
```

**DML**

```sql
INSERT INTO t VALUES (1, 'ada', 9.5, true);
INSERT INTO t (id, name) VALUES (2, 'linus');
UPDATE t SET score = 10.0 WHERE id = 1;
DELETE FROM t WHERE id = 2;
```

**查询**

```sql
SELECT * FROM t;
SELECT id, name FROM t WHERE score > 5 ORDER BY name LIMIT 10 OFFSET 20;
SELECT a.id, b.name FROM a JOIN b ON a.id = b.a_id WHERE a.score > 5;
SELECT COUNT(*) FROM t;
EXPLAIN SELECT id FROM t WHERE id = 1;
```

**事务与运维**

```sql
BEGIN;
INSERT INTO t VALUES (3, 'grace', 8.0, true);
COMMIT;   -- 或 ROLLBACK
VACUUM;   -- 回收已终结版本，压缩页内空洞
```

### 明确不支持

写在这里是为了让你不必去猜：

- **聚合**：除 `COUNT(*)` / `COUNT(expr)` 外没有 `SUM` / `AVG` / `MIN` / `MAX`，也没有 `GROUP BY` / `HAVING`
- **`DISTINCT`**、`IN`、`BETWEEN`、`LIKE`、子查询、视图、触发器、`ALTER TABLE`
- **外键**、**`CHECK` 约束**（`NOT NULL` 支持）
- **类型**只有 `INT` / `REAL` / `BOOL` / `TEXT`；单字段上限 4000 字节，不做溢出页链
- **并发**：单写者模型，见[现状与边界](#现状与边界)

---

## 作为库使用

MiniDB 是嵌入式库——它就是一堆 Rust 文件，不需要服务进程。

```toml
[dependencies]
minidb = { path = "path/to/MiniDB" }
```

```rust
use minidb::database::Database;

fn main() -> minidb::common::error::Result<()> {
    // open_with(路径, buffer pool 帧数, 是否每次提交都 fsync)
    let mut db = Database::open_with("demo.db", 256, true)?;

    db.execute("CREATE TABLE t (id INT PRIMARY KEY, name TEXT)")?;
    db.execute("INSERT INTO t VALUES (1, 'ada')")?;

    let rs = db.execute_one("SELECT id, name FROM t WHERE id = 1")?;
    for row in &rs.rows {
        println!("{:?}", row);
    }

    Ok(())
}
```

`execute` 接受多语句脚本并逐条返回结果集；`execute_one` 要求恰好一条语句。

**关于自动提交**：没有显式 `BEGIN` 时，每条写数据的语句自己包一层 `BEGIN ... COMMIT`。需要多条 DML「全有或全无」时请显式用 `BEGIN` / `COMMIT`。DDL 使用单语句事务，删除表或索引的页在提交后释放。只读查询不会自动开启事务。

---

## 架构

```text
┌─────────────────────────────────────────────┐
│  SQL 前端    lexer → parser → AST           │
├─────────────────────────────────────────────┤
│  执行层      binder（选索引/裁剪投影）→     │
│              Volcano 执行器（流式拉取）     │
├─────────────────────────────────────────────┤
│  目录        Catalog：三张系统表 + 内存索引  │
│  事务        TxnManager（状态表）+ undo     │
├─────────────────────────────────────────────┤
│  存储        堆表（TableHeap） + B+Tree 索引 │
│              BufferPool（CLOCK 淘汰）        │
├─────────────────────────────────────────────┤
│  持久化      Pager（4KB 页 + CRC32C）        │
│              WAL（预写日志 + redo 恢复）     │
└─────────────────────────────────────────────┘
```

### 几个值得一看的设计决定

完整的设计文档见 [`docs/DESIGN.md`](docs/DESIGN.md)（1200+ 行，含 39 条 ADR），这里只列几个：

- **undo 不写 CLR**：回滚用幂等的逆操作，崩溃后从日志头重做全部 undo。多花时间，但省掉一整类 bug。
- **redo 靠 `page_lsn` 闸门**：页头记「这一页最后重放到哪条 lsn」，`page_lsn < lsn` 才重放，天然幂等。
- **checkpoint 换日志文件**：lsn = `base_lsn + 文件偏移`，换文件时 `base` 前移，lsn 保持单调——否则旧页会把新记录误判成「已重放过」。
- **B+Tree 键是多列拼接的保序字节**：树内一切比较退化成 `memcmp`；范围扫描用「前缀块的字节后继」表达半开区间。
- **B+Tree 结构变更使用多页 WAL 镜像**，使分裂和摘空节点能完整重放，事务回滚只撤销逻辑键操作。
- **写 `xmax` 是等长原地覆盖**：undo 幂等且不可能失败。代价是空间只增不减，所以有 `VACUUM`。

---

## 性能

10 万行 / 50 万行，单线程，release 构建：

| 规模 | INSERT | SeqScan | 主键点查 | 范围查询 vs 全表扫描 | `LIMIT 10` |
| --- | --- | --- | --- | --- | --- |
| 10 万行 | 23k 行/秒 | 1.55M 行/秒 | 37µs | 0.71ms vs 61ms（**86×**） | **9µs** |
| 50 万行 | 25k 行/秒 | 1.78M 行/秒 | 36µs | 48ms vs 228ms（**4.7×**） | 约 10µs |

几点说明：

- 范围查询的加速比**随表变大而下降**，这不是索引失效：索引省掉的是「扫完全表」，省不掉「按 RID 回表那 1% 的随机页读取」。表越大、buffer pool 相对越小，那部分就从页缓存跌到真实 IO。
- `LIMIT 10` 的延迟**与表大小无关**——这是流式扫描 + 早停的直接证据（改之前 10 万行要 56ms）。
- `count(*)` 走「只数槽位」的快路径，4.3M 行/秒。
- 跑一次基准：`cargo run --release --example bench`。

排序基准（10 万行、2048 帧、预热后取五次 release 执行时间的中位数，含 SQL 解析与结果物化）。复现命令为 `cargo run --release --example bench -- sort`。

| 查询 | 原版（9a3a95b） | 优化后 | 提升 |
| --- | ---: | ---: | ---: |
| 全量文本排序 | 77.86 ms | 51.72 ms | 1.51× |
| 全量表达式排序 | 320.36 ms | 126.23 ms | 2.54× |
| `ORDER BY id DESC LIMIT 10` | 40.57 ms | 28.83 ms | 1.41× |
| `ORDER BY id DESC LIMIT 10000` | 464.32 ms | 65.28 ms | 7.11× |
| 表达式排序 `LIMIT 10000` | 339.49 ms | 76.52 ms | 4.44× |

排序直接读取列值、缓存计算表达式的排序键，并使用最大堆保留 `OFFSET + LIMIT` 个候选。上述数据来自原版与完整优化版本在同一台机器上的实测对照。

---

## 测试

```console
$ cargo test                      # 全部（约 1 分钟）
$ cargo test --test wal_recovery # 单个套件
$ cargo test --lib txn           # 按名字过滤
```

308 个常规测试及 1 个慢速持久性测试，覆盖：

| 套件 | 覆盖什么 |
| --- | --- |
| `sql_basic` / `sql_scripts` | SQL 端到端 + 脚本输出快照（逐字节比对） |
| `txn_mvcc` | 事务隔离、回滚、崩溃后未提交事务消失 |
| `wal_recovery` | 200 次随机崩溃点重放、撕裂尾截断、checkpoint 截断 |
| `btree_oracle` | B+Tree 与 `BTreeMap` 模型对拍 |
| `vacuum` | 空间回收 A/B 对照、压缩后崩溃重放 |
| `sqlite_diff` | 1 万条随机 DML 与 SQLite 逐条比对结果集 |
| `projection` | 裁剪路径 vs 全表路径逐行对拍 |
| `fuzz_parser` | 9000+ 组畸形输入，解析器不得 panic |

慢测试默认跳过：

```console
$ cargo test --release --test durability_1m -- --ignored --nocapture
```

这是 100 万行 × 200 次随机崩溃的验收（release 下约 6 分钟），也是 §1.3 持久性判据的实测来源。

---

## 现状与边界

诚实地说清它**不是什么**：

- **单写者**。任一时刻最多一个活动事务。`WriteConflict` 错误类型已定义但**永远触发不了**——快照隔离在这里退化成「回滚 + 崩溃安全」的工具，不是并发控制手段。
- **不是数据库服务**。没有网络协议、没有权限、没有备份接口。它是嵌入式库。
- **WAL 受 32 位 LSN 上限约束**（约 4 GiB 的累计日志字节偏移）。checkpoint 回收日志文件空间，逻辑 LSN 继续增长。32 位事务号耗尽时也会明确报错，需要导出数据并重建。
- **并发协议尚未实现**。要支持多写者，得重做可见性判定（快照区间 + `xip` + commit_ts）并把整库互斥拆成页级 latch——这是独立立项的工程，不是加个检查能解决的。
- **VACUUM 不缩文件**，只压页内空洞；整页空了也不会归还给空闲链表。
- **没有统计信息**，因此不做 JOIN 顺序选择与代价估算（明确的取舍，不是遗漏）。
- **格式兼容性**。整洁关闭或已提交的 v3 数据库可继续打开。旧版本遗留的活动事务可能包含无法区分逻辑插入与分裂搬运的日志，建议使用创建该数据库的版本处理完事务后升级。新版本 WAL 含多页 B+Tree 镜像时，旧版会拒绝恢复。

正在做的方向与优先级见 [`docs/DESIGN.md` §24](docs/DESIGN.md) 的待办清单。

---

## 文档

| 文件 | 内容 |
| --- | --- |
| [`docs/DESIGN.md`](docs/DESIGN.md) | 设计文档：分层、每层的取舍、39 条 ADR、每个里程碑的踩坑记录、待办清单 |
| [`docs/FORMAT.md`](docs/FORMAT.md) | 磁盘格式规范：页布局、WAL 记录字节布局、恢复语义 |

---

## 许可

MIT
