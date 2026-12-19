//! 性能基准（DESIGN §1.3 验收判据 4、§12 M7/M8）。
//!
//! 不用 criterion：本项目的约束是「零依赖」，而这里要看的只是量级——20k 行/秒的写入、
//! 50 万行/秒的扫描、点查 50µs 以内。差一个数量级是设计问题，差 10% 不值得引入框架。
//!
//! 用法：
//!
//! ```text
//! cargo run --release --example bench            # 默认 10 万行
//! cargo run --release --example bench -- 500000  # 指定规模
//! cargo run --release --example bench -- sort    # 10 万行排序取五次中位数
//! ```
//!
//! # 为什么 INSERT 要量两遍
//!
//! 同一个批量事务、同一份代码，只改 buffer pool 大小（256 帧 = 1MB / 4096 帧 = 16MB）。
//! 两者接近说明写入瓶颈不在页淘汰上——真实的瓶颈是**每次写页都要重算整页 CRC**
//! （`Page::seal`）。这条基准最初报 12k 行/秒，换成 slicing-by-8 的 CRC 实现后
//! 直接到 26k；把 CRC 换回去、把池子放大到 4096 帧，仍然是 12k。两个数字一起看，
//! 才能一眼排除「加内存」这种无效优化。
//!
//! # 为什么 LIMIT 要单独量
//!
//! M8 之前 `SELECT ... LIMIT 10` 也会把整张表读进 `Vec` 再取前 10 行——延迟与表大小
//! 成正比，而这恰恰是「翻页」最不能接受的。现在 `LIMIT 10` 只碰首页，耗时应该与
//! 10 万行还是 50 万行几乎无关；这个数字要是随规模涨，说明短路在某处被破坏了。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use minidb::database::Database;
use minidb::db::wal_path_for;
use minidb::record::format::Value;

const RANGE_SQL: &str = "SELECT id FROM bench WHERE k >= 500 AND k < 510";

fn main() {
    if std::env::args().nth(1).as_deref() == Some("sort") {
        benchmark_sort();
        return;
    }
    let mut rows: i64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(100_000);
    // 范围查询的期望行数按「每个 k 值出现 rows/1000 次」算，取整千免得数不清
    rows -= rows % 1000;
    println!("MiniDB 基准：{rows} 行\n");

    // ---------- 写入：默认池 vs 热池 ----------
    let (small_path, mut db, small) = load(rows, 256);
    report(
        "INSERT（256 帧：边插边淘汰 + fsync）",
        rows as f64 / small.as_secs_f64(),
        "行/秒",
        None,
    );
    let (big_path, big_db, big) = load(rows, 4096);
    drop(big_db);
    let _ = std::fs::remove_file(&big_path);
    let _ = std::fs::remove_file(wal_path_for(&big_path));
    report(
        "INSERT（4096 帧：全表常驻，仅提交时 fsync）",
        rows as f64 / big.as_secs_f64(),
        "行/秒",
        Some((20_000.0, true)),
    );

    // ---------- 全表扫描 ----------
    // 谓词落在没建索引的 payload 上：扫完全部行、每行都不命中、不物化结果
    let t0 = Instant::now();
    let rs = db
        .execute("SELECT count(*) FROM bench WHERE payload > 'zzz'")
        .unwrap();
    let scan = t0.elapsed();
    assert_eq!(rs[0].rows[0][0], Value::Int(0), "谓词不该命中任何行");
    report(
        "SeqScan（谓词全否，不物化）",
        rows as f64 / scan.as_secs_f64(),
        "行/秒",
        Some((500_000.0, true)),
    );

    // count(*) 只需要「有多少条」：M8 起走「只数槽位、不解码整行」的快路径（ADR 33）
    let t0 = Instant::now();
    let rs = db.execute("SELECT count(*) FROM bench").unwrap();
    let count = t0.elapsed();
    assert_eq!(rs[0].rows[0][0], Value::Int(rows), "count(*) 必须数全");
    report(
        "count(*)（只数槽位，不解码行）",
        rows as f64 / count.as_secs_f64(),
        "行/秒",
        None,
    );

    // ---------- LIMIT 短路 ----------
    // 首行延迟：与表大小无关才说明流式扫描真的生效了
    let limit_probes = 2_000i64;
    let t0 = Instant::now();
    for _ in 0..limit_probes {
        let rs = db.execute("SELECT id FROM bench LIMIT 10").unwrap();
        assert_eq!(rs[0].rows.len(), 10);
    }
    report(
        "LIMIT 10（流式扫描，只碰首页）",
        (t0.elapsed() / limit_probes as u32).as_secs_f64() * 1e6,
        "µs/次",
        None,
    );

    // Top-N：ORDER BY + LIMIT 只维护 10 行，不再物化整表
    let t0 = Instant::now();
    let rs = db
        .execute("SELECT id, k FROM bench ORDER BY k DESC LIMIT 10")
        .unwrap();
    let topn = t0.elapsed();
    assert_eq!(rs[0].rows.len(), 10);
    report(
        "ORDER BY k DESC LIMIT 10（有界排序）",
        topn.as_secs_f64() * 1e3,
        "ms/次",
        None,
    );

    // ---------- 主键点查 ----------
    let probes = 10_000i64;
    let t0 = Instant::now();
    for i in 0..probes {
        let id = (i * 7919) % rows;
        let rs = db
            .execute(&format!("SELECT payload FROM bench WHERE id = {id}"))
            .unwrap();
        assert_eq!(rs[0].rows.len(), 1, "点查 {id} 丢了行");
    }
    let point = t0.elapsed() / probes as u32;
    report(
        "主键点查（含 SQL 解析，不写事务）",
        point.as_secs_f64() * 1e6,
        "µs/次",
        Some((50.0, false)),
    );

    // ---------- 投影裁剪（M10） ----------
    // 宽表、只取一列：裁剪省掉的是「5 个 100 字节 TEXT 的 UTF-8 校验 + String 分配」。
    {
        let path = temp_path();
        let mut w = Database::open_with(&path, 1024, false).unwrap();
        w.execute("CREATE TABLE wide (id INT PRIMARY KEY, a TEXT, b TEXT, c TEXT, d TEXT, e TEXT)")
            .unwrap();
        let cell = "z".repeat(150);
        w.execute("BEGIN").unwrap();
        for start in (0..20_000).step_by(200) {
            let vals: Vec<String> = (start..start + 200)
                .map(|i| format!("({i}, '{cell}', '{cell}', '{cell}', '{cell}', '{cell}')"))
                .collect();
            w.execute(&format!("INSERT INTO wide VALUES {}", vals.join(",")))
                .unwrap();
        }
        w.execute("COMMIT").unwrap();

        let t0 = Instant::now();
        let rs = w.execute("SELECT id FROM wide").unwrap();
        let pruned = t0.elapsed();
        assert_eq!(rs[0].rows.len(), 20_000);

        let t0 = Instant::now();
        let rs = w.execute("SELECT * FROM wide").unwrap();
        let full = t0.elapsed();
        assert_eq!(rs[0].rows.len(), 20_000);
        assert_eq!(rs[0].rows[0].len(), 6);

        report(
            "投影裁剪：宽表只取 id（5×150B）",
            pruned.as_secs_f64() * 1e3,
            "ms/2万行",
            None,
        );
        report(
            "投影裁剪：同表 SELECT *",
            full.as_secs_f64() * 1e3,
            "ms/2万行",
            None,
        );
        println!(
            "裁剪后快 {:.2}×：省掉 5 个 150 字节 TEXT 的 UTF-8 校验与 String 分配。\n         差距不大是因为 1KB 行宽上限下「扫描 + 拷贝」才是主项，解码只占一成左右；\n         这条优化的意义是少读少算，不是把全表扫描变成另一个数量级。\n",
            full.as_secs_f64() / pruned.as_secs_f64()
        );

        drop(w);
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(wal_path_for(&path));
    }

    // ---------- 范围查询：有索引 ----------
    db.execute("CREATE INDEX bench_k ON bench (k)").unwrap();
    let want = (10 * (rows / 1000)) as usize;
    let with_index = time_queries(&mut db, RANGE_SQL, want, 1_000);
    report(
        "范围查询（二级索引，命中 1% 的行）",
        with_index.as_secs_f64() * 1e6,
        "µs/次",
        None,
    );

    // ---------- 同一个谓词：删掉索引再量一次 ----------
    db.execute("DROP INDEX bench_k").unwrap();
    let without_index = time_queries(&mut db, RANGE_SQL, want, 1_000);
    report(
        "范围查询（无索引，全表扫描）",
        without_index.as_secs_f64() * 1e6,
        "µs/次",
        None,
    );
    println!(
        "\n索引让这条范围查询快了 {:.1}×（命中率越低越快）。\n\
         注意：这个比值随「表大小 / buffer pool 大小」变化——表一大，回表就退化成随机 IO，\n\
         索引省下的是扫描，省不下那 1% 的随机页读取（见 DESIGN §20 与 ADR 24）。",
        without_index.as_secs_f64() / with_index.as_secs_f64()
    );

    db.checkpoint().unwrap();
    drop(db);
    let _ = std::fs::remove_file(&small_path);
    let _ = std::fs::remove_file(wal_path_for(&small_path));
}

/// 无索引排序，预热后测量五次，包含 SQL 解析、执行与结果物化。
fn benchmark_sort() {
    let path = temp_path();
    let mut db = Database::open_with(&path, 2048, false).unwrap();
    db.execute_one("CREATE TABLE t (id INT, score INT, label TEXT)")
        .unwrap();
    db.execute_one("BEGIN").unwrap();
    for start in (0..100_000).step_by(1000) {
        let values: Vec<_> = (start..start + 1000)
            .map(|i| {
                let score = (i * 10037) % 997 + 1;
                format!("({i},{score},'row_{i:08}_abcde_fghij_klmno_pqrst')")
            })
            .collect();
        db.execute_one(&format!("INSERT INTO t VALUES {}", values.join(",")))
            .unwrap();
    }
    db.execute_one("COMMIT").unwrap();

    for (name, sql, expected) in [
        (
            "全量文本排序",
            "SELECT id FROM t ORDER BY label DESC",
            100_000,
        ),
        (
            "全量表达式排序",
            "SELECT id FROM t ORDER BY score * 3 + (id / 17) DESC, label ASC",
            100_000,
        ),
        ("LIMIT 10", "SELECT id FROM t ORDER BY id DESC LIMIT 10", 10),
        (
            "LIMIT 10000",
            "SELECT id FROM t ORDER BY id DESC LIMIT 10000",
            10_000,
        ),
        (
            "表达式 LIMIT 10000",
            "SELECT id FROM t ORDER BY score * 3 + (id / 17) DESC, label ASC LIMIT 10000",
            10_000,
        ),
    ] {
        assert_eq!(db.execute_one(sql).unwrap().rows.len(), expected);
        let mut times = Vec::with_capacity(5);
        for _ in 0..5 {
            let start = Instant::now();
            std::hint::black_box(db.execute_one(sql).unwrap());
            times.push(start.elapsed());
        }
        times.sort_unstable();
        println!("{name:24} {:.2} ms", times[2].as_secs_f64() * 1000.0);
    }
    db.close().unwrap();
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(wal_path_for(&path));
}

/// 建一个库、灌 `rows` 行，返回（路径, 句柄, 单事务写入耗时）。
fn load(rows: i64, frames: usize) -> (PathBuf, Database, Duration) {
    let path = temp_path();
    let mut db = Database::open_with(&path, frames, true).unwrap();
    db.execute("CREATE TABLE bench (id INT PRIMARY KEY, k INT, payload TEXT)")
        .unwrap();

    let payload = "x".repeat(48);
    let batch = 200i64;
    let t0 = Instant::now();
    db.execute("BEGIN").unwrap();
    for start in (0..rows).step_by(batch as usize) {
        let mut vals = Vec::with_capacity(batch as usize);
        for i in start..(start + batch).min(rows) {
            vals.push(format!("({i}, {}, '{payload}')", i % 1000));
        }
        db.execute(&format!("INSERT INTO bench VALUES {}", vals.join(",")))
            .unwrap();
    }
    db.execute("COMMIT").unwrap();
    let elapsed = t0.elapsed();
    (path, db, elapsed)
}

fn time_queries(db: &mut Database, sql: &str, want: usize, probes: i64) -> Duration {
    let t0 = Instant::now();
    for _ in 0..probes {
        let rs = db.execute(sql).unwrap();
        assert_eq!(rs[0].rows.len(), want, "范围查询行数不对: {sql}");
    }
    t0.elapsed() / probes as u32
}

fn report(name: &str, value: f64, unit: &str, floor: Option<(f64, bool)>) {
    // `floor` 的第二项表示「越大越好」
    let verdict = match floor {
        None => String::new(),
        Some((limit, higher_better)) => {
            let ok = if higher_better {
                value >= limit
            } else {
                value <= limit
            };
            let want = if higher_better {
                format!("≥ {limit:.0} {unit}")
            } else {
                format!("≤ {limit:.0} {unit}")
            };
            format!("  [{} {}]", if ok { "达标" } else { "未达标" }, want)
        }
    };
    let width = 40;
    println!("{name:<width$} {value:>12.0} {unit}{verdict}");
}

fn temp_path() -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!("minidb_bench_{}_{}.db", std::process::id(), nanos))
}
