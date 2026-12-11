//! Binder：把 AST 变成物理计划（DESIGN §8.3）。
//!
//! 三件事在这里一次做完，执行期就不用再回头看 catalog：
//!
//! 1. **名字解析**：`a` / `t.a` → 行内下标；歧义与未知列在此报错。
//! 2. **类型检查**（§8.5）：只允许 INT/REAL 互通，其余严格同类。
//! 3. **规则优化**（§8.4）：谓词下推、等值命中索引、常量折叠、投影裁剪
//!    （裁剪体现为：执行器只读需要的列——本项目按整行读，故只落实前三项）。
//!
//! 顺序很关键：**先建 scope、再绑定 WHERE、最后建扫描节点**。反过来的话，
//! 谓词下推需要「先造节点再改节点」，计划树就得变成可变结构。

use crate::catalog::{is_system_table, Catalog, IndexMeta};
use crate::common::error::{DbError, Result};
use crate::exec::executor::coerce;
use crate::exec::expr::{self, Expr};
use crate::exec::plan::{IndexRange, KeyTerm, Node, Plan};
use crate::record::format::Value;
use crate::record::schema::{Column, DataType, Schema};
use crate::sql::ast::{
    self, BinOp, Expr as AstExpr, FromItem, Select, SelectItems, Stmt, TableRef,
};

impl TableBind {
    /// EXPLAIN 里显示成 `emp e`（有别名时）或 `emp`。
    fn display(&self) -> String {
        if self.alias.eq_ignore_ascii_case(&self.name) {
            self.name.clone()
        } else {
            format!("{} {}", self.name, self.alias)
        }
    }
}

pub struct Binder<'a> {
    catalog: &'a Catalog,
}

#[derive(Clone, Debug)]
pub struct ScopeCol {
    /// 表别名（没有别名时就是表名）
    pub table: String,
    pub name: String,
    pub ty: DataType,
    pub not_null: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Scope {
    pub cols: Vec<ScopeCol>,
}

impl Scope {
    fn find(&self, table: Option<&str>, name: &str) -> Result<usize> {
        let mut hits = Vec::new();
        for (i, c) in self.cols.iter().enumerate() {
            if !c.name.eq_ignore_ascii_case(name) {
                continue;
            }
            if let Some(t) = table {
                if !c.table.eq_ignore_ascii_case(t) {
                    continue;
                }
            }
            hits.push(i);
        }
        match hits.len() {
            0 => Err(DbError::NotFound(match table {
                Some(t) => format!("列 {t}.{name}"),
                None => format!("列 {name}"),
            })),
            1 => Ok(hits[0]),
            _ => Err(DbError::Unsupported(format!(
                "列名 {name} 有歧义（{} 张表都有这一列），请加表名限定",
                hits.len()
            ))),
        }
    }
}

/// 一张表在 scope 里占据的列区间
struct TableBind {
    /// 表名（EXPLAIN 里显示）
    name: String,
    /// 用户给的别名，没有则等于表名
    alias: String,
    table_id: i64,
    start: usize,
    end: usize,
}

/// 绑定后的表达式 + 推断出的类型（`None` 表示只可能是 NULL）。
struct Bound {
    expr: Expr,
    ty: Option<DataType>,
}

impl<'a> Binder<'a> {
    pub fn new(catalog: &'a Catalog) -> Self {
        Binder { catalog }
    }

    pub fn bind(&self, stmt: &Stmt) -> Result<Plan> {
        match stmt {
            Stmt::CreateTable { name, columns } => {
                if is_system_table(name) {
                    return Err(DbError::AlreadyExists(format!(
                        "{name} 是系统表名（以 __mini_ 开头）"
                    )));
                }
                let schema = Schema::new(
                    columns
                        .iter()
                        .map(|c| {
                            let mut col = Column::new(c.name.clone(), c.ty);
                            col.not_null = c.not_null || c.primary_key;
                            col.primary_key = c.primary_key;
                            col
                        })
                        .collect(),
                )?;
                Ok(Plan::CreateTable {
                    name: name.clone(),
                    schema,
                })
            }
            Stmt::CreateIndex {
                name,
                table,
                columns,
                unique,
            } => {
                let t = self
                    .catalog
                    .table(table)
                    .ok_or_else(|| DbError::NotFound(format!("表 {table}")))?;
                if is_system_table(&t.name) {
                    return Err(DbError::Unsupported("不能给系统表建索引".into()));
                }
                let mut idx_cols = Vec::with_capacity(columns.len());
                for c in columns {
                    let i = t
                        .schema
                        .column_index(c)
                        .ok_or_else(|| DbError::NotFound(format!("表 {table} 的列 {c}")))?;
                    if idx_cols.contains(&i) {
                        return Err(DbError::Unsupported(format!("索引列 {c} 重复")));
                    }
                    idx_cols.push(i);
                }
                Ok(Plan::CreateIndex {
                    name: name.clone(),
                    table: t.name.clone(),
                    table_id: t.table_id,
                    columns: idx_cols,
                    unique: *unique,
                    implicit: false,
                })
            }
            Stmt::DropIndex { name } => {
                if is_system_table(name) {
                    return Err(DbError::Unsupported("系统索引不能删除".into()));
                }
                if self.catalog.index(name).is_none() {
                    return Err(DbError::NotFound(format!("索引 {name}")));
                }
                Ok(Plan::DropIndex { name: name.clone() })
            }
            Stmt::Vacuum { table } => match table {
                Some(name) => {
                    if is_system_table(name) {
                        return Err(DbError::Unsupported("系统表不能 VACUUM".into()));
                    }
                    let t = self
                        .catalog
                        .table(name)
                        .ok_or_else(|| DbError::NotFound(format!("表 {name}")))?;
                    Ok(Plan::Vacuum {
                        tables: vec![(t.table_id, t.name.clone())],
                    })
                }
                None => Ok(Plan::Vacuum {
                    tables: self
                        .catalog
                        .tables()
                        .iter()
                        .filter(|t| !is_system_table(&t.name))
                        .map(|t| (t.table_id, t.name.clone()))
                        .collect(),
                }),
            },
            Stmt::DropTable { name } => {
                if is_system_table(name) {
                    return Err(DbError::Unsupported("系统表不能删除".into()));
                }
                if self.catalog.table(name).is_none() {
                    return Err(DbError::NotFound(format!("表 {name}")));
                }
                Ok(Plan::DropTable { name: name.clone() })
            }
            Stmt::Insert {
                table,
                columns,
                rows,
            } => self.bind_insert(table, columns.as_deref(), rows),
            Stmt::Select(sel) => self.bind_select(sel),
            Stmt::Update {
                table,
                assigns,
                filter,
            } => self.bind_update(table, assigns, filter.as_ref()),
            Stmt::Delete { table, filter } => self.bind_delete(table, filter.as_ref()),
            Stmt::Explain(inner) => Ok(Plan::Explain {
                inner: Box::new(self.bind(inner)?),
            }),
            Stmt::Begin => Ok(Plan::Begin),
            Stmt::Commit => Ok(Plan::Commit),
            Stmt::Rollback => Ok(Plan::Rollback),
        }
    }

    // ---------- SELECT ----------

    fn bind_select(&self, sel: &Select) -> Result<Plan> {
        let (scope, tables, joins) = self.build_scope(&sel.from)?;

        // 1) WHERE：绑定 + 拆成合取项，便于下推
        let mut conjuncts = Vec::new();
        if let Some(f) = &sel.filter {
            let b = self.bind_expr(f, &scope)?;
            require_bool(&b, "WHERE")?;
            conjuncts = split_conjuncts(b.expr);
        }

        // 2) 把只引用单表的合取项下推到该表的扫描节点
        let mut per_table: Vec<Vec<Expr>> = vec![Vec::new(); tables.len()];
        let mut residual = Vec::new();
        for c in conjuncts {
            match tables.iter().position(|t| refs_within(&c, t.start, t.end)) {
                Some(i) => per_table[i].push(c),
                None => residual.push(c),
            }
        }

        // 3) 建扫描节点（顺带做「等值命中索引」的规则优化）
        let mut scans: Vec<Node> = Vec::with_capacity(tables.len());
        for (i, t) in tables.iter().enumerate() {
            let preds = std::mem::take(&mut per_table[i]);
            scans.push(self.build_scan(t, preds)?);
        }

        // 4) 按书写顺序左深连接
        let mut node = scans.into_iter().next().unwrap_or(Node::SingleRow);
        for (i, j) in joins.into_iter().enumerate() {
            // joins[i] 的右表是 tables[i + 1]；该表的谓词已在第 2 步下推
            let rb = &tables[i + 1];
            let right = self.build_scan(rb, Vec::new())?;
            let on = match &j.on {
                Some(e) => {
                    let b = self.bind_expr(e, &scope)?;
                    require_bool(&b, "JOIN ON")?;
                    Some(b.expr)
                }
                None => None,
            };
            node = Node::Join {
                left: Box::new(node),
                right: Box::new(right),
                on,
            };
        }

        // 5) 无法下推的谓词放在连接之上
        for c in residual {
            node = Node::Filter {
                input: Box::new(node),
                pred: c,
            };
        }

        // 6) ORDER BY（先绑 scope，再试输出别名）
        let mut sort_keys = Vec::new();
        for k in &sel.order_by {
            let e = match self.bind_expr(&k.expr, &scope) {
                Ok(b) => b.expr,
                Err(err) => match alias_binding(&k.expr, &sel.items, &scope) {
                    Some(b) => b,
                    None => return Err(err),
                },
            };
            sort_keys.push((e, k.asc));
        }

        // 7) 投影 / 聚合
        let (node, columns) = match &sel.items {
            SelectItems::Star => {
                if scope.cols.is_empty() {
                    return Err(DbError::Unsupported("SELECT * 需要 FROM".into()));
                }
                let items = scope
                    .cols
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        (
                            Expr::Column {
                                idx: i,
                                name: c.name.clone(),
                            },
                            c.name.clone(),
                        )
                    })
                    .collect();
                (
                    Node::Project {
                        input: Box::new(node),
                        items,
                    },
                    labels(&scope),
                )
            }
            SelectItems::List(list) => {
                let agg = list.iter().find(|i| is_count(&i.expr));
                if let Some(item) = agg {
                    if list.len() != 1 {
                        return Err(DbError::Unsupported(
                            "聚合查询里不能与普通列混用（不支持 GROUP BY）".into(),
                        ));
                    }
                    let (star, e) = match &item.expr {
                        AstExpr::Func { args, star, .. } => {
                            let e = match args.first() {
                                Some(a) => Some(self.bind_expr(a, &scope)?.expr),
                                None => None,
                            };
                            (*star, e)
                        }
                        _ => return Err(DbError::Internal("聚合识别不一致")),
                    };
                    let label = item.alias.clone().unwrap_or_else(|| "count".to_string());
                    let node = Node::Project {
                        input: Box::new(Node::Count {
                            input: Box::new(node),
                            star,
                            expr: e,
                        }),
                        items: vec![(
                            Expr::Column {
                                idx: 0,
                                name: label.clone(),
                            },
                            label.clone(),
                        )],
                    };
                    (node, vec![label])
                } else {
                    let mut items = Vec::with_capacity(list.len());
                    let mut names = Vec::with_capacity(list.len());
                    for it in list {
                        if matches!(it.expr, AstExpr::Star) {
                            return Err(DbError::Unsupported(
                                "暂不支持 t.* 形式，请显式列出列名".into(),
                            ));
                        }
                        let b = self.bind_expr(&it.expr, &scope)?;
                        // 没有别名时：列名用 schema 里的规范写法（大小写统一），
                        // 表达式用它的源文本，便于用户对上自己的 SQL。
                        let name = match (&it.alias, &b.expr) {
                            (Some(a), _) => a.clone(),
                            (None, Expr::Column { idx, .. }) => scope.cols[*idx].name.clone(),
                            (None, _) => it.expr.to_string(),
                        };
                        items.push((b.expr, name.clone()));
                        names.push(name);
                    }
                    (
                        Node::Project {
                            input: Box::new(node),
                            items,
                        },
                        names,
                    )
                }
            }
        };

        // 8) ORDER BY 在投影之前生效（`SELECT a AS x ... ORDER BY a` 与 `ORDER BY x` 都对）
        let node = if sort_keys.is_empty() {
            node
        } else {
            // 排序键引用的是投影前的行；拆开 Project 与它下面的输入
            match node {
                Node::Project { input, items } => Node::Project {
                    input: Box::new(Node::Sort {
                        input,
                        keys: sort_keys,
                    }),
                    items,
                },
                other => Node::Sort {
                    input: Box::new(other),
                    keys: sort_keys,
                },
            }
        };

        // 9) LIMIT / OFFSET（§17 决策 3：不新增算子）
        let node = if sel.limit.is_some() || sel.offset.is_some() {
            Node::Limit {
                input: Box::new(node),
                limit: sel.limit.map(|v| v as u64),
                offset: sel.offset.unwrap_or(0) as u64,
            }
        } else {
            node
        };

        // 10) 投影裁剪（§8.4 规则 3）
        let node = self.prune_projection(node);

        Ok(Plan::Query { node, columns })
    }

    /// 投影裁剪（§8.4 规则 3）：把「上面到底要用哪些列」推到扫描节点。
    ///
    /// 只在单表链路上做：有 JOIN 时列下标是拼接后的全局下标，按单表算集合必错；
    /// 有聚合时 `Project` 引用的是聚合输出，不是表列。`Limit`/`Sort`/`Filter` 可以穿过。
    ///
    /// 判据是「引用集合 ⊊ 表宽度」：`SELECT *` 或本来就用到全部列的查询不裁，
    /// 免得为一个空优化改动计划（EXPLAIN 也会因此少一行噪声）。
    fn prune_projection(&self, node: Node) -> Node {
        match node {
            Node::Limit {
                input,
                limit,
                offset,
            } => Node::Limit {
                input: Box::new(self.prune_projection(*input)),
                limit,
                offset,
            },
            Node::Project { input, items } => {
                let mut needed: Vec<u16> = Vec::new();
                for (e, _) in &items {
                    walk_columns(e, &mut |i| needed.push(i as u16));
                }
                let Some(table_id) = chain_columns(&input, &mut needed) else {
                    return Node::Project { input, items };
                };
                let Some(meta) = self.catalog.table_by_id(table_id) else {
                    return Node::Project { input, items };
                };
                needed.sort_unstable();
                needed.dedup();
                if needed.len() >= meta.schema.len() {
                    return Node::Project { input, items };
                }
                let mut input = input;
                set_projection(&mut input, &needed);
                Node::Project { input, items }
            }
            other => other,
        }
    }

    /// 扫 `FROM`，建立 scope 与「表 → 列区间」映射；同时记录 JOIN 链。
    ///
    /// `joins[i]` 描述的是 `tables[i + 1]` 这棵右表如何接进左边：逗号连接与
    /// CROSS JOIN 的 `on` 为 `None`。左深顺序天然由 `tables` 的顺序给出。
    fn build_scope(&self, from: &[FromItem]) -> Result<(Scope, Vec<TableBind>, Vec<JoinSpec>)> {
        let mut scope = Scope::default();
        let mut tables: Vec<TableBind> = Vec::new();
        let mut joins: Vec<JoinSpec> = Vec::new();

        for item in from {
            match item {
                FromItem::Table(t) => {
                    if !tables.is_empty() {
                        joins.push(JoinSpec { on: None });
                    }
                    self.push_table(t, &mut scope, &mut tables)?;
                }
                FromItem::Joined { base, joins: js } => {
                    if !tables.is_empty() {
                        joins.push(JoinSpec { on: None });
                    }
                    self.push_table(base, &mut scope, &mut tables)?;
                    for j in js {
                        joins.push(JoinSpec { on: j.on.clone() });
                        self.push_table(&j.table, &mut scope, &mut tables)?;
                    }
                }
            }
        }

        debug_assert_eq!(joins.len() + 1, tables.len().max(1));
        Ok((scope, tables, joins))
    }

    fn push_table(
        &self,
        t: &TableRef,
        scope: &mut Scope,
        tables: &mut Vec<TableBind>,
    ) -> Result<()> {
        let meta = self
            .catalog
            .table(&t.name)
            .ok_or_else(|| DbError::NotFound(format!("表 {}", t.name)))?;
        let alias = t.alias.clone().unwrap_or_else(|| meta.name.clone());
        let start = scope.cols.len();
        for col in meta.schema.columns() {
            scope.cols.push(ScopeCol {
                table: alias.clone(),
                name: col.name.clone(),
                ty: col.ty,
                not_null: col.not_null,
            });
        }
        tables.push(TableBind {
            name: meta.name.clone(),
            alias,
            table_id: meta.table_id,
            start,
            end: scope.cols.len(),
        });
        Ok(())
    }

    /// 建扫描节点：先看能否用索引，否则全表扫描。
    ///
    /// 索引选择按「等值列数多者优先，其次有范围者优先」排序。只在**没有更优候选**
    /// 时退到全表扫描——注意「一条谓词都用不上」也算不可用：顺着叶子链扫完整棵树
    /// 并不比顺序扫堆表便宜。
    fn build_scan(&self, t: &TableBind, preds: Vec<Expr>) -> Result<Node> {
        let mut best: Option<(usize, usize, bool)> = None; // (位置, 等值列数, 有范围)
        let mut best_range: Option<IndexRange> = None;
        for (pos, idx) in self.catalog.indexes_for(t.table_id).into_iter().enumerate() {
            let Some(range) = self.match_index(t, idx, &preds) else {
                continue;
            };
            if !range.is_usable() {
                continue;
            }
            let key = (
                range.eq.len(),
                range.lower.is_some() || range.upper.is_some(),
            );
            let better = match best {
                None => true,
                Some((_, eq_len, has_range)) => key > (eq_len, has_range),
            };
            if better {
                best = Some((pos, key.0, key.1));
                best_range = Some(range);
            }
        }

        let best_pos = best.map(|(pos, ..)| pos);

        let filter = if preds.is_empty() {
            None
        } else {
            Some(
                preds
                    .into_iter()
                    .reduce(|a, b| Expr::Binary {
                        op: BinOp::And,
                        left: Box::new(a),
                        right: Box::new(b),
                    })
                    .expect("非空"),
            )
        };

        if let (Some(pos), Some(range)) = (best_pos, best_range) {
            let idx = (*self.catalog.indexes_for(t.table_id)[pos]).clone();
            return Ok(Node::IndexScan {
                table: t.display(),
                table_id: t.table_id,
                index: idx.name.clone(),
                index_id: idx.index_id,
                range,
                filter,
                projection: None,
            });
        }

        Ok(Node::SeqScan {
            table: t.display(),
            table_id: t.table_id,
            filter,
            projection: None,
        })
    }

    /// 判断某个索引能覆盖多少谓词，产出扫描区间；一条都用不上时返回 `None`。
    ///
    /// 只认「索引列看图 op 常量」这一种形状：`col op col`、`col op 函数(...)`
    /// 都不是常量区间，交给残余谓词逐行判断。
    fn match_index(&self, t: &TableBind, idx: &IndexMeta, preds: &[Expr]) -> Option<IndexRange> {
        let meta = self.catalog.table_by_id(t.table_id)?;
        let mut range = IndexRange::default();

        // 1) 最左前缀：从第一列开始，连续能取到「等值」的尽可能多
        for c in &idx.columns {
            let ty = meta.schema.columns()[*c].ty;
            let Some(v) = const_eq(preds, t.start + c) else {
                break;
            };
            let v = coerce_to(v, ty)?;
            range.eq.push(KeyTerm {
                column: meta.schema.columns()[*c].name.clone(),
                value: Expr::Const(v),
            });
        }
        if range.eq.len() == idx.columns.len() {
            return Some(range);
        }

        // 2) 紧跟等值前缀的那一列，最多再取一个范围（下界 + 上界）
        let c = idx.columns[range.eq.len()];
        let ty = meta.schema.columns()[c].ty;
        let (lo, hi) = const_range(preds, t.start + c);
        let column = meta.schema.columns()[c].name.clone();
        let term = |v: Value, inc: bool| {
            coerce_to(v, ty).map(|v| {
                (
                    KeyTerm {
                        column: column.clone(),
                        value: Expr::Const(v),
                    },
                    inc,
                )
            })
        };
        range.lower = lo.and_then(|(v, inc)| term(v, inc));
        range.upper = hi.and_then(|(v, inc)| term(v, inc));
        Some(range)
    }

    // ---------- DML ----------

    fn bind_insert(
        &self,
        table: &str,
        columns: Option<&[String]>,
        rows: &[Vec<AstExpr>],
    ) -> Result<Plan> {
        let meta = self
            .catalog
            .table(table)
            .ok_or_else(|| DbError::NotFound(format!("表 {table}")))?;
        if is_system_table(&meta.name) {
            return Err(DbError::Unsupported("不能直接写系统表".into()));
        }
        let width = meta.schema.len();

        // 目标列下标（None 表示按建表顺序全列）
        let target: Vec<usize> = match columns {
            Some(cols) => {
                if cols.len() != rows.first().map(|r| r.len()).unwrap_or(0) {
                    return Err(DbError::Unsupported(
                        "列数与 VALUES 的元素个数不一致".into(),
                    ));
                }
                let mut v = Vec::with_capacity(cols.len());
                for c in cols {
                    let i = meta
                        .schema
                        .column_index(c)
                        .ok_or_else(|| DbError::NotFound(format!("表 {table} 的列 {c}")))?;
                    if v.contains(&i) {
                        return Err(DbError::Unsupported(format!("INSERT 列 {c} 重复")));
                    }
                    v.push(i);
                }
                v
            }
            None => (0..width).collect(),
        };

        let empty = Scope::default();
        let mut bound_rows = Vec::with_capacity(rows.len());
        for row in rows {
            if row.len() != target.len() {
                return Err(DbError::Unsupported(format!(
                    "VALUES 列数 {} 与目标列数 {} 不一致",
                    row.len(),
                    target.len()
                )));
            }
            let mut values = vec![Expr::Const(Value::Null); width];
            for (expr, col_idx) in row.iter().zip(&target) {
                let b = self.bind_expr(expr, &empty).map_err(|e| match e {
                    DbError::NotFound(_) => {
                        DbError::Unsupported("INSERT 的 VALUES 里不能引用列".into())
                    }
                    other => other,
                })?;
                check_assignable(
                    &b,
                    meta.schema.columns()[*col_idx].ty,
                    &meta.schema.columns()[*col_idx].name,
                )?;
                values[*col_idx] = b.expr;
            }
            bound_rows.push(values);
        }

        Ok(Plan::Insert {
            table: meta.name.clone(),
            table_id: meta.table_id,
            rows: bound_rows,
        })
    }

    fn bind_update(
        &self,
        table: &str,
        assigns: &[(String, AstExpr)],
        filter: Option<&AstExpr>,
    ) -> Result<Plan> {
        let meta = self
            .catalog
            .table(table)
            .ok_or_else(|| DbError::NotFound(format!("表 {table}")))?;
        if is_system_table(&meta.name) {
            return Err(DbError::Unsupported("不能直接改系统表".into()));
        }
        let (scope, tables, _) = self.build_scope(&[FromItem::Table(TableRef {
            name: meta.name.clone(),
            alias: None,
        })])?;

        let mut bound_assigns = Vec::with_capacity(assigns.len());
        for (name, expr) in assigns {
            let idx = meta
                .schema
                .column_index(name)
                .ok_or_else(|| DbError::NotFound(format!("表 {table} 的列 {name}")))?;
            if bound_assigns.iter().any(|(i, _)| *i == idx) {
                return Err(DbError::Unsupported(format!("SET 列 {name} 重复")));
            }
            let b = self.bind_expr(expr, &scope)?;
            check_assignable(&b, meta.schema.columns()[idx].ty, name)?;
            bound_assigns.push((idx, b.expr));
        }

        let preds = match filter {
            Some(f) => {
                let b = self.bind_expr(f, &scope)?;
                require_bool(&b, "WHERE")?;
                split_conjuncts(b.expr)
            }
            None => Vec::new(),
        };
        let t = &tables[0];
        let input = self.build_scan(t, preds)?;

        Ok(Plan::Update {
            table: meta.name.clone(),
            table_id: meta.table_id,
            input,
            assigns: bound_assigns,
        })
    }

    fn bind_delete(&self, table: &str, filter: Option<&AstExpr>) -> Result<Plan> {
        let meta = self
            .catalog
            .table(table)
            .ok_or_else(|| DbError::NotFound(format!("表 {table}")))?;
        if is_system_table(&meta.name) {
            return Err(DbError::Unsupported("不能直接改系统表".into()));
        }
        let (scope, tables, _) = self.build_scope(&[FromItem::Table(TableRef {
            name: meta.name.clone(),
            alias: None,
        })])?;
        let preds = match filter {
            Some(f) => {
                let b = self.bind_expr(f, &scope)?;
                require_bool(&b, "WHERE")?;
                split_conjuncts(b.expr)
            }
            None => Vec::new(),
        };
        let input = self.build_scan(&tables[0], preds)?;
        Ok(Plan::Delete {
            table: meta.name.clone(),
            table_id: meta.table_id,
            input,
        })
    }

    // ---------- 表达式 ----------

    fn bind_expr(&self, e: &AstExpr, scope: &Scope) -> Result<Bound> {
        match e {
            AstExpr::Literal(l) => {
                let v = match l {
                    ast::Literal::Null => Value::Null,
                    ast::Literal::Int(i) => Value::Int(*i),
                    ast::Literal::Real(f) => Value::Real(*f),
                    ast::Literal::Str(s) => Value::Text(s.clone()),
                    ast::Literal::Bool(b) => Value::Bool(*b),
                };
                Ok(Bound {
                    ty: v.data_type(),
                    expr: Expr::Const(v),
                })
            }
            AstExpr::Column { table, name } => {
                let idx = scope.find(table.as_deref(), name)?;
                Ok(Bound {
                    ty: Some(scope.cols[idx].ty),
                    expr: Expr::Column {
                        idx,
                        name: name.clone(),
                    },
                })
            }
            AstExpr::Unary { op, expr } => {
                let b = self.bind_expr(expr, scope)?;
                match op {
                    ast::UnaryOp::Neg => {
                        let ty = b.ty.ok_or(DbError::TypeMismatch {
                            expected: "数值",
                            got: "NULL",
                        })?;
                        if !expr::is_numeric(ty) {
                            return Err(DbError::TypeMismatch {
                                expected: "数值",
                                got: ty.name(),
                            });
                        }
                        Ok(fold(
                            Expr::Unary {
                                op: *op,
                                expr: Box::new(b.expr),
                            },
                            Some(ty),
                        ))
                    }
                    ast::UnaryOp::Not => {
                        require_bool(&b, "NOT")?;
                        Ok(fold(
                            Expr::Unary {
                                op: *op,
                                expr: Box::new(b.expr),
                            },
                            Some(DataType::Bool),
                        ))
                    }
                }
            }
            AstExpr::Binary { op, left, right } => {
                let l = self.bind_expr(left, scope)?;
                let r = self.bind_expr(right, scope)?;
                let (lty, rty) = (l.ty, r.ty);

                let out_ty = match op {
                    BinOp::And | BinOp::Or => {
                        require_bool(&l, "AND/OR")?;
                        require_bool(&r, "AND/OR")?;
                        Some(DataType::Bool)
                    }
                    BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => {
                        let lt = lty.unwrap_or(DataType::Int);
                        let rt = rty.unwrap_or(DataType::Int);
                        if !expr::is_numeric(lt) || !expr::is_numeric(rt) {
                            return Err(DbError::TypeMismatch {
                                expected: "数值",
                                got: if expr::is_numeric(lt) {
                                    rt.name()
                                } else {
                                    lt.name()
                                },
                            });
                        }
                        Some(if lt == DataType::Int && rt == DataType::Int {
                            DataType::Int
                        } else {
                            DataType::Real
                        })
                    }
                    _ => {
                        // 比较：NULL 字面量可与任意类型比较
                        match (lty, rty) {
                            (Some(a), Some(b)) if !expr::same_family(a, b) => {
                                return Err(DbError::TypeMismatch {
                                    expected: a.name(),
                                    got: b.name(),
                                })
                            }
                            _ => {}
                        }
                        Some(DataType::Bool)
                    }
                };

                Ok(fold(
                    Expr::Binary {
                        op: *op,
                        left: Box::new(l.expr),
                        right: Box::new(r.expr),
                    },
                    out_ty,
                ))
            }
            AstExpr::IsNull { expr, negated } => {
                let b = self.bind_expr(expr, scope)?;
                Ok(fold(
                    Expr::IsNull {
                        expr: Box::new(b.expr),
                        negated: *negated,
                    },
                    Some(DataType::Bool),
                ))
            }
            AstExpr::Func { name, .. } => Err(DbError::Unsupported(format!(
                "函数 {name} 目前只能出现在 SELECT 列表里（且仅 COUNT）"
            ))),
            AstExpr::Star => Err(DbError::Unsupported("* 不能出现在这里".into())),
        }
    }
}

/// JOIN 链上的一个连接点：右表的 ON 条件（右表按顺序对应 `tables[i + 1]`）。
struct JoinSpec {
    on: Option<AstExpr>,
}

fn require_bool(b: &Bound, _ctx: &str) -> Result<()> {
    match b.ty {
        Some(DataType::Bool) | None => Ok(()),
        Some(other) => Err(DbError::TypeMismatch {
            expected: "BOOL",
            got: other.name(),
        }),
    }
}

/// 赋值兼容性（INSERT/UPDATE）：允许 INT → REAL，其余必须同类。
fn check_assignable(b: &Bound, target: DataType, _col_name: &str) -> Result<()> {
    match b.ty {
        None => Ok(()), // NULL 交给 NOT NULL 约束在运行期判断
        Some(t) if t == target => Ok(()),
        Some(DataType::Int) if target == DataType::Real => Ok(()),
        Some(t) => Err(DbError::TypeMismatch {
            expected: target.name(),
            got: t.name(),
        }),
    }
}

/// 常量折叠（§8.4 规则 3）。折叠失败（如除以 0）保留原表达式，让错误在运行期报出。
fn fold(expr: Expr, ty: Option<DataType>) -> Bound {
    if !contains_const_only(&expr) {
        return Bound { expr, ty };
    }
    match expr.eval(&[]) {
        Ok(v) => Bound {
            ty: v.data_type().or(ty),
            expr: Expr::Const(v),
        },
        Err(_) => Bound { expr, ty },
    }
}

fn contains_const_only(e: &Expr) -> bool {
    match e {
        Expr::Const(_) => true,
        Expr::Column { .. } => false,
        Expr::Unary { expr, .. } => contains_const_only(expr),
        Expr::Binary { left, right, .. } => contains_const_only(left) && contains_const_only(right),
        Expr::IsNull { expr, .. } => contains_const_only(expr),
    }
}

/// 把 `a AND b AND c` 拆成 `[a, b, c]`；非 AND 表达式原样返回。
fn split_conjuncts(e: Expr) -> Vec<Expr> {
    match e {
        Expr::Binary {
            op: BinOp::And,
            left,
            right,
        } => {
            let mut v = split_conjuncts(*left);
            v.extend(split_conjuncts(*right));
            v
        }
        other => vec![other],
    }
}

/// 表达式引用的列是否全部落在 `[start, end)` 内。
fn refs_within(e: &Expr, start: usize, end: usize) -> bool {
    let mut ok = true;
    walk_columns(e, &mut |idx| {
        if idx < start || idx >= end {
            ok = false;
        }
    });
    ok
}

fn walk_columns(e: &Expr, f: &mut impl FnMut(usize)) {
    match e {
        Expr::Const(_) => {}
        Expr::Column { idx, .. } => f(*idx),
        Expr::Unary { expr, .. } => walk_columns(expr, f),
        Expr::Binary { left, right, .. } => {
            walk_columns(left, f);
            walk_columns(right, f);
        }
        Expr::IsNull { expr, .. } => walk_columns(expr, f),
    }
}

/// 找 `col = 常量` 里的常量。两侧都认（`1 = id` 等价于 `id = 1`）。
fn const_eq(preds: &[Expr], target: usize) -> Option<Value> {
    for p in preds {
        let Expr::Binary {
            op: BinOp::Eq,
            left,
            right,
        } = p
        else {
            continue;
        };
        if let (Expr::Column { idx, .. }, Expr::Const(v)) = (&**left, &**right) {
            if *idx == target {
                return Some(v.clone());
            }
        }
        if let (Expr::Const(v), Expr::Column { idx, .. }) = (&**left, &**right) {
            if *idx == target {
                return Some(v.clone());
            }
        }
    }
    None
}

/// 索引某一列上的一个界：`(常量, 是否含端点)`。
type KeyBound = Option<(Value, bool)>;

/// 找 `col <op> 常量` 里的下界与上界（各取第一个）。
///
/// 只取**一个**边界是刻意的：`b > 5 AND b > 9` 取到 5 只是区间放宽，残余谓词会再
/// 过滤一次，结果仍然正确；反向取窄就会丢行。宽度不足可以容忍，过窄不行。
fn const_range(preds: &[Expr], target: usize) -> (KeyBound, KeyBound) {
    let mut lo = None;
    let mut hi = None;
    for p in preds {
        let Expr::Binary { op, left, right } = p else {
            continue;
        };
        // 归一成「列 在左、常量在右」；常量在左时把运算符翻转
        let (op, v) = match (&**left, &**right) {
            (Expr::Column { idx, .. }, Expr::Const(v)) if *idx == target => (*op, v),
            (Expr::Const(v), Expr::Column { idx, .. }) if *idx == target => (flip(*op), v),
            _ => continue,
        };
        match op {
            BinOp::Gt if lo.is_none() => lo = Some((v.clone(), false)),
            BinOp::GtEq if lo.is_none() => lo = Some((v.clone(), true)),
            BinOp::Lt if hi.is_none() => hi = Some((v.clone(), false)),
            BinOp::LtEq if hi.is_none() => hi = Some((v.clone(), true)),
            _ => {}
        }
    }
    (lo, hi)
}

/// `a > b` 等价于 `b < a`：常量在左边时用它换算出「列在左边」的形式。
fn flip(op: BinOp) -> BinOp {
    match op {
        BinOp::Lt => BinOp::Gt,
        BinOp::LtEq => BinOp::GtEq,
        BinOp::Gt => BinOp::Lt,
        BinOp::GtEq => BinOp::LtEq,
        other => other,
    }
}

/// 把常量归一成列的类型（`INT` 常量写进 `REAL` 列时必须先转成 REAL，
/// 否则编码出来的标签不同，索引比的是 `01…` 而存的是 `02…`，点查会静默漏行）。
fn coerce_to(v: Value, ty: DataType) -> Option<Value> {
    if v.is_null() {
        // `col = NULL` 恒为 UNKNOWN，拿它去定位索引只会白扫一段区间
        return None;
    }
    coerce(v, ty).ok()
}

fn is_count(e: &AstExpr) -> bool {
    matches!(e, AstExpr::Func { name, .. } if name.eq_ignore_ascii_case("COUNT"))
}

fn labels(scope: &Scope) -> Vec<String> {
    scope
        .cols
        .iter()
        .map(|c| {
            let dup = scope
                .cols
                .iter()
                .filter(|o| o.name.eq_ignore_ascii_case(&c.name))
                .count()
                > 1;
            if dup {
                format!("{}.{}", c.table, c.name)
            } else {
                c.name.clone()
            }
        })
        .collect()
}

/// `ORDER BY <别名>`：把输出别名还原成它对应的表达式。
fn alias_binding(e: &AstExpr, items: &SelectItems, scope: &Scope) -> Option<Expr> {
    let name = match e {
        AstExpr::Column { table: None, name } => name,
        _ => return None,
    };
    let list = match items {
        SelectItems::List(l) => l,
        SelectItems::Star => return None,
    };
    for it in list {
        let Some(alias) = it.alias.as_deref() else {
            continue;
        };
        if !alias.eq_ignore_ascii_case(name) {
            continue;
        }
        // 别名对应的是已绑定的输出列；这里借用 scope 重新解析一次
        if let AstExpr::Column { table, name } = &it.expr {
            if let Ok(idx) = scope.find(table.as_deref(), name) {
                return Some(Expr::Column {
                    idx,
                    name: name.clone(),
                });
            }
        }
    }
    None
}

/// 沿「扫描之上只允许 Filter/Sort」的链路收集列引用，返回被扫的表 id。
///
/// 返回 `None` 表示链路上有 JOIN、聚合或别的算子——这类形状不做投影裁剪。
fn chain_columns(node: &Node, out: &mut Vec<u16>) -> Option<i64> {
    match node {
        Node::SeqScan {
            table_id, filter, ..
        } => {
            if let Some(f) = filter {
                walk_columns(f, &mut |i| out.push(i as u16));
            }
            Some(*table_id)
        }
        Node::IndexScan {
            table_id, filter, ..
        } => {
            if let Some(f) = filter {
                walk_columns(f, &mut |i| out.push(i as u16));
            }
            Some(*table_id)
        }
        Node::Filter { input, pred } => {
            walk_columns(pred, &mut |i| out.push(i as u16));
            chain_columns(input, out)
        }
        Node::Sort { input, keys } => {
            for (e, _) in keys {
                walk_columns(e, &mut |i| out.push(i as u16));
            }
            chain_columns(input, out)
        }
        _ => None,
    }
}

fn set_projection(node: &mut Node, cols: &[u16]) {
    match node {
        Node::SeqScan { projection, .. } | Node::IndexScan { projection, .. } => {
            *projection = Some(cols.to_vec());
        }
        Node::Filter { input, .. } => set_projection(input, cols),
        Node::Sort { input, .. } => set_projection(input, cols),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::schema::Column;
    use crate::sql::parser::parse_one;
    use crate::storage::buffer_pool::BufferPool;
    use crate::storage::pager::Pager;
    use std::path::{Path, PathBuf};

    fn temp_path(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "minidb_binder_{tag}_{}_{}.db",
            std::process::id(),
            nanos
        ))
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(crate::db::wal_path_for(path));
    }

    fn with_catalog<T>(tag: &str, f: impl FnOnce(&BufferPool, &mut Catalog) -> T) -> T {
        let path = temp_path(tag);
        let pager = Pager::open_or_create(&path).unwrap();
        let pool = BufferPool::new(pager, 16).unwrap();
        let mut cat = Catalog::open(&pool).unwrap();
        let out = f(&pool, &mut cat);
        drop(cat);
        cleanup(&path);
        out
    }

    fn users(cat: &mut Catalog, pool: &BufferPool) -> i64 {
        let schema = Schema::new(vec![
            Column::new("id", DataType::Int).primary_key(),
            Column::new("name", DataType::Text),
            Column::new("score", DataType::Real),
        ])
        .unwrap();
        let id = cat.create_table(pool, "users", schema).unwrap();
        cat.create_index(pool, "idx_name", id, vec![1], false)
            .unwrap();
        id
    }

    #[test]
    fn binds_column_names_case_insensitively() {
        with_catalog("case", |pool, cat| {
            users(cat, pool);
            let b = Binder::new(cat);
            let plan = b
                .bind(&parse_one("select ID, NaMe from USERS").unwrap())
                .unwrap();
            match plan {
                Plan::Query { columns, .. } => assert_eq!(columns, vec!["id", "name"]),
                other => panic!("{other:?}"),
            }
        });
    }

    #[test]
    fn unknown_and_ambiguous_columns_are_errors() {
        with_catalog("amb", |pool, cat| {
            users(cat, pool);
            let schema = Schema::new(vec![
                Column::new("id", DataType::Int),
                Column::new("uid", DataType::Int),
            ])
            .unwrap();
            cat.create_table(pool, "orders", schema).unwrap();
            let b = Binder::new(cat);
            assert!(b
                .bind(&parse_one("select nope from users").unwrap())
                .is_err());
            assert!(
                b.bind(&parse_one("select id from users, orders").unwrap())
                    .is_err(),
                "同名列不加限定必须报歧义"
            );
            assert!(b
                .bind(&parse_one("select users.id from users, orders").unwrap())
                .is_ok());
        });
    }

    #[test]
    fn equality_on_indexed_column_becomes_index_scan() {
        with_catalog("idx", |pool, cat| {
            users(cat, pool);
            let b = Binder::new(cat);
            let plan = b
                .bind(&parse_one("select id from users where name = 'bob'").unwrap())
                .unwrap();
            let text = plan.explain_text();
            assert!(text.contains("IndexScan idx_name"), "{text}");

            // 非等值条件仍是全表扫描
            let plan = b
                .bind(&parse_one("select id from users where score > 1").unwrap())
                .unwrap();
            assert!(plan.explain_text().contains("SeqScan users"));
        });
    }

    #[test]
    fn type_errors_are_caught_at_bind_time() {
        with_catalog("types", |pool, cat| {
            users(cat, pool);
            let b = Binder::new(cat);
            assert!(b
                .bind(&parse_one("select * from users where name > 1").unwrap())
                .is_err());
            assert!(b
                .bind(&parse_one("select * from users where id").unwrap())
                .is_err());
            assert!(b
                .bind(&parse_one("insert into users values ('x', 'y', 1.0)").unwrap())
                .is_err());
        });
    }

    #[test]
    fn constants_fold() {
        with_catalog("fold", |pool, cat| {
            users(cat, pool);
            let b = Binder::new(cat);
            let plan = b.bind(&parse_one("select 1 + 2 * 3").unwrap()).unwrap();
            assert!(
                plan.explain_text().contains("Project"),
                "{}",
                plan.explain_text()
            );
            // 折叠后的常量应出现在投影项里
            if let Plan::Query { node, .. } = &plan {
                let s = node.explain(0);
                assert!(s.contains('7'), "常量折叠失败: {s}");
            }
        });
    }
}
