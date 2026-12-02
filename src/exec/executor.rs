//! Volcano 执行器（DESIGN §8.3）：每个算子实现「拉一行」，`next()` 返回 `None` 即结束。
//!
//! # 两个扫描算子不是同一种东西
//!
//! `SeqScan` 是**流式**的（M8）：它持有 `HeapCursor`，`next()` 一次拉一行，上层
//! 停（`LIMIT 10`）扫描就停，延迟与表大小无关。`IndexScan` 仍然先物化——它要先
//! 走完整棵 B+Tree 拿到全部 RID，再逐个回表；物化的是「候选 RID 对应的行」，
//! 数量由区间宽度决定而不是表大小，所以没有同样的延迟问题。
//!
//! 两者都实现同一个 `next()`，把 `SeqScan` 从物化换成游标时上层算子一行没改——
//! 这正是 Volcano 接口的价值（ADR 23 的账单在 M8 结清）。
//!
//! # 三处「少干活」的地方
//!
//! - `LIMIT n`：读到第 n 行就不再问下游要（`Exec::Limit` 早停）；
//! - `ORDER BY ... LIMIT n`：截断下推给 `Sort`，只维护 n 行的有序数组（`bounded_sort`）；
//! - `COUNT(*)` 且无 `WHERE`：直接数堆页里的活槽位，连行都不解码（`CountHeap`）。
//!
//! # DML 为什么不走 `next()`
//!
//! UPDATE/DELETE 需要 `Rid`，而 `Vec<Value>` 里没有它。这里用 `collect_rid_rows`
//! 单独处理 DML 的输入子树（binder 保证它只会是扫描 + 过滤），避免让所有算子
//! 都背上「可能带 Rid」的负担。

use std::cmp::Ordering;

use crate::btree::key::encode_key;
use crate::btree::tree::BTree;
use crate::catalog::{Catalog, IndexMeta, PK_INDEX_PREFIX};
use crate::common::error::{DbError, Result};
use crate::common::rid::Rid;
use crate::db::Db;
use crate::exec::expr::{compare_for_sort, Expr};
use crate::exec::plan::{Node, Plan};
use crate::exec::range::{bounds_of, KeyBounds};
use crate::heap::table_heap::{HeapCursor, TableHeap};
use crate::record::format::{Tuple, Value};
use crate::record::schema::{DataType, Schema};
use crate::storage::buffer_pool::BufferPool;
use crate::txn::{undo, Snapshot, TxnManager};

/// 一条语句的执行结果。DDL/DML 只有 `notice`，查询有列与行。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ResultSet {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub notice: Option<String>,
}

impl ResultSet {
    pub fn notice(msg: impl Into<String>) -> Self {
        ResultSet {
            columns: Vec::new(),
            rows: Vec::new(),
            notice: Some(msg.into()),
        }
    }
}

/// 执行一条已绑定的计划。
pub fn execute(
    pool: &BufferPool,
    catalog: &mut Catalog,
    db: &Db,
    txns: &mut TxnManager,
    plan: Plan,
) -> Result<ResultSet> {
    match plan {
        Plan::Query { node, columns } => {
            let vis = Snapshot::new(db.current_txn(), txns);
            let mut exec = build(&node, pool, catalog, &vis)?;
            let mut rows = Vec::new();
            while let Some(row) = exec.next()? {
                rows.push(row);
            }
            Ok(ResultSet {
                columns,
                rows,
                notice: None,
            })
        }
        Plan::Insert {
            table_id, rows, ..
        } => {
            let vis = Snapshot::new(db.current_txn(), txns);
            exec_insert(pool, catalog, table_id, &rows, &vis)
        }
        Plan::Update {
            table_id,
            input,
            assigns,
            ..
        } => {
            let vis = Snapshot::new(db.current_txn(), txns);
            exec_update(pool, catalog, table_id, &input, &assigns, &vis)
        }
        Plan::Delete { table_id, input, .. } => {
            let vis = Snapshot::new(db.current_txn(), txns);
            exec_delete(pool, catalog, table_id, &input, &vis)
        }
        Plan::Vacuum { tables } => {
            // VACUUM 的前提是「此刻没有活动事务」：它只回收已终结的版本，
            // 而「是否终结」的判据来自 TxnManager，一个还在跑的写事务会让
            // 判据失效（它的行可能正要被回滚读到）。
            let active = db.current_txn();
            if active.is_some() {
                return Err(DbError::Unsupported(
                    "VACUUM 不能在事务内执行（请先 COMMIT 或 ROLLBACK）".into(),
                ));
            }
            let mut total = crate::heap::VacuumStats::default();
            for (table_id, _name) in &tables {
                let stats = catalog
                    .heap_mut(*table_id)
                    .ok_or(DbError::Internal("VACUUM 目标表没有堆"))?
                    .vacuum(pool, txns, active)?;
                total.pages += stats.pages;
                total.rows += stats.rows;
                total.bytes += stats.bytes;
            }
            Ok(ResultSet::notice(format!(
                "VACUUM 完成：压缩 {} 页，回收 {} 行版本（{} 字节）",
                total.pages, total.rows, total.bytes
            )))
        }
        Plan::CreateTable { name, schema } => {
            let pk = schema.primary_key_index();
            let pk_col = schema.columns().get(pk.unwrap_or(0)).map(|c| c.name.clone());
            let table_id = catalog.create_table(pool, &name, schema)?;
            let mut msg = format!("表 {name} 已创建");
            if let (Some(pk_idx), Some(col)) = (pk, pk_col) {
                let idx_name = format!("{PK_INDEX_PREFIX}{name}");
                catalog.create_index(pool, &idx_name, table_id, vec![pk_idx], true)?;
                msg.push_str(&format!("（自动创建主键索引 {idx_name} ON {col}）"));
            }
            Ok(ResultSet::notice(msg))
        }
        Plan::CreateIndex {
            name,
            table,
            table_id,
            columns,
            unique,
            ..
        } => {
            catalog.create_index(pool, &name, table_id, columns.clone(), unique)?;
            // 回填已有行：索引必须覆盖建索引之前写入的数据
            let meta = catalog
                .table_by_id(table_id)
                .ok_or(DbError::Internal("建索引后表消失了"))?
                .clone();
            let idx = (*catalog
                .index(&name)
                .ok_or(DbError::Internal("索引未登记"))?)
            .clone();
            let heap = catalog
                .heap(table_id)
                .ok_or(DbError::Internal("表堆缺失"))?;
            let mut pairs: Vec<(Rid, Vec<Value>)> = Vec::new();
            let vis = Snapshot::new(db.current_txn(), txns);
            heap.scan_visible(pool, &vis, |rid, bytes| {
                let t = Tuple::decode(&meta.schema, bytes)?;
                pairs.push((rid, t.values));
                Ok(())
            })?;
            let tree = BTree::open(pool, idx.index_id, idx.anchor_page)?;
            for (rid, values) in pairs {
                let key = index_key(&idx, &values, &table)?;
                if unique {
                    let existing = tree.get(pool, &key)?;
                    if existing.iter().any(|r| *r != rid) {
                        return Err(DbError::AlreadyExists(format!(
                            "唯一索引 {name} 回填失败：键已重复"
                        )));
                    }
                }
                tree.insert(pool, &key, rid)?;
            }
            Ok(ResultSet::notice(format!(
                "索引 {name} ON {table} 已创建{}",
                if unique { "（UNIQUE）" } else { "" }
            )))
        }
        Plan::DropTable { name } => {
            catalog.drop_table(pool, &name)?;
            Ok(ResultSet::notice(format!("表 {name} 已删除")))
        }
        Plan::DropIndex { name } => {
            catalog.drop_index(pool, &name)?;
            Ok(ResultSet::notice(format!("索引 {name} 已删除")))
        }
        Plan::Explain { inner } => Ok(ResultSet {
            columns: vec!["plan".into()],
            rows: vec![vec![Value::Text(inner.explain_text())]],
            notice: None,
        }),
        Plan::Begin => {
            let txn = db.begin()?;
            Ok(ResultSet::notice(format!("事务 {txn} 已开始")))
        }
        Plan::Commit => {
            let txn = db
                .current_txn()
                .ok_or_else(|| DbError::Unsupported("没有活跃事务".into()))?;
            db.commit(txn)?;
            Ok(ResultSet::notice(format!("事务 {txn} 已提交")))
        }
        Plan::Rollback => {
            let txn = db
                .current_txn()
                .ok_or_else(|| DbError::Unsupported("没有活跃事务".into()))?;
            let stats = undo::rollback_txn(pool, catalog, db, txn)?;
            db.abort(txn)?;
            txns.mark_aborted(txn);
            Ok(ResultSet::notice(format!(
                "事务 {txn} 已回滚（撤销 {} 条日志记录：{} 行、{} 个索引条目）",
                stats.records, stats.rows, stats.index_entries
            )))
        }
    }
}

// ---------- 查询算子 ----------

enum Exec<'a> {
    SingleRow {
        done: bool,
    },
    Seq {
        pool: &'a BufferPool,
        vis: &'a Snapshot<'a>,
        schema: Schema,
        filter: Option<Expr>,
        /// 投影裁剪：只解码这些列（`None` = 全列）
        projection: Option<Vec<u16>>,
        cursor: HeapCursor,
    },
    Index {
        pool: &'a BufferPool,
        vis: &'a Snapshot<'a>,
        catalog: &'a Catalog,
        table_id: i64,
        index_id: i64,
        bounds: KeyBounds,
        filter: Option<Expr>,
        /// 投影裁剪：只解码这些列（`None` = 全列）
        projection: Option<Vec<u16>>,
        /// 只缓存 RID（M9）：行本身等要到第几行才回表读第几行
        rids: Vec<Rid>,
        pos: usize,
        loaded: bool,
    },
    Filter {
        input: Box<Exec<'a>>,
        pred: Expr,
    },
    Project {
        input: Box<Exec<'a>>,
        items: Vec<(Expr, String)>,
    },
    Join {
        left: Box<Exec<'a>>,
        right: Box<Exec<'a>>,
        on: Option<Expr>,
        right_rows: Vec<Vec<Value>>,
        left_row: Option<Vec<Value>>,
        idx: usize,
        loaded: bool,
    },
    Sort {
        input: Box<Exec<'a>>,
        keys: Vec<(Expr, bool)>,
        /// 只保留前 N 行（`ORDER BY ... LIMIT n` 的截断下推，M8）
        cap: Option<usize>,
        rows: Vec<Vec<Value>>,
        pos: usize,
        loaded: bool,
    },
    Limit {
        input: Box<Exec<'a>>,
        limit: Option<u64>,
        offset: u64,
        skipped: u64,
        emitted: u64,
    },
    Count {
        input: Box<Exec<'a>>,
        star: bool,
        expr: Option<Expr>,
        done: bool,
    },
    /// `COUNT(*)` 无过滤的快路径：只数槽位，不解码整行（M8）。
    CountHeap {
        pool: &'a BufferPool,
        vis: &'a Snapshot<'a>,
        heap: TableHeap,
        done: bool,
    },
}

impl<'a> Exec<'a> {
    fn next(&mut self) -> Result<Option<Vec<Value>>> {
        match self {
            Exec::SingleRow { done } => {
                if *done {
                    Ok(None)
                } else {
                    *done = true;
                    Ok(Some(Vec::new()))
                }
            }
            Exec::Seq {
                pool,
                vis,
                schema,
                filter,
                projection,
                cursor,
            } => loop {
                // 关键点：这里是「拉一行」，不是「装一页」。上层一停，扫描就停。
                let Some((_, bytes)) = cursor.next(pool, vis)? else {
                    return Ok(None);
                };
                let t = match projection {
                    Some(cols) => Tuple::decode_selected(schema, bytes, cols)?,
                    None => Tuple::decode(schema, bytes)?,
                };
                if let Some(f) = filter {
                    if !f.eval_predicate(&t.values)? {
                        continue;
                    }
                }
                return Ok(Some(t.values));
            },
            Exec::Index {
                pool,
                vis,
                catalog,
                table_id,
                index_id,
                bounds,
                filter,
                projection,
                rids,
                pos,
                loaded,
            } => {
                if !*loaded {
                    *rids = index_scan_rids(pool, catalog, *table_id, *index_id, bounds)?;
                    *loaded = true;
                }
                // 逐条回表：`LIMIT 10` 只读 10 个堆页，而不是把命中区间的行全部读出来
                while *pos < rids.len() {
                    let rid = rids[*pos];
                    *pos += 1;
                    if let Some(values) = fetch_indexed_row(
                        pool,
                        catalog,
                        *table_id,
                        filter.as_ref(),
                        projection.as_deref(),
                        vis,
                        rid,
                    )? {
                        return Ok(Some(values));
                    }
                }
                Ok(None)
            }
            Exec::Filter { input, pred } => loop {
                match input.next()? {
                    None => return Ok(None),
                    Some(row) => {
                        if pred.eval_predicate(&row)? {
                            return Ok(Some(row));
                        }
                    }
                }
            },
            Exec::Project { input, items } => match input.next()? {
                None => Ok(None),
                Some(row) => {
                    let mut out = Vec::with_capacity(items.len());
                    for (e, _) in items {
                        out.push(e.eval(&row)?);
                    }
                    Ok(Some(out))
                }
            },
            Exec::Join {
                left,
                right,
                on,
                right_rows,
                left_row,
                idx,
                loaded,
            } => {
                if !*loaded {
                    let mut buf = Vec::new();
                    while let Some(r) = right.next()? {
                        buf.push(r);
                    }
                    *right_rows = buf;
                    *loaded = true;
                }
                loop {
                    if left_row.is_none() {
                        match left.next()? {
                            None => return Ok(None),
                            Some(l) => {
                                *left_row = Some(l);
                                *idx = 0;
                            }
                        }
                    }
                    let l = left_row.as_ref().expect("刚刚填充");
                    while *idx < right_rows.len() {
                        let r = &right_rows[*idx];
                        *idx += 1;
                        let mut combined = l.clone();
                        combined.extend(r.iter().cloned());
                        let keep = match on {
                            None => true,
                            Some(e) => e.eval_predicate(&combined)?,
                        };
                        if keep {
                            return Ok(Some(combined));
                        }
                    }
                    *left_row = None;
                }
            }
            Exec::Sort {
                input,
                keys,
                cap,
                rows,
                pos,
                loaded,
            } => {
                if !*loaded {
                    if let Some(cap) = *cap {
                        *rows = bounded_sort(input, keys, cap)?;
                    } else {
                        *rows = full_sort(input, keys)?;
                    }
                    *loaded = true;
                }
                let out = rows.get(*pos).cloned();
                if out.is_some() {
                    *pos += 1;
                }
                Ok(out)
            }
            Exec::Limit {
                input,
                limit,
                offset,
                skipped,
                emitted,
            } => {
                while *skipped < *offset {
                    if input.next()?.is_none() {
                        return Ok(None);
                    }
                    *skipped += 1;
                }
                if let Some(l) = limit {
                    if *emitted >= *l {
                        return Ok(None);
                    }
                }
                match input.next()? {
                    None => Ok(None),
                    Some(r) => {
                        *emitted += 1;
                        Ok(Some(r))
                    }
                }
            }
            Exec::Count {
                input,
                star,
                expr,
                done,
            } => {
                if *done {
                    return Ok(None);
                }
                *done = true;
                let mut n: i64 = 0;
                while let Some(row) = input.next()? {
                    let count_it = if *star {
                        true
                    } else {
                        match expr {
                            Some(e) => !e.eval(&row)?.is_null(),
                            None => true,
                        }
                    };
                    if count_it {
                        n += 1;
                    }
                }
                Ok(Some(vec![Value::Int(n)]))
            }
            Exec::CountHeap {
                pool,
                vis,
                heap,
                done,
            } => {
                if *done {
                    return Ok(None);
                }
                *done = true;
                let n = heap.count_visible(pool, vis)?;
                Ok(Some(vec![Value::Int(n as i64)]))
            }
        }
    }
}

/// 比较两行的排序键。求值错误塞进 `err`——`sort_by` / `binary_search_by` 的
/// 闭包只能返回 `Ordering`，没有地方放 `Result`。
fn compare_rows(a: &[Value], b: &[Value], keys: &[(Expr, bool)], err: &mut Option<DbError>) -> Ordering {
    if err.is_some() {
        return Ordering::Equal;
    }
    for (e, asc) in keys.iter() {
        let (Ok(va), Ok(vb)) = (e.eval(a), e.eval(b)) else {
            *err = Some(DbError::Eval("排序键求值失败".into()));
            return Ordering::Equal;
        };
        match compare_for_sort(&va, &vb) {
            Ok(Ordering::Equal) => continue,
            Ok(o) => return if *asc { o } else { o.reverse() },
            Err(e) => {
                *err = Some(e);
                return Ordering::Equal;
            }
        }
    }
    Ordering::Equal
}

fn full_sort(
    input: &mut Exec<'_>,
    keys: &[(Expr, bool)],
) -> Result<Vec<Vec<Value>>> {
    let mut buf = Vec::new();
    while let Some(r) = input.next()? {
        buf.push(r);
    }
    // 排完再抛：顺序已无意义，但错误信息是准确的
    let mut err: Option<DbError> = None;
    buf.sort_by(|a, b| compare_rows(a, b, keys, &mut err));
    match err {
        Some(e) => Err(e),
        None => Ok(buf),
    }
}

/// 有界排序：只维护「到目前为止最好的 `cap` 行」。
///
/// # 为什么值得单独写
///
/// `ORDER BY x LIMIT 10` 在 10 万行的表上，完整排序要物化 10 万行再排，
/// 而这 10 万行里 99990 行从来没被输出过。这里用「有序数组 + 二分插入」把
/// 内存压到 O(cap)：先和当前最差的一行比，比不过就直接丢（绝大多数行走这条
/// 分支，只花一次比较）；比得过才二分找位置并插入。
///
/// # 相等的键
///
/// 落选的是「与边界行完全相等」的那些行。SQL 不保证 ORDER BY 里并列行的顺序，
/// 所以这里丢掉哪个都合法——但这确实意味着并发之外的场景下，同一张表两次
/// `LIMIT` 查询也可能返回不同的并列行，这是标准允许的。
fn bounded_sort(
    input: &mut Exec<'_>,
    keys: &[(Expr, bool)],
    cap: usize,
) -> Result<Vec<Vec<Value>>> {
    let mut kept: Vec<Vec<Value>> = Vec::new();
    if cap == 0 {
        return Ok(kept); // LIMIT 0：连一行都不用读
    }
    let mut err: Option<DbError> = None;
    while let Some(r) = input.next()? {
        // 快速拒绝：绝大多数行不该进榜
        if kept.len() >= cap {
            let worst = kept.last().expect("cap > 0 且已填满");
            if compare_rows(&r, worst, keys, &mut err) != Ordering::Less {
                continue;
            }
        }
        let at = kept
            .binary_search_by(|probe| compare_rows(probe, &r, keys, &mut err))
            .unwrap_or_else(|e| e);
        kept.insert(at, r);
        if kept.len() > cap {
            kept.pop();
        }
    }
    match err {
        Some(e) => Err(e),
        None => Ok(kept),
    }
}

fn build<'a>(
    node: &Node,
    pool: &'a BufferPool,
    catalog: &'a Catalog,
    vis: &'a Snapshot<'a>,
) -> Result<Exec<'a>> {
    Ok(match node {
        Node::SingleRow => Exec::SingleRow { done: false },
        Node::SeqScan {
            table_id,
            filter,
            projection,
            ..
        } => {
            let meta = catalog
                .table_by_id(*table_id)
                .ok_or(DbError::Internal("扫描的表不在 catalog 里"))?;
            let heap = catalog
                .heap(*table_id)
                .ok_or(DbError::Internal("扫描的表没有堆"))?;
            Exec::Seq {
                pool,
                vis,
                schema: meta.schema.clone(),
                filter: filter.clone(),
                projection: projection.clone(),
                cursor: heap.cursor(),
            }
        }
        Node::IndexScan {
            table_id,
            index_id,
            range,
            filter,
            projection,
            ..
        } => {
            // 键表达式在 binder 里已被限制成常量，这里求值不需要行上下文
            let eq: Vec<Value> = range
                .eq
                .iter()
                .map(|t| t.value.eval(&[]))
                .collect::<Result<_>>()?;
            let lower = match &range.lower {
                Some((t, inc)) => Some((t.value.eval(&[])?, *inc)),
                None => None,
            };
            let upper = match &range.upper {
                Some((t, inc)) => Some((t.value.eval(&[])?, *inc)),
                None => None,
            };
            Exec::Index {
                pool,
                vis,
                catalog,
                table_id: *table_id,
                index_id: *index_id,
                bounds: bounds_of(&eq, lower, upper),
                filter: filter.clone(),
                projection: projection.clone(),
                rids: Vec::new(),
                pos: 0,
                loaded: false,
            }
        }
        Node::Filter { input, pred } => Exec::Filter {
            input: Box::new(build(input, pool, catalog, vis)?),
            pred: pred.clone(),
        },
        Node::Project { input, items } => Exec::Project {
            input: Box::new(build(input, pool, catalog, vis)?),
            items: items.clone(),
        },
        Node::Join {
            left,
            right,
            on,
        } => {
            // 右表在左边之上，所以左表的列下标保持不变——这是 binder 建 scope 的顺序
            let l = build(left, pool, catalog, vis)?;
            let r = build(right, pool, catalog, vis)?;
            Exec::Join {
                left: Box::new(l),
                right: Box::new(r),
                on: on.clone(),
                right_rows: Vec::new(),
                left_row: None,
                idx: 0,
                loaded: false,
            }
        }
        Node::Sort { input, keys } => Exec::Sort {
            input: Box::new(build(input, pool, catalog, vis)?),
            keys: keys.clone(),
            cap: None,
            rows: Vec::new(),
            pos: 0,
            loaded: false,
        },
        Node::Limit {
            input,
            limit,
            offset,
        } => {
            // `ORDER BY ... LIMIT n`：把「只要前 n 行」下推给 Sort，省掉全量物化
            // （M8）。注意必须留 `offset + n` 行——前 offset 行会被上面的
            // Limit 丢掉，只留 n 行就不够了。
            if let Some(n) = limit {
                if let Some(exec) = build_limited(input, *offset as usize + *n as usize, pool, catalog, vis)? {
                    return Ok(Exec::Limit {
                        input: Box::new(exec),
                        limit: *limit,
                        offset: *offset,
                        skipped: 0,
                        emitted: 0,
                    });
                }
            }
            Exec::Limit {
                input: Box::new(build(input, pool, catalog, vis)?),
                limit: *limit,
                offset: *offset,
                skipped: 0,
                emitted: 0,
            }
        }
        Node::Count { input, star, expr } => {
            // COUNT(*) 且无过滤：只需要行数，连行都不解码
            if *star && expr.is_none() {
                if let Node::SeqScan {
                    table_id,
                    filter: None,
                    ..
                } = &**input
                {
                    if let Some(heap) = catalog.heap(*table_id) {
                        return Ok(Exec::CountHeap {
                            pool,
                            vis,
                            heap: *heap,
                            done: false,
                        });
                    }
                }
            }
            Exec::Count {
                input: Box::new(build(input, pool, catalog, vis)?),
                star: *star,
                expr: expr.clone(),
                done: false,
            }
        }
    })
}

/// 尝试把 `LIMIT` 的截断意图下推给唯一的 `Sort`：只认 `Sort` 与
/// `Project → Sort` 两种形态（binder 只会产出这两种，ORDER BY 在投影之前生效）。
///
/// 返回 `None` 表示这棵子树里没有可截断的 Sort，调用方走常规路径。
/// 单独成函数是为了不让 `build` 变成一个嵌套的模式匹配迷宫。
fn build_limited<'a>(
    input: &Node,
    keep: usize,
    pool: &'a BufferPool,
    catalog: &'a Catalog,
    vis: &'a Snapshot<'a>,
) -> Result<Option<Exec<'a>>> {
    let sort_with_cap = |node: &Node| -> Result<Option<Exec<'a>>> {
        let Node::Sort { input, keys } = node else {
            return Ok(None);
        };
        Ok(Some(Exec::Sort {
            input: Box::new(build(input, pool, catalog, vis)?),
            keys: keys.clone(),
            cap: Some(keep),
            rows: Vec::new(),
            pos: 0,
            loaded: false,
        }))
    };

    if let Some(exec) = sort_with_cap(input)? {
        return Ok(Some(exec));
    }
    if let Node::Project { input, items } = input {
        if let Some(sort) = sort_with_cap(input)? {
            return Ok(Some(Exec::Project {
                input: Box::new(sort),
                items: items.clone(),
            }));
        }
    }
    Ok(None)
}

// ---------- DML ----------

fn exec_insert(
    pool: &BufferPool,
    catalog: &mut Catalog,
    table_id: i64,
    rows: &[Vec<Expr>],
    vis: &Snapshot<'_>,
) -> Result<ResultSet> {
    let meta = catalog
        .table_by_id(table_id)
        .ok_or_else(|| DbError::NotFound(format!("表 #{table_id}")))?
        .clone();
    let schema = meta.schema.clone();
    let indexes: Vec<IndexMeta> = catalog
        .indexes_for(table_id)
        .into_iter()
        .cloned()
        .collect();

    let mut inserted = 0usize;
    for row in rows {
        let mut values = Vec::with_capacity(schema.len());
        for (expr, col) in row.iter().zip(schema.columns()) {
            values.push(coerce(expr.eval(&[])?, col.ty)?);
        }
        check_not_null(&schema, &values)?;
        let tuple = Tuple::new(values).with_xmin(vis.self_txn.unwrap_or(0));

        // 唯一性先查，避免「插进堆表后才发现冲突」
        for idx in &indexes {
            if idx.unique {
                check_unique(pool, catalog, &schema, idx, &tuple.values, None, vis)?;
            }
        }

        let bytes = tuple.encode(&schema)?;
        // 借用顺序：`check_unique` 要 `&Catalog`，插入要 `&mut TableHeap`，
        // 两者不能同时借，所以堆的 `&mut` 只在这两行之间存活。
        let rid = catalog
            .heap_mut(table_id)
            .ok_or(DbError::Internal("表没有堆"))?
            .insert(pool, &bytes)?;
        for idx in &indexes {
            let key = index_key(idx, &tuple.values, &meta.name)?;
            let tree = BTree::open(pool, idx.index_id, idx.anchor_page)?;
            tree.insert(pool, &key, rid)?;
        }
        inserted += 1;
    }
    Ok(ResultSet::notice(format!(
        "已插入 {inserted} 行到 {}",
        meta.name
    )))
}

fn exec_update(
    pool: &BufferPool,
    catalog: &mut Catalog,
    table_id: i64,
    input: &Node,
    assigns: &[(usize, Expr)],
    vis: &Snapshot<'_>,
) -> Result<ResultSet> {
    let meta = catalog
        .table_by_id(table_id)
        .ok_or_else(|| DbError::NotFound(format!("表 #{table_id}")))?
        .clone();
    let schema = meta.schema.clone();
    let indexes: Vec<IndexMeta> = catalog
        .indexes_for(table_id)
        .into_iter()
        .cloned()
        .collect();

    let txn = vis.self_txn.unwrap_or(0);
    let victims = collect_rid_rows(pool, catalog, input, vis)?;

    let mut updated = 0usize;
    for (rid, old_values) in victims {
        let mut new_values = old_values.clone();
        for (col_idx, expr) in assigns {
            let v = expr.eval(&old_values)?;
            new_values[*col_idx] = coerce(v, schema.columns()[*col_idx].ty)?;
        }
        check_not_null(&schema, &new_values)?;
        let tuple = Tuple::new(new_values.clone()).with_xmin(vis.self_txn.unwrap_or(0));

        // 唯一性检查要排除自己这一行（`UPDATE t SET a = a` 不能自撞）
        for idx in &indexes {
            if idx.unique {
                check_unique(pool, catalog, &schema, idx, &tuple.values, Some(rid), vis)?;
            }
        }

        let bytes = tuple.encode(&schema)?;
        let new_rid = catalog
            .heap_mut(table_id)
            .ok_or(DbError::Internal("表没有堆"))?
            .update(pool, rid, &bytes, txn)?;

        // 索引双写：先删旧键条目，再插新条目（rid 可能因搬移而变）
        for idx in &indexes {
            let tree = BTree::open(pool, idx.index_id, idx.anchor_page)?;
            let old_key = index_key(idx, &old_values, &meta.name)?;
            tree.delete(pool, &old_key, rid)?;
            let new_key = index_key(idx, &new_values, &meta.name)?;
            tree.insert(pool, &new_key, new_rid)?;
        }
        updated += 1;
    }
    Ok(ResultSet::notice(format!(
        "已更新 {updated} 行于 {}",
        meta.name
    )))
}

fn exec_delete(
    pool: &BufferPool,
    catalog: &mut Catalog,
    table_id: i64,
    input: &Node,
    vis: &Snapshot<'_>,
) -> Result<ResultSet> {
    let meta = catalog
        .table_by_id(table_id)
        .ok_or_else(|| DbError::NotFound(format!("表 #{table_id}")))?
        .clone();
    let indexes: Vec<IndexMeta> = catalog
        .indexes_for(table_id)
        .into_iter()
        .cloned()
        .collect();

    let txn = vis.self_txn.unwrap_or(0);
    let victims = collect_rid_rows(pool, catalog, input, vis)?;

    let mut deleted = 0usize;
    for (rid, values) in victims {
        let removed = catalog
            .heap_mut(table_id)
            .ok_or(DbError::Internal("表没有堆"))?
            .delete(pool, rid, txn)?;
        if !removed {
            continue;
        }
        for idx in &indexes {
            let tree = BTree::open(pool, idx.index_id, idx.anchor_page)?;
            let key = index_key(idx, &values, &meta.name)?;
            tree.delete(pool, &key, rid)?;
        }
        deleted += 1;
    }
    Ok(ResultSet::notice(format!(
        "已删除 {deleted} 行于 {}",
        meta.name
    )))
}

/// 沿索引扫一段区间并回表取行。查询算子与 DML 共用这一份，保证两条路径看到同一批行。
///
/// 「索引是提示、堆才是真相」在这里落实为三道闸：索引条目指向的槽位可能已被回收、
/// 行可能已被逻辑删除、行的索引列可能早就改成了别的值（旧条目残留）。
fn index_scan_rows(
    pool: &BufferPool,
    catalog: &Catalog,
    table_id: i64,
    index_id: i64,
    bounds: &KeyBounds,
    filter: Option<&Expr>,
    vis: &Snapshot<'_>,
) -> Result<Vec<(Rid, Vec<Value>)>> {
    let rids = index_scan_rids(pool, catalog, table_id, index_id, bounds)?;
    let mut out = Vec::with_capacity(rids.len());
    for rid in rids {
        if let Some(values) =
            fetch_indexed_row(pool, catalog, table_id, filter, None, vis, rid)?
        {
            out.push((rid, values));
        }
    }
    Ok(out)
}

/// 只走索引：拿到命中区间内的**全部 RID**，不碰堆页。
///
/// 这个列表本身就是「候选集」，大小由区间宽度决定，与表大小无关；真正贵的
/// 随机回表留给调用方按需做（`LIMIT` 一短路，剩下的 RID 连读都不读）。
fn index_scan_rids(
    pool: &BufferPool,
    catalog: &Catalog,
    table_id: i64,
    index_id: i64,
    bounds: &KeyBounds,
) -> Result<Vec<Rid>> {
    let idx = catalog
        .indexes()
        .iter()
        .find(|i| i.index_id == index_id)
        .ok_or(DbError::Internal("索引不在 catalog 里"))?;
    if catalog.table_by_id(table_id).is_none() {
        return Err(DbError::Internal("索引扫描的表不在 catalog 里"));
    }
    let tree = BTree::open(pool, idx.index_id, idx.anchor_page)?;
    let mut rids = Vec::new();
    tree.scan_half_open(pool, bounds.lower.as_deref(), bounds.upper.as_deref(), |_key, rid| {
        rids.push(rid);
        Ok(())
    })?;
    Ok(rids)
}

/// 单条回表：RID → 行字节 → 可见性 → 解码 → 残余谓词。任何一关不过就返回 `None`。
fn fetch_indexed_row(
    pool: &BufferPool,
    catalog: &Catalog,
    table_id: i64,
    filter: Option<&Expr>,
    projection: Option<&[u16]>,
    vis: &Snapshot<'_>,
    rid: Rid,
) -> Result<Option<Vec<Value>>> {
    let meta = catalog
        .table_by_id(table_id)
        .ok_or(DbError::Internal("索引扫描的表不在 catalog 里"))?;
    let heap = catalog
        .heap(table_id)
        .ok_or(DbError::Internal("索引扫描的表没有堆"))?;

    // 索引条目可能指向已被回收（VACUUM）或从未落地（回滚）的槽位，扫到就跳过
    let Some(bytes) = heap.get(pool, rid)? else {
        return Ok(None);
    };
    // 索引是「提示」不是「真相」：条目是否还活着，看堆里的行
    if !vis.visible_bytes(&bytes) {
        return Ok(None);
    }
    let t = match projection {
        Some(cols) => Tuple::decode_selected(&meta.schema, &bytes, cols)?,
        None => Tuple::decode(&meta.schema, &bytes)?,
    };
    // 区间已经尽量收窄，但边界是靠字节比较算出来的；残余谓词再判一次最稳。
    // 这一条同时挡住了「槽位被 VACUUM 回收后又插入新行」的陈旧索引条目。
    if let Some(f) = filter {
        if !f.eval_predicate(&t.values)? {
            return Ok(None);
        }
    }
    Ok(Some(t.values))
}

/// 收集 DML 的作用行（带 Rid）。binder 保证输入只会是扫描 + 过滤的组合。
fn collect_rid_rows(
    pool: &BufferPool,
    catalog: &Catalog,
    node: &Node,
    vis: &Snapshot<'_>,
) -> Result<Vec<(Rid, Vec<Value>)>> {
    match node {
        Node::SeqScan {
            table_id, filter, ..
        } => {
            let meta = catalog
                .table_by_id(*table_id)
                .ok_or(DbError::Internal("DML 目标表不在 catalog 里"))?;
            let heap = catalog
                .heap(*table_id)
                .ok_or(DbError::Internal("DML 目标表没有堆"))?;
            let mut out = Vec::new();
            heap.scan_visible(pool, vis, |rid, bytes| {
                let t = Tuple::decode(&meta.schema, bytes)?;
                if let Some(f) = filter {
                    if !f.eval_predicate(&t.values)? {
                        return Ok(());
                    }
                }
                out.push((rid, t.values));
                Ok(())
            })?;
            Ok(out)
        }
        Node::IndexScan {
            table_id,
            index_id,
            range,
            filter,
            ..
        } => {
            let eq: Vec<Value> = range
                .eq
                .iter()
                .map(|t| t.value.eval(&[]))
                .collect::<Result<_>>()?;
            let lower = match &range.lower {
                Some((t, inc)) => Some((t.value.eval(&[])?, *inc)),
                None => None,
            };
            let upper = match &range.upper {
                Some((t, inc)) => Some((t.value.eval(&[])?, *inc)),
                None => None,
            };
            index_scan_rows(
                pool,
                catalog,
                *table_id,
                *index_id,
                &bounds_of(&eq, lower, upper),
                filter.as_ref(),
                vis,
            )
        }
        Node::Filter { input, pred } => {
            let mut rows = collect_rid_rows(pool, catalog, input, vis)?;
            rows.retain(|(_, v)| pred.eval_predicate(v).unwrap_or(false));
            Ok(rows)
        }
        other => Err(DbError::Internal(match other {
            Node::Join { .. } => "UPDATE/DELETE 不支持多表输入",
            _ => "DML 输入必须是扫描节点",
        })),
    }
}

/// NOT NULL 检查放在执行层做（而不是 `Tuple::check_constraints`），
/// 是为了把**列名**写进错误信息：`约束冲突: 列 name 不允许 NULL`。
fn check_not_null(schema: &Schema, values: &[Value]) -> Result<()> {
    for (col, v) in schema.columns().iter().zip(values) {
        if col.not_null && v.is_null() {
            return Err(DbError::Constraint(format!("列 {} 不允许 NULL", col.name)));
        }
    }
    Ok(())
}

fn index_key(idx: &IndexMeta, values: &[Value], _table: &str) -> Result<Vec<u8>> {
    let mut key_vals = Vec::with_capacity(idx.columns.len());
    for c in &idx.columns {
        key_vals.push(
            values
                .get(*c)
                .cloned()
                .ok_or(DbError::Internal("索引列越界"))?,
        );
    }
    Ok(encode_key(&key_vals))
}

/// 唯一性检查（DESIGN §6.3）。
///
/// MVCC 下索引条目不等于「活着的行」：回滚过的事务可能留下条目、改过键的行可能
/// 留下旧键条目。所以这里不能「命中就报错」，必须回到堆里确认：
/// 这一行**当前可见**，且它的索引列**确实等于待插入的键**，才算真冲突。
fn check_unique(
    pool: &BufferPool,
    catalog: &Catalog,
    schema: &Schema,
    idx: &IndexMeta,
    values: &[Value],
    skip: Option<Rid>,
    vis: &Snapshot<'_>,
) -> Result<()> {
    let tree = BTree::open(pool, idx.index_id, idx.anchor_page)?;
    let key = index_key(idx, values, "")?;
    let Some(heap) = catalog.heap(idx.table_id) else {
        return Ok(());
    };
    for rid in tree.get(pool, &key)? {
        if Some(rid) == skip {
            continue; // `UPDATE t SET a = a` 不能自撞
        }
        let Some(bytes) = heap.get(pool, rid)? else {
            continue;
        };
        if !vis.visible_bytes(&bytes) {
            continue;
        }
        let row = Tuple::decode(schema, &bytes)?;
        if index_key(idx, &row.values, "")? != key {
            continue; // 过期条目：行的键已经不是这个了
        }
        return Err(DbError::AlreadyExists(format!(
            "唯一索引 {} 上已存在相同键",
            idx.name
        )));
    }
    Ok(())
}

/// 把值变成列类型允许的形式：只做 INT → REAL 的放行（§8.5）。
pub(crate) fn coerce(v: Value, ty: DataType) -> Result<Value> {
    match (&v, ty) {
        (Value::Null, _) => Ok(Value::Null),
        (Value::Int(i), DataType::Real) => Ok(Value::Real(*i as f64)),
        (Value::Int(_), DataType::Int)
        | (Value::Real(_), DataType::Real)
        | (Value::Bool(_), DataType::Bool)
        | (Value::Text(_), DataType::Text) => Ok(v),
        (other, ty) => Err(DbError::TypeMismatch {
            expected: ty.name(),
            got: other.type_name(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::Catalog;
    use crate::db::Db;
    use crate::exec::binder::Binder;
    use crate::sql::parser::parse_one;
    use std::path::{Path, PathBuf};

    struct Fixture {
        db: Db,
        cat: Catalog,
        txns: TxnManager,
        path: PathBuf,
        /// 为真时 Drop 不删文件（模拟「进程崩溃后重开」）
        keep: bool,
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "minidb_exec_{tag}_{}_{}.db",
                std::process::id(),
                nanos
            ));
            Self::open_at(path)
        }

        fn open_at(path: PathBuf) -> Self {
            let db = Db::open(&path).unwrap();
            let cat = Catalog::open(db.pool()).unwrap();
            Fixture {
                db,
                cat,
                txns: TxnManager::default(),
                path,
                keep: false,
            }
        }

        fn run(&mut self, sql: &str) -> Result<ResultSet> {
            let plan = Binder::new(&self.cat).bind(&parse_one(sql)?)?;
            execute(
                self.db.pool(),
                &mut self.cat,
                &self.db,
                &mut self.txns,
                plan,
            )
        }

        fn rows(&mut self, sql: &str) -> Vec<Vec<Value>> {
            self.run(sql).unwrap().rows
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            if self.keep {
                return;
            }
            let _ = std::fs::remove_file(&self.path);
            let _ = std::fs::remove_file(crate::db::wal_path_for(Path::new(&self.path)));
        }
    }

    fn seed(f: &mut Fixture) {
        f.run("create table t (id int primary key, name text, score real)")
            .unwrap();
        f.run("insert into t values (1,'a',1.5),(2,'b',2.5),(3,'c',3.5)")
            .unwrap();
    }

    #[test]
    fn create_insert_select_roundtrip() {
        let mut f = Fixture::new("basic");
        seed(&mut f);
        let rows = f.rows("select id, name from t where id = 2");
        assert_eq!(rows, vec![vec![Value::Int(2), Value::Text("b".into())]]);
        let rows = f.rows("select count(*) from t");
        assert_eq!(rows, vec![vec![Value::Int(3)]]);
    }

    #[test]
    fn primary_key_index_serves_point_lookup() {
        let mut f = Fixture::new("pk");
        seed(&mut f);
        let plan = Binder::new(&f.cat)
            .bind(&parse_one("select name from t where id = 3").unwrap())
            .unwrap();
        assert!(
            plan.explain_text().contains("IndexScan pk_t"),
            "{}",
            plan.explain_text()
        );
        // 主键重复必须被拒绝
        assert!(f.run("insert into t values (1,'dup',0.0)").is_err());
    }

    #[test]
    fn update_maintains_indexes() {
        let mut f = Fixture::new("upd");
        f.run("create table u (id int primary key, v text)").unwrap();
        f.run("create index idx_v on u (v)").unwrap();
        f.run("insert into u values (1,'x'),(2,'y')").unwrap();
        f.run("update u set v = 'z' where id = 1").unwrap();
        assert_eq!(
            f.rows("select id from u where v = 'z'"),
            vec![vec![Value::Int(1)]]
        );
        assert!(f.rows("select id from u where v = 'x'").is_empty());
    }

    #[test]
    fn delete_removes_rows_and_index_entries() {
        let mut f = Fixture::new("del");
        seed(&mut f);
        f.run("delete from t where id = 2").unwrap();
        assert!(f.rows("select * from t where id = 2").is_empty());
        assert_eq!(f.rows("select count(*) from t"), vec![vec![Value::Int(2)]]);
    }

    #[test]
    fn order_limit_offset_and_join() {
        let mut f = Fixture::new("join");
        seed(&mut f);
        f.run("create table s (tid int, tag text)").unwrap();
        f.run("insert into s values (1,'p'),(1,'q'),(3,'r')")
            .unwrap();
        let rows = f.rows(
            "select t.name, s.tag from t join s on t.id = s.tid order by t.name desc, s.tag desc limit 2 offset 0",
        );
        assert_eq!(
            rows,
            vec![
                vec![Value::Text("c".into()), Value::Text("r".into())],
                vec![Value::Text("a".into()), Value::Text("q".into())],
            ]
        );
    }

    #[test]
    fn cross_join_and_no_from_select() {
        let mut f = Fixture::new("cross");
        f.run("create table a (x int)").unwrap();
        f.run("create table b (y int)").unwrap();
        f.run("insert into a values (1),(2)").unwrap();
        f.run("insert into b values (10),(20)").unwrap();
        assert_eq!(f.rows("select * from a, b").len(), 4);
        assert_eq!(
            f.rows("select 1 + 2"),
            vec![vec![Value::Int(3)]]
        );
    }

    #[test]
    fn explain_does_not_execute() {
        let mut f = Fixture::new("explain");
        seed(&mut f);
        let before = f.rows("select count(*) from t");
        let rs = f.run("explain delete from t").unwrap();
        assert!(rs.rows[0][0].clone().to_string().contains("Delete"));
        assert_eq!(f.rows("select count(*) from t"), before);
    }

    #[test]
    fn data_survives_reopen() {
        let mut f = Fixture::new("reopen");
        seed(&mut f);
        let path = f.path.clone();
        f.keep = true;
        drop(f);
        let mut f = Fixture::open_at(path.clone());
        assert_eq!(
            f.rows("select count(*) from t"),
            vec![vec![Value::Int(3)]]
        );
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(crate::db::wal_path_for(&path));
    }

    #[test]
    fn not_null_and_type_checks_hold_at_runtime() {
        let mut f = Fixture::new("constraints");
        f.run("create table n (id int not null, v real)").unwrap();
        assert!(f.run("insert into n values (null, 1.0)").is_err());
        // INT 字面量可以写进 REAL 列
        f.run("insert into n values (1, 2)").unwrap();
        assert_eq!(
            f.rows("select v from n"),
            vec![vec![Value::Real(2.0)]]
        );
    }

    #[test]
    fn txn_statements_lifecycle() {
        let mut f = Fixture::new("txn");
        seed(&mut f);
        assert!(f.run("begin").unwrap().notice.unwrap().contains("事务"));
        f.run("insert into t values (9,'i',9.0)").unwrap();
        assert!(f.run("commit").is_ok());
        assert!(f.run("commit").is_err(), "没有活跃事务时 commit 必须报错");
    }
}
