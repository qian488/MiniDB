//! M9 验收：VACUUM（DESIGN §7.7、§12）。
//!
//! VACUUM 要同时兑现两件事，缺一件都不算做完：
//!
//! 1. **空间真的回来了**——不是「逻辑上不可见」，而是页里腾出了字节，
//!    并且后续插入能用上（否则文件只会一直涨，回收等于白做）。
//! 2. **什么都没弄坏**——被压掉的只是「对任何快照都不可能再可见」的版本；
//!    活行、索引、重开后的数据必须一字不差。
//!
//! 判据尽量用**页数**（`pages()`）而不是字节数：页数是可复现的整数，
//! 而「回收了多少字节」会随填充策略变动。

use minidb::database::Database;
use minidb::db::wal_path_for;
use minidb::record::format::Value;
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
            "minidb_vacuum_{tag}_{}_{}.db",
            std::process::id(),
            nanos
        ));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(wal_path_for(&path));
        TempDb { path }
    }

    /// 帧数故意小：页会真的被淘汰，`page_count` 才是文件真实规模
    fn open(&self) -> Database {
        Database::open_with(&self.path, 16, true).unwrap()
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
    let r = rows(db, sql);
    assert_eq!(r.len(), 1, "{sql} 应返回一行");
    r[0][0].clone()
}

fn count(db: &mut Database, table: &str) -> i64 {
    match one(db, &format!("SELECT count(*) FROM {table}")) {
        Value::Int(n) => n,
        other => panic!("count 不是整数: {other:?}"),
    }
}

fn notice(db: &mut Database, sql: &str) -> String {
    db.execute(sql)
        .unwrap_or_else(|e| panic!("{sql} 执行失败: {e}"))
        .into_iter()
        .next()
        .unwrap()
        .notice
        .unwrap_or_default()
}

/// 文件当前有多少页（含空闲页）。
fn pages(db: &Database) -> u32 {
    db.db().meta().page_count
}

/// 灌 `n` 行，payload 撑大一点，保证跨很多页。
fn seed(db: &mut Database, n: i64) {
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, a INT, payload TEXT)")
        .unwrap();
    db.execute("BEGIN").unwrap();
    let payload = "x".repeat(200);
    for start in (0..n).step_by(100) {
        let mut vals = Vec::new();
        for i in start..(start + 100).min(n) {
            vals.push(format!("({i}, {}, '{payload}')", i % 17));
        }
        db.execute(&format!("INSERT INTO t VALUES {}", vals.join(",")))
            .unwrap();
    }
    db.execute("COMMIT").unwrap();
}

// ---------- 1. 空间回来了，而且真的被复用 ----------

#[test]
fn vacuum_reclaims_space_and_the_space_gets_reused() {
    // A/B 对照：同样的「灌满 → 删 90% → 再灌回来」，只差一次 VACUUM。
    // 单看一个数字说明不了问题（页数里还混着主键索引的页），两组一减就看得很清楚。
    let with_vacuum = fill_delete_vacuum_refill(true);
    let without_vacuum = fill_delete_vacuum_refill(false);
    assert!(
        with_vacuum + 60 <= without_vacuum,
        "VACUUM 应该省下大量页：不 VACUUM 重插后 {without_vacuum} 页，\
         VACUUM 后重插只要 {with_vacuum} 页"
    );
}

/// 一次完整流程，返回最终页数。`do_vacuum` 是唯一变量。
fn fill_delete_vacuum_refill(do_vacuum: bool) -> u32 {
    let tmp = TempDb::new(if do_vacuum { "reuse_yes" } else { "reuse_no" });
    let mut db = tmp.open();
    seed(&mut db, 2000);

    db.execute("DELETE FROM t WHERE id >= 200").unwrap();
    assert_eq!(count(&mut db, "t"), 200);

    if do_vacuum {
        let msg = notice(&mut db, "VACUUM t");
        assert!(
            msg.contains("回收 1800 行版本"),
            "1800 个删除版本都该被物理回收: {msg}"
        );
    }

    // 插回同样多的行（id 换一批，避免主键冲突）
    db.execute("BEGIN").unwrap();
    let payload = "x".repeat(200);
    for start in (2000..4000).step_by(100) {
        let mut vals = Vec::new();
        for i in start..start + 100 {
            vals.push(format!("({i}, {}, '{payload}')", i % 17));
        }
        db.execute(&format!("INSERT INTO t VALUES {}", vals.join(",")))
            .unwrap();
    }
    db.execute("COMMIT").unwrap();
    assert_eq!(count(&mut db, "t"), 2200);

    pages(&db)
}

#[test]
fn vacuum_on_a_clean_table_changes_nothing() {
    let tmp = TempDb::new("clean");
    let mut db = tmp.open();
    seed(&mut db, 200);

    let msg = notice(&mut db, "VACUUM t");
    assert!(
        msg.contains("回收 0 行版本"),
        "没有死版本时应如实报 0: {msg}"
    );
    assert_eq!(count(&mut db, "t"), 200);
}

// ---------- 2. 活行与索引一字不差 ----------

#[test]
fn vacuum_keeps_live_rows_and_indexes_intact() {
    let tmp = TempDb::new("live");
    let mut db = tmp.open();
    seed(&mut db, 600);
    db.execute("CREATE INDEX t_a ON t (a)").unwrap();
    db.execute("DELETE FROM t WHERE id >= 300").unwrap();

    notice(&mut db, "VACUUM");

    assert_eq!(count(&mut db, "t"), 300);
    // 主键点查仍可走索引
    assert_eq!(one(&mut db, "SELECT id FROM t WHERE id = 1"), Value::Int(1));
    // 二级索引扫出来的集合必须与全表扫描一致
    let mut via_index = rows(&mut db, "SELECT id FROM t WHERE a = 3");
    let mut via_scan = rows(&mut db, "SELECT id FROM t WHERE a + 0 = 3");
    via_index.sort_by_key(|r| format!("{:?}", r[0]));
    via_scan.sort_by_key(|r| format!("{:?}", r[0]));
    assert_eq!(via_index, via_scan, "索引路径与全表扫描必须给出同一批行");
    assert!(!via_index.is_empty());

    // 每行的 payload 都还在（没被压成半行）
    let sample = rows(&mut db, "SELECT payload FROM t WHERE id = 1");
    assert_eq!(sample.len(), 1);
    match &sample[0][0] {
        Value::Text(s) => assert_eq!(s.len(), 200, "payload 长度被改坏了"),
        other => panic!("payload 不是 TEXT: {other:?}"),
    }
}

#[test]
fn vacuum_survives_reopen() {
    let tmp = TempDb::new("reopen");
    let mut db = tmp.open();
    seed(&mut db, 500);
    db.execute("DELETE FROM t WHERE id < 400").unwrap();
    notice(&mut db, "VACUUM t");
    db.checkpoint().unwrap();
    db.close().unwrap();

    let mut db = tmp.open();
    assert_eq!(count(&mut db, "t"), 100);
    assert_eq!(
        one(&mut db, "SELECT a FROM t WHERE id = 400"),
        Value::Int(400 % 17)
    );
}

// ---------- 3. 只回收「已终结」的版本 ----------

#[test]
fn vacuum_removes_versions_left_by_rolled_back_transactions() {
    let tmp = TempDb::new("rollback");
    let mut db = tmp.open();
    seed(&mut db, 100);
    let before = count(&mut db, "t");

    // 回滚掉的 500 行：对任何快照都不可见，但在文件里占着位置
    db.execute("BEGIN").unwrap();
    let payload = "y".repeat(200);
    for start in (100..600).step_by(100) {
        let mut vals = Vec::new();
        for i in start..start + 100 {
            vals.push(format!("({i}, 0, '{payload}')"));
        }
        db.execute(&format!("INSERT INTO t VALUES {}", vals.join(",")))
            .unwrap();
    }
    db.execute("ROLLBACK").unwrap();

    assert_eq!(count(&mut db, "t"), before, "回滚后行数必须复原");
    let msg = notice(&mut db, "VACUUM t");
    assert!(
        msg.contains("回收 500 行版本"),
        "回滚掉的 500 行应该被物理回收: {msg}"
    );
    assert_eq!(count(&mut db, "t"), before);
    // 主键仍可复用：回收之后 100..600 这些 id 不该再冲突
    db.execute("INSERT INTO t VALUES (100, 5, 'ok')").unwrap();
    assert_eq!(count(&mut db, "t"), before + 1);
}

#[test]
fn vacuum_inside_a_transaction_is_rejected() {
    let tmp = TempDb::new("in_txn");
    let mut db = tmp.open();
    seed(&mut db, 10);

    db.execute("BEGIN").unwrap();
    let err = db.execute("VACUUM").unwrap_err().to_string();
    assert!(err.contains("VACUUM"), "错误信息应说清原因: {err}");
    // 事务本身不受影响，还能继续用
    db.execute("INSERT INTO t VALUES (999, 1, 'x')").unwrap();
    db.execute("COMMIT").unwrap();
    assert_eq!(count(&mut db, "t"), 11);
}

// ---------- 4. 崩溃安全：压缩过一半也要收敛 ----------

#[test]
fn vacuum_page_image_is_replayed_after_a_crash() {
    let tmp = TempDb::new("crash");
    let mut db = tmp.open();
    seed(&mut db, 400);
    db.execute("DELETE FROM t WHERE id < 300").unwrap();
    notice(&mut db, "VACUUM t");

    // 不 checkpoint 直接崩：内存里的页全丢，只有 WAL 还在
    db.db().pool().abandon();
    drop(db);

    let mut db = tmp.open();
    assert_eq!(
        count(&mut db, "t"),
        100,
        "崩溃后 VACUUM 的结果必须由 redo 补齐"
    );
    assert_eq!(one(&mut db, "SELECT payload FROM t WHERE id = 300"), {
        Value::Text("x".repeat(200))
    });
}

#[test]
fn crash_without_checkpoint_after_vacuum_keeps_rows_readable_by_index() {
    let tmp = TempDb::new("crash_index");
    let mut db = tmp.open();
    seed(&mut db, 400);
    db.execute("CREATE INDEX t_a ON t (a)").unwrap();
    db.execute("DELETE FROM t WHERE id < 100").unwrap();
    notice(&mut db, "VACUUM t");
    db.db().pool().abandon();
    drop(db);

    let mut db = tmp.open();
    let mut via_index = rows(&mut db, "SELECT id FROM t WHERE a = 5");
    let mut via_scan = rows(&mut db, "SELECT id FROM t WHERE a + 0 = 5");
    via_index.sort_by_key(|r| format!("{:?}", r[0]));
    via_scan.sort_by_key(|r| format!("{:?}", r[0]));
    assert_eq!(via_index, via_scan);
    assert!(!via_index.is_empty());
}

// ---------- 5. 随机对拍：VACUUM 不改变「看得见的东西」 ----------

/// 确定性伪随机（零依赖）。
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(6364136223846793005).wrapping_add(1))
    }
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % n
    }
}

#[test]
fn randomized_vacuum_never_changes_the_visible_state() {
    let tmp = TempDb::new("random");
    let mut db = tmp.open();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, a INT, payload TEXT)")
        .unwrap();
    db.execute("CREATE INDEX t_a ON t (a)").unwrap();

    let mut rng = Rng::new(20261202);
    let mut model: Vec<(i64, i64)> = Vec::new();
    let mut next_id = 0i64;

    for round in 0..40 {
        let op = rng.below(100);
        if op < 55 {
            // 插入
            let a = rng.below(20) as i64;
            let id = next_id;
            next_id += 1;
            db.execute(&format!("INSERT INTO t VALUES ({id}, {a}, 'p{id}')"))
                .unwrap();
            model.push((id, a));
        } else if op < 85 && !model.is_empty() {
            // 删除
            let pick = rng.below(model.len() as u64) as usize;
            let (id, _) = model.remove(pick);
            db.execute(&format!("DELETE FROM t WHERE id = {id}"))
                .unwrap();
        } else if op < 92 {
            // 回滚掉的插入：占空间但不可见
            db.execute("BEGIN").unwrap();
            let a = rng.below(20) as i64;
            db.execute(&format!(
                "INSERT INTO t VALUES ({}, {a}, 'ghost')",
                100_000 + round
            ))
            .unwrap();
            db.execute("ROLLBACK").unwrap();
        } else {
            notice(&mut db, "VACUUM t");
        }

        // 每一轮都核对：行数、（按 a 分组的计数）必须与模型一致
        assert_eq!(
            count(&mut db, "t"),
            model.len() as i64,
            "第 {round} 轮行数不对"
        );
        for a in 0..20i64 {
            let want = model.iter().filter(|(_, x)| *x == a).count() as i64;
            let got = match one(&mut db, &format!("SELECT count(*) FROM t WHERE a = {a}")) {
                Value::Int(n) => n,
                other => panic!("{other:?}"),
            };
            assert_eq!(got, want, "第 {round} 轮 a={a} 的计数不对");
        }
    }
}

#[test]
fn vacuum_on_all_tables_when_no_table_is_named() {
    let tmp = TempDb::new("all");
    let mut db = tmp.open();
    seed(&mut db, 100);
    db.execute("CREATE TABLE u (id INT PRIMARY KEY)").unwrap();
    db.execute("INSERT INTO u VALUES (1), (2)").unwrap();
    db.execute("DELETE FROM t WHERE id < 50").unwrap();
    db.execute("DELETE FROM u WHERE id = 1").unwrap();

    notice(&mut db, "VACUUM");
    assert_eq!(count(&mut db, "t"), 50);
    assert_eq!(count(&mut db, "u"), 1);
}
