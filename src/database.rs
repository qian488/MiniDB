//! 会话层：把 `Db`（页/WAL）与 `Catalog`（元数据）拼成一个能跑 SQL 的整体。
//!
//! 为什么不让 `Db` 直接持有 catalog：
//!
//! - M1–M4 的测试直接拿 `Db` 做页级验证，多一个 catalog 会让页数、事务号都变；
//! - catalog 需要 `&mut`（建表会插行），而 `Db` 的多数接口是 `&self`，
//!   两者绑在一起后借用检查会到处打架。
//!
//! 这一层刻意保持极薄：解析 → 绑定 → 执行，加上结果格式化。

use std::path::Path;

use crate::catalog::{is_system_table, Catalog};
use crate::common::consts::DEFAULT_BUFFER_FRAMES;
use crate::common::error::{DbError, Result};
use crate::db::Db;
use crate::exec::{execute, Binder, ResultSet};
use crate::record::format::Value;
use crate::sql::parser::parse_sql;
use crate::txn::{undo, TxnManager};

pub struct Database {
    db: Db,
    catalog: Catalog,
    /// 事务状态表。只显式记「中止过的事务」，见 `txn::manager` 的说明。
    txns: TxnManager,
    failed: bool,
}

impl Database {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(path, DEFAULT_BUFFER_FRAMES, true)
    }

    pub fn open_with(path: impl AsRef<Path>, frames: usize, sync_on_commit: bool) -> Result<Self> {
        let db = Db::open_with_sync(path, frames, sync_on_commit)?;
        // 崩溃前没提交的事务：先接回日志链，再走与显式 ROLLBACK 完全相同的撤销路径。
        // 这一步必须在返回前完成，否则调用方看到的第一个查询就会读到「幽灵行」。
        let recovery = db.recovery().clone();
        let txns = TxnManager::new(
            recovery
                .aborted_txns
                .iter()
                .copied()
                .chain(recovery.losers.iter().map(|l| l.txn_id)),
        );
        let mut catalog = None;
        for loser in &recovery.losers {
            db.resume_txn(loser.txn_id, loser.last_lsn)?;
            catalog = Some(undo::rollback_recovery(&db, loser.txn_id)?);
            db.abort(loser.txn_id)?;
        }
        let catalog = match catalog {
            Some(catalog) => catalog,
            None => Catalog::open(db.pool())?,
        };

        Ok(Database {
            db,
            catalog,
            txns,
            failed: false,
        })
    }

    pub fn txns(&self) -> &TxnManager {
        &self.txns
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    pub fn catalog(&self) -> &Catalog {
        &self.catalog
    }

    /// 同时借出 `&Db` 与 `&mut Catalog`。
    ///
    /// undo 需要这两者并存（读日志要 `&Db`，回滚索引要 `&mut Catalog`），
    /// 而它们同属一个结构体，所以必须一次借出、不要在外部交替调用 `db()`/`catalog_mut()`。
    pub fn parts_mut(&mut self) -> (&Db, &mut Catalog) {
        (&self.db, &mut self.catalog)
    }

    /// 用户表（不含 `__mini_*` 系统表）。
    pub fn user_tables(&self) -> Vec<&str> {
        self.catalog
            .tables()
            .iter()
            .filter(|t| !is_system_table(&t.name))
            .map(|t| t.name.as_str())
            .collect()
    }

    /// 执行一段 SQL（可含多条语句）。任一条失败即返回错误，**此前的语句已生效**
    /// （与 SQLite CLI 的行为一致；要全有或全无请显式用 BEGIN/COMMIT）。
    ///
    /// # 自动提交
    ///
    /// 没有显式事务时，每条语句自己包一层 `BEGIN ... COMMIT`。这不是可选的便利：
    /// WAL 只在 COMMIT 时 fsync（§5.3），不提交就意味着**崩溃后日志可能丢失**，
    /// 而 catalog 的元数据恰好也是日志里的普通记录。
    pub fn execute(&mut self, sql: &str) -> Result<Vec<ResultSet>> {
        let stmts = parse_sql(sql)?;
        let mut out = Vec::with_capacity(stmts.len());
        for stmt in &stmts {
            out.push(self.run_stmt(stmt)?);
        }
        Ok(out)
    }

    /// 执行一条已解析的语句（脚本执行器用它逐条跑并独立处理错误）。
    pub fn execute_stmt(&mut self, stmt: &crate::sql::Stmt) -> Result<ResultSet> {
        self.run_stmt(stmt)
    }

    fn run_stmt(&mut self, stmt: &crate::sql::Stmt) -> Result<ResultSet> {
        if self.failed {
            return Err(DbError::Internal("事务结束失败，请重新打开数据库以恢复"));
        }
        // DDL 维护内存目录，并在单语句事务提交后回收页。显式事务目前只支持 DML。
        if matches!(stmt, crate::sql::Stmt::Vacuum { .. }) && self.db.current_txn().is_some() {
            return Err(DbError::Unsupported(
                "VACUUM 不能在事务内执行（它只回收已终结的版本，请先 COMMIT 或 ROLLBACK）".into(),
            ));
        }
        if stmt.is_ddl() && self.db.current_txn().is_some() {
            return Err(DbError::Unsupported(
                "DDL 不能在显式事务里执行（本版本不支持回滚建表/删表，请先 COMMIT）".into(),
            ));
        }

        let auto = self.db.current_txn().is_none() && writes_data(stmt);
        let txn = if auto { Some(self.db.begin()?) } else { None };

        let result = match Binder::new(&self.catalog).bind(stmt) {
            Ok(plan) => execute(
                self.db.pool(),
                &mut self.catalog,
                &self.db,
                &mut self.txns,
                plan,
            ),
            Err(e) => Err(e),
        };

        match result {
            Ok(rs) => {
                if let Some(t) = txn {
                    if let Err(err) = self.db.commit(t) {
                        self.failed = true;
                        return Err(err);
                    }
                    if stmt.is_ddl() {
                        // DROP 的页只在目录删除已经提交后才能释放。
                        if let Err(err) = self.catalog.reclaim_dropped_pages(self.db.pool()) {
                            self.failed = true;
                            return Err(err);
                        }
                    }
                }
                Ok(rs)
            }
            Err(e) => {
                // 遇到存储损坏或 I/O 故障时让下次打开执行恢复，避免继续修改未知状态的页。
                if matches!(e, DbError::Corruption { .. } | DbError::Io(_)) {
                    self.failed = true;
                    return Err(e);
                }
                // 语句失败 = 事务失败（Postgres 语义）：整段撤销再写 ABORT。
                // 这样「多行 INSERT 插到第 3 行才发现唯一冲突」不会留下前两行。
                // 显式事务同理——不做语句级 savepoint，代价是用户必须重新 BEGIN。
                if let Some(t) = self.db.current_txn() {
                    if matches!(stmt, crate::sql::Stmt::Commit | crate::sql::Stmt::Rollback) {
                        self.failed = true;
                        return Err(e);
                    }
                    let rolled_back = if stmt.is_ddl() {
                        undo::rollback_recovery(&self.db, t).map(|catalog| self.catalog = catalog)
                    } else {
                        undo::rollback_txn(self.db.pool(), &mut self.catalog, &self.db, t)
                            .map(|_| ())
                    }
                    .and_then(|_| self.db.abort(t));
                    if let Err(err) = rolled_back {
                        self.failed = true;
                        return Err(err);
                    }
                    self.txns.mark_aborted(t);
                }
                Err(e)
            }
        }
    }

    /// 只执行一条语句（REPL 单行输入）。
    pub fn execute_one(&mut self, sql: &str) -> Result<ResultSet> {
        let stmts = parse_sql(sql)?;
        match stmts.len() {
            1 => self.run_stmt(&stmts[0]),
            0 => Err(DbError::Parse {
                line: 1,
                col: 1,
                msg: "空语句".into(),
            }),
            n => Err(DbError::Unsupported(format!(
                "一次性输入了 {n} 条语句，请分开执行"
            ))),
        }
    }

    pub fn checkpoint(&self) -> Result<()> {
        self.db.checkpoint()
    }

    pub fn close(self) -> Result<()> {
        self.db.close()
    }
}

/// 只有会改数据的语句才需要自动提交事务。
///
/// 早期版本把 `SELECT` 也包进 `BEGIN ... COMMIT`，代价是**每次查询一次 fsync**
/// （COMMIT 会刷 WAL）。单写者下没有并发可隔离、读也永远看得见已提交的数据，
/// 包一层事务除了慢没有任何好处——基准里点查 1.3ms 有 1.2ms 花在这上面。
fn writes_data(stmt: &crate::sql::Stmt) -> bool {
    matches!(
        stmt,
        crate::sql::Stmt::Insert { .. }
            | crate::sql::Stmt::Update { .. }
            | crate::sql::Stmt::Delete { .. }
            | crate::sql::Stmt::CreateTable { .. }
            | crate::sql::Stmt::CreateIndex { .. }
            | crate::sql::Stmt::DropTable { .. }
            | crate::sql::Stmt::DropIndex { .. }
    )
}

/// 把结果集渲染成等宽文本表（REPL 用）。
///
/// 列宽按「显示宽度」取最大值；中文等宽字符算 2 列，否则表格会错位。
pub fn format_result(rs: &ResultSet) -> String {
    if let Some(n) = &rs.notice {
        return n.clone();
    }
    if rs.columns.is_empty() {
        return String::new();
    }

    let mut widths: Vec<usize> = rs.columns.iter().map(|c| disp_width(c)).collect();
    let cells: Vec<Vec<String>> = rs
        .rows
        .iter()
        .map(|row| row.iter().map(render_value).collect())
        .collect();
    for row in &cells {
        for (i, cell) in row.iter().enumerate() {
            if i < widths.len() {
                widths[i] = widths[i].max(disp_width(cell));
            }
        }
    }

    let mut out = String::new();
    out.push_str(&render_row(&rs.columns, &widths));
    out.push('\n');
    let sep: Vec<String> = widths.iter().map(|w| "-".repeat(*w)).collect();
    out.push_str(&sep.join("-+-"));
    out.push('\n');
    for row in &cells {
        out.push_str(&render_row(row, &widths));
        out.push('\n');
    }
    out.push_str(&format!("({} 行)", rs.rows.len()));
    out
}

fn render_value(v: &Value) -> String {
    match v {
        Value::Null => "NULL".to_string(),
        Value::Text(s) => s.clone(),
        other => other.to_string(),
    }
}

fn render_row(cells: &[String], widths: &[usize]) -> String {
    let mut parts = Vec::with_capacity(cells.len());
    for (i, cell) in cells.iter().enumerate() {
        let w = widths.get(i).copied().unwrap_or_else(|| disp_width(cell));
        parts.push(format!(
            "{cell}{}",
            " ".repeat(w.saturating_sub(disp_width(cell)))
        ));
    }
    parts.join(" | ")
}

/// 终端显示宽度：CJK / 全角标点算 2。
fn disp_width(s: &str) -> usize {
    s.chars()
        .map(|c| {
            let code = c as u32;
            let wide = matches!(code,
                0x1100..=0x115F | 0x2E80..=0xA4CF | 0xAC00..=0xD7A3
                | 0xF900..=0xFAFF | 0xFE30..=0xFE6F | 0xFF00..=0xFF60
                | 0xFFE0..=0xFFE6 | 0x20000..=0x3FFFD);
            if wide {
                2
            } else {
                1
            }
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn temp_path(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "minidb_session_{tag}_{}_{}.db",
            std::process::id(),
            nanos
        ))
    }

    #[test]
    fn multi_statement_script_runs_in_order() {
        let path = temp_path("script");
        let mut db = Database::open(&path).unwrap();
        let out = db
            .execute(
                "create table t (id int primary key, v text);
                 insert into t values (1,'a'),(2,'b');
                 select id, v from t order by id;",
            )
            .unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!(out[2].rows.len(), 2);
        assert_eq!(out[2].rows[0][1], Value::Text("a".into()));
        db.close().unwrap();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(crate::db::wal_path_for(&path));
    }

    #[test]
    fn format_aligns_columns_and_marks_null() {
        let rs = ResultSet {
            columns: vec!["id".into(), "name".into()],
            rows: vec![
                vec![Value::Int(1), Value::Null],
                vec![Value::Int(22), Value::Text("张三".into())],
            ],
            notice: None,
        };
        let text = format_result(&rs);
        // 表头 + 分隔线 + 2 行 + 统计
        assert_eq!(text.lines().count(), 5, "{text}");
        assert!(text.contains("NULL"));
        assert!(text.contains("(2 行)"));
    }

    #[test]
    fn error_in_the_middle_keeps_earlier_statements() {
        let path = temp_path("partial");
        let mut db = Database::open(&path).unwrap();
        let err = db
            .execute(
                "create table t (id int); insert into t values (1); insert into nope values (1);",
            )
            .unwrap_err();
        assert!(matches!(err, DbError::NotFound(_)));
        let rows = db.execute("select count(*) from t").unwrap();
        assert_eq!(rows[0].rows[0][0], Value::Int(1));
        db.close().unwrap();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(crate::db::wal_path_for(&path));
    }

    #[test]
    fn execute_one_rejects_multiple_statements_before_writing() {
        let path = temp_path("one");
        let mut db = Database::open(&path).unwrap();
        assert!(db
            .execute_one("CREATE TABLE t (id INT); INSERT INTO t VALUES (1)")
            .is_err());
        assert!(db.catalog().table("t").is_none());
        db.close().unwrap();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(crate::db::wal_path_for(&path));
    }

    #[test]
    fn failed_unique_index_backfill_leaves_no_catalog_entries() {
        let path = temp_path("unique_backfill");
        {
            let mut db = Database::open_with(&path, 8, true).unwrap();
            db.execute("CREATE TABLE t (id INT, v INT); INSERT INTO t VALUES (1,7),(2,7)")
                .unwrap();
            assert!(db.execute_one("CREATE UNIQUE INDEX u ON t(v)").is_err());
            assert!(db.catalog().index("u").is_none());
            assert!(db
                .execute_one("SELECT * FROM __mini_indexes WHERE name = 'u'")
                .unwrap()
                .rows
                .is_empty());
            assert_eq!(
                db.execute_one("SELECT id FROM t WHERE v=7 ORDER BY id")
                    .unwrap()
                    .rows,
                vec![vec![Value::Int(1)], vec![Value::Int(2)]]
            );
            db.execute_one("CREATE INDEX u ON t(v)").unwrap();
            db.db().pool().abandon();
        }
        let mut db = Database::open_with(&path, 8, true).unwrap();
        assert!(!db.catalog().index("u").unwrap().unique);
        assert_eq!(
            db.execute_one("SELECT COUNT(*) FROM t WHERE v=7")
                .unwrap()
                .rows,
            vec![vec![Value::Int(2)]]
        );
        db.close().unwrap();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(crate::db::wal_path_for(&path));
    }

    #[test]
    fn crash_with_incomplete_table_definition_recovers() {
        let path = temp_path("partial_ddl");
        {
            let mut db = Database::open(&path).unwrap();
            db.execute_one("CREATE TABLE base (id INT PRIMARY KEY)")
                .unwrap();
            db.db.begin().unwrap();
            let schema =
                crate::record::schema::Schema::new(vec![crate::record::schema::Column::new(
                    "x".repeat(2000),
                    crate::record::schema::DataType::Int,
                )])
                .unwrap();
            assert!(db
                .catalog
                .create_table(db.db.pool(), "ghost", schema)
                .is_err());
            db.db.pool().abandon();
        }
        let mut db = Database::open(&path).unwrap();
        assert!(db.catalog().table("ghost").is_none());
        assert!(db
            .execute_one("SELECT * FROM __mini_tables WHERE name = 'ghost'")
            .unwrap()
            .rows
            .is_empty());
        db.execute_one("INSERT INTO base VALUES (1)").unwrap();
        db.close().unwrap();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(crate::db::wal_path_for(&path));
    }

    #[test]
    fn crash_before_drop_commit_preserves_table_and_indexes() {
        let path = temp_path("drop_ddl");
        {
            let mut db = Database::open(&path).unwrap();
            db.execute("CREATE TABLE t (id INT PRIMARY KEY); INSERT INTO t VALUES (1)")
                .unwrap();
            db.db.begin().unwrap();
            db.catalog.drop_table_deferred(db.db.pool(), "t").unwrap();
            db.db.pool().abandon();
        }
        let mut db = Database::open(&path).unwrap();
        assert_eq!(
            db.execute_one("SELECT id FROM t WHERE id = 1")
                .unwrap()
                .rows,
            vec![vec![Value::Int(1)]]
        );
        db.execute_one("DROP TABLE t").unwrap();
        assert!(db.catalog().table("t").is_none());
        assert_ne!(db.db().meta().free_list_head, 0);
        db.close().unwrap();
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(crate::db::wal_path_for(&path));
    }
}
