//! 模糊测试：随机字节流喂给词法/语法分析器，只允许两种结果——
//! `Ok(...)` 或 `Err(DbError::Parse/Unsupported)`，**不允许 panic**。
//!
//! 为什么值得单独立一个文件：parser 是唯一直接面对「用户输入」的组件，
//! 一个 `unwrap()` 就意味着一个能被空输入打挂的数据库。这里不追求覆盖率，
//! 只守住「不崩」这条底线；语义正确性由 `sql_basic.rs` 与单元测试负责。

use minidb::common::error::DbError;
use minidb::sql::parser::{parse_one, parse_sql};

/// 极简 LCG（数值来自 Numerical Recipes），避免引入 rand 依赖（ADR 6）。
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

    fn below(&mut self, n: usize) -> usize {
        if n == 0 {
            0
        } else {
            (self.next() % n as u64) as usize
        }
    }
}

const ALPHABET: &[u8] =
    b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_ ,()*;'=<>+-/.!\n\t";

const CORPUS: &[&str] = &[
    "SELECT * FROM t",
    "SELECT a, b AS c FROM t JOIN s ON t.id = s.id WHERE a > 1 ORDER BY a DESC LIMIT 3 OFFSET 1",
    "INSERT INTO t (a, b) VALUES (1, 'x'), (2, 'y')",
    "UPDATE t SET a = a + 1 WHERE b IS NOT NULL",
    "DELETE FROM t WHERE a <> 1 AND NOT b",
    "CREATE TABLE t (id INT PRIMARY KEY, name TEXT NOT NULL, r REAL, f BOOL)",
    "CREATE UNIQUE INDEX i ON t (a, b)",
    "DROP TABLE t",
    "EXPLAIN SELECT count(*) FROM t",
    "BEGIN; COMMIT; ROLLBACK;",
];

fn check(src: &str) {
    // 任何返回的错误都必须是「用户错误」，不能是 Internal/Corruption
    if let Err(e) = parse_sql(src) {
        match e {
            DbError::Parse { .. } | DbError::Unsupported(_) => {}
            other => panic!("解析 {src:?} 时出现了不该有的错误: {other:?}"),
        }
    }
    if let Err(e) = parse_one(src) {
        assert!(
            matches!(e, DbError::Parse { .. } | DbError::Unsupported(_)),
            "parse_one({src:?}) 返回 {e:?}"
        );
    }
}

#[test]
fn random_byte_strings_never_panic() {
    let mut rng = Rng::new(0xC0FFEE);
    for _ in 0..3000 {
        let len = rng.below(64);
        let s: String = (0..len)
            .map(|_| ALPHABET[rng.below(ALPHABET.len())] as char)
            .collect();
        check(&s);
    }
}

#[test]
fn arbitrary_unicode_never_panics() {
    let mut rng = Rng::new(0xDEADBEEF);
    for _ in 0..1500 {
        let len = rng.below(24);
        let s: String = (0..len)
            .map(|_| {
                // 覆盖 ASCII、CJK、代理区之外的码位与组合符
                let cp = match rng.below(4) {
                    0 => rng.below(0x80) as u32,
                    1 => 0x4E00 + rng.below(0x1000) as u32,
                    2 => 0x1F600 + rng.below(0x40) as u32,
                    _ => 0x300 + rng.below(0x40) as u32,
                };
                char::from_u32(cp).unwrap_or('?')
            })
            .collect();
        check(&s);
    }
}

#[test]
fn mutated_valid_sql_never_panics() {
    let mut rng = Rng::new(42);
    for _ in 0..3000 {
        let base = CORPUS[rng.below(CORPUS.len())];
        let mut chars: Vec<char> = base.chars().collect();
        match rng.below(3) {
            0 if !chars.is_empty() => {
                let i = rng.below(chars.len());
                chars.remove(i);
            }
            1 => {
                let i = rng.below(chars.len() + 1);
                chars.insert(i, ALPHABET[rng.below(ALPHABET.len())] as char);
            }
            _ if !chars.is_empty() => {
                let i = rng.below(chars.len());
                chars[i] = ALPHABET[rng.below(ALPHABET.len())] as char;
            }
            _ => {}
        }
        let s: String = chars.into_iter().collect();
        check(&s);
    }
}

#[test]
fn truncations_of_valid_sql_never_panic() {
    for base in CORPUS {
        let chars: Vec<char> = base.chars().collect();
        for cut in 0..=chars.len() {
            let s: String = chars[..cut].iter().collect();
            check(&s);
        }
    }
}

#[test]
fn pathological_inputs_are_bounded() {
    // 深层嵌套括号：递归下降会吃掉栈，这里只验证它不会 panic 或无限循环
    let deep = format!("SELECT {}1{}", "(".repeat(100), ")".repeat(100));
    check(&deep);
    // 超长标识符与超长字符串
    check(&format!("SELECT {} FROM t", "a".repeat(5000)));
    check(&format!("SELECT '{}'", "x".repeat(10000)));
    // 只有注释
    check("-- 只有注释\n");
    // 未闭合的引号/括号
    check("SELECT 'abc");
    check("SELECT (1");
}

#[test]
fn errors_carry_a_position_in_range() {
    let src = "SELECT * FROM";
    let err = parse_sql(src).unwrap_err();
    match err {
        DbError::Parse { line, col, .. } => {
            assert_eq!(line, 1);
            assert!(col >= 1 && col <= src.len() + 1, "列号越界: {col}");
        }
        other => panic!("{other:?}"),
    }
}
