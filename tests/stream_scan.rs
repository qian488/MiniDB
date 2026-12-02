//! M8 验收：流式扫描与短路（DESIGN §8.3、§12）。
//!
//! 这一组测试回答的问题和别的组不一样：**「结果对不对」早就在 M5 验过了，
//! 现在要验的是「有没有白干活」**。
//!
//! 判据不是计时（那玩意儿在 CI 上不可靠），而是 buffer pool 的 `misses`：
//! 它数的是「真正从磁盘读了多少次页」。`SELECT * FROM t LIMIT 1` 如果还把整张
//! 表读了一遍，`misses` 会跟着页数涨；流式扫描只该碰第一页。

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
            "minidb_stream_{tag}_{}_{}.db",
            std::process::id(),
            nanos
        ));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(wal_path_for(&path));
        TempDb { path }
    }

    /// 帧数少一点，让页真的会被淘汰——否则 `misses` 永远是 0，测不出任何东西。
    fn open(&self, frames: usize) -> Database {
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

fn misses(db: &Database) -> u64 {
    db.db().pool().stats().misses
}

/// 建一张 `n` 行的表（`id` 主键 + `a`/`b` 两个非唯一列）。
fn seed(db: &mut Database, n: i64) {
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, a INT, b TEXT)")
        .unwrap();
    let mut i = 0;
    while i < n {
        let end = (i + 500).min(n);
        let mut sql = String::from("INSERT INTO t VALUES ");
        for k in i..end {
            if k > i {
                sql.push(',');
            }
            sql.push_str(&format!("({k},{},'v{k}')", k % 97));
        }
        db.execute(&sql).unwrap();
        i = end;
    }
}

// ---------- 「有没有白读页」 ----------

#[test]
fn limit_one_only_touches_the_first_page() {
    let tmp = TempDb::new("limit_one");
    // 16 帧装不下整张表，保证末尾的页一定被淘汰过
    let mut db = tmp.open(16);
    seed(&mut db, 3000);

    let before = misses(&db);
    let got = rows(&mut db, "SELECT id, a, b FROM t LIMIT 1");
    let after = misses(&db);

    assert_eq!(got.len(), 1);
    assert_eq!(got[0][0], Value::Int(0), "流式扫描必须保持插入顺序");
    assert!(
        after - before <= 2,
        "LIMIT 1 只该碰首页（最多再多读一页元数据），实际多读了 {} 页",
        after - before
    );
}

#[test]
fn limit_zero_reads_no_data_page_at_all() {
    let tmp = TempDb::new("limit_zero");
    let mut db = tmp.open(16);
    seed(&mut db, 3000);

    let before = misses(&db);
    let got = rows(&mut db, "SELECT * FROM t LIMIT 0");
    let after = misses(&db);

    assert!(got.is_empty());
    assert_eq!(after, before, "LIMIT 0 不该读任何页");
}

#[test]
fn order_by_limit_keeps_only_the_top_rows() {
    let tmp = TempDb::new("topn");
    let mut db = tmp.open(16);
    seed(&mut db, 3000);

    let before = misses(&db);
    let got = rows(&mut db, "SELECT id FROM t ORDER BY id DESC LIMIT 3");
    let after = misses(&db);

    assert_eq!(
        got,
        vec![
            vec![Value::Int(2999)],
            vec![Value::Int(2998)],
            vec![Value::Int(2997)],
        ]
    );
    // Top-N 也要读完整个输入（无序数据里最大的三行可能在任何位置），
    // 但**内存**只留三行。内存占用没法从外部断言，由 `bounded_sort` 保证；
    // 这里只钉住「页还是得读完」这个事实。
    assert!(after - before > 10, "无序 ORDER BY 必须把表读完");
}

// ---------- 结果正确性 ----------

#[test]
fn limit_offset_walks_the_physical_order() {
    let tmp = TempDb::new("offset");
    let mut db = tmp.open(64);
    seed(&mut db, 50);

    let all: Vec<i64> = rows(&mut db, "SELECT id FROM t")
        .into_iter()
        .map(|r| match r[0] {
            Value::Int(v) => v,
            ref o => panic!("{o:?}"),
        })
        .collect();
    assert_eq!(all.len(), 50);
    assert_eq!(all, (0..50).collect::<Vec<_>>(), "物理顺序 = 插入顺序");

    for offset in [0usize, 1, 7, 49, 50, 51] {
        for limit in [0usize, 1, 5, 50, 51] {
            let sql = format!("SELECT id FROM t LIMIT {limit} OFFSET {offset}");
            let got: Vec<i64> = rows(&mut db, &sql)
                .into_iter()
                .map(|r| match r[0] {
                    Value::Int(v) => v,
                    ref o => panic!("{o:?}"),
                })
                .collect();
            let want: Vec<i64> = all.iter().skip(offset).take(limit).copied().collect();
            assert_eq!(got, want, "{sql}");
        }
    }
}

#[test]
fn limit_with_filter_yields_the_first_matching_rows() {
    let tmp = TempDb::new("filter");
    let mut db = tmp.open(64);
    seed(&mut db, 300);

    // 无 LIMIT 的版本给出「过滤后的完整序列」，LIMIT 版本必须是它的前缀。
    // 流式扫描改变了「什么时候停」，但绝不能改变「先看到谁」。
    let full: Vec<Vec<Value>> = rows(&mut db, "SELECT id FROM t WHERE a = 5");
    assert!(full.len() > 3);
    let limited = rows(&mut db, "SELECT id FROM t WHERE a = 5 LIMIT 3");
    assert_eq!(limited, full[..3].to_vec());
}

#[test]
fn count_star_agrees_with_scan_after_deletes_and_rollbacks() {
    let tmp = TempDb::new("count");
    let mut db = tmp.open(64);
    seed(&mut db, 200);

    assert_eq!(count(&mut db, "t"), 200);

    db.execute("DELETE FROM t WHERE a = 5").unwrap();
    let deleted = (0..200).filter(|k| k % 97 == 5).count() as i64;
    let after_delete = 200 - deleted;
    assert_eq!(count(&mut db, "t"), after_delete);
    // COUNT 的快速路径（只数槽位不解码）必须和全表扫描给出同一个数
    assert_eq!(
        rows(&mut db, "SELECT id FROM t").len() as i64,
        after_delete,
        "count(*) 与全表扫描的行数必须一致"
    );

    // 未提交的插入对「外面」不可见，count 也不能看见
    db.execute("BEGIN").unwrap();
    db.execute("INSERT INTO t VALUES (9999, 0, 'x')").unwrap();
    assert_eq!(count(&mut db, "t"), after_delete + 1, "事务内看得见自己");
    db.execute("ROLLBACK").unwrap();
    assert_eq!(count(&mut db, "t"), after_delete, "回滚后必须回到原数");
}

#[test]
fn count_star_with_filter_still_filters() {
    let tmp = TempDb::new("count_filter");
    let mut db = tmp.open(64);
    seed(&mut db, 97 * 3);

    // 这张表里 a = id % 97，所以 a = 7 恰好 3 行
    assert_eq!(
        one(&mut db, "SELECT count(*) FROM t WHERE a = 7"),
        Value::Int(3)
    );
}

#[test]
fn limit_beyond_the_table_returns_everything() {
    let tmp = TempDb::new("over");
    let mut db = tmp.open(64);
    seed(&mut db, 30);
    assert_eq!(rows(&mut db, "SELECT id FROM t LIMIT 1000").len(), 30);
    assert_eq!(rows(&mut db, "SELECT id FROM t OFFSET 1000").len(), 0);
}

#[test]
fn order_by_with_offset_and_limit_matches_an_in_memory_sort() {
    let tmp = TempDb::new("oracle");
    let mut db = tmp.open(32);

    // 数据故意让 a 大量重复（只有 7 个值），逼出「并列键」这条路径
    db.execute("CREATE TABLE o (id INT PRIMARY KEY, a INT)")
        .unwrap();
    let mut rng = Rng::new(20261201);
    let mut model: Vec<(i64, i64)> = Vec::new();
    for id in 0..400i64 {
        model.push((id, rng.below(7)));
    }
    // 分批插入：单条 INSERT 各自一个事务，400 次 fsync 在慢盘上会拖垮测试
    for chunk in model.chunks(100) {
        let mut sql = String::from("INSERT INTO o VALUES ");
        for (i, (id, a)) in chunk.iter().enumerate() {
            if i > 0 {
                sql.push(',');
            }
            sql.push_str(&format!("({id}, {a})"));
        }
        db.execute(&sql).unwrap();
    }

    for round in 0..20 {
        let key = if round % 2 == 0 { "a" } else { "id" };
        let asc = round % 4 < 2;
        let limit = 1 + rng.below(30) as usize;
        let offset = rng.below(20) as usize;
        let sql = format!(
            "SELECT id, a FROM o ORDER BY {key} {} LIMIT {limit} OFFSET {offset}",
            if asc { "ASC" } else { "DESC" }
        );

        let mut sorted = model.clone();
        sorted.sort_by(|x, y| {
            let (kx, ky) = if key == "a" { (x.1, y.1) } else { (x.0, y.0) };
            if asc {
                kx.cmp(&ky)
            } else {
                ky.cmp(&kx)
            }
        });
        let want: Vec<Vec<Value>> = sorted
            .iter()
            .skip(offset)
            .take(limit)
            .map(|(id, a)| vec![Value::Int(*id), Value::Int(*a)])
            .collect();

        let got = rows(&mut db, &sql);
        // 并列键的顺序 SQL 不保证，所以只比较排序键序列。
        assert_eq!(got.len(), want.len(), "{sql} 行数不对");
        let key_of = |r: &Vec<Value>| {
            if key == "a" {
                r[1].clone()
            } else {
                r[0].clone()
            }
        };
        assert_eq!(
            got.iter().map(key_of).collect::<Vec<_>>(),
            want.iter().map(key_of).collect::<Vec<_>>(),
            "{sql} 的排序键序列不对"
        );
    }
}

#[test]
fn streaming_scan_respects_transaction_visibility() {
    let tmp = TempDb::new("vis");
    let mut db = tmp.open(64);
    db.execute("CREATE TABLE v (id INT PRIMARY KEY)").unwrap();
    db.execute("INSERT INTO v VALUES (1),(2)").unwrap();

    db.execute("BEGIN").unwrap();
    db.execute("INSERT INTO v VALUES (3),(4),(5)").unwrap();
    // 游标走的是同一份快照：自己写的行要能看见
    assert_eq!(rows(&mut db, "SELECT id FROM v").len(), 5);
    assert_eq!(one(&mut db, "SELECT count(*) FROM v"), Value::Int(5));
    db.execute("ROLLBACK").unwrap();

    assert_eq!(rows(&mut db, "SELECT id FROM v").len(), 2);
    assert_eq!(one(&mut db, "SELECT count(*) FROM v"), Value::Int(2));
}

#[test]
fn reopened_table_streams_from_the_whole_page_chain() {
    let tmp = TempDb::new("reopen");
    {
        let mut db = tmp.open(16);
        seed(&mut db, 1500);
        db.close().unwrap();
    }
    let mut db = tmp.open(16);
    // 跨页、且是重开之后：游标必须沿 next_page 链走完
    assert_eq!(rows(&mut db, "SELECT id FROM t").len(), 1500);
    assert_eq!(count(&mut db, "t"), 1500);
    let tail = rows(&mut db, "SELECT id FROM t OFFSET 1497");
    assert_eq!(tail.len(), 3);
}

/// 线性同余，够用即可（不引第三方）。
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

    fn below(&mut self, n: i64) -> i64 {
        (self.next() % n.max(1) as u64) as i64
    }
}
