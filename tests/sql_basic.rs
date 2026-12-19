//! M5 验收：SQL 前端 + catalog 的端到端行为。
//!
//! 只通过 `Database` 的公开接口（SQL 字符串）驱动，不碰内部结构——
//! 这样测试既是功能验收，也是「用户视角」的文档。

use minidb::common::error::DbError;
use minidb::database::Database;
use minidb::record::format::Value;
use std::path::{Path, PathBuf};

struct TestDb {
    db: Option<Database>,
    path: PathBuf,
    keep: bool,
}

#[test]
fn unique_indexes_treat_both_real_zero_encodings_as_equal() {
    let mut f = TestDb::new("unique_zero");
    f.run("CREATE TABLE t (a REAL, b INT); CREATE UNIQUE INDEX u ON t(a,b); INSERT INTO t VALUES (-0.0,1),(0.0,2)");
    assert!(matches!(
        f.db().execute_one("INSERT INTO t VALUES (0.0,1)"),
        Err(DbError::AlreadyExists(_))
    ));
    assert!(matches!(
        f.db().execute_one("UPDATE t SET b=1 WHERE b=2"),
        Err(DbError::AlreadyExists(_))
    ));
    assert_eq!(f.one("SELECT COUNT(*) FROM t WHERE a=0.0"), Value::Int(2));
    f.run("CREATE TABLE s (v REAL); INSERT INTO s VALUES (-0.0),(0.0)");
    assert!(matches!(
        f.db().execute_one("CREATE UNIQUE INDEX u2 ON s(v)"),
        Err(DbError::AlreadyExists(_))
    ));
    assert!(f.db().catalog().index("u2").is_none());
}

impl TestDb {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "minidb_m5_{tag}_{}_{}.db",
            std::process::id(),
            nanos
        ));
        let db = Database::open_with(&path, 32, true).unwrap();
        TestDb {
            db: Some(db),
            path,
            keep: false,
        }
    }

    fn db(&mut self) -> &mut Database {
        self.db.as_mut().expect("数据库已关闭")
    }

    fn run(&mut self, sql: &str) -> Vec<minidb::exec::ResultSet> {
        self.db().execute(sql).unwrap()
    }

    fn rows(&mut self, sql: &str) -> Vec<Vec<Value>> {
        let mut v = self.run(sql);
        assert_eq!(v.len(), 1, "期望单条语句: {sql}");
        v.remove(0).rows
    }

    fn one(&mut self, sql: &str) -> Value {
        let mut rows = self.rows(sql);
        assert_eq!(rows.len(), 1, "期望恰好一行: {sql}");
        let row = rows.remove(0);
        assert_eq!(row.len(), 1, "期望恰好一列: {sql}");
        row[0].clone()
    }

    /// 模拟崩溃：丢弃内存脏页与未刷盘的日志，不做 checkpoint。
    fn crash(&mut self) {
        let db = self.db.take().expect("数据库已关闭");
        db.db().pool().abandon();
        drop(db);
    }

    fn reopen(&mut self) {
        if self.db.is_none() {
            self.db = Some(Database::open_with(&self.path, 32, true).unwrap());
        }
    }

    fn close(&mut self) {
        if let Some(db) = self.db.take() {
            db.close().unwrap();
        }
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        if let Some(db) = self.db.take() {
            let _ = db.close();
        }
        if self.keep {
            return;
        }
        let _ = std::fs::remove_file(&self.path);
        let _ = std::fs::remove_file(minidb::db::wal_path_for(Path::new(&self.path)));
    }
}

fn sorted(rows: &mut [Vec<Value>]) {
    rows.sort_by(|a, b| format!("{a:?}").cmp(&format!("{b:?}")));
}

#[test]
fn ddl_dml_select_roundtrip() {
    let mut t = TestDb::new("basic");
    t.run("CREATE TABLE t (id INT PRIMARY KEY, name TEXT NOT NULL, score REAL)");
    t.run("INSERT INTO t VALUES (1,'a',1.5),(2,'b',2.5),(3,'c',3.5)");
    assert_eq!(
        t.rows("SELECT id, name FROM t ORDER BY id"),
        vec![
            vec![Value::Int(1), Value::Text("a".into())],
            vec![Value::Int(2), Value::Text("b".into())],
            vec![Value::Int(3), Value::Text("c".into())],
        ]
    );
    assert_eq!(t.one("SELECT count(*) FROM t"), Value::Int(3));
    assert_eq!(
        t.one("SELECT count(id) FROM t WHERE score > 2"),
        Value::Int(2)
    );
    t.close();
}

#[test]
fn where_uses_three_valued_logic() {
    let mut t = TestDb::new("null");
    t.run("CREATE TABLE n (id INT, v INT)");
    t.run("INSERT INTO n VALUES (1, 10), (2, NULL)");
    // v = NULL 与 v <> 10 都不匹配 NULL 行
    assert_eq!(t.rows("SELECT id FROM n WHERE v = NULL").len(), 0);
    assert_eq!(t.rows("SELECT id FROM n WHERE v <> 10").len(), 0);
    assert_eq!(t.rows("SELECT id FROM n WHERE v IS NULL").len(), 1);
    assert_eq!(t.rows("SELECT id FROM n WHERE NOT (v = 10)").len(), 0);
}

#[test]
fn index_is_used_and_maintained() {
    let mut t = TestDb::new("index");
    t.run("CREATE TABLE u (id INT PRIMARY KEY, email TEXT)");
    t.run("INSERT INTO u VALUES (1,'a@x'),(2,'b@x'),(3,'c@x')");
    // 建索引时已有数据 → 必须回填
    t.run("CREATE INDEX idx_email ON u (email)");
    assert_eq!(
        t.rows("SELECT id FROM u WHERE email = 'b@x'"),
        vec![vec![Value::Int(2)]]
    );

    let plan = t.one("EXPLAIN SELECT id FROM u WHERE email = 'c@x'");
    let Value::Text(text) = plan else {
        panic!("EXPLAIN 应返回文本");
    };
    assert!(text.contains("IndexScan idx_email"), "{text}");

    // UPDATE 改键：旧键必须消失、新键必须可查
    t.run("UPDATE u SET email = 'z@x' WHERE id = 1");
    assert_eq!(t.rows("SELECT id FROM u WHERE email = 'a@x'").len(), 0);
    assert_eq!(
        t.rows("SELECT id FROM u WHERE email = 'z@x'"),
        vec![vec![Value::Int(1)]]
    );

    // DELETE 后索引条目也要消失
    t.run("DELETE FROM u WHERE id = 2");
    assert_eq!(t.rows("SELECT id FROM u WHERE email = 'b@x'").len(), 0);
    assert_eq!(t.one("SELECT count(*) FROM u"), Value::Int(2));
}

#[test]
fn unique_index_rejects_duplicates() {
    let mut t = TestDb::new("unique");
    t.run("CREATE TABLE u (id INT, code TEXT)");
    t.run("CREATE UNIQUE INDEX uq_code ON u (code)");
    t.run("INSERT INTO u VALUES (1,'x')");
    let err = t.db().execute("INSERT INTO u VALUES (2,'x')").unwrap_err();
    assert!(matches!(err, DbError::AlreadyExists(_)), "{err:?}");
    // 主键重复同样被拒
    t.run("CREATE TABLE p (id INT PRIMARY KEY)");
    t.run("INSERT INTO p VALUES (1)");
    assert!(t.db().execute("INSERT INTO p VALUES (1)").is_err());
}

#[test]
fn multi_column_index_point_lookup() {
    let mut t = TestDb::new("multicol");
    t.run("CREATE TABLE m (a INT, b INT, c TEXT)");
    t.run("CREATE INDEX idx_ab ON m (a, b)");
    t.run("INSERT INTO m VALUES (1,1,'x'),(1,2,'y'),(2,1,'z')");
    assert_eq!(
        t.rows("SELECT c FROM m WHERE a = 1 AND b = 2"),
        vec![vec![Value::Text("y".into())]]
    );
    // 只给部分列（最左前缀）时退化为全表扫描，但结果必须正确
    let mut got = t.rows("SELECT c FROM m WHERE a = 1");
    sorted(&mut got);
    assert_eq!(got.len(), 2);
}

#[test]
fn join_order_limit_offset() {
    let mut t = TestDb::new("join");
    t.run("CREATE TABLE d (id INT PRIMARY KEY, name TEXT)");
    t.run("CREATE TABLE e (did INT, tag TEXT)");
    t.run("INSERT INTO d VALUES (1,'x'),(2,'y'),(3,'z')");
    t.run("INSERT INTO e VALUES (1,'p'),(1,'q'),(3,'r')");

    let mut rows =
        t.rows("SELECT d.name, e.tag FROM d JOIN e ON d.id = e.did ORDER BY d.name, e.tag");
    assert_eq!(rows.len(), 3);
    assert_eq!(
        rows[0],
        vec![Value::Text("x".into()), Value::Text("p".into())]
    );

    rows = t.rows("SELECT d.name FROM d JOIN e ON d.id = e.did ORDER BY d.name DESC LIMIT 1");
    assert_eq!(rows, vec![vec![Value::Text("z".into())]]);

    rows = t.rows("SELECT d.name, e.tag FROM d JOIN e ON d.id = e.did ORDER BY d.name, e.tag LIMIT 2 OFFSET 1");
    assert_eq!(
        rows,
        vec![
            vec![Value::Text("x".into()), Value::Text("q".into())],
            vec![Value::Text("z".into()), Value::Text("r".into())],
        ]
    );

    // 逗号 = CROSS JOIN
    assert_eq!(t.rows("SELECT * FROM d, e").len(), 9);
}

#[test]
fn aggregate_count_and_arithmetic() {
    let mut t = TestDb::new("agg");
    t.run("CREATE TABLE a (v INT)");
    t.run("INSERT INTO a VALUES (1),(2),(3),(NULL)");
    assert_eq!(t.one("SELECT count(*) FROM a"), Value::Int(4));
    assert_eq!(t.one("SELECT count(v) FROM a"), Value::Int(3));
    assert_eq!(t.one("SELECT 2 * 3 + 1"), Value::Int(7));
    assert_eq!(t.one("SELECT -1 + 1"), Value::Int(0));
    // 除以 0 是运行期错误，不是 panic
    assert!(t.db().execute("SELECT 1 / 0").is_err());
}

#[test]
fn explain_never_executes() {
    let mut t = TestDb::new("explain");
    t.run("CREATE TABLE x (id INT)");
    t.run("INSERT INTO x VALUES (1),(2),(3)");
    for sql in [
        "EXPLAIN SELECT * FROM x",
        "EXPLAIN UPDATE x SET id = 9",
        "EXPLAIN DELETE FROM x",
        "EXPLAIN INSERT INTO x VALUES (4)",
    ] {
        let plan = t.one(sql);
        assert!(matches!(plan, Value::Text(_)), "{sql}");
    }
    assert_eq!(
        t.one("SELECT count(*) FROM x"),
        Value::Int(3),
        "EXPLAIN 不能改数据"
    );
}

#[test]
fn drop_table_and_index_reclaims_pages() {
    let mut t = TestDb::new("drop");
    t.run("CREATE TABLE big (id INT, v TEXT)");
    t.run("INSERT INTO big VALUES (1,'x'),(2,'y'),(3,'z')");
    t.run("CREATE INDEX big_v ON big (v)");
    let before = t.db().db().meta().page_count;
    t.run("DROP TABLE big");
    assert!(t.db().execute("SELECT * FROM big").is_err());
    assert!(t.db().execute("CREATE INDEX i ON big (v)").is_err());
    let after = t.db().db().meta();
    assert_eq!(after.page_count, before, "文件不缩短，但页应进空闲链表");
    assert_ne!(after.free_list_head, 0, "释放的页必须挂回 free list");
}

#[test]
fn data_and_catalog_survive_clean_restart() {
    let mut t = TestDb::new("restart");
    t.run("CREATE TABLE r (id INT PRIMARY KEY, v TEXT)");
    t.run("INSERT INTO r VALUES (1,'a'),(2,'b')");
    t.close();

    t.reopen();
    assert_eq!(t.one("SELECT count(*) FROM r"), Value::Int(2));
    assert_eq!(
        t.rows("SELECT v FROM r WHERE id = 2"),
        vec![vec![Value::Text("b".into())]]
    );
    // 表仍在说明 catalog 三张系统表也被正确持久化
    assert_eq!(t.db().user_tables(), vec!["r"]);
}

#[test]
fn crash_after_commit_keeps_data_and_catalog() {
    let mut t = TestDb::new("crash");
    t.run("CREATE TABLE c (id INT PRIMARY KEY, v TEXT)");
    t.run("INSERT INTO c VALUES (1,'a'),(2,'b'),(3,'c')");
    t.run("CREATE INDEX c_v ON c (v)");
    // 不 checkpoint 直接「崩溃」
    t.crash();

    t.reopen();
    assert_eq!(t.one("SELECT count(*) FROM c"), Value::Int(3));
    assert_eq!(
        t.rows("SELECT id FROM c WHERE v = 'c'"),
        vec![vec![Value::Int(3)]],
        "索引必须能被恢复（索引页与堆页都要重放）"
    );
    // 恢复后还能继续写入
    t.run("INSERT INTO c VALUES (4,'d')");
    assert_eq!(t.one("SELECT count(*) FROM c"), Value::Int(4));
}

#[test]
fn crash_mid_statement_falls_back_to_a_consistent_prefix() {
    let mut t = TestDb::new("crashmid");
    t.run("CREATE TABLE k (id INT PRIMARY KEY, v TEXT)");
    // 逐条插入，每次都在「已插入若干行」的状态下崩溃一次
    for i in 0..5 {
        t.run(&format!("INSERT INTO k VALUES ({i},'v{i}')"));
        t.crash();
        t.reopen();
    }
    assert_eq!(t.one("SELECT count(*) FROM k"), Value::Int(5));
    assert_eq!(t.one("SELECT count(*) FROM k WHERE id = 3"), Value::Int(1));
}

#[test]
fn transaction_statements_rollback_for_real() {
    let mut t = TestDb::new("txn");
    t.run("CREATE TABLE y (id INT)");
    let rs = t.run("BEGIN");
    assert!(rs[0].notice.as_ref().unwrap().contains("事务"));
    t.run("INSERT INTO y VALUES (1)");
    t.run("COMMIT");
    assert_eq!(t.one("SELECT count(*) FROM y"), Value::Int(1));

    t.run("BEGIN");
    t.run("INSERT INTO y VALUES (2)");
    // 事务内必须看得见自己的写（否则 UPDATE ... WHERE 的自读自写全废）
    assert_eq!(t.one("SELECT count(*) FROM y"), Value::Int(2));
    let rs = t.run("ROLLBACK");
    assert!(
        rs[0].notice.as_ref().unwrap().contains("回滚"),
        "{:?}",
        rs[0].notice
    );
    // M6 的核心验收：回滚真的撤销了那一行，而不是只写一条 ABORT 记录
    assert_eq!(t.one("SELECT count(*) FROM y"), Value::Int(1));
    assert!(t.db().execute("COMMIT").is_err(), "已回滚的事务不能再提交");
}

#[test]
fn unicode_identifiers_and_bare_aliases() {
    let mut t = TestDb::new("unicode");
    t.run("CREATE TABLE 员工 (编号 INT PRIMARY KEY, 姓名 TEXT, 月薪 REAL)");
    t.run("INSERT INTO 员工 VALUES (1,'张三',8000),(2,'李四',9500)");
    let rows = t.rows("SELECT 姓名 AS 名字 FROM 员工 WHERE 月薪 > 9000");
    assert_eq!(rows, vec![vec![Value::Text("李四".into())]]);
    // 裸别名（不写 AS）必须与 AS 等价，否则自连接写法无从下手
    let rows = t.rows("SELECT a.姓名, b.姓名 FROM 员工 a JOIN 员工 b ON a.编号 < b.编号");
    assert_eq!(rows.len(), 1);
    assert_eq!(t.one("SELECT count(*) FROM 员工"), Value::Int(2));
}

#[test]
fn system_tables_are_protected_and_visible_for_debugging() {
    let mut t = TestDb::new("sys");
    t.run("CREATE TABLE z (id INT)");
    assert!(t.db().execute("DROP TABLE __mini_tables").is_err());
    assert!(t
        .db()
        .execute("INSERT INTO __mini_tables VALUES (99,'x',0,1,1)")
        .is_err());
    // 允许只读查看（调试便利）
    assert_eq!(t.one("SELECT count(*) FROM __mini_tables"), Value::Int(4));
}

#[test]
fn a_second_handle_is_refused_while_the_first_is_open() {
    let mut t = TestDb::new("lock");
    t.run("CREATE TABLE l (id INT PRIMARY KEY)");
    t.run("INSERT INTO l VALUES (1)");

    let err = Database::open_with(&t.path, 32, true)
        .err()
        .expect("第二个句柄必须被拒绝——两个写者会各自刷盘，把库写坏");
    match err {
        DbError::Locked(msg) => {
            assert!(msg.contains("minidb_m5_lock"), "错误信息应带上路径: {msg}");
        }
        other => panic!("期望 Locked，实际 {other:?}"),
    }

    // 关掉第一个句柄，锁要跟着释放——否则崩溃之后就再也打不开了
    t.close();
    let mut db = Database::open_with(&t.path, 32, true).expect("前一个句柄关闭后应能打开");
    assert_eq!(db.execute("SELECT id FROM l").unwrap()[0].rows.len(), 1);
}
