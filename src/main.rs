//! CLI / REPL 入口。
//!
//! 支持：`minidb [db_path]`、SQL 语句、`.help`、`.info`、`.tables`、`.checkpoint`、`exit`。
//! 非交互模式（管道输入）下不打印提示符，便于脚本化测试。
//!
//! 单条语句出错**不会退出**：打印错误后继续读下一行（与 sqlite3 一致），
//! 否则一次手误就得重连。

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::PathBuf;

use minidb::common::config::Config;
use minidb::common::error::Result;
use minidb::database::{format_result, Database};
use minidb::db::Db;

fn main() {
    if let Err(err) = run() {
        eprintln!("错误: {err}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let mut cfg = Config::from_env()?;

    if let Some(arg) = std::env::args().nth(1) {
        if arg == "-h" || arg == "--help" {
            print_help();
            return Ok(());
        }
        cfg = cfg.with_db_path(PathBuf::from(arg));
    }

    let mut db = Database::open_with(&cfg.db_path, cfg.buffer_frames, cfg.sync_on_commit)?;

    println!(
        "MiniDB {}  (page=4096B, frames={}, db={})",
        minidb::VERSION,
        cfg.buffer_frames,
        db.db().path().display()
    );
    let rec = db.db().recovery();
    if rec.records > 0 {
        println!(
            "恢复完成: {} 条日志, 重放 {} 条, 跳过 {} 条, 截断 {} 字节, loser {:?}",
            rec.records, rec.redone, rec.skipped, rec.truncated_bytes, rec.losers
        );
    }

    let stdin = io::stdin();
    let interactive = stdin.is_terminal();
    let mut line = String::new();

    loop {
        if interactive {
            print!("minidb> ");
            let _ = io::stdout().flush();
        }

        line.clear();
        let read = stdin.lock().read_line(&mut line).unwrap_or(0);
        if read == 0 {
            if interactive {
                println!();
            }
            break;
        }

        let input = line.trim();
        if input.is_empty() {
            continue;
        }

        match input {
            "exit" | "quit" | ".exit" | ".quit" | "\\q" => break,
            ".help" | "\\h" => print_help(),
            ".info" => print_info(&db, &cfg),
            ".tables" => {
                let names = db.user_tables();
                if names.is_empty() {
                    println!("（没有用户表）");
                } else {
                    println!("{}", names.join("\n"));
                }
            }
            ".checkpoint" => match db.checkpoint() {
                Ok(()) => println!("checkpoint 完成"),
                Err(e) => println!("错误: {e}"),
            },
            sql => match db.execute_one(sql) {
                Ok(rs) => {
                    let text = format_result(&rs);
                    if !text.is_empty() {
                        println!("{text}");
                    }
                }
                Err(e) => println!("错误: {e}"),
            },
        }
    }

    db.close()?;
    Ok(())
}

fn print_help() {
    println!(
        "用法: minidb [db_path]\n\
         \n\
         命令:\n\
         \x20 .help        显示本帮助\n\
         \x20 .info        显示数据库状态（含 WAL 与恢复统计）\n\
         \x20 .tables      列出用户表\n\
         \x20 .checkpoint  刷脏页与元数据到磁盘\n\
         \x20 exit         退出（关闭前会 checkpoint）\n\
         \n\
         支持的 SQL（不区分大小写，语句以 ';' 结尾可多行）:\n\
         \x20 CREATE TABLE t (id INT PRIMARY KEY, name TEXT NOT NULL);\n\
         \x20 CREATE [UNIQUE] INDEX i ON t (a, b);\n\
         \x20 DROP TABLE t;  DROP INDEX i;\n\
         \x20 INSERT INTO t VALUES (...), (...);  INSERT INTO t (a, b) VALUES (...);\n\
         \x20 SELECT ... FROM t [JOIN s ON ...] [WHERE ...] [ORDER BY ...] [LIMIT n] [OFFSET m];\n\
         \x20 UPDATE t SET a = ... [WHERE ...];  DELETE FROM t [WHERE ...];\n\
         \x20 EXPLAIN <select|insert|update|delete>;\n\
         \x20 BEGIN;  COMMIT;  ROLLBACK;\n\
         \x20 VACUUM [t];  压缩堆表页、回收死版本（不能在事务内）\n\
         类型: INT / REAL / TEXT / BOOL；函数: COUNT(*)；运算符: = <> < <= > >= + - * / AND OR NOT IS NULL\n\
         \n\
         环境变量:\n\
         \x20 MINIDB_DB              数据库文件路径（默认 ./minidb.db）\n\
         \x20 MINIDB_BUFFER_FRAMES   buffer pool 帧数（默认 256，最少 8）\n\
         \x20 MINIDB_SYNC            设为 0 关闭提交时 fsync（仅限测试）\n\
         \n\
         当前进度: M0–M11（页/文件层、buffer pool、堆表、WAL 与 redo 恢复、B+Tree、SQL 前端、\n\
         事务与 MVCC/undo、最左前缀与范围索引扫描、流式扫描与 LIMIT/COUNT 早停、\n\
         VACUUM 物理回收、投影裁剪、WAL 检查点回收与整库排他锁、README 与 CI）。\n\
         事务语义: 任何语句失败都会整事务回滚（Postgres 语义）；ROLLBACK 真正撤销写入；\n\
         未提交的事务在崩溃或退出后自动丢弃；DDL 不能在显式事务里执行。"
    );
}

fn print_info(db: &Database, cfg: &Config) {
    let db_handle: &Db = db.db();
    let meta = db_handle.meta();
    println!("db path      : {}", db_handle.path().display());
    println!("wal path     : {}", db_handle.wal_path().display());
    println!("page size    : 4096 B");
    println!("page count   : {}", meta.page_count);
    println!("free list    : {}", meta.free_list_head);
    println!("catalog root : {}", meta.catalog_root);
    println!("next txn id  : {}", meta.next_txn_id);
    println!("next ts      : {}", meta.next_ts);
    println!("meta lsn     : {}", meta.meta_lsn);
    println!("buffer frames: {}", cfg.buffer_frames);

    let tables = db.catalog().tables().len();
    let indexes = db.catalog().indexes().len();
    println!("tables       : {tables}（含 3 张系统表）");
    println!("indexes      : {indexes}");

    if let Some(stats) = db_handle.wal_stats() {
        let next = db_handle
            .wal_next_lsn()
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".to_string());
        println!(
            "wal          : next_lsn={next} appends={} flushes={} bytes={} commits={}",
            stats.appends, stats.flushes, stats.bytes_written, stats.commits
        );
    } else {
        println!("wal          : 未启用");
    }

    let pool = db_handle.stats();
    println!(
        "buffer pool  : hits={} misses={} evictions={} writes={}",
        pool.hits, pool.misses, pool.evictions, pool.writes
    );

    let rec = db_handle.recovery();
    println!(
        "last recovery: records={} redone={} skipped={} truncated={}B losers={:?}",
        rec.records, rec.redone, rec.skipped, rec.truncated_bytes, rec.losers
    );
}
