//! 语法树（DESIGN §8.2）。只描述「写了什么」，不含任何类型或列位置信息——
//! 这些由 `exec::binder` 补齐。保持 AST 与 schema 解耦，是为了让 EXPLAIN
//! 能打印出用户原话，而不是打印绑定后的下标。

use crate::record::schema::DataType;

#[derive(Clone, Debug, PartialEq)]
pub enum Stmt {
    CreateTable {
        name: String,
        columns: Vec<ColumnDef>,
    },
    CreateIndex {
        name: String,
        table: String,
        columns: Vec<String>,
        unique: bool,
    },
    DropTable {
        name: String,
    },
    DropIndex {
        name: String,
    },
    /// `VACUUM [表名]`：物理回收已终结的行版本，压缩页内布局（M9）。
    ///
    /// 不是事务性语句：它只清理「已提交删除 / 已中止插入」的版本，本身不进
    /// 事务链，所以也被 `is_ddl()` 挡住——不允许在显式事务里执行。
    Vacuum {
        table: Option<String>,
    },
    Insert {
        table: String,
        /// `INSERT INTO t (a,b) VALUES ...`；`None` 表示按建表顺序全列。
        columns: Option<Vec<String>>,
        rows: Vec<Vec<Expr>>,
    },
    Select(Box<Select>),
    Update {
        table: String,
        assigns: Vec<(String, Expr)>,
        filter: Option<Expr>,
    },
    Delete {
        table: String,
        filter: Option<Expr>,
    },
    Explain(Box<Stmt>),
    Begin,
    Commit,
    Rollback,
}

impl Stmt {
    /// 语句的短名字，用于结果集标题与 EXPLAIN 根节点。
    pub fn name(&self) -> &'static str {
        match self {
            Stmt::CreateTable { .. } => "CreateTable",
            Stmt::CreateIndex { .. } => "CreateIndex",
            Stmt::DropTable { .. } => "DropTable",
            Stmt::DropIndex { .. } => "DropIndex",
            Stmt::Vacuum { .. } => "Vacuum",
            Stmt::Insert { .. } => "Insert",
            Stmt::Select(_) => "Select",
            Stmt::Update { .. } => "Update",
            Stmt::Delete { .. } => "Delete",
            Stmt::Explain(_) => "Explain",
            Stmt::Begin => "Begin",
            Stmt::Commit => "Commit",
            Stmt::Rollback => "Rollback",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ColumnDef {
    pub name: String,
    pub ty: DataType,
    pub primary_key: bool,
    pub not_null: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Select {
    pub items: SelectItems,
    /// 逗号分隔的 FROM 项，逗号语义等价于 CROSS JOIN。
    pub from: Vec<FromItem>,
    pub filter: Option<Expr>,
    pub order_by: Vec<OrderKey>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SelectItems {
    Star,
    List(Vec<SelectItem>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct SelectItem {
    pub expr: Expr,
    /// `AS` 之后的别名；没有则为 `None`，输出列名由表达式推断。
    pub alias: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FromItem {
    /// 单表（可带别名），没有 JOIN。
    Table(TableRef),
    /// `base JOIN a ON .. JOIN b ON ..`，按书写顺序左深连接。
    Joined {
        base: TableRef,
        joins: Vec<JoinClause>,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct TableRef {
    pub name: String,
    pub alias: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct JoinClause {
    pub table: TableRef,
    pub on: Option<Expr>,
    /// `CROSS JOIN` / 逗号连接时为 `None`
    pub kind: JoinKind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Cross,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OrderKey {
    pub expr: Expr,
    pub asc: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Not,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Add,
    Sub,
    Mul,
    Div,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
}

impl BinOp {
    pub fn symbol(self) -> &'static str {
        match self {
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Eq => "=",
            BinOp::NotEq => "<>",
            BinOp::Lt => "<",
            BinOp::LtEq => "<=",
            BinOp::Gt => ">",
            BinOp::GtEq => ">=",
            BinOp::And => "AND",
            BinOp::Or => "OR",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Literal(Literal),
    Column {
        table: Option<String>,
        name: String,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    /// 目前只支持 `COUNT(*)` / `COUNT(expr)`（DESIGN §8.3 的 `Count` 算子）。
    Func {
        name: String,
        args: Vec<Expr>,
        /// `COUNT(*)` 时为空
        star: bool,
    },
    /// 星号只出现在 `SELECT *` 与 `COUNT(*)` 两处，由 parser 直接识别。
    Star,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Literal {
    Null,
    Int(i64),
    Real(f64),
    Str(String),
    Bool(bool),
}

impl Stmt {
    /// 是否改变表结构（DDL）。DDL 的页分配/回收不可逆，因此不允许出现在
    /// 可回滚的显式事务里——见 `database::run_stmt` 的注释。
    pub fn is_ddl(&self) -> bool {
        matches!(
            self,
            Stmt::CreateTable { .. }
                | Stmt::CreateIndex { .. }
                | Stmt::DropTable { .. }
                | Stmt::DropIndex { .. }
                | Stmt::Vacuum { .. }
        )
    }
}

impl std::fmt::Display for Expr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Expr::Literal(Literal::Null) => write!(f, "NULL"),
            Expr::Literal(Literal::Int(v)) => write!(f, "{v}"),
            Expr::Literal(Literal::Real(v)) => write!(f, "{v}"),
            Expr::Literal(Literal::Str(s)) => write!(f, "'{s}'"),
            Expr::Literal(Literal::Bool(b)) => write!(f, "{}", if *b { "TRUE" } else { "FALSE" }),
            Expr::Column { table, name } => match table {
                Some(t) => write!(f, "{t}.{name}"),
                None => write!(f, "{name}"),
            },
            Expr::Unary { op, expr } => match op {
                UnaryOp::Neg => write!(f, "-{expr}"),
                UnaryOp::Not => write!(f, "NOT {expr}"),
            },
            Expr::Binary { op, left, right } => write!(f, "{left} {} {right}", op.symbol()),
            Expr::IsNull { expr, negated } => {
                write!(f, "{expr} IS {}NULL", if *negated { "NOT " } else { "" })
            }
            Expr::Func { name, args, star } => {
                let a: Vec<String> = args.iter().map(|e| e.to_string()).collect();
                write!(
                    f,
                    "{}({}{})",
                    name.to_ascii_lowercase(),
                    if *star { "*" } else { "" },
                    a.join(", ")
                )
            }
            Expr::Star => write!(f, "*"),
        }
    }
}
