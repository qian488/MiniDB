//! 递归下降 parser + Pratt 表达式解析（DESIGN §8.2）。
//!
//! 结构：每个非终结符一个函数，函数名 = 产生式名；表达式的二元运算符用
//! 「优先级爬升」处理（`parse_binary(min_prec)`），避免为每一级写一个函数。
//!
//! 所有失败都返回 `DbError::Parse { line, col, msg }`，绝不 panic——
//! 随机字节流喂进来必须能安全走完（`tests/fuzz_parser.rs` 守着这一条）。

use crate::common::error::{DbError, Result};
use crate::record::schema::DataType;
use crate::sql::ast::*;
use crate::sql::lexer::{tokenize, Tok, Token};

pub fn parse_sql(src: &str) -> Result<Vec<Stmt>> {
    let toks = tokenize(src)?;
    let mut p = Parser { toks, pos: 0 };
    let mut out = Vec::new();
    loop {
        while p.eat_sym(";") {}
        if p.at_end() {
            break;
        }
        out.push(p.statement()?);
        if !p.at_end() && !p.peek_is_sym(";") {
            return Err(p.err("语句之间缺少 ';'"));
        }
    }
    Ok(out)
}

/// 解析单条语句（多余内容视为错误），供单元测试与 REPL 单行输入使用。
pub fn parse_one(src: &str) -> Result<Stmt> {
    let mut v = parse_sql(src)?;
    match v.len() {
        1 => Ok(v.remove(0)),
        0 => Err(DbError::Parse {
            line: 1,
            col: 1,
            msg: "空语句".into(),
        }),
        n => Err(DbError::Unsupported(format!(
            "一次只能执行一条语句，收到 {n} 条"
        ))),
    }
}

/// 紧跟表名之后、属于语句结构而不是别名的关键字。
fn is_table_trailing_keyword(id: &str) -> bool {
    const KEYWORDS: [&str; 18] = [
        "WHERE", "JOIN", "INNER", "CROSS", "LEFT", "RIGHT", "FULL", "ON", "ORDER", "LIMIT",
        "OFFSET", "GROUP", "HAVING", "UNION", "AS", "SET", "VALUES", "AND",
    ];
    KEYWORDS.iter().any(|k| id.eq_ignore_ascii_case(k))
}

const NOT_PRECEDENCE: u8 = 3;
const COMPARISON_PRECEDENCE: u8 = 4;
const SIGN_PRECEDENCE: u8 = 7;
// 绑定、求值和销毁表达式树也会递归，因此同时限制嵌套和左结合运算链。
const MAX_EXPR_STEPS: usize = 256;

struct Parser {
    toks: Vec<Token>,
    pos: usize,
}

impl Parser {
    // ---------- 词法辅助 ----------

    fn at_end(&self) -> bool {
        self.pos >= self.toks.len()
    }

    fn peek(&self) -> Option<&Token> {
        self.toks.get(self.pos)
    }

    fn peek_is_kw(&self, kw: &str) -> bool {
        self.peek().map(|t| t.is_kw(kw)).unwrap_or(false)
    }

    fn peek_is_sym(&self, sym: &str) -> bool {
        self.peek().map(|t| t.is_sym(sym)).unwrap_or(false)
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.peek_is_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn eat_sym(&mut self, sym: &str) -> bool {
        if self.peek_is_sym(sym) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(self.err(&format!("期望关键字 {kw}")))
        }
    }

    fn expect_sym(&mut self, sym: &str) -> Result<()> {
        if self.eat_sym(sym) {
            Ok(())
        } else {
            Err(self.err(&format!("期望 '{sym}'")))
        }
    }

    /// 位置信息取自「当前未消费的 token」；到结尾时回退到最后一个 token。
    fn err(&self, msg: &str) -> DbError {
        let (line, col) = match self.peek() {
            Some(t) => (t.line, t.col),
            None => self
                .toks
                .last()
                .map(|t| (t.line, t.col + t.describe().chars().count()))
                .unwrap_or((1, 1)),
        };
        DbError::Parse {
            line,
            col,
            msg: msg.to_string(),
        }
    }

    fn ident(&mut self) -> Result<String> {
        match self.peek().map(|t| t.tok.clone()) {
            Some(Tok::Ident(s)) => {
                self.pos += 1;
                Ok(s)
            }
            _ => Err(self.err("期望标识符")),
        }
    }

    fn peek_ident(&self) -> Option<String> {
        match self.peek().map(|t| t.tok.clone()) {
            Some(Tok::Ident(s)) => Some(s),
            _ => None,
        }
    }

    fn int_literal(&mut self) -> Result<i64> {
        match self.peek().map(|t| t.tok.clone()) {
            Some(Tok::Int(v)) => {
                self.pos += 1;
                Ok(v)
            }
            _ => Err(self.err("期望整数")),
        }
    }

    // ---------- 语句 ----------

    fn statement(&mut self) -> Result<Stmt> {
        let kw = match self.peek_ident() {
            Some(s) => s.to_ascii_uppercase(),
            None => return Err(self.err("期望语句起始关键字")),
        };
        match kw.as_str() {
            "CREATE" => self.create(),
            "VACUUM" => {
                self.pos += 1;
                // 表名可选：不带就是全库
                let table = if self.peek_ident().is_some() {
                    Some(self.ident()?)
                } else {
                    None
                };
                Ok(Stmt::Vacuum { table })
            }
            "DROP" => self.drop_stmt(),
            "INSERT" => self.insert(),
            "SELECT" => Ok(Stmt::Select(Box::new(self.select()?))),
            "UPDATE" => self.update(),
            "DELETE" => self.delete(),
            "EXPLAIN" => {
                self.pos += 1;
                if self.peek_is_kw("EXPLAIN") {
                    return Err(self.err("EXPLAIN 不支持嵌套"));
                }
                let inner = self.statement()?;
                match inner {
                    Stmt::Select(_)
                    | Stmt::Update { .. }
                    | Stmt::Delete { .. }
                    | Stmt::Insert { .. } => Ok(Stmt::Explain(Box::new(inner))),
                    other => Err(self.err(&format!("EXPLAIN 不支持 {} 语句", other.name()))),
                }
            }
            "BEGIN" => {
                self.pos += 1;
                self.eat_kw("TRANSACTION");
                Ok(Stmt::Begin)
            }
            "COMMIT" | "END" => {
                self.pos += 1;
                self.eat_kw("TRANSACTION");
                Ok(Stmt::Commit)
            }
            "ROLLBACK" => {
                self.pos += 1;
                self.eat_kw("TRANSACTION");
                Ok(Stmt::Rollback)
            }
            other => Err(self.err(&format!("不支持的语句: {other}"))),
        }
    }

    fn create(&mut self) -> Result<Stmt> {
        self.expect_kw("CREATE")?;
        if self.eat_kw("TABLE") {
            let name = self.ident()?;
            self.expect_sym("(")?;
            let mut columns = Vec::new();
            loop {
                columns.push(self.column_def()?);
                if !self.eat_sym(",") {
                    break;
                }
            }
            self.expect_sym(")")?;
            return Ok(Stmt::CreateTable { name, columns });
        }
        let unique = self.eat_kw("UNIQUE");
        self.expect_kw("INDEX")?;
        let name = self.ident()?;
        self.expect_kw("ON")?;
        let table = self.ident()?;
        self.expect_sym("(")?;
        let mut columns = vec![self.ident()?];
        while self.eat_sym(",") {
            columns.push(self.ident()?);
        }
        self.expect_sym(")")?;
        Ok(Stmt::CreateIndex {
            name,
            table,
            columns,
            unique,
        })
    }

    fn column_def(&mut self) -> Result<ColumnDef> {
        let name = self.ident()?;
        let ty = self.data_type()?;
        let mut primary_key = false;
        let mut not_null = false;
        loop {
            if self.eat_kw("PRIMARY") {
                self.expect_kw("KEY")?;
                primary_key = true;
            } else if self.eat_kw("NOT") {
                self.expect_kw("NULL")?;
                not_null = true;
            } else if self.eat_kw("NULL") {
                // 显式可空：默认就是可空，接受但不起作用
            } else {
                break;
            }
        }
        if primary_key {
            not_null = true;
        }
        Ok(ColumnDef {
            name,
            ty,
            primary_key,
            not_null,
        })
    }

    fn data_type(&mut self) -> Result<DataType> {
        let name = self.peek_ident().ok_or_else(|| self.err("期望列类型"))?;
        let ty = match name.to_ascii_uppercase().as_str() {
            "INT" | "INTEGER" => DataType::Int,
            "REAL" | "DOUBLE" | "FLOAT" => DataType::Real,
            "TEXT" | "STRING" | "VARCHAR" => DataType::Text,
            "BOOL" | "BOOLEAN" => DataType::Bool,
            other => return Err(self.err(&format!("未知类型 {other}"))),
        };
        self.pos += 1;
        Ok(ty)
    }

    fn drop_stmt(&mut self) -> Result<Stmt> {
        self.expect_kw("DROP")?;
        if self.eat_kw("INDEX") {
            let name = self.ident()?;
            return Ok(Stmt::DropIndex { name });
        }
        self.expect_kw("TABLE")?;
        let name = self.ident()?;
        Ok(Stmt::DropTable { name })
    }

    fn insert(&mut self) -> Result<Stmt> {
        self.expect_kw("INSERT")?;
        self.expect_kw("INTO")?;
        let table = self.ident()?;
        let mut columns = None;
        if self.eat_sym("(") {
            let mut cols = vec![self.ident()?];
            while self.eat_sym(",") {
                cols.push(self.ident()?);
            }
            self.expect_sym(")")?;
            columns = Some(cols);
        }
        self.expect_kw("VALUES")?;
        let mut rows = Vec::new();
        loop {
            self.expect_sym("(")?;
            let mut vals = vec![self.expr()?];
            while self.eat_sym(",") {
                vals.push(self.expr()?);
            }
            self.expect_sym(")")?;
            rows.push(vals);
            if !self.eat_sym(",") {
                break;
            }
        }
        Ok(Stmt::Insert {
            table,
            columns,
            rows,
        })
    }

    fn update(&mut self) -> Result<Stmt> {
        self.expect_kw("UPDATE")?;
        let table = self.ident()?;
        self.expect_kw("SET")?;
        let mut assigns = Vec::new();
        loop {
            let col = self.ident()?;
            self.expect_sym("=")?;
            let expr = self.expr()?;
            assigns.push((col, expr));
            if !self.eat_sym(",") {
                break;
            }
        }
        let filter = if self.eat_kw("WHERE") {
            Some(self.expr()?)
        } else {
            None
        };
        Ok(Stmt::Update {
            table,
            assigns,
            filter,
        })
    }

    fn delete(&mut self) -> Result<Stmt> {
        self.expect_kw("DELETE")?;
        self.expect_kw("FROM")?;
        let table = self.ident()?;
        let filter = if self.eat_kw("WHERE") {
            Some(self.expr()?)
        } else {
            None
        };
        Ok(Stmt::Delete { table, filter })
    }

    fn select(&mut self) -> Result<Select> {
        self.expect_kw("SELECT")?;

        // DISTINCT / 聚合以外的修饰词一律明确拒绝，避免「静默忽略」。
        if self.peek_is_kw("DISTINCT") {
            return Err(self.err("暂不支持 DISTINCT"));
        }

        let items = if self.eat_sym("*") {
            SelectItems::Star
        } else {
            let mut list = Vec::new();
            loop {
                let expr = self.expr()?;
                let alias = if self.eat_kw("AS") {
                    Some(self.ident()?)
                } else {
                    None
                };
                list.push(SelectItem { expr, alias });
                if !self.eat_sym(",") {
                    break;
                }
            }
            SelectItems::List(list)
        };

        let mut from = Vec::new();
        if self.eat_kw("FROM") {
            from.push(self.parse_from_item()?);
            while self.eat_sym(",") {
                from.push(self.parse_from_item()?);
            }
        }

        let filter = if self.eat_kw("WHERE") {
            Some(self.expr()?)
        } else {
            None
        };

        let mut order_by = Vec::new();
        if self.eat_kw("ORDER") {
            self.expect_kw("BY")?;
            loop {
                let expr = self.expr()?;
                let asc = if self.eat_kw("ASC") {
                    true
                } else {
                    !self.eat_kw("DESC")
                };
                order_by.push(OrderKey { expr, asc });
                if !self.eat_sym(",") {
                    break;
                }
            }
        }

        let mut limit = None;
        let mut offset = None;
        if self.eat_kw("LIMIT") {
            let v = self.int_literal()?;
            if v < 0 {
                return Err(self.err("LIMIT 不能为负数"));
            }
            limit = Some(v);
        }
        // OFFSET 可以单独出现（Postgres 语义）：`OFFSET 10` 等价于
        // 「跳过 10 行、不限条数」。MySQL 要求 LIMIT 在前，本库跟 Postgres 走。
        if self.eat_kw("OFFSET") {
            let o = self.int_literal()?;
            if o < 0 {
                return Err(self.err("OFFSET 不能为负数"));
            }
            offset = Some(o);
        }

        Ok(Select {
            items,
            from,
            filter,
            order_by,
            limit,
            offset,
        })
    }

    fn parse_from_item(&mut self) -> Result<FromItem> {
        let base = self.table_ref()?;
        let mut joins = Vec::new();
        loop {
            if self.eat_sym(",") {
                // 逗号连接在 select() 里处理；这里只在 JOIN 链内部遇到逗号时停下
                self.pos -= 1;
                break;
            }
            let kind = if self.eat_kw("JOIN") {
                JoinKind::Inner
            } else if self.peek_is_kw("INNER") {
                self.pos += 1;
                self.expect_kw("JOIN")?;
                JoinKind::Inner
            } else if self.peek_is_kw("CROSS") {
                self.pos += 1;
                self.expect_kw("JOIN")?;
                JoinKind::Cross
            } else if self.peek_is_kw("LEFT") || self.peek_is_kw("RIGHT") || self.peek_is_kw("FULL")
            {
                return Err(self.err("暂不支持外连接"));
            } else {
                break;
            };

            let table = self.table_ref()?;
            let on = if self.eat_kw("ON") {
                Some(self.expr()?)
            } else {
                None
            };
            joins.push(JoinClause { table, on, kind });
        }

        if joins.is_empty() {
            Ok(FromItem::Table(base))
        } else {
            Ok(FromItem::Joined { base, joins })
        }
    }

    fn table_ref(&mut self) -> Result<TableRef> {
        let name = self.ident()?;
        // `FROM emp e` 的裸别名很常见（自连接几乎必用），必须支持；
        // 判定方式是「下一个 token 是标识符且不是会跟在表名后的关键字」。
        let alias = if self.eat_kw("AS") {
            Some(self.ident()?)
        } else {
            match self.peek_ident() {
                Some(id) if !is_table_trailing_keyword(&id) => {
                    self.pos += 1;
                    Some(id)
                }
                _ => None,
            }
        };
        Ok(TableRef { name, alias })
    }

    // ---------- 表达式 ----------

    fn expr(&mut self) -> Result<Expr> {
        let mut steps_left = MAX_EXPR_STEPS;
        self.parse_binary(0, &mut steps_left)
    }

    /// 优先级爬升：`min_prec` 以下的运算符不在本层结合。
    fn parse_binary(&mut self, min_prec: u8, steps_left: &mut usize) -> Result<Expr> {
        let mut left = self.parse_prefix(steps_left)?;
        loop {
            if min_prec <= COMPARISON_PRECEDENCE && self.eat_kw("IS") {
                self.expr_step(steps_left)?;
                let negated = self.eat_kw("NOT");
                self.expect_kw("NULL")?;
                left = Expr::IsNull {
                    expr: Box::new(left),
                    negated,
                };
                continue;
            }
            let Some((op, prec)) = self.peek_binop() else {
                break;
            };
            if prec < min_prec {
                break;
            }
            self.pos += 1;
            self.expr_step(steps_left)?;
            // 全部左结合：右操作数要求更高优先级
            let right = self.parse_binary(prec + 1, steps_left)?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }

        Ok(left)
    }

    fn peek_binop(&self) -> Option<(BinOp, u8)> {
        if let Some(t) = self.peek() {
            if t.is_kw("OR") {
                return Some((BinOp::Or, 1));
            }
            if t.is_kw("AND") {
                return Some((BinOp::And, 2));
            }
            if let Tok::Sym(s) = &t.tok {
                let op = match *s {
                    "=" => Some((BinOp::Eq, COMPARISON_PRECEDENCE)),
                    "<>" => Some((BinOp::NotEq, COMPARISON_PRECEDENCE)),
                    "<" => Some((BinOp::Lt, COMPARISON_PRECEDENCE)),
                    "<=" => Some((BinOp::LtEq, COMPARISON_PRECEDENCE)),
                    ">" => Some((BinOp::Gt, COMPARISON_PRECEDENCE)),
                    ">=" => Some((BinOp::GtEq, COMPARISON_PRECEDENCE)),
                    "+" => Some((BinOp::Add, 5)),
                    "-" => Some((BinOp::Sub, 5)),
                    "*" => Some((BinOp::Mul, 6)),
                    "/" => Some((BinOp::Div, 6)),
                    _ => None,
                };
                return op;
            }
        }
        None
    }

    fn expr_step(&self, steps_left: &mut usize) -> Result<()> {
        *steps_left = steps_left
            .checked_sub(1)
            .ok_or_else(|| self.err("表达式过于复杂"))?;
        Ok(())
    }

    fn parse_prefix(&mut self, steps_left: &mut usize) -> Result<Expr> {
        if self.eat_kw("NOT") {
            self.expr_step(steps_left)?;
            let e = self.parse_binary(NOT_PRECEDENCE, steps_left)?;
            return Ok(Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(e),
            });
        }
        if self.eat_sym("-") {
            self.expr_step(steps_left)?;
            let e = self.parse_binary(SIGN_PRECEDENCE, steps_left)?;
            return Ok(Expr::Unary {
                op: UnaryOp::Neg,
                expr: Box::new(e),
            });
        }
        if self.eat_sym("+") {
            self.expr_step(steps_left)?;
            return self.parse_binary(SIGN_PRECEDENCE, steps_left);
        }
        self.primary(steps_left)
    }

    fn primary(&mut self, steps_left: &mut usize) -> Result<Expr> {
        let tok = match self.peek().map(|t| t.tok.clone()) {
            Some(t) => t,
            None => return Err(self.err("表达式意外结束")),
        };
        match tok {
            Tok::Int(v) => {
                self.pos += 1;
                Ok(Expr::Literal(Literal::Int(v)))
            }
            Tok::Real(v) => {
                self.pos += 1;
                Ok(Expr::Literal(Literal::Real(v)))
            }
            Tok::Str(s) => {
                self.pos += 1;
                Ok(Expr::Literal(Literal::Str(s)))
            }
            Tok::Sym("(") => {
                self.pos += 1;
                self.expr_step(steps_left)?;
                let e = self.parse_binary(0, steps_left)?;
                self.expect_sym(")")?;
                Ok(e)
            }
            Tok::Sym("*") => {
                self.pos += 1;
                Ok(Expr::Star)
            }
            Tok::Sym(_) => Err(self.err("表达式中出现意外的符号")),
            Tok::Ident(name) => {
                let upper = name.to_ascii_uppercase();
                match upper.as_str() {
                    "NULL" => {
                        self.pos += 1;
                        Ok(Expr::Literal(Literal::Null))
                    }
                    "TRUE" => {
                        self.pos += 1;
                        Ok(Expr::Literal(Literal::Bool(true)))
                    }
                    "FALSE" => {
                        self.pos += 1;
                        Ok(Expr::Literal(Literal::Bool(false)))
                    }
                    _ => {
                        self.pos += 1;
                        // 函数调用：ident '(' ... ')'
                        if self.eat_sym("(") {
                            self.expr_step(steps_left)?;
                            let mut args = Vec::new();
                            let mut star = false;
                            if self.eat_sym("*") {
                                star = true;
                            } else if !self.peek_is_sym(")") {
                                args.push(self.parse_binary(0, steps_left)?);
                                while self.eat_sym(",") {
                                    args.push(self.parse_binary(0, steps_left)?);
                                }
                            }
                            self.expect_sym(")")?;
                            return Ok(Expr::Func {
                                name: upper,
                                args,
                                star,
                            });
                        }
                        // 限定列名：table.column
                        if self.eat_sym(".") {
                            let col = self.ident()?;
                            return Ok(Expr::Column {
                                table: Some(name),
                                name: col,
                            });
                        }
                        Ok(Expr::Column { table: None, name })
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(src: &str) -> Stmt {
        parse_one(src).unwrap()
    }

    #[test]
    fn create_table_with_constraints() {
        let s = one("create table t (id INT PRIMARY KEY, name TEXT NOT NULL, ok BOOL);");
        match s {
            Stmt::CreateTable { name, columns } => {
                assert_eq!(name, "t");
                assert_eq!(columns.len(), 3);
                assert!(columns[0].primary_key && columns[0].not_null);
                assert!(columns[1].not_null && !columns[1].primary_key);
                assert_eq!(columns[2].ty, DataType::Bool);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn create_unique_index() {
        match one("CREATE UNIQUE INDEX idx ON t (a, b)") {
            Stmt::CreateIndex {
                name,
                table,
                columns,
                unique,
            } => {
                assert_eq!((name.as_str(), table.as_str()), ("idx", "t"));
                assert_eq!(columns, vec!["a".to_string(), "b".to_string()]);
                assert!(unique);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn insert_multi_row_and_column_list() {
        match one("INSERT INTO t (a, b) VALUES (1, 'x'), (2, 'y')") {
            Stmt::Insert { columns, rows, .. } => {
                assert_eq!(columns.unwrap().len(), 2);
                assert_eq!(rows.len(), 2);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn precedence_mul_before_add_before_and() {
        let e = match one("SELECT 1 + 2 * 3 = 7 AND TRUE") {
            Stmt::Select(s) => match s.items {
                SelectItems::List(items) => items[0].expr.clone(),
                _ => panic!(),
            },
            other => panic!("{other:?}"),
        };
        // 顶层应该是 AND，左孩子是比较，比较的左边是 +，其右边是 *
        match e {
            Expr::Binary {
                op: BinOp::And,
                left,
                ..
            } => match *left {
                Expr::Binary {
                    op: BinOp::Eq,
                    left: l,
                    ..
                } => match *l {
                    Expr::Binary {
                        op: BinOp::Add,
                        right,
                        ..
                    } => {
                        assert!(matches!(*right, Expr::Binary { op: BinOp::Mul, .. }))
                    }
                    other => panic!("{other:?}"),
                },
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn select_with_join_order_limit_offset() {
        let s = one("select t.a, s.b as bb from t join s on t.id = s.id where t.a > 1 order by t.a desc limit 10 offset 5");
        match s {
            Stmt::Select(s) => {
                assert_eq!(s.from.len(), 1);
                assert_eq!(s.limit, Some(10));
                assert_eq!(s.offset, Some(5));
                assert_eq!(s.order_by.len(), 1);
                assert!(!s.order_by[0].asc);
                assert!(s.filter.is_some());
            }
            other => panic!("{other:?}"),
        }
    }

    /// OFFSET 允许单独出现（Postgres 语义）。M8 之前它必须跟在 LIMIT 后面，
    /// 于是「跳过前 N 行」只能写成 `LIMIT 巨大数 OFFSET N`。
    #[test]
    fn offset_without_limit_is_allowed() {
        match one("select * from t offset 7") {
            Stmt::Select(s) => {
                assert_eq!(s.limit, None);
                assert_eq!(s.offset, Some(7));
            }
            other => panic!("{other:?}"),
        }
        assert!(parse_one("select * from t offset -1").is_err());
        assert!(parse_one("select * from t limit 3 offset 7").is_ok());
    }

    #[test]
    fn bare_table_alias_and_self_join() {
        let s = one("select a.name, b.name from emp a join emp b on a.id = b.boss");
        match s {
            Stmt::Select(sel) => {
                assert_eq!(sel.from.len(), 1, "一个 from_item 里应包含 join 链");
            }
            other => panic!("{other:?}"),
        }
        // 没有别名时不能把 WHERE 当成别名吃掉
        assert!(parse_one("select * from emp where id = 1").is_ok());
    }

    #[test]
    fn count_star_and_is_null() {
        assert!(parse_one("select count(*) from t").is_ok());
        match one("select * from t where a is not null") {
            Stmt::Select(s) => {
                assert!(matches!(s.filter, Some(Expr::IsNull { negated: true, .. })))
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn multiple_statements_split_on_semicolon() {
        let v = parse_sql("select 1; select 2;").unwrap();
        assert_eq!(v.len(), 2);
    }

    #[test]
    fn trailing_garbage_is_rejected() {
        assert!(parse_one("select 1 select 2").is_err());
        assert!(parse_one("select 1 from").is_err());
        assert!(parse_one("select from t").is_err());
    }

    #[test]
    fn explain_wraps_only_dml() {
        assert!(matches!(one("explain select * from t"), Stmt::Explain(_)));
        assert!(parse_one("explain create table t (a int)").is_err());
    }

    #[test]
    fn unsupported_constructs_are_explicit() {
        assert!(parse_one("select distinct a from t").is_err());
        assert!(parse_one("select * from a left join b on a.i=b.i").is_err());
        assert!(parse_one("select * from t limit -1").is_err());
    }

    #[test]
    fn empty_input_yields_no_statements() {
        assert!(parse_sql("").unwrap().is_empty());
        assert!(parse_sql(";;;").unwrap().is_empty());
        assert!(parse_one("").is_err());
    }

    #[test]
    fn bounds_expression_complexity_with_a_parse_error() {
        let allowed = format!("select {}1{}", "(".repeat(100), ")".repeat(100));
        assert!(parse_one(&allowed).is_ok());
        for expr in [
            format!(
                "{}1{}",
                "(".repeat(MAX_EXPR_STEPS + 1),
                ")".repeat(MAX_EXPR_STEPS + 1)
            ),
            format!("1{}", " + 1".repeat(MAX_EXPR_STEPS + 1)),
        ] {
            assert!(matches!(
                parse_one(&format!("select {expr}")),
                Err(DbError::Parse { .. })
            ));
        }
    }
}
