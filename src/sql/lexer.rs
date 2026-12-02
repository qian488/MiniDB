//! 手写词法扫描器（DESIGN §8.1）。
//!
//! 刻意不引正则/词法生成器：SQL 的词法边界非常简单，手写 300 行比配置一个
//! 生成器更容易调试，也符合 ADR 6「核心组件自己写」的约定。
//!
//! 关键字**不单独归类**：一律产出 `Tok::Ident`，由 parser 用大小写不敏感的
//! `peek_kw` / `eat_kw` 判断。好处是错误信息里保留用户原始拼写，
//! 代价是表名不能叫 `select`（已在文档里写明）。
//!
//! 标识符允许非 ASCII 字母：`SELECT name AS 姓名 FROM 员工` 能用中文命名。
//! 判定用 `char::is_alphabetic` / `is_alphanumeric`（Unicode 感知），
//! 但**不允许**在标识符中间出现空格或全角标点——那些必须靠引号（目前不支持）或下划线。

use crate::common::error::{DbError, Result};

#[derive(Clone, Debug, PartialEq)]
pub enum Tok {
    Ident(String),
    /// 整数常量。超出 i64 时报 `Parse`，不做静默截断。
    Int(i64),
    Real(f64),
    Str(String),
    /// 运算符与标点，取自固定集合。
    Sym(&'static str),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Token {
    pub tok: Tok,
    /// 1 基行号（相对于整段输入）。
    pub line: usize,
    /// 1 基列号。
    pub col: usize,
}

impl Token {
    pub fn is_kw(&self, kw: &str) -> bool {
        matches!(&self.tok, Tok::Ident(s) if s.eq_ignore_ascii_case(kw))
    }

    pub fn is_sym(&self, sym: &str) -> bool {
        matches!(&self.tok, Tok::Sym(s) if *s == sym)
    }

    /// 供错误信息使用：把 token 还原成人能读的片段。
    pub fn describe(&self) -> String {
        match &self.tok {
            Tok::Ident(s) => s.clone(),
            Tok::Int(v) => v.to_string(),
            Tok::Real(v) => v.to_string(),
            Tok::Str(s) => format!("'{s}'"),
            Tok::Sym(s) => (*s).to_string(),
        }
    }
}

/// 双字符运算符必须先于单字符匹配，否则 `<=` 会被拆成 `<` 和 `=`。
const TWO_CHAR_SYMS: [&str; 3] = ["<=", ">=", "<>"];

fn one_char_sym(c: char) -> Option<&'static str> {
    match c {
        '=' => Some("="),
        '<' => Some("<"),
        '>' => Some(">"),
        '+' => Some("+"),
        '-' => Some("-"),
        '*' => Some("*"),
        '/' => Some("/"),
        ',' => Some(","),
        '(' => Some("("),
        ')' => Some(")"),
        '.' => Some("."),
        ';' => Some(";"),
        _ => None,
    }
}

pub fn tokenize(src: &str) -> Result<Vec<Token>> {
    let chars: Vec<char> = src.chars().collect();
    let mut out = Vec::new();
    let mut i = 0usize;
    let mut line = 1usize;
    let mut col = 1usize;

    // 推进一个字符并维护行列号；换行只在 '\n' 上触发。
    macro_rules! bump {
        () => {{
            if chars[i] == '\n' {
                line += 1;
                col = 1;
            } else {
                col += 1;
            }
            i += 1;
        }};
    }

    while i < chars.len() {
        let c = chars[i];

        if c.is_whitespace() {
            bump!();
            continue;
        }

        // `--` 到行尾的注释
        if c == '-' && i + 1 < chars.len() && chars[i + 1] == '-' {
            while i < chars.len() && chars[i] != '\n' {
                bump!();
            }
            continue;
        }

        // 标识符 / 关键字（允许非 ASCII 字母，见文件头注释）
        if c.is_alphabetic() || c == '_' {
            let (start_line, start_col) = (line, col);
            let mut s = String::new();
            while i < chars.len() && (chars[i].is_alphanumeric() || chars[i] == '_') {
                s.push(chars[i]);
                bump!();
            }
            out.push(Token {
                tok: Tok::Ident(s),
                line: start_line,
                col: start_col,
            });
            continue;
        }

        // 数字：整数或 `1.5` / `1.` / `.5`。指数形式暂不支持（会报语法错误而非静默错值）。
        if c.is_ascii_digit() || (c == '.' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit()) {
            let (start_line, start_col) = (line, col);
            let mut s = String::new();
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                s.push(chars[i]);
                bump!();
            }
            let tok = if s.contains('.') {
                match s.parse::<f64>() {
                    Ok(v) if v.is_finite() => Tok::Real(v),
                    _ => {
                        return Err(parse_err(start_line, start_col, "非法的浮点常量"))
                    }
                }
            } else {
                match s.parse::<i64>() {
                    Ok(v) => Tok::Int(v),
                    Err(_) => {
                        return Err(parse_err(
                            start_line,
                            start_col,
                            "整数常量超出 i64 范围",
                        ))
                    }
                }
            };
            out.push(Token {
                tok,
                line: start_line,
                col: start_col,
            });
            continue;
        }

        // 字符串：单引号，内部 `''` 表示一个单引号
        if c == '\'' {
            let (start_line, start_col) = (line, col);
            bump!();
            let mut s = String::new();
            let mut closed = false;
            while i < chars.len() {
                if chars[i] == '\'' {
                    if i + 1 < chars.len() && chars[i + 1] == '\'' {
                        s.push('\'');
                        bump!();
                        bump!();
                        continue;
                    }
                    bump!();
                    closed = true;
                    break;
                }
                s.push(chars[i]);
                bump!();
            }
            if !closed {
                return Err(parse_err(start_line, start_col, "字符串缺少右引号"));
            }
            out.push(Token {
                tok: Tok::Str(s),
                line: start_line,
                col: start_col,
            });
            continue;
        }

        // 双字符运算符
        if i + 1 < chars.len() {
            let two: String = chars[i..i + 2].iter().collect();
            if let Some(sym) = TWO_CHAR_SYMS.iter().find(|s| **s == two) {
                let (start_line, start_col) = (line, col);
                bump!();
                bump!();
                out.push(Token {
                    tok: Tok::Sym(sym),
                    line: start_line,
                    col: start_col,
                });
                continue;
            }
        }

        // `<>` 也接受 `!=`
        if c == '!' {
            if i + 1 < chars.len() && chars[i + 1] == '=' {
                let (start_line, start_col) = (line, col);
                bump!();
                bump!();
                out.push(Token {
                    tok: Tok::Sym("<>"),
                    line: start_line,
                    col: start_col,
                });
                continue;
            }
            return Err(parse_err(line, col, "不认识的字符 '!'"));
        }

        if let Some(sym) = one_char_sym(c) {
            let (start_line, start_col) = (line, col);
            bump!();
            out.push(Token {
                tok: Tok::Sym(sym),
                line: start_line,
                col: start_col,
            });
            continue;
        }

        return Err(parse_err(line, col, &format!("不认识的字符 '{c}'")));
    }

    Ok(out)
}

fn parse_err(line: usize, col: usize, msg: &str) -> DbError {
    DbError::Parse {
        line,
        col,
        msg: msg.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(src: &str) -> Vec<Tok> {
        tokenize(src).unwrap().into_iter().map(|t| t.tok).collect()
    }

    #[test]
    fn splits_keywords_idents_and_punct() {
        assert_eq!(
            toks("SELECT a, b2 FROM t;"),
            vec![
                Tok::Ident("SELECT".into()),
                Tok::Ident("a".into()),
                Tok::Sym(","),
                Tok::Ident("b2".into()),
                Tok::Ident("FROM".into()),
                Tok::Ident("t".into()),
                Tok::Sym(";"),
            ]
        );
    }

    #[test]
    fn numbers_and_strings() {
        assert_eq!(
            toks("1 2.5 .5 'it''s'"),
            vec![
                Tok::Int(1),
                Tok::Real(2.5),
                Tok::Real(0.5),
                Tok::Str("it's".into()),
            ]
        );
    }

    #[test]
    fn multi_char_operators_win_over_single() {
        assert_eq!(
            toks("a<=b >= c <> d != e"),
            vec![
                Tok::Ident("a".into()),
                Tok::Sym("<="),
                Tok::Ident("b".into()),
                Tok::Sym(">="),
                Tok::Ident("c".into()),
                Tok::Sym("<>"),
                Tok::Ident("d".into()),
                Tok::Sym("<>"),
                Tok::Ident("e".into()),
            ]
        );
    }

    #[test]
    fn comments_are_skipped() {
        assert_eq!(
            toks("1 -- 注释\n2"),
            vec![Tok::Int(1), Tok::Int(2)]
        );
    }

    #[test]
    fn errors_carry_position() {
        let err = tokenize("select 'abc").unwrap_err();
        match err {
            DbError::Parse { line, col, .. } => {
                assert_eq!((line, col), (1, 8));
            }
            other => panic!("期望 Parse，得到 {other:?}"),
        }
    }

    #[test]
    fn huge_integer_is_rejected() {
        assert!(tokenize("99999999999999999999999").is_err());
    }

    #[test]
    fn unicode_identifiers_are_allowed() {
        assert_eq!(
            toks("SELECT 姓名 FROM 员工"),
            vec![
                Tok::Ident("SELECT".into()),
                Tok::Ident("姓名".into()),
                Tok::Ident("FROM".into()),
                Tok::Ident("员工".into()),
            ]
        );
    }

    #[test]
    fn trailing_dot_number() {
        assert_eq!(toks("1."), vec![Tok::Real(1.0)]);
    }
}
