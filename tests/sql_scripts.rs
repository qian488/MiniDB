//! SQL 脚本快照测试（DESIGN §1.3 判据 1、§11「集成」层）。
//!
//! 每个 `tests/sql/*.sql` 逐条执行，把「表格 / notice / 错误信息」渲染成文本，
//! 与同名 `.expected` 逐字节比较。与 Rust 端到端测试互补：
//!
//! - Rust 测试擅长断言具体值，但看不出「整体输出长什么样」；
//! - 快照测试能钉住输出格式本身（列宽、NULL 写法、错误文案），改动一眼可见。
//!
//! 重新生成期望文件：`MINIDB_BLESS=1 cargo test --test sql_scripts`
//!（生成后必须人工读一遍 diff，否则快照就退化成「记录 bug」）。

use minidb::database::{format_result, Database};
use minidb::sql::parser::parse_one;
use std::path::{Path, PathBuf};

/// 按 `;` 切分语句，跳过字符串字面量与 `--` 注释里的分号。
///
/// 为什么不用 `parse_sql` 整段解析：一段脚本里只要有一条语法错误，整段就失败，
/// 后面正确的语句也没机会跑——而 REPL 的行为是「错一条、继续下一条」。
/// 脚本快照要复现的是 REPL 的行为。
fn split_statements(sql: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = sql.chars().peekable();
    let mut in_line_comment = false;
    while let Some(c) = chars.next() {
        if in_line_comment {
            if c == '\n' {
                in_line_comment = false;
                cur.push(c);
            }
            continue;
        }
        if c == '-' && chars.peek() == Some(&'-') {
            in_line_comment = true;
            continue;
        }
        if c == '\'' {
            cur.push(c);
            // 字符串内部：`''` 是转义，直接照搬
            while let Some(d) = chars.next() {
                cur.push(d);
                if d == '\'' {
                    if chars.peek() == Some(&'\'') {
                        cur.push(chars.next().unwrap());
                        continue;
                    }
                    break;
                }
            }
            continue;
        }
        if c == ';' {
            if !cur.trim().is_empty() {
                out.push(cur.trim().to_string());
            }
            cur.clear();
            continue;
        }
        cur.push(c);
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

fn script_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/sql")
}

fn run_script(path: &Path) -> String {
    let sql = std::fs::read_to_string(path).unwrap();
    let chunks = split_statements(&sql);
    assert!(!chunks.is_empty(), "{} 里没有语句", path.display());

    let db_path = std::env::temp_dir().join(format!(
        "minidb_script_{}_{}.db",
        std::process::id(),
        path.file_stem().unwrap().to_string_lossy()
    ));
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(minidb::db::wal_path_for(&db_path));

    let mut db = Database::open(&db_path).unwrap();
    let mut out = Vec::new();
    for chunk in &chunks {
        // 与 REPL 行为一致：解析失败或执行失败都只打印错误，继续下一条
        match parse_one(chunk) {
            Ok(stmt) => match db.execute_stmt(&stmt) {
                Ok(rs) => {
                    let text = format_result(&rs);
                    if !text.is_empty() {
                        out.push(text);
                    }
                }
                Err(e) => out.push(format!("错误: {e}")),
            },
            Err(e) => out.push(format!("错误: {e}")),
        }
    }
    let _ = db.close();
    let _ = std::fs::remove_file(&db_path);
    let _ = std::fs::remove_file(minidb::db::wal_path_for(&db_path));
    stabilize_txn_ids(&out.join("\n"))
}

/// 把 `事务 7` 里的绝对事务号换成「第几次见到它」的序号（`事务 #1`、`事务 #2`）。
///
/// 事务号是内部单调计数器，谁在它前面跑过几条语句就能改变它：M7 把只读语句从
/// 自动提交里摘出来之后，脚本里同一条 BEGIN 拿到的事务号从 7 变成 5，快照全红，
/// 但**语义一个字都没变**。快照要钉的是「BEGIN 与 COMMIT 说的是同一个事务」，
/// 而不是「它恰好是第 7 号」。换成序号后，这类无关改动不会再制造假失败。
fn stabilize_txn_ids(text: &str) -> String {
    let mut seen: Vec<String> = Vec::new();
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        // 找 "事务 " 后紧跟的数字串
        if text[i..].starts_with("事务 ") {
            let start = i + "事务 ".len();
            let end = bytes[start..]
                .iter()
                .position(|b| !b.is_ascii_digit())
                .map(|p| start + p);
            if let Some(end) = end {
                let id = &text[start..end];
                let label = match seen.iter().position(|s| s == id) {
                    Some(n) => n + 1,
                    None => {
                        seen.push(id.to_string());
                        seen.len()
                    }
                };
                out.push_str(&format!("事务 #{label}"));
                i = end;
                continue;
            }
        }
        // 按字符推进，避免把一个多字节字符切断
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

#[test]
fn sql_scripts_match_expected_snapshots() {
    let dir = script_dir();
    let mut scripts: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap_or_else(|e| panic!("读不到 {}: {e}", dir.display()))
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().map(|x| x == "sql").unwrap_or(false))
        .collect();
    scripts.sort();
    assert!(!scripts.is_empty(), "{} 下没有 .sql 脚本", dir.display());

    let bless = std::env::var("MINIDB_BLESS").is_ok();
    let mut failures = Vec::new();

    for script in scripts {
        let actual = run_script(&script);
        let expected_path = script.with_extension("expected");
        if bless {
            std::fs::write(&expected_path, &actual).unwrap();
            continue;
        }
        let expected = std::fs::read_to_string(&expected_path)
            .unwrap_or_else(|e| panic!("缺少 {}: {e}", expected_path.display()));
        if expected.trim_end() != actual.trim_end() {
            failures.push(format!(
                "{} 输出不一致\n--- 期望 ---\n{expected}\n--- 实际 ---\n{actual}",
                script.file_name().unwrap().to_string_lossy()
            ));
        }
    }

    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}
