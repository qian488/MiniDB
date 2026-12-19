//! §1.3 第 2 条：**100 万行 + 200 次崩溃**的持久性验收（M10 补齐）。
//!
//! 这条默认不跑：debug 构建下灌 100 万行要几分钟，放进常规回归会让「改一行跑一次」
//! 变得没人愿意做。要跑就显式打开：
//!
//! ```text
//! cargo test --release --test durability_1m -- --ignored --nocapture
//! ```
//!
//! 环境变量可以缩放规模，便于先小规模验证脚本本身：
//! - `MINIDB_ROWS`（默认 1_000_000）
//! - `MINIDB_CRASHES`（默认 200）
//!
//! 两件事必须同时成立才叫通过：
//! 1. **不丢**：每次「提交 → 崩溃 → 重开」之后，行数与抽样内容都对得上；
//! 2. **不坏**：定期做全库页 checksum 校验，并抽一条索引区间查询与全表结果对拍。

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use minidb::database::Database;
use minidb::record::format::Value;

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("minidb_1m_{tag}_{}_{}", std::process::id(), nanos));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    db.execute(sql)
        .unwrap_or_else(|e| panic!("{sql} 执行失败: {e}"))
        .into_iter()
        .next()
        .unwrap()
        .rows
}

fn count(db: &mut Database) -> i64 {
    match &rows(db, "SELECT COUNT(*) FROM t")[0][0] {
        Value::Int(n) => *n,
        other => panic!("COUNT 返回 {other:?}"),
    }
}

fn one_int(db: &mut Database, sql: &str) -> i64 {
    match &rows(db, sql)[0][0] {
        Value::Int(n) => *n,
        other => panic!("{sql} 返回 {other:?}"),
    }
}

/// 全库页校验：任何一页 checksum 失败都会在这里冒出来。
fn verify_all_pages(db: &Database) {
    let db = db.db();
    for pid in 0..db.pool().page_count() {
        db.pool()
            .fetch(pid)
            .unwrap_or_else(|e| panic!("页 {pid} 校验失败: {e}"));
    }
}

fn seed(db: &mut Database, n: usize) {
    db.execute("CREATE TABLE t (id INT PRIMARY KEY, a INT, s TEXT)")
        .unwrap();
    db.execute("CREATE INDEX i_a ON t (a)").unwrap();

    // 一批 1000 行、一个事务：单行一个事务会把 WAL 刷成几万次，慢到没法用
    let mut id = 0usize;
    while id < n {
        let end = (id + 1000).min(n);
        let vals: Vec<String> = (id..end)
            .map(|i| format!("({i}, {}, 'row-{i}')", i % 997))
            .collect();
        db.execute("BEGIN").unwrap();
        db.execute(&format!("INSERT INTO t VALUES {}", vals.join(",")))
            .unwrap();
        db.execute("COMMIT").unwrap();
        id = end;
    }
    db.checkpoint().unwrap();
}

fn cleanup(dir: &Path) {
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
#[ignore = "慢：100 万行 + 200 次崩溃。用 cargo test --release --test durability_1m -- --ignored 运行"]
fn one_million_rows_survive_two_hundred_crashes() {
    let total = env_usize("MINIDB_ROWS", 1_000_000);
    let crashes = env_usize("MINIDB_CRASHES", 200);
    let dir = temp_dir("run");
    let path = dir.join("t.db");

    let started = std::time::Instant::now();
    let mut db = Database::open_with(&path, 256, true).unwrap();
    seed(&mut db, total);
    eprintln!(
        "灌入 {total} 行耗时 {:.1}s（{:.0} 行/秒）",
        started.elapsed().as_secs_f64(),
        total as f64 / started.elapsed().as_secs_f64()
    );
    assert_eq!(count(&mut db), total as i64);
    // 使用列上的算术表达式迫使对照查询走 SeqScan，避免两个查询都使用 i_a。
    let full_scan_sql = "SELECT COUNT(*) FROM t WHERE a + 0 >= 0 AND a + 0 < 500";
    let explain = rows(&mut db, &format!("EXPLAIN {full_scan_sql}"));
    assert!(matches!(&explain[0][0], Value::Text(plan) if plan.contains("SeqScan")));

    // 每条被改过的行的期望值：只记「改动过的」，不建 100 万条的内存模型
    let mut model: HashMap<i64, i64> = HashMap::new();
    let mut rng: u64 = 0x1234_5678_9abc_def0;
    let mut next = |n: u64| {
        rng = rng
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (rng >> 11) % n
    };

    let crash_started = std::time::Instant::now();
    for round in 0..crashes {
        // 1) 一批写 + 一次提交（提交即持久，崩溃不能丢）
        db.execute("BEGIN").unwrap();
        for _ in 0..20 {
            let id = next(total as u64) as i64;
            let a = next(997) as i64;
            db.execute(&format!("UPDATE t SET a = {a} WHERE id = {id}"))
                .unwrap();
            model.insert(id, a);
        }
        db.execute("COMMIT").unwrap();

        // 2) 崩溃：丢弃脏页与未刷盘的日志缓冲，析构时不 checkpoint
        db.db().pool().abandon();
        drop(db);

        // 3) 重开：行数必须一行不少，抽样点查必须等于模型
        db = Database::open_with(&path, 256, true).unwrap();
        assert_eq!(
            count(&mut db),
            total as i64,
            "第 {round} 轮崩溃后行数不对（丢了已提交的写？）"
        );
        for (&id, &a) in model.iter().take(5) {
            assert_eq!(
                one_int(&mut db, &format!("SELECT a FROM t WHERE id = {id}")),
                a,
                "第 {round} 轮崩溃后 id={id} 的值不对"
            );
        }

        // 4) 每 20 轮做一次贵的检查：全库校验 + 索引区间与全表 COUNT 对拍
        if round % 20 == 0 {
            verify_all_pages(&db);
            let via_index = one_int(&mut db, "SELECT COUNT(*) FROM t WHERE a >= 0 AND a < 500");
            let via_scan = one_int(&mut db, full_scan_sql);
            assert_eq!(via_index, via_scan, "第 {round} 轮：索引与全表扫描不一致");
            eprintln!(
                "第 {round} 轮：{} 行，崩溃+重开平均 {:.2}s",
                total,
                crash_started.elapsed().as_secs_f64() / (round + 1) as f64
            );
        }
    }

    // 收尾：一次干净关闭 + 重开，确认 checkpoint 之后的库仍然自洽
    db.checkpoint().unwrap();
    db.close().unwrap();
    let mut db = Database::open_with(&path, 256, true).unwrap();
    assert_eq!(count(&mut db), total as i64);
    for (&id, &a) in model.iter().take(50) {
        assert_eq!(
            one_int(&mut db, &format!("SELECT a FROM t WHERE id = {id}")),
            a
        );
    }
    verify_all_pages(&db);
    db.close().unwrap();

    eprintln!(
        "完成：{total} 行 × {crashes} 次崩溃，总耗时 {:.1}s",
        started.elapsed().as_secs_f64()
    );
    cleanup(&dir);
}
