//! M7 验收：范围扫描与最左前缀（DESIGN §6、§8.4 规则 4）。
//!
//! 这一组测试只回答一个问题：**索引区间翻译得对不对**。区间算宽了只是慢，算窄了
//! 就是丢数据，而且全表扫描永远看不出来——所以这里既有针对边界的定点用例，也有
//! 拿「内存里自己算一遍」当 oracle 的随机对拍。

use minidb::database::Database;
use minidb::db::wal_path_for;
use minidb::record::format::Value;
use std::collections::BTreeSet;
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
            "minidb_range_{tag}_{}_{}.db",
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
    let rs = rows(db, &format!("EXPLAIN {sql}"));
    match &rs[0][0] {
        Value::Text(s) => s.clone(),
        other => panic!("EXPLAIN 返回了 {other:?}"),
    }
}

/// 查询返回的主键集合（排好序，便于与期望直接比较）。
fn ids(db: &mut Database, sql: &str) -> Vec<i64> {
    let mut v: Vec<i64> = rows(db, sql)
        .into_iter()
        .map(|r| match r[0] {
            Value::Int(i) => i,
            ref other => panic!("id 不是 INT: {other:?}"),
        })
        .collect();
    v.sort_unstable();
    v
}

fn setup(tag: &str) -> (TempDb, Database) {
    let tmp = TempDb::new(tag);
    let mut db = tmp.open();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT)")
        .unwrap();
    db.execute("CREATE INDEX t_ab ON t (a, b)").unwrap();
    // a 取 0..=4，b 取 0..=4，每格一行：索引里既有重复前缀也有跨叶子的连续键
    let mut n = 0;
    for a in 0..5 {
        for b in 0..5 {
            db.execute(&format!("INSERT INTO t VALUES ({n}, {a}, {b})"))
                .unwrap();
            n += 1;
        }
    }
    // 再造一批 b 重复、a 相同但顺序打散的行，模拟「同一前缀块内很多 RID」
    db.execute("INSERT INTO t VALUES (100, 0, 0), (101, 0, 0), (102, 4, 4)")
        .unwrap();
    (tmp, db)
}

// ---------- 定点用例 ----------

#[test]
fn equality_prefix_restricts_to_one_block() {
    let (_tmp, mut db) = setup("prefix");
    let sql = "SELECT id FROM t WHERE a = 2";
    assert!(
        explain(&mut db, sql).contains("IndexScan t_ab"),
        "{}",
        explain(&mut db, sql)
    );
    // a=2 的 5 行
    let got = ids(&mut db, sql);
    let want: Vec<i64> = (10..15).collect();
    assert_eq!(got, want);
}

#[test]
fn range_after_the_prefix_skips_the_boundary_block() {
    let (_tmp, mut db) = setup("gt");
    // a=1 里 b > 2 必须排除 b=2 那一格（a=1,b=2 → id 7）
    let got = ids(&mut db, "SELECT id FROM t WHERE a = 1 AND b > 2");
    assert_eq!(got, vec![8, 9]);
    // a=1 里 b >= 2 必须包含它
    let got = ids(&mut db, "SELECT id FROM t WHERE a = 1 AND b >= 2");
    assert_eq!(got, vec![7, 8, 9]);
    // 上界的两端同样要精确
    assert_eq!(
        ids(&mut db, "SELECT id FROM t WHERE a = 1 AND b < 2"),
        vec![5, 6]
    );
    assert_eq!(
        ids(&mut db, "SELECT id FROM t WHERE a = 1 AND b <= 2"),
        vec![5, 6, 7]
    );
    // 双侧都收紧
    assert_eq!(
        ids(
            &mut db,
            "SELECT id FROM t WHERE a = 1 AND b >= 1 AND b <= 3"
        ),
        vec![6, 7, 8]
    );
}

#[test]
fn empty_range_returns_nothing_instead_of_everything() {
    let (_tmp, mut db) = setup("empty");
    // 上下界交叉成空区间：这里最容易写成「区间无效 → 退化成全表扫描」
    assert!(ids(&mut db, "SELECT id FROM t WHERE a = 2 AND b > 3 AND b < 1").is_empty());
    // 等值前缀不存在的 a
    assert!(ids(&mut db, "SELECT id FROM t WHERE a = 9").is_empty());
    // 范围落到索引之外
    assert!(ids(&mut db, "SELECT id FROM t WHERE a >= 9").is_empty());
}

#[test]
fn range_on_the_first_column_needs_no_equality_prefix() {
    let (_tmp, mut db) = setup("first");
    let sql = "SELECT id FROM t WHERE a >= 3";
    assert!(
        explain(&mut db, sql).contains("IndexScan t_ab"),
        "{}",
        explain(&mut db, sql)
    );
    let got = ids(&mut db, sql);
    let want: Vec<i64> = (15..25).chain([102]).collect();
    assert_eq!(got, want);

    // 第二列单独给范围就用不上索引了（最左前缀约束）
    let sql = "SELECT id FROM t WHERE b = 3";
    assert!(
        explain(&mut db, sql).contains("SeqScan t"),
        "{}",
        explain(&mut db, sql)
    );
    assert_eq!(ids(&mut db, sql), vec![3, 8, 13, 18, 23]);
}

#[test]
fn multi_column_equality_uses_the_whole_key() {
    let (_tmp, mut db) = setup("fullkey");
    let sql = "SELECT id FROM t WHERE a = 0 AND b = 2";
    let text = explain(&mut db, sql);
    assert!(text.contains("IndexScan t_ab"), "{text}");
    assert!(text.contains("a = 0 AND b = 2"), "{text}");
    assert_eq!(ids(&mut db, sql), vec![2]);

    // 同一个键有三条索引条目（相同 a,b 的行），一条都不能漏
    assert_eq!(
        ids(&mut db, "SELECT id FROM t WHERE a = 0 AND b = 0"),
        vec![0, 100, 101]
    );
}

#[test]
fn text_prefixes_do_not_swallow_longer_strings() {
    let tmp = TempDb::new("text");
    let mut db = tmp.open();
    db.execute("CREATE TABLE s (id INT PRIMARY KEY, name TEXT)")
        .unwrap();
    db.execute("CREATE INDEX s_name ON s (name)").unwrap();
    db.execute("INSERT INTO s VALUES (1,'a'),(2,'ab'),(3,'abc'),(4,'b'),(5,'')")
        .unwrap();

    assert_eq!(ids(&mut db, "SELECT id FROM s WHERE name = 'ab'"), vec![2]);
    assert_eq!(
        ids(
            &mut db,
            "SELECT id FROM s WHERE name >= 'ab' AND name < 'b'"
        ),
        vec![2, 3]
    );
    assert_eq!(
        ids(&mut db, "SELECT id FROM s WHERE name > 'ab' AND name < 'b'"),
        vec![3]
    );
    assert_eq!(ids(&mut db, "SELECT id FROM s WHERE name <= ''"), vec![5]);
}

#[test]
fn real_column_accepts_int_literals_in_the_index_range() {
    let tmp = TempDb::new("real");
    let mut db = tmp.open();
    db.execute("CREATE TABLE r (id INT PRIMARY KEY, score REAL)")
        .unwrap();
    db.execute("CREATE INDEX r_score ON r (score)").unwrap();
    db.execute("INSERT INTO r VALUES (1, 1.5), (2, 2.0), (3, 2.5)")
        .unwrap();

    // INT 字面量必须先转成 REAL 才能和索引里的键编码对上，否则会静默返回 0 行
    assert_eq!(ids(&mut db, "SELECT id FROM r WHERE score = 2"), vec![2]);
    assert_eq!(ids(&mut db, "SELECT id FROM r WHERE score > 2"), vec![3]);
    assert_eq!(
        ids(&mut db, "SELECT id FROM r WHERE score <= 2"),
        vec![1, 2]
    );
}

#[test]
fn null_never_drives_an_index_lookup() {
    let tmp = TempDb::new("null");
    let mut db = tmp.open();
    db.execute("CREATE TABLE n (id INT PRIMARY KEY, a INT)")
        .unwrap();
    db.execute("CREATE INDEX n_a ON n (a)").unwrap();
    db.execute("INSERT INTO n VALUES (1, 1), (2, NULL)")
        .unwrap();

    let sql = "SELECT id FROM n WHERE a = NULL";
    // `= NULL` 恒为 UNKNOWN：既不能返回 NULL 行，也不该白跑一次索引定位
    assert!(ids(&mut db, sql).is_empty());
    assert!(
        explain(&mut db, sql).contains("SeqScan n"),
        "{}",
        explain(&mut db, sql)
    );
    // IS NULL 走全表扫描但结果正确
    assert_eq!(ids(&mut db, "SELECT id FROM n WHERE a IS NULL"), vec![2]);
}

#[test]
fn dml_uses_the_same_range_scan() {
    let (_tmp, mut db) = setup("dml");
    db.execute("UPDATE t SET b = 99 WHERE a = 4 AND b >= 3")
        .unwrap();
    assert_eq!(
        ids(&mut db, "SELECT id FROM t WHERE b = 99"),
        vec![23, 24, 102]
    );
    db.execute("DELETE FROM t WHERE a = 0 AND b < 2").unwrap();
    assert!(ids(&mut db, "SELECT id FROM t WHERE a = 0 AND b < 2").is_empty());
    // 删完之后索引区间仍然自洽
    assert_eq!(ids(&mut db, "SELECT id FROM t WHERE a = 0"), vec![2, 3, 4]);
}

#[test]
fn order_by_and_limit_still_work_on_a_range_scan() {
    let (_tmp, mut db) = setup("sort");
    let got = rows(
        &mut db,
        "SELECT id, b FROM t WHERE a = 3 AND b >= 1 AND b <= 3 ORDER BY id DESC LIMIT 2",
    );
    assert_eq!(
        got,
        vec![
            vec![Value::Int(18), Value::Int(3)],
            vec![Value::Int(17), Value::Int(2)],
        ]
    );
}

// ---------- 随机对拍 ----------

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

/// 一条随机范围查询：既是 SQL 文本，也是能在内存里算一遍的判据。
///
/// 两者必须描述**同一个**谓词——所以这里只允许「索引能表达的形状」，
/// 一旦形状超出（比如 b 列单独给范围），就说明这条用例不该出现在这组里。
enum Shape {
    Eq(i64),
    Range(Option<(i64, bool)>, Option<(i64, bool)>),
    PairEq(i64, i64),
    PairRange(i64, Option<(i64, bool)>, Option<(i64, bool)>),
}

impl Shape {
    fn sql(&self) -> String {
        let term = |col: &str, (v, inc): (i64, bool), lower: bool| {
            let op = match (lower, inc) {
                (true, true) => ">=",
                (true, false) => ">",
                (false, true) => "<=",
                (false, false) => "<",
            };
            format!("{col} {op} {v}")
        };
        match self {
            Shape::Eq(a) => format!("a = {a}"),
            Shape::Range(lo, hi) => [
                lo.map(|b| term("a", b, true)),
                hi.map(|b| term("a", b, false)),
            ]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" AND "),
            Shape::PairEq(a, b) => format!("a = {a} AND b = {b}"),
            Shape::PairRange(a, lo, hi) => {
                let mut parts = vec![format!("a = {a}")];
                if let Some(l) = lo {
                    parts.push(term("b", *l, true));
                }
                if let Some(h) = hi {
                    parts.push(term("b", *h, false));
                }
                parts.join(" AND ")
            }
        }
    }

    fn matches(&self, a: i64, b: i64) -> bool {
        let cmp = |v: i64, (bound, inc): (i64, bool), lower: bool| {
            if lower {
                if inc {
                    v >= bound
                } else {
                    v > bound
                }
            } else if inc {
                v <= bound
            } else {
                v < bound
            }
        };
        match self {
            Shape::Eq(x) => a == *x,
            Shape::Range(lo, hi) => {
                lo.map(|l| cmp(a, l, true)).unwrap_or(true)
                    && hi.map(|h| cmp(a, h, false)).unwrap_or(true)
            }
            Shape::PairEq(x, y) => a == *x && b == *y,
            Shape::PairRange(x, lo, hi) => {
                a == *x
                    && lo.map(|l| cmp(b, l, true)).unwrap_or(true)
                    && hi.map(|h| cmp(b, h, false)).unwrap_or(true)
            }
        }
    }
}

fn random_shape(rng: &mut Rng) -> Shape {
    let a = rng.below(6);
    let b = rng.below(6);
    match rng.below(4) {
        0 => Shape::Eq(a),
        1 => {
            let lo = if rng.below(2) == 0 {
                Some((rng.below(6), rng.below(2) == 0))
            } else {
                None
            };
            let hi = if rng.below(2) == 0 {
                Some((rng.below(6), rng.below(2) == 0))
            } else if lo.is_none() {
                Some((rng.below(6), true))
            } else {
                None
            };
            Shape::Range(lo, hi)
        }
        2 => Shape::PairEq(a, b),
        _ => {
            let lo = if rng.below(2) == 0 {
                Some((rng.below(6), rng.below(2) == 0))
            } else {
                None
            };
            let hi = if rng.below(2) == 0 {
                Some((rng.below(6), rng.below(2) == 0))
            } else {
                None
            };
            Shape::PairRange(a, lo, hi)
        }
    }
}

/// 300 行数据 × 200 条随机区间查询：索引路径必须与「内存里自己算一遍」逐行一致。
///
/// 数据刻意做成「a 与 b 都有大量重复」，这样每段区间里有多个 RID，边界差一行就会暴露。
#[test]
fn randomized_ranges_match_an_in_memory_oracle() {
    let tmp = TempDb::new("oracle");
    let mut db = tmp.open();
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT)")
        .unwrap();
    db.execute("CREATE INDEX t_ab ON t (a, b)").unwrap();

    let mut model: Vec<(i64, i64, i64)> = Vec::new();
    let mut rng = Rng::new(7);
    for id in 0..300i64 {
        let a = rng.below(12) - 2; // 含负数
        let b = rng.below(12) - 2;
        db.execute(&format!("INSERT INTO t VALUES ({id}, {a}, {b})"))
            .unwrap();
        model.push((id, a, b));
    }

    for round in 0..200 {
        let shape = random_shape(&mut rng);
        let sql = format!("SELECT id FROM t WHERE {}", shape.sql());
        let got: BTreeSet<i64> = ids(&mut db, &sql).into_iter().collect();

        let want: BTreeSet<i64> = model
            .iter()
            .filter(|(_, a, b)| shape.matches(*a, *b))
            .map(|(id, ..)| *id)
            .collect();
        assert_eq!(got, want, "round {round}: {sql}");

        // 区间形状都落在最左前缀上，应当全部走索引
        let text = explain(&mut db, &sql);
        assert!(
            text.contains("IndexScan t_ab"),
            "round {round}: {sql}\n{text}"
        );
    }
}
