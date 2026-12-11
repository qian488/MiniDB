//! 物理计划（DESIGN §8.3）。一节点一算子，`EXPLAIN` 直接打印这棵树。
//!
//! 计划里只放「已经绑定好」的东西：列是下标，类型已检查，索引已选定。
//! 因此执行期不可能再出现「找不到列」这类错误，只剩下求值与 IO 失败。

use crate::exec::expr::Expr;
use crate::record::schema::Schema;

/// 索引扫描的一个键项：索引列名 + 与该列比较的常量表达式。
///
/// 列名只为 EXPLAIN 可读性而留（执行期用的是下标与编码后的字节）。
#[derive(Clone, Debug, PartialEq)]
pub struct KeyTerm {
    pub column: String,
    pub value: Expr,
}

/// 索引扫描的谓词形态：等值前缀 + 紧随其后那一列的一个范围。
///
/// 「范围只能落在紧接着的一列」不是实现偷懒，而是保序编码的硬约束：多列键按字典序
/// 比较，一旦某一列给了范围，后面列的次序就用不上了（`a > 1 AND b = 2` 里 `b = 2`
/// 无法定位到连续区间）。
#[derive(Clone, Debug, PartialEq, Default)]
pub struct IndexRange {
    /// 索引左起连续列的 `col = 常量`
    pub eq: Vec<KeyTerm>,
    /// 紧随 `eq` 那一列的下界，`bool` 表示是否含端点
    pub lower: Option<(KeyTerm, bool)>,
    /// 紧随 `eq` 那一列的上界，`bool` 表示是否含端点
    pub upper: Option<(KeyTerm, bool)>,
}

impl IndexRange {
    /// 是否值得用索引：至少有一列被约束住（整棵树全扫不如顺序扫堆表）。
    pub fn is_usable(&self) -> bool {
        !self.eq.is_empty() || self.lower.is_some() || self.upper.is_some()
    }

    /// EXPLAIN 用：`a = 1 AND b > 5 AND b < 9`。
    pub fn describe(&self) -> String {
        let mut parts: Vec<String> = self
            .eq
            .iter()
            .map(|t| format!("{} = {}", t.column, t.value))
            .collect();
        if let Some((t, inc)) = &self.lower {
            parts.push(format!(
                "{} >{} {}",
                t.column,
                if *inc { "=" } else { "" },
                t.value
            ));
        }
        if let Some((t, inc)) = &self.upper {
            parts.push(format!(
                "{} <{} {}",
                t.column,
                if *inc { "=" } else { "" },
                t.value
            ));
        }
        parts.join(" AND ")
    }
}

#[derive(Clone, Debug)]
pub enum Node {
    /// 无 FROM 的 `SELECT 1`：产出一行零列。
    SingleRow,
    /// 全表扫描。`filter` 是下推下来的谓词（只引用本表列）。
    SeqScan {
        table: String,
        table_id: i64,
        filter: Option<Expr>,
        /// 投影裁剪（M10）：只解码这些列，其余位置填 `NULL`。`None` = 全列。
        projection: Option<Vec<u16>>,
    },
    /// 索引扫描：`range.eq` 是索引**左起连续列**的等值常量（最左前缀），
    /// 其后最多再跟一列的范围约束。
    IndexScan {
        table: String,
        table_id: i64,
        index: String,
        index_id: i64,
        range: IndexRange,
        /// 索引无法覆盖的残余谓词（仍需逐行过滤）
        filter: Option<Expr>,
        /// 投影裁剪（M10）：同 `SeqScan::projection`
        projection: Option<Vec<u16>>,
    },
    Filter {
        input: Box<Node>,
        pred: Expr,
    },
    Join {
        left: Box<Node>,
        right: Box<Node>,
        /// `None` 表示 CROSS JOIN（无条件连接）
        on: Option<Expr>,
    },
    Sort {
        input: Box<Node>,
        keys: Vec<(Expr, bool)>,
    },
    Limit {
        input: Box<Node>,
        limit: Option<u64>,
        offset: u64,
    },
    Count {
        input: Box<Node>,
        /// `COUNT(*)`
        star: bool,
        expr: Option<Expr>,
    },
    Project {
        input: Box<Node>,
        items: Vec<(Expr, String)>,
    },
}

impl Node {
    /// 缩进文本形式，供 EXPLAIN 使用。第一个参数是缩进层级。
    pub fn explain(&self, depth: usize) -> String {
        let pad = "  ".repeat(depth);
        match self {
            Node::SingleRow => format!("{pad}SingleRow"),
            Node::SeqScan {
                table,
                filter,
                projection,
                ..
            } => {
                let mut s = format!("{pad}SeqScan {table}");
                if let Some(p) = projection {
                    s.push_str(&format!("  [proj: {}]", join_idx(p)));
                }
                if let Some(f) = filter {
                    s.push_str(&format!("  [filter: {f}]"));
                }
                s
            }
            Node::IndexScan {
                table,
                index,
                range,
                filter,
                projection,
                ..
            } => {
                let mut s = format!("{pad}IndexScan {index} ON {table}  [{}]", range.describe());
                if let Some(p) = projection {
                    s.push_str(&format!("  [proj: {}]", join_idx(p)));
                }
                if let Some(f) = filter {
                    s.push_str(&format!("  [filter: {f}]"));
                }
                s
            }
            Node::Filter { input, pred } => {
                format!("{pad}Filter {pred}\n{}", input.explain(depth + 1))
            }
            Node::Join { left, right, on } => {
                let mut s = format!("{pad}NestedLoopJoin");
                if let Some(e) = on {
                    s.push_str(&format!("  [on: {e}]"));
                }
                s.push('\n');
                s.push_str(&left.explain(depth + 1));
                s.push('\n');
                s.push_str(&right.explain(depth + 1));
                s
            }
            Node::Sort { input, keys } => {
                let ks: Vec<String> = keys
                    .iter()
                    .map(|(e, asc)| format!("{e} {}", if *asc { "ASC" } else { "DESC" }))
                    .collect();
                format!(
                    "{pad}Sort [{}]\n{}",
                    ks.join(", "),
                    input.explain(depth + 1)
                )
            }
            Node::Limit {
                input,
                limit,
                offset,
            } => {
                let l = limit.map(|v| v.to_string()).unwrap_or_else(|| "∞".into());
                format!(
                    "{pad}Limit {l} OFFSET {offset}\n{}",
                    input.explain(depth + 1)
                )
            }
            Node::Count { input, star, expr } => {
                let arg = if *star {
                    "*".to_string()
                } else {
                    expr.as_ref().map(|e| e.to_string()).unwrap_or_default()
                };
                format!("{pad}Count({arg})\n{}", input.explain(depth + 1))
            }
            Node::Project { input, items } => {
                // 名字与表达式不一致时把表达式也打出来（常量折叠后才看得见效果）
                let names: Vec<String> = items
                    .iter()
                    .map(|(e, n)| {
                        let text = e.to_string();
                        if &text == n {
                            n.clone()
                        } else {
                            format!("{n} <- {text}")
                        }
                    })
                    .collect();
                format!(
                    "{pad}Project [{}]\n{}",
                    names.join(", "),
                    input.explain(depth + 1)
                )
            }
        }
    }
}

/// 一条语句的完整计划。
#[derive(Clone, Debug)]
pub enum Plan {
    Query {
        node: Node,
        columns: Vec<String>,
    },
    Insert {
        table: String,
        table_id: i64,
        /// 每个 VALUES 元组按表 schema 顺序给出（未写的列填 NULL）
        rows: Vec<Vec<Expr>>,
    },
    Update {
        table: String,
        table_id: i64,
        input: Node,
        /// (列下标, 新值)
        assigns: Vec<(usize, Expr)>,
    },
    Delete {
        table: String,
        table_id: i64,
        input: Node,
    },
    CreateTable {
        name: String,
        schema: Schema,
    },
    CreateIndex {
        name: String,
        table: String,
        table_id: i64,
        columns: Vec<usize>,
        unique: bool,
        /// 由 CREATE TABLE 的主键自动创建（名字 `pk_<table>`）
        implicit: bool,
    },
    DropTable {
        name: String,
    },
    DropIndex {
        name: String,
    },
    /// `VACUUM`：表名已解析成 id（`None` 表示全库用户表）。
    Vacuum {
        tables: Vec<(i64, String)>,
    },
    Explain {
        inner: Box<Plan>,
    },
    Begin,
    Commit,
    Rollback,
}

impl Plan {
    /// EXPLAIN 的文本形式。DDL/DML 打印自己的操作与输入子树。
    pub fn explain_text(&self) -> String {
        match self {
            Plan::Query { node, columns } => {
                format!("{}\n-- columns: {}", node.explain(0), columns.join(", "))
            }
            Plan::Insert { table, rows, .. } => {
                format!("Insert INTO {table}  [{} row(s)]", rows.len())
            }
            Plan::Update {
                table,
                input,
                assigns,
                ..
            } => {
                let sets: Vec<String> = assigns
                    .iter()
                    .map(|(idx, e)| format!("#{idx} = {e}"))
                    .collect();
                format!(
                    "Update {table} SET {}\n{}",
                    sets.join(", "),
                    input.explain(1)
                )
            }
            Plan::Delete { table, input, .. } => {
                format!("Delete FROM {table}\n{}", input.explain(1))
            }
            Plan::CreateTable { name, schema } => {
                let cols: Vec<String> = schema
                    .columns()
                    .iter()
                    .map(|c| {
                        let mut s = format!("{} {}", c.name, c.ty.name());
                        if c.primary_key {
                            s.push_str(" PRIMARY KEY");
                        } else if c.not_null {
                            s.push_str(" NOT NULL");
                        }
                        s
                    })
                    .collect();
                format!("CreateTable {name} ({})", cols.join(", "))
            }
            Plan::CreateIndex {
                name,
                table,
                columns,
                unique,
                implicit,
                ..
            } => {
                let cols: Vec<String> = columns.iter().map(|c| format!("#{c}")).collect();
                format!(
                    "CreateIndex {name} ON {table} ({}){}",
                    cols.join(", "),
                    if *unique { " UNIQUE" } else { "" }
                ) + if *implicit { " [implicit PK]" } else { "" }
            }
            Plan::DropTable { name } => format!("DropTable {name}"),
            Plan::DropIndex { name } => format!("DropIndex {name}"),
            Plan::Vacuum { tables } => {
                if tables.is_empty() {
                    "Vacuum".to_string()
                } else {
                    let names: Vec<&str> = tables.iter().map(|(_, n)| n.as_str()).collect();
                    format!("Vacuum {}", names.join(", "))
                }
            }
            Plan::Explain { inner } => format!("Explain\n{}", inner.explain_text()),
            Plan::Begin => "Begin".into(),
            Plan::Commit => "Commit".into(),
            Plan::Rollback => "Rollback".into(),
        }
    }
}

/// `[proj: 0, 2]` 里的列号列表。
fn join_idx(cols: &[u16]) -> String {
    cols.iter()
        .map(|c| c.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}
