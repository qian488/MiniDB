//! M10 验收：投影裁剪（DESIGN §8.4 规则 3）。
//!
//! 裁剪有两个失败模式，测试各盯一头：
//!
//! 1. **裁多了**：把 `WHERE` / `ORDER BY` / 连接条件还要用的列裁掉，结果静默变成
//!    `NULL`——不报错、不 panic，只是答错。所以「裁到什么程度」必须由整棵计划树的
//!    引用集合决定，测试直接检查 `EXPLAIN` 里的 `[proj: ...]`。
//! 2. **裁了但结果变了**：解码跳列时游标错位，后面的列全读成垃圾。这条只能靠
//!    「同一批数据，裁剪路径与全表路径逐行对拍」来钉。

use minidb::database::Database;
use minidb::db::wal_path_for;
use minidb::record::format::Value;
use std::path::PathBuf;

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
            "minidb_proj_{tag}_{}_{}.db",
            std::process::id(),
            nanos
        ));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(wal_path_for(&path));
        TempDb { path }
    }

    fn open(&self) -> Database {
        Database::open_with(&self.path, 32, true).unwrap()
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

fn explain(db: &mut Database, sql: &str) -> String {
    let out = db.execute(&format!("EXPLAIN {sql}")).unwrap();
    match &out[0].rows[0][0] {
        Value::Text(s) => s.clone(),
        other => panic!("EXPLAIN 应返回文本，实际 {other:?}"),
    }
}

/// 宽表：`payload` 是 200 字节的 TEXT，跳不跳过它差别最大。
fn seed(db: &mut Database, n: i64) {
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, payload TEXT)")
        .unwrap();
    db.execute("CREATE INDEX i_a ON t (a)").unwrap();
    let payload = "p".repeat(200);
    db.execute("BEGIN").unwrap();
    for start in (0..n).step_by(100) {
        let end = (start + 100).min(n);
        let vals: Vec<String> = (start..end)
            .map(|i| format!("({i}, {}, {}, '{payload}')", i % 10, i % 7))
            .collect();
        db.execute(&format!("INSERT INTO t VALUES {}", vals.join(",")))
            .unwrap();
    }
    db.execute("COMMIT").unwrap();
}

#[test]
fn only_the_referenced_columns_are_decoded() {
    // 选 a、按 b 过滤：真正要读的是 {a, b}，宽列 payload 与主键 id 都不该解码
    let tmp = TempDb::new("basic");
    let mut db = tmp.open();
    seed(&mut db, 50);

    let plan = explain(&mut db, "SELECT a FROM t WHERE b > 3");
    assert!(
        plan.contains("[proj: 1, 2]"),
        "应只解码 a(1) 与 b(2)：\n{plan}"
    );
}

#[test]
fn select_star_is_not_pruned() {
    let tmp = TempDb::new("star");
    let mut db = tmp.open();
    seed(&mut db, 10);

    let plan = explain(&mut db, "SELECT * FROM t");
    assert!(
        !plan.contains("[proj:"),
        "SELECT * 用到了全部列，不该出现裁剪标记：\n{plan}"
    );
}

#[test]
fn order_by_keeps_the_sort_key_even_if_it_is_not_selected() {
    // `SELECT a ... ORDER BY b` 里 b 不在输出里，但排序要用它——裁掉就会全 NULL 排序
    let tmp = TempDb::new("order");
    let mut db = tmp.open();
    seed(&mut db, 100);

    let plan = explain(&mut db, "SELECT a FROM t ORDER BY b, a LIMIT 5");
    assert!(
        plan.contains("[proj: 1, 2]"),
        "排序键 b(2) 必须留在投影里：\n{plan}"
    );

    // 结果必须真的是按 b 排的（b 若被裁成全 NULL，顺序会退回插入序）。
    // 带上 a 做次级键，避免并列时顺序不确定。
    let got = rows(&mut db, "SELECT a FROM t ORDER BY b, a LIMIT 3");
    let all = rows(&mut db, "SELECT a, b FROM t ORDER BY b, a LIMIT 3");
    let want: Vec<Vec<Value>> = all.into_iter().map(|r| vec![r[0].clone()]).collect();
    assert_eq!(got, want);
}

#[test]
fn joins_are_left_alone() {
    let tmp = TempDb::new("join");
    let mut db = tmp.open();
    db.execute("CREATE TABLE u (id INT PRIMARY KEY, name TEXT)")
        .unwrap();
    db.execute("CREATE TABLE v (id INT PRIMARY KEY, uid INT)")
        .unwrap();
    db.execute("INSERT INTO u VALUES (1, 'x'), (2, 'y')")
        .unwrap();
    db.execute("INSERT INTO v VALUES (10, 1), (11, 2)").unwrap();

    let plan = explain(&mut db, "SELECT u.name FROM u JOIN v ON u.id = v.uid");
    assert!(
        !plan.contains("[proj:"),
        "多表时列下标是拼接后的全局下标，不能按单表裁：\n{plan}"
    );
}

#[test]
fn nulls_and_long_text_survive_the_skip() {
    let tmp = TempDb::new("nulls");
    let mut db = tmp.open();
    seed(&mut db, 20);
    db.execute("INSERT INTO t VALUES (999, NULL, NULL, NULL)")
        .unwrap();
    db.execute("UPDATE t SET payload = NULL WHERE id = 3")
        .unwrap();

    // 选 id + payload（跨越了被跳过的 a、b），NULL 与长文本都要原样出来
    let got = rows(
        &mut db,
        "SELECT id, payload FROM t WHERE id >= 3 ORDER BY id",
    );
    // 0..19 的 17 行 + 额外插入的 999
    assert_eq!(got.len(), 18);
    for r in &got {
        match (&r[1], &r[0]) {
            (Value::Null, Value::Int(3)) => {}
            (Value::Null, Value::Int(999)) => {}
            (Value::Text(s), _) => assert_eq!(s.len(), 200, "长文本被截断了"),
            (other, _) => panic!("id={:?} 的 payload 不对: {other:?}", r[0]),
        }
    }
}

#[test]
fn pruned_results_match_the_full_row_path() {
    // 同一批行，一条走裁剪（只读 a）、一条不裁（SELECT *），按 id 对齐后逐行比
    let tmp = TempDb::new("parity");
    let mut db = tmp.open();
    seed(&mut db, 200);
    db.execute("DELETE FROM t WHERE b = 0").unwrap();
    db.execute("UPDATE t SET a = a + 100 WHERE id < 50")
        .unwrap();

    let pruned = rows(&mut db, "SELECT id, a FROM t WHERE a > 50 ORDER BY id");
    let full = rows(&mut db, "SELECT * FROM t ORDER BY id");
    let expect: Vec<Vec<Value>> = full
        .into_iter()
        .filter(|r| matches!(r[1], Value::Int(v) if v > 50))
        .map(|r| vec![r[0].clone(), r[1].clone()])
        .collect();
    assert_eq!(pruned, expect);
}

#[test]
fn index_path_is_pruned_too() {
    let tmp = TempDb::new("index");
    let mut db = tmp.open();
    seed(&mut db, 60);

    let plan = explain(&mut db, "SELECT payload FROM t WHERE a = 3");
    assert!(
        plan.contains("IndexScan"),
        "这条应走索引（a 上有索引）：\n{plan}"
    );
    assert!(
        plan.contains("[proj: 1, 3]"),
        "索引回表也应只解码 a(1) 与 payload(3)：\n{plan}"
    );

    let got = rows(&mut db, "SELECT payload FROM t WHERE a = 3");
    assert_eq!(got.len(), 6);
    for r in got {
        assert!(matches!(&r[0], Value::Text(s) if s.len() == 200));
    }
}

#[test]
fn update_and_delete_are_unaffected() {
    // DML 走的是 collect_rid_rows，不走 Project——裁剪不能影响它们
    let tmp = TempDb::new("dml");
    let mut db = tmp.open();
    seed(&mut db, 40);

    db.execute("UPDATE t SET payload = 'x' WHERE b = 1")
        .unwrap();
    db.execute("DELETE FROM t WHERE a = 2").unwrap();

    let left = rows(&mut db, "SELECT id, payload FROM t WHERE payload = 'x'");
    assert_eq!(left.len(), 5, "b=1 的行有 6 条，其中 a=2 的被删了 1 条");
    assert_eq!(rows(&mut db, "SELECT id FROM t WHERE a = 2").len(), 0);
}
