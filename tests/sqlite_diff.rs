//! 与 SQLite 的差分测试（DESIGN §1.3 第 3 条）。
//!
//! 自建 oracle（内存模型、`BTreeMap`）能抓「实现和自己想的不一样」，抓不到
//! 「自己和别人想的不一样」。差分测试补的就是这一半：同一批语句分别喂给 MiniDB
//! 与 SQLite，逐条比对**结果集**。
//!
//! 为了让两边真的可比，生成器刻意收窄了语言面：
//!
//! - 只建 `id INT PRIMARY KEY, a INT, s TEXT`（不碰 REAL——SQLite 的动态类型会让
//!   `2` 与 `2.0` 的打印形式不稳定）；
//! - 所有 SELECT 都带 `ORDER BY id`（没有它，「同样的行、不同的顺序」会被误判为不一致）；
//! - 文本只用 ASCII，避开排序规则与转义差异；
//! - 只生成双方都支持的语法（§1.2 的非目标里那些，本来也不该出现在对拍里）。
//!
//! SQLite 通过本机的 `python -c "import sqlite3"` 驱动（项目本身零依赖，测试工具
//! 可以借宿主环境）。**没有 python 时这条测试会打印原因并跳过**，不会假装通过。

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use minidb::database::Database;
use minidb::db::wal_path_for;
use minidb::record::format::Value;

// ---------- SQLite 对端 ----------

/// 一个常驻的 python 进程：`stdin` 收 `TAG\t<sql>`，`stdout` 回
/// `OK <行数>` + 每行 `\t` 分隔的单元格（NULL 打印成 `\N`），或 `ERR <信息>`。
const HELPER: &str = r#"
import sqlite3, sys
db = sqlite3.connect(sys.argv[1])
# 整场对拍只开一个事务：每句一次 commit 就是每句一次 fsync，
# 1 万句能把测试拖到几分钟（正确性不受影响，我们比的是语义）。
db.execute("BEGIN")
out = sys.stdout
for line in sys.stdin:
    line = line.rstrip("\n")
    if not line:
        continue
    tag, sql = line.split("\t", 1)
    if tag == "QUIT":
        db.commit()
        break
    try:
        cur = db.execute(sql)
        rows = cur.fetchall()
        out.write("OK %d\n" % len(rows))
        for r in rows:
            out.write("\t".join("\\N" if v is None else str(v) for v in r) + "\n")
    except Exception as e:
        out.write("ERR %s: %s\n" % (type(e).__name__, e))
    out.flush()
"#;

struct Sqlite {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Sqlite {
    /// `None` 表示本机没有可用的 python + sqlite3。
    fn open(db_path: &Path) -> Option<Self> {
        let probe = Command::new("python")
            .args(["-c", "import sqlite3"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !matches!(probe, Ok(s) if s.success()) {
            return None;
        }
        let mut child = Command::new("python")
            .args([
                "-c",
                HELPER,
                db_path.to_str().expect("临时路径必须是 UTF-8"),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .ok()?;
        let stdin = child.stdin.take()?;
        let stdout = BufReader::new(child.stdout.take()?);
        Some(Sqlite {
            child,
            stdin,
            stdout,
        })
    }

    /// 执行一条语句，返回结果行（`Ok`）或错误文本（`Err`）。
    fn exec(&mut self, sql: &str) -> Result<Vec<Vec<String>>, String> {
        writeln!(self.stdin, "Q\t{sql}").expect("写 sqlite 进程失败");
        self.stdin.flush().expect("flush sqlite 进程失败");

        let mut head = String::new();
        self.stdout
            .read_line(&mut head)
            .expect("读 sqlite 进程失败");
        let head = head.trim_end();
        if let Some(msg) = head.strip_prefix("ERR ") {
            return Err(msg.to_string());
        }
        let n: usize = head
            .strip_prefix("OK ")
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("sqlite 回复格式不对: {head:?}"));
        let mut rows = Vec::with_capacity(n);
        for _ in 0..n {
            let mut line = String::new();
            self.stdout
                .read_line(&mut line)
                .expect("读 sqlite 数据行失败");
            let line = line.trim_end_matches(['\n', '\r']);
            rows.push(line.split('\t').map(|s| s.to_string()).collect());
        }
        Ok(rows)
    }
}

impl Drop for Sqlite {
    fn drop(&mut self) {
        let _ = writeln!(self.stdin, "QUIT\t");
        let _ = self.child.wait();
    }
}

// ---------- MiniDB 对端 ----------

fn cell(v: &Value) -> String {
    match v {
        Value::Null => "\\N".to_string(),
        Value::Int(i) => i.to_string(),
        Value::Real(f) => f.to_string(),
        Value::Bool(b) => (if *b { "1" } else { "0" }).to_string(),
        Value::Text(s) => s.clone(),
    }
}

fn minidb_exec(db: &mut Database, sql: &str) -> Result<Vec<Vec<String>>, String> {
    match db.execute(sql) {
        Ok(mut sets) => {
            let rows = sets.pop().map(|s| s.rows).unwrap_or_default();
            Ok(rows
                .into_iter()
                .map(|r| r.iter().map(cell).collect())
                .collect())
        }
        Err(e) => Err(e.to_string()),
    }
}

// ---------- 随机语句 ----------

/// 固定种子的线性同余（不引第三方 crate，且要可复现）。
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 11
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// 生成一条语句，并返回它是否应该产出结果集（只有 SELECT 才比对行）。
fn gen_stmt(rng: &mut Rng, live: &mut Vec<i64>, next_id: &mut i64, out: &mut Vec<String>) -> bool {
    let pick = rng.below(100);
    if pick < 40 || live.is_empty() {
        let id = *next_id;
        *next_id += 1;
        live.push(id);
        let a = rng.below(1000);
        out.push(format!("INSERT INTO t VALUES ({id}, {a}, 'v{id}')"));
        false
    } else if pick < 55 {
        let idx = rng.below(live.len() as u64) as usize;
        let id = live[idx];
        let a = rng.below(1000);
        out.push(format!("UPDATE t SET a = {a} WHERE id = {id}"));
        false
    } else if pick < 65 {
        let idx = rng.below(live.len() as u64) as usize;
        let id = live.swap_remove(idx);
        out.push(format!("DELETE FROM t WHERE id = {id}"));
        false
    } else if pick < 80 {
        let lo = rng.below(500);
        let hi = lo + 1 + rng.below(500);
        out.push(format!(
            "SELECT id, a, s FROM t WHERE a >= {lo} AND a < {hi} ORDER BY id"
        ));
        true
    } else if pick < 90 {
        let id = live[rng.below(live.len() as u64) as usize];
        out.push(format!(
            "SELECT id, a, s FROM t WHERE id = {id} ORDER BY id"
        ));
        true
    } else {
        out.push("SELECT COUNT(*) FROM t".to_string());
        true
    }
}

// ---------- 验收 ----------

#[test]
fn ten_thousand_statements_match_sqlite() {
    let base = std::env::temp_dir().join(format!("minidb_diff_{}", std::process::id()));
    let _ = std::fs::create_dir_all(&base);
    let minidb_path = base.join("minidb.db");
    let sqlite_path = base.join("sqlite.db");
    let _ = std::fs::remove_file(&minidb_path);
    let _ = std::fs::remove_file(wal_path_for(&minidb_path));
    let _ = std::fs::remove_file(&sqlite_path);

    let Some(mut sq) = Sqlite::open(&sqlite_path) else {
        eprintln!("跳过：本机没有 python + sqlite3，无法做差分对拍");
        return;
    };

    // sync=false：差分测试比的是**语义**，不是掉电后的持久性；每条语句一次 fsync
    // 会把 1 万条语句拖到几分钟，得不偿失。
    let mut db = Database::open_with(&minidb_path, 64, false).unwrap();

    // 4 个种子 × 2500 条 = 1 万条，正好对上 §1.3 的规模
    let mut checked = 0usize;
    let mut compared_rows = 0usize;
    for seed in 0..4u64 {
        // 每个种子一张干净的表：id 由生成器从 1 开始发，跨种子复用会撞主键。
        // MiniDB 不支持 `IF EXISTS`，所以两边的清理语句分开写。
        if seed > 0 {
            minidb_exec(&mut db, "DROP TABLE t").unwrap_or_else(|e| panic!("DROP: {e}"));
            sq.exec("DROP TABLE IF EXISTS t").unwrap();
        }
        for sql in [
            "CREATE TABLE t (id INT PRIMARY KEY, a INT, s TEXT)",
            "CREATE INDEX i_a ON t (a)",
        ] {
            minidb_exec(&mut db, sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
            sq.exec(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        let mut rng = Rng(0x5EED_0000 + seed);
        let mut live: Vec<i64> = Vec::new();
        let mut next_id = 1i64;

        for step in 0..2500 {
            let mut batch = Vec::new();
            let expect_rows = gen_stmt(&mut rng, &mut live, &mut next_id, &mut batch);
            let sql = batch.pop().unwrap();

            let mine = minidb_exec(&mut db, &sql)
                .unwrap_or_else(|e| panic!("seed {seed} step {step}: MiniDB 拒绝 {sql}: {e}"));
            let theirs = sq
                .exec(&sql)
                .unwrap_or_else(|e| panic!("seed {seed} step {step}: sqlite 拒绝 {sql}: {e}"));

            if expect_rows {
                assert_eq!(
                    mine, theirs,
                    "seed {seed} step {step} 结果不一致\nSQL: {sql}"
                );
                compared_rows += mine.len();
            }
            checked += 1;
        }

        // 每轮结束做一次全表对拍：上面的 SELECT 只覆盖部分区间，这里补全
        let sql = "SELECT id, a, s FROM t ORDER BY id";
        assert_eq!(
            minidb_exec(&mut db, sql).unwrap(),
            sq.exec(sql).unwrap_or_else(|e| panic!("{sql}: {e}")),
            "seed {seed} 轮末全表不一致"
        );
    }

    // 最终状态（跨种子累积）
    let sql = "SELECT id, a, s FROM t ORDER BY id";
    let mine = minidb_exec(&mut db, sql).unwrap();
    let theirs = sq.exec(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!(mine, theirs, "最终全表不一致");
    assert_eq!(checked, 10_000, "应跑满 1 万条语句");
    assert!(compared_rows > 1_000, "比对到的行太少，SELECT 没真正跑到");

    drop(db);
    let _ = std::fs::remove_file(&minidb_path);
    let _ = std::fs::remove_file(wal_path_for(&minidb_path));
    let _ = std::fs::remove_file(&sqlite_path);
    let _ = std::fs::remove_dir(&base);
}
