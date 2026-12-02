//! SQL 前端：词法 → 语法树 →（绑定/执行在 `crate::exec`）。

pub mod ast;
pub mod lexer;
pub mod parser;

pub use ast::Stmt;
pub use parser::{parse_one, parse_sql};
