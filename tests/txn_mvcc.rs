//! M6 验收：事务、MVCC 可见性、undo 与「崩溃在回滚中途」（DESIGN §7、§12）。
//!
//! 这一组测试的共同点：它们都在追问同一个问题——**未提交的写到底能不能漏出来**。
//! 三条防线依次是：语句失败整事务回滚、显式 ROLLBACK 的 undo、崩溃恢复时对 loser 的 undo。

use minidb::common::error::DbError;
use minidb::database::Database;
use minidb::db::wal_path_for;
use minidb::record::format::Value;
use minidb::txn::undo;
use std::path::PathBuf;

// ---------- 夹具 ----------

struct TempDb {
    path: PathBuf,
}

impl TempDb {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "minidb_txn_{tag}_{}_{}.db",
            std::process::id(),
            nanos
        ));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(wal_path_for(&path));
        TempDb { path }
    }

    fn open(&self) -> Database {
        Database::open(&self.path).unwrap()
    }

    fn open_with_frames(&self, frames: usize) -> Database {
        Database::open_with(&self.path, frames, true).unwrap()
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(wal_path_for(&self.path));
    }
}

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    db.execute(sql)
        .unwrap_or_else(|e| panic!("{sql} 执行失败: {e}"))
        .into_iter()
        .next()
        .unwrap()
        .rows
}

fn one(db: &mut Database, sql: &str) -> Value {
    rows(db, sql)
        .into_iter()
        .next()
        .and_then(|r| r.into_iter().next())
        .unwrap_or_else(|| panic!("{sql} 没有返回行"))
}

fn count(db: &mut Database, table: &str) -> i64 {
    match one(db, &format!("SELECT count(*) FROM {table}")) {
        Value::Int(v) => v,
        other => panic!("count 返回了 {other:?}"),
    }
}

// ---------- 显式事务 ----------

#[test]
fn rollback_undoes_insert_update_and_delete() {
    let tmp = TempDb::new("undo_all");
    let mut db = tmp.open();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, name TEXT, v INT)")
        .unwrap();
    db.execute("INSERT INTO t VALUES (1,'a',10),(2,'b',20),(3,'c',30)")
        .unwrap();

    // INSERT 回滚
    db.execute("BEGIN").unwrap();
    db.execute("INSERT INTO t VALUES (4,'d',40)").unwrap();
    assert_eq!(count(&mut db, "t"), 4, "事务内要看得见自己的插入");
    db.execute("ROLLBACK").unwrap();
    assert_eq!(count(&mut db, "t"), 3, "回滚必须撤销插入");

    // UPDATE 回滚（同时验证索引条目被换回来：name 不参与索引，走主键索引点查）
    db.execute("BEGIN").unwrap();
    db.execute("UPDATE t SET name='A', v=11 WHERE id=1")
        .unwrap();
    assert_eq!(
        rows(&mut db, "SELECT name, v FROM t WHERE id = 1"),
        vec![vec![Value::Text("A".into()), Value::Int(11)]]
    );
    db.execute("ROLLBACK").unwrap();
    assert_eq!(
        rows(&mut db, "SELECT name, v FROM t WHERE id = 1"),
        vec![vec![Value::Text("a".into()), Value::Int(10)]],
        "回滚必须把旧版本写回去"
    );

    // DELETE 回滚：行要回来，而且**索引条目也要回来**，否则点查找不到它
    db.execute("BEGIN").unwrap();
    db.execute("DELETE FROM t WHERE id = 2").unwrap();
    assert_eq!(count(&mut db, "t"), 2);
    db.execute("ROLLBACK").unwrap();
    assert_eq!(count(&mut db, "t"), 3);
    assert_eq!(
        rows(&mut db, "SELECT name FROM t WHERE id = 2"),
        vec![vec![Value::Text("b".into())]],
        "回滚 DELETE 必须恢复索引条目（点查走的是 pk_t）"
    );

    // 回滚之后，被撤销的键必须可以重新插入（唯一索引不能被幽灵条目挡住）
    db.execute("INSERT INTO t VALUES (4,'d',40)").unwrap();
    assert_eq!(count(&mut db, "t"), 4);
}

#[test]
fn rollback_frees_the_unique_key_it_used() {
    let tmp = TempDb::new("unique");
    let mut db = tmp.open();
    db.execute("CREATE TABLE u (k TEXT PRIMARY KEY)").unwrap();

    db.execute("BEGIN").unwrap();
    db.execute("INSERT INTO u VALUES ('x')").unwrap();
    db.execute("ROLLBACK").unwrap();

    // 键 x 在回滚后必须重新可用：唯一性检查要能看穿「已中止」的索引条目
    db.execute("INSERT INTO u VALUES ('x')").unwrap();
    assert_eq!(count(&mut db, "u"), 1);
    assert!(db.execute("INSERT INTO u VALUES ('x')").is_err());
}

#[test]
fn failed_statement_rolls_back_the_whole_transaction() {
    let tmp = TempDb::new("stmt_atomic");
    let mut db = tmp.open();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY)").unwrap();
    db.execute("INSERT INTO t VALUES (1)").unwrap();

    // 多行插入里第 2 行冲突：前一行也必须消失（语句级原子性）
    let err = db.execute("INSERT INTO t VALUES (2),(1),(3)").unwrap_err();
    assert!(matches!(err, DbError::AlreadyExists(_)), "{err:?}");
    assert_eq!(count(&mut db, "t"), 1, "失败语句不能留下半截数据");

    // 显式事务里的失败同样整段回滚（Postgres 语义），事务也随之结束
    db.execute("BEGIN").unwrap();
    db.execute("INSERT INTO t VALUES (5)").unwrap();
    assert!(db.execute("INSERT INTO t VALUES (5)").is_err());
    assert_eq!(count(&mut db, "t"), 1, "失败语句之前写入的行也要撤销");
    assert!(db.execute("COMMIT").is_err(), "整事务已回滚，不能再提交");
}

#[test]
fn ddl_is_rejected_inside_an_explicit_transaction() {
    let tmp = TempDb::new("ddl_txn");
    let mut db = tmp.open();
    db.execute("CREATE TABLE t (id INT)").unwrap();

    db.execute("BEGIN").unwrap();
    db.execute("INSERT INTO t VALUES (1)").unwrap();
    let err = db.execute("CREATE TABLE bad (id INT)").unwrap_err();
    assert!(matches!(err, DbError::Unsupported(_)), "{err:?}");

    // 拒绝发生在语句开始之前，所以事务本身不受影响：还能继续写、还能提交
    db.execute("INSERT INTO t VALUES (2)").unwrap();
    db.execute("COMMIT").unwrap();
    assert_eq!(count(&mut db, "t"), 2);

    // 事务外建表照常
    db.execute("CREATE TABLE ok (id INT)").unwrap();
}

// ---------- 崩溃 ----------

#[test]
fn crash_with_open_transaction_leaves_nothing_behind() {
    let tmp = TempDb::new("crash_txn");
    let n = 200;
    {
        let mut db = tmp.open_with_frames(16);
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1,1)").unwrap();
        db.execute("BEGIN").unwrap();
        for i in 0..n {
            db.execute(&format!("INSERT INTO t VALUES ({}, {})", i + 100, i))
                .unwrap();
        }
        assert_eq!(count(&mut db, "t"), n + 1);
        // 模拟进程崩溃：丢掉内存、不 checkpoint、不写 ABORT
        db.db().pool().abandon();
    }

    let mut db = tmp.open_with_frames(16);
    assert_eq!(count(&mut db, "t"), 1, "未提交的事务在恢复时必须整体消失");
    assert_eq!(one(&mut db, "SELECT v FROM t WHERE id = 1"), Value::Int(1));
    // 崩溃点之后数据库仍然可写，且键空间是干净的
    db.execute("INSERT INTO t VALUES (100, -1)").unwrap();
    assert_eq!(count(&mut db, "t"), 2);
}

#[test]
fn crash_after_partial_undo_still_converges() {
    let tmp = TempDb::new("crash_undo");
    let n = 200;
    {
        let mut db = tmp.open_with_frames(8);
        db.execute("CREATE TABLE t (id INT PRIMARY KEY, v INT)")
            .unwrap();
        db.execute("INSERT INTO t VALUES (1,1)").unwrap();
        db.execute("BEGIN").unwrap();
        for i in 0..n {
            db.execute(&format!("INSERT INTO t VALUES ({}, {})", i + 100, i))
                .unwrap();
        }

        // 手工跑一遍 undo，但**不写 ABORT**：等价于「撤销动作做完了、还没来得及
        // 提交中止记录就断电」。页可能已经刷了一部分，也可能没有。
        let txn = db.db().current_txn().unwrap();
        let (handle, catalog) = db.parts_mut();
        let stats = undo::rollback_txn(handle.pool(), catalog, handle, txn).unwrap();
        assert!(
            stats.rows >= n as usize,
            "应撤销至少 {n} 行，实际 {}",
            stats.rows
        );
        db.db().pool().abandon();
    }

    // 恢复会重放全部日志（包括撤销动作本身），再对 loser 做一次逆序撤销。
    // 关键点：撤销记录的逆操作是「恢复原状」，所以必须按逆序先解掉它们。
    let mut db = tmp.open_with_frames(8);
    assert_eq!(count(&mut db, "t"), 1, "重复撤销不能把已撤销的行弄回来");
    assert_eq!(
        rows(&mut db, "SELECT id, v FROM t ORDER BY id"),
        vec![vec![Value::Int(1), Value::Int(1)]]
    );
    db.execute("INSERT INTO t VALUES (100, -1)").unwrap();
    assert_eq!(count(&mut db, "t"), 2);
}

#[test]
fn closing_with_an_open_transaction_discards_it() {
    let tmp = TempDb::new("close_mid_txn");
    {
        let mut db = tmp.open();
        db.execute("CREATE TABLE t (id INT)").unwrap();
        db.execute("INSERT INTO t VALUES (1)").unwrap();
        db.execute("BEGIN").unwrap();
        for i in 2..40 {
            db.execute(&format!("INSERT INTO t VALUES ({i})")).unwrap();
        }
        // 正常 drop（会 checkpoint、会把页刷盘），但事务从未 COMMIT
    }

    let mut db = tmp.open();
    assert_eq!(count(&mut db, "t"), 1, "退出时未提交的事务必须被丢弃");
}

#[test]
fn committed_transaction_survives_and_is_visible_after_reopen() {
    let tmp = TempDb::new("commit_kept");
    {
        let mut db = tmp.open();
        db.execute("CREATE TABLE t (id INT)").unwrap();
        db.execute("BEGIN").unwrap();
        for i in 0..50 {
            db.execute(&format!("INSERT INTO t VALUES ({i})")).unwrap();
        }
        db.execute("COMMIT").unwrap();
        db.db().pool().abandon();
    }
    let mut db = tmp.open();
    assert_eq!(count(&mut db, "t"), 50);
}

// ---------- 可见性细节 ----------

#[test]
fn rollback_of_a_delete_keeps_the_row_readable_through_the_index() {
    let tmp = TempDb::new("del_index");
    let mut db = tmp.open();
    db.execute("CREATE TABLE d (id INT PRIMARY KEY, tag TEXT)")
        .unwrap();
    db.execute("INSERT INTO d VALUES (1,'a'),(2,'b'),(3,'c')")
        .unwrap();
    db.execute("CREATE INDEX d_tag ON d (tag)").unwrap();

    db.execute("BEGIN").unwrap();
    db.execute("DELETE FROM d WHERE id = 2").unwrap();
    db.execute("ROLLBACK").unwrap();

    // tag 上的二级索引条目也必须回来
    assert_eq!(
        rows(&mut db, "SELECT id FROM d WHERE tag = 'b'"),
        vec![vec![Value::Int(2)]]
    );
    // EXPLAIN 应该仍然选中 d_tag，证明恢复的是索引而不是退化成全表扫
    let plan = rows(&mut db, "EXPLAIN SELECT id FROM d WHERE tag = 'b'");
    let text = match &plan[0][0] {
        Value::Text(s) => s.clone(),
        other => panic!("EXPLAIN 返回了 {other:?}"),
    };
    assert!(text.contains("IndexScan d_tag"), "{text}");
}

#[test]
fn update_that_moves_the_row_between_pages_rolls_back() {
    let tmp = TempDb::new("move");
    let mut db = tmp.open_with_frames(8);
    db.execute("CREATE TABLE m (id INT PRIMARY KEY, body TEXT)")
        .unwrap();
    db.execute("INSERT INTO m VALUES (1,'small'), (2,'small')")
        .unwrap();

    // 变长 UPDATE：堆表会「插新版本 + 逻辑删旧版本」，Rid 变了，索引也得跟着改
    let big = "x".repeat(600);
    db.execute("BEGIN").unwrap();
    db.execute(&format!("UPDATE m SET body = '{big}' WHERE id = 1"))
        .unwrap();
    db.execute("ROLLBACK").unwrap();

    assert_eq!(
        rows(&mut db, "SELECT body FROM m WHERE id = 1"),
        vec![vec![Value::Text("small".into())]],
        "变长更新的回滚要把旧版本原样写回"
    );
    assert_eq!(count(&mut db, "m"), 2, "旧版本不能因为搬页而变成两行");
}

// ---------- 随机对拍：事务 × 崩溃 × 索引一致性 ----------

/// 线性同余，够用且无依赖（与 `btree_oracle` 的做法一致）。
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(6364136223846793005).wrapping_add(1))
    }

    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 11
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// 一条随机写操作：既能生成 SQL，也能作用到模型上（两条路必须一致）。
enum Op {
    Insert(i64, String),
    Update(i64, String),
    Delete(i64),
}

impl Op {
    fn sql(&self) -> String {
        match self {
            Op::Insert(id, tag) => format!("INSERT INTO t VALUES ({id}, '{tag}')"),
            Op::Update(id, tag) => format!("UPDATE t SET tag = '{tag}' WHERE id = {id}"),
            Op::Delete(id) => format!("DELETE FROM t WHERE id = {id}"),
        }
    }

    fn apply(&self, model: &mut std::collections::BTreeMap<i64, String>) {
        match self {
            Op::Insert(id, tag) => {
                model.insert(*id, tag.clone());
            }
            Op::Update(id, tag) => {
                if let Some(slot) = model.get_mut(id) {
                    *slot = tag.clone();
                }
            }
            Op::Delete(id) => {
                model.remove(id);
            }
        }
    }
}

fn model_dump(model: &std::collections::BTreeMap<i64, String>) -> Vec<Vec<Value>> {
    model
        .iter()
        .map(|(k, v)| vec![Value::Int(*k), Value::Text(v.clone())])
        .collect()
}

/// 30 个种子 ×「随机写 → 随机选择提交/回滚/崩溃 → 重开对拍」。
///
/// 这里对拍三件事，任何一处不一致都说明 undo 漏了东西：
/// 1. 主键索引点查（`WHERE id = ?`）与模型一致；
/// 2. 二级索引点查（`WHERE tag = ?`）与模型一致——undo 最容易在这里漏「把条目插回去」；
/// 3. 全表扫描的行数与内容与模型一致。
#[test]
fn randomized_transactions_match_the_model_across_crashes() {
    for seed in 0..48u64 {
        let tmp = TempDb::new(&format!("fuzz{seed}"));
        let mut model: std::collections::BTreeMap<i64, String> = std::collections::BTreeMap::new();
        {
            let mut db = tmp.open_with_frames(8);
            db.execute("CREATE TABLE t (id INT PRIMARY KEY, tag TEXT)")
                .unwrap();
            db.execute("CREATE INDEX t_tag ON t (tag)").unwrap();
            db.db().pool().abandon();
        }

        let mut rng = Rng::new(seed ^ 0x5EED);
        for round in 0..12 {
            let mut db = tmp.open_with_frames(8);
            // 每次重开都先确认「恢复后的库就是模型」
            assert_eq!(
                rows(&mut db, "SELECT id, tag FROM t ORDER BY id"),
                model_dump(&model),
                "seed {seed} round {round}: 恢复后的表与模型不一致 (recovery={:?})",
                db.db().recovery()
            );

            let mut staged = model.clone();
            db.execute("BEGIN").unwrap();
            // 任一语句失败都会把整个事务回滚掉（Postgres 语义），
            // 此时 staged 已经作废，后面的提交/回滚都必须按「什么都没发生」处理。
            let mut failed = false;
            let ops = 1 + rng.below(6);
            for _ in 0..ops {
                let id = rng.below(20) as i64;
                let op = match rng.below(3) {
                    0 => Op::Insert(id, format!("v{}", rng.below(5))),
                    1 => Op::Update(id, format!("v{}", rng.below(5))),
                    _ => Op::Delete(id),
                };
                match db.execute(&op.sql()) {
                    Ok(_) => op.apply(&mut staged),
                    Err(_) => {
                        // 事务已整体回滚，后面的语句会落到自动提交上——
                        // 那就不再属于这个事务了，必须立刻停手
                        failed = true;
                        break;
                    }
                }
            }

            if failed {
                assert!(db.execute("COMMIT").is_err(), "失败后事务应已结束");
                continue;
            }

            let fate = rng.below(100);
            if fate < 55 {
                // 和平提交
                db.execute("COMMIT").unwrap();
                model = staged;
            } else if fate < 75 {
                // 显式回滚：模型不动
                db.execute("ROLLBACK").unwrap();
            } else {
                // 崩溃：不提交就掉电。模型同样不动（未提交 = 从未发生）
                db.db().pool().abandon();
            }
        }

        // 最后一轮：不开事务，直接核对两个索引都能给出正确答案
        let mut db = tmp.open_with_frames(8);
        assert_eq!(
            rows(&mut db, "SELECT id, tag FROM t ORDER BY id"),
            model_dump(&model),
            "seed {seed}: 最终状态与模型不一致"
        );
        for tag in ["v0", "v1", "v2", "v3", "v4"] {
            let mut expected: Vec<Vec<Value>> = model
                .iter()
                .filter(|(_, v)| v.as_str() == tag)
                .map(|(k, _)| vec![Value::Int(*k)])
                .collect();
            expected.sort_by_key(|r| match r[0] {
                Value::Int(v) => v,
                _ => i64::MAX,
            });
            let mut got = rows(&mut db, &format!("SELECT id FROM t WHERE tag = '{tag}'"));
            got.sort_by_key(|r| match r[0] {
                Value::Int(v) => v,
                _ => i64::MAX,
            });
            assert_eq!(
                got, expected,
                "seed {seed}: 二级索引 tag={tag} 与模型不一致"
            );
        }
        for (id, tag) in &model {
            assert_eq!(
                rows(&mut db, &format!("SELECT tag FROM t WHERE id = {id}")),
                vec![vec![Value::Text(tag.clone())]],
                "seed {seed}: 主键点查 {id} 与模型不一致"
            );
        }
        assert_eq!(count(&mut db, "t"), model.len() as i64);
    }
}

#[test]
fn crash_during_create_table_leaves_no_orphan_table() {
    let tmp = TempDb::new("ddl_crash");
    {
        let mut db = tmp.open();
        db.execute("CREATE TABLE base (id INT)").unwrap();
        // 绕过 DDL 守卫，直接在一个未提交的事务里建表：这正是「CREATE TABLE
        // 写到一半掉电」时磁盘上的样子（catalog 行已写，COMMIT 没写）。
        db.db().begin().unwrap();
        let schema =
            minidb::record::schema::Schema::new(vec![minidb::record::schema::Column::new(
                "id",
                minidb::record::schema::DataType::Int,
            )
            .primary_key()])
            .unwrap();
        let (handle, catalog) = db.parts_mut();
        catalog
            .create_table(handle.pool(), "ghost", schema)
            .unwrap();
        db.db().pool().abandon();
    }

    let mut db = tmp.open();
    // 表不该存在：既不能查到，也不能在内存 catalog 里留下幽灵
    assert!(
        !db.user_tables().contains(&"ghost"),
        "幽灵表残留: {:?}",
        db.user_tables()
    );
    assert!(db.execute("SELECT * FROM ghost").is_err());
    // 库还能正常用
    db.execute("CREATE TABLE base2 (id INT)").unwrap();
    db.execute("INSERT INTO base2 VALUES (1)").unwrap();
    assert_eq!(count(&mut db, "base2"), 1);
}
