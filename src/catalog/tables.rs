//! Catalog：用三张普通堆表存「有哪些表、哪些列、哪些索引」（DESIGN §9）。
//!
//! # 为什么不放进 META 页
//!
//! META 是一张固定格式的结构体，随表数量增长需要变长存储；而堆表已经是
//! 一个免维护的「可增长记录列表」，直接复用它，DDL 就退化成普通的 INSERT —
//! 也就自动获得了 WAL 与崩溃恢复能力。
//!
//! # 自举（bootstrap）
//!
//! `META.catalog_root` 指向 `__mini_tables` 的第一页。首次打开库时：
//!
//! ```text
//! 建 __mini_tables → 把它的 first_page 写进 META → 依次建另外两张并立刻登记
//! ```
//!
//! 每一步都是「先落页、再登记」。如果在这中间崩溃，下次打开会看到
//! 「META 有根、但登记行缺失」——`open` 会**补齐缺失的系统表**而不是报错。
//! 宁可留下几个孤儿页（空闲链表里迟早会被复用），也不能让一个半成品 catalog
//! 把整个库判死。

use std::collections::HashMap;

use crate::btree::tree::BTree;
use crate::common::error::{DbError, Result};
use crate::heap::table_heap::TableHeap;
use crate::record::format::{Tuple, Value};
use crate::record::schema::{Column, DataType, Schema};
use crate::storage::buffer_pool::BufferPool;

pub const SYS_TABLES: &str = "__mini_tables";
pub const SYS_COLUMNS: &str = "__mini_columns";
pub const SYS_INDEXES: &str = "__mini_indexes";

/// 隐式主键索引的名字前缀：`pk_<table>`。
pub const PK_INDEX_PREFIX: &str = "pk_";

pub fn is_system_table(name: &str) -> bool {
    name.eq_ignore_ascii_case(SYS_TABLES)
        || name.eq_ignore_ascii_case(SYS_COLUMNS)
        || name.eq_ignore_ascii_case(SYS_INDEXES)
}

// ---------- 三张系统表的硬编码 schema ----------
//
// 这些 schema 是「引导 schema」：不能从 catalog 里读，因为它们就是 catalog。
// 改列顺序等于改磁盘格式，必须同步升 FORMAT_VERSION 并写迁移。

fn sys_tables_schema() -> Schema {
    Schema::new(vec![
        Column::new("table_id", DataType::Int),
        Column::new("name", DataType::Text),
        Column::new("root_page", DataType::Int),
        Column::new("first_page", DataType::Int),
        Column::new("next_row_id", DataType::Int),
    ])
    .expect("系统表 schema 必须合法")
}

fn sys_columns_schema() -> Schema {
    Schema::new(vec![
        Column::new("table_id", DataType::Int),
        Column::new("col_idx", DataType::Int),
        Column::new("name", DataType::Text),
        Column::new("ty", DataType::Int),
        Column::new("not_null", DataType::Int),
        Column::new("is_pk", DataType::Int),
    ])
    .expect("系统表 schema 必须合法")
}

fn sys_indexes_schema() -> Schema {
    Schema::new(vec![
        Column::new("index_id", DataType::Int),
        Column::new("table_id", DataType::Int),
        Column::new("name", DataType::Text),
        Column::new("seq", DataType::Int),
        Column::new("col_idx", DataType::Int),
        Column::new("is_unique", DataType::Int),
        Column::new("root_page", DataType::Int),
    ])
    .expect("系统表 schema 必须合法")
}

// ---------- 内存中的元数据 ----------

#[derive(Clone, Debug)]
pub struct TableMeta {
    pub table_id: i64,
    pub name: String,
    pub schema: Schema,
    pub first_page: u32,
    /// 预留：自增主键用。v3 不生成行号，固定写 1。
    pub next_row_id: i64,
}

/// 加载索引时按 `index_id` 聚合的中间态（一个索引在系统表里是「一行一列」）。
///
/// 系统表 `__mini_indexes` 每行只存**一列**，一个多列索引要靠 `(index_id, seq)`
/// 拼回来。这个结构就是那个拼接过程的草稿。
struct IndexAccum {
    table_id: i64,
    name: String,
    unique: bool,
    /// 索引 B+Tree 的根页。
    anchor: u32,
    /// `(seq, col_idx)`：序号 + 列号，加载时按 seq 排序。
    cols: Vec<(i64, i64)>,
}

#[derive(Clone, Debug)]
pub struct IndexMeta {
    pub index_id: i64,
    pub table_id: i64,
    pub name: String,
    /// 索引列在**表 schema** 中的位置，顺序即键的拼接顺序。
    pub columns: Vec<usize>,
    pub unique: bool,
    /// B+Tree 锚点页号（不是根页）。
    pub anchor_page: u32,
}

impl IndexMeta {
    pub fn is_implicit(&self) -> bool {
        self.name.to_ascii_lowercase().starts_with(PK_INDEX_PREFIX)
    }
}

pub struct Catalog {
    tables: Vec<TableMeta>,
    /// 与 `tables` 按 `table_id` 平行；用 HashMap 是因为执行层按 id 取堆表。
    heaps: HashMap<i64, TableHeap>,
    indexes: Vec<IndexMeta>,
    sys_tables: TableHeap,
    sys_columns: TableHeap,
    sys_indexes: TableHeap,
    next_table_id: i64,
    next_index_id: i64,
}

impl Catalog {
    // ---------- 打开 / 自举 ----------

    pub fn open(pool: &BufferPool) -> Result<Self> {
        let root = pool.meta().catalog_root;
        let mut sys_tables = if root == 0 {
            let heap = TableHeap::create(pool)?;
            pool.set_catalog_root(heap.first_page())?;
            heap
        } else {
            TableHeap::open(pool, root)?
        };

        // 读出已登记的表行（名字 → 第一页）。空库这里得到空列表。
        let mut rows: Vec<(String, u32)> = Vec::new();
        let tables_schema = sys_tables_schema();
        sys_tables.scan(pool, |_rid, bytes| {
            let t = Tuple::decode(&tables_schema, bytes)?;
            let name = match t.values.get(1) {
                Some(Value::Text(s)) => s.clone(),
                _ => return Err(bad("系统表的 name 不是 TEXT")),
            };
            let page = as_int(t.values.get(3), "first_page")? as u32;
            if page == 0 {
                return Err(bad("系统表登记的 first_page 为 0"));
            }
            rows.push((name, page));
            Ok(())
        })?;

        // `__mini_tables` 自己的登记行：首次自举或上次崩在登记前，都在这里补上。
        if !rows.iter().any(|(n, _)| n.eq_ignore_ascii_case(SYS_TABLES)) {
            let page = sys_tables.first_page();
            insert_sys_table_row(&mut sys_tables, pool, 1, SYS_TABLES, 0, page)?;
            rows.push((SYS_TABLES.to_string(), page));
        }

        let registered = |name: &str| -> Option<u32> {
            rows.iter()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
                .map(|(_, p)| *p)
        };

        // 另外两张系统表：登记了就打开，没登记就当场建 + 立刻登记。
        let sys_columns = match registered(SYS_COLUMNS) {
            Some(page) => TableHeap::open(pool, page)?,
            None => {
                let heap = TableHeap::create(pool)?;
                let page = heap.first_page();
                insert_sys_table_row(&mut sys_tables, pool, 2, SYS_COLUMNS, 0, page)?;
                heap
            }
        };
        let sys_indexes = match registered(SYS_INDEXES) {
            Some(page) => TableHeap::open(pool, page)?,
            None => {
                let heap = TableHeap::create(pool)?;
                let page = heap.first_page();
                insert_sys_table_row(&mut sys_tables, pool, 3, SYS_INDEXES, 0, page)?;
                heap
            }
        };

        let mut cat = Catalog {
            tables: Vec::new(),
            heaps: HashMap::new(),
            indexes: Vec::new(),
            sys_tables,
            sys_columns,
            sys_indexes,
            next_table_id: 4,
            next_index_id: 1,
        };
        cat.ensure_system_columns(pool)?;
        cat.load(pool)?;
        Ok(cat)
    }

    /// 三张系统表自己的列定义也要登记在 `__mini_columns` 里，否则 `load` 会
    /// 认为它们「有表无列」。同样做成幂等的：缺才补。
    fn ensure_system_columns(&mut self, pool: &BufferPool) -> Result<()> {
        let wanted: [(i64, &str, Schema); 3] = [
            (1, SYS_TABLES, sys_tables_schema()),
            (2, SYS_COLUMNS, sys_columns_schema()),
            (3, SYS_INDEXES, sys_indexes_schema()),
        ];
        for (table_id, _name, schema) in wanted {
            let mut present = 0usize;
            let cols_schema = sys_columns_schema();
            self.sys_columns.scan(pool, |_rid, bytes| {
                let t = Tuple::decode(&cols_schema, bytes)?;
                if matches!(t.values.first(), Some(Value::Int(v)) if *v == table_id) {
                    present += 1;
                }
                Ok(())
            })?;
            if present >= schema.len() {
                continue;
            }
            for (i, col) in schema.columns().iter().enumerate() {
                let tuple = Tuple::new(vec![
                    Value::Int(table_id),
                    Value::Int(i as i64),
                    Value::Text(col.name.clone()),
                    Value::Int(col.ty.tag() as i64),
                    Value::Int(i64::from(col.not_null)),
                    Value::Int(i64::from(col.primary_key)),
                ]);
                let bytes = tuple.encode(&cols_schema)?;
                self.sys_columns.insert(pool, &bytes)?;
            }
        }
        Ok(())
    }

    fn register_table_row(
        &mut self,
        pool: &BufferPool,
        table_id: i64,
        name: &str,
        root_page: u32,
        first_page: u32,
    ) -> Result<()> {
        insert_sys_table_row(
            &mut self.sys_tables,
            pool,
            table_id,
            name,
            root_page,
            first_page,
        )
    }

    /// 从三张系统表加载全部元数据到内存。
    fn load(&mut self, pool: &BufferPool) -> Result<()> {
        // 1) 表 + 列
        let tables_schema = sys_tables_schema();
        let mut table_rows: Vec<(i64, String, u32, i64)> = Vec::new();
        self.sys_tables.scan(pool, |_rid, bytes| {
            let t = Tuple::decode(&tables_schema, bytes)?;
            let id = as_int(t.values.first(), "table_id")?;
            let name = match t.values.get(1) {
                Some(Value::Text(s)) => s.clone(),
                _ => return Err(bad("系统表的 name 不是 TEXT")),
            };
            let first_page = as_int(t.values.get(3), "first_page")? as u32;
            let next_row_id = as_int(t.values.get(4), "next_row_id")?;
            table_rows.push((id, name, first_page, next_row_id));
            Ok(())
        })?;

        let cols_schema = sys_columns_schema();
        // table_id -> (col_idx, Column)
        let mut col_rows: HashMap<i64, Vec<(i64, Column)>> = HashMap::new();
        self.sys_columns.scan(pool, |_rid, bytes| {
            let t = Tuple::decode(&cols_schema, bytes)?;
            let table_id = as_int(t.values.first(), "table_id")?;
            let col_idx = as_int(t.values.get(1), "col_idx")?;
            let name = match t.values.get(2) {
                Some(Value::Text(s)) => s.clone(),
                _ => return Err(bad("系统列的 name 不是 TEXT")),
            };
            let ty_tag = as_int(t.values.get(3), "ty")? as u8;
            let ty = DataType::from_tag(ty_tag).ok_or_else(|| bad("系统列的类型标签非法"))?;
            let not_null = as_int(t.values.get(4), "not_null")? != 0;
            let is_pk = as_int(t.values.get(5), "is_pk")? != 0;
            let mut col = Column::new(name, ty);
            col.not_null = not_null || is_pk;
            col.primary_key = is_pk;
            col_rows.entry(table_id).or_default().push((col_idx, col));
            Ok(())
        })?;

        table_rows.sort_by_key(|(id, ..)| *id);
        for (table_id, name, first_page, next_row_id) in table_rows {
            let mut cols = col_rows.remove(&table_id).ok_or({
                DbError::Corruption {
                    page_id: 0,
                    reason: "表在 __mini_tables 里存在但没有任何列记录",
                }
            })?;
            cols.sort_by_key(|(idx, _)| *idx);
            for (expected, (idx, _)) in cols.iter().enumerate() {
                if *idx != expected as i64 {
                    return Err(DbError::Corruption {
                        page_id: 0,
                        reason: "列的 col_idx 不连续",
                    });
                }
            }
            let schema = Schema::new(cols.into_iter().map(|(_, c)| c).collect())?;
            let heap = TableHeap::open(pool, first_page)?;
            self.heaps.insert(table_id, heap);
            self.tables.push(TableMeta {
                table_id,
                name,
                schema,
                first_page,
                next_row_id,
            });
            self.next_table_id = self.next_table_id.max(table_id + 1);
        }

        // 2) 索引（一列一行，按 seq 排序后拼成列列表）
        let idx_schema = sys_indexes_schema();
        let mut acc: HashMap<i64, IndexAccum> = HashMap::new();
        self.sys_indexes.scan(pool, |_rid, bytes| {
            let t = Tuple::decode(&idx_schema, bytes)?;
            let index_id = as_int(t.values.first(), "index_id")?;
            let table_id = as_int(t.values.get(1), "table_id")?;
            let name = match t.values.get(2) {
                Some(Value::Text(s)) => s.clone(),
                _ => return Err(bad("索引名不是 TEXT")),
            };
            let seq = as_int(t.values.get(3), "seq")?;
            let col_idx = as_int(t.values.get(4), "col_idx")?;
            let unique = as_int(t.values.get(5), "is_unique")? != 0;
            let anchor = as_int(t.values.get(6), "root_page")? as u32;
            let e = acc.entry(index_id).or_insert_with(|| IndexAccum {
                table_id,
                name,
                unique,
                anchor,
                cols: Vec::new(),
            });
            e.cols.push((seq, col_idx));
            Ok(())
        })?;

        let mut loaded: Vec<IndexMeta> = Vec::new();
        for (index_id, acc) in acc {
            let IndexAccum {
                table_id,
                name,
                unique,
                anchor: anchor_page,
                mut cols,
            } = acc;
            cols.sort_by_key(|(seq, _)| *seq);
            let table =
                self.tables
                    .iter()
                    .find(|t| t.table_id == table_id)
                    .ok_or(DbError::Corruption {
                        page_id: 0,
                        reason: "索引指向不存在的表",
                    })?;
            let mut columns = Vec::with_capacity(cols.len());
            for (_, col_idx) in cols {
                if col_idx < 0 || col_idx as usize >= table.schema.len() {
                    return Err(DbError::Corruption {
                        page_id: 0,
                        reason: "索引列号越界",
                    });
                }
                columns.push(col_idx as usize);
            }
            loaded.push(IndexMeta {
                index_id,
                table_id,
                name,
                columns,
                unique,
                anchor_page,
            });
            self.next_index_id = self.next_index_id.max(index_id + 1);
        }
        loaded.sort_by_key(|i| i.index_id);
        self.indexes = loaded;
        Ok(())
    }

    // ---------- 查询 ----------

    pub fn tables(&self) -> &[TableMeta] {
        &self.tables
    }

    pub fn indexes(&self) -> &[IndexMeta] {
        &self.indexes
    }

    pub fn table(&self, name: &str) -> Option<&TableMeta> {
        self.tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
    }

    pub fn table_by_id(&self, table_id: i64) -> Option<&TableMeta> {
        self.tables.iter().find(|t| t.table_id == table_id)
    }

    pub fn heap(&self, table_id: i64) -> Option<&TableHeap> {
        self.heaps.get(&table_id)
    }

    pub fn heap_mut(&mut self, table_id: i64) -> Option<&mut TableHeap> {
        self.heaps.get_mut(&table_id)
    }

    pub fn index(&self, name: &str) -> Option<&IndexMeta> {
        self.indexes
            .iter()
            .find(|i| i.name.eq_ignore_ascii_case(name))
    }

    pub fn indexes_for(&self, table_id: i64) -> Vec<&IndexMeta> {
        self.indexes
            .iter()
            .filter(|i| i.table_id == table_id)
            .collect()
    }

    // ---------- DDL ----------

    pub fn create_table(&mut self, pool: &BufferPool, name: &str, schema: Schema) -> Result<i64> {
        if is_system_table(name) {
            return Err(DbError::AlreadyExists(name.to_string()));
        }
        if self.table(name).is_some() {
            return Err(DbError::AlreadyExists(name.to_string()));
        }

        let heap = TableHeap::create(pool)?;
        let table_id = self.next_table_id;
        let first_page = heap.first_page();

        // 先落元数据再改内存：元数据写失败时内存不会出现「磁盘上没有的表」
        self.register_table_row(pool, table_id, name, 0, first_page)?;
        let cols_schema = sys_columns_schema();
        for (i, col) in schema.columns().iter().enumerate() {
            let tuple = Tuple::new(vec![
                Value::Int(table_id),
                Value::Int(i as i64),
                Value::Text(col.name.clone()),
                Value::Int(col.ty.tag() as i64),
                Value::Int(i64::from(col.not_null)),
                Value::Int(i64::from(col.primary_key)),
            ]);
            let bytes = tuple.encode(&cols_schema)?;
            self.sys_columns.insert(pool, &bytes)?;
        }

        self.next_table_id += 1;
        self.heaps.insert(table_id, heap);
        self.tables.push(TableMeta {
            table_id,
            name: name.to_string(),
            schema,
            first_page,
            next_row_id: 1,
        });
        Ok(table_id)
    }

    pub fn create_index(
        &mut self,
        pool: &BufferPool,
        name: &str,
        table_id: i64,
        columns: Vec<usize>,
        unique: bool,
    ) -> Result<i64> {
        if columns.is_empty() {
            return Err(DbError::Internal("索引至少要有一列"));
        }
        if self.index(name).is_some() {
            return Err(DbError::AlreadyExists(name.to_string()));
        }
        let table = self
            .table_by_id(table_id)
            .ok_or_else(|| DbError::NotFound(format!("表 #{table_id}")))?;
        for c in &columns {
            if *c >= table.schema.len() {
                return Err(DbError::Internal("索引列号越界"));
            }
        }

        let index_id = self.next_index_id;
        let tree = BTree::create(pool, index_id)?;
        let anchor_page = tree.anchor_page();

        let idx_schema = sys_indexes_schema();
        for (seq, col_idx) in columns.iter().enumerate() {
            let tuple = Tuple::new(vec![
                Value::Int(index_id),
                Value::Int(table_id),
                Value::Text(name.to_string()),
                Value::Int(seq as i64),
                Value::Int(*col_idx as i64),
                Value::Int(i64::from(unique)),
                Value::Int(anchor_page as i64),
            ]);
            let bytes = tuple.encode(&idx_schema)?;
            self.sys_indexes.insert(pool, &bytes)?;
        }

        self.next_index_id += 1;
        self.indexes.push(IndexMeta {
            index_id,
            table_id,
            name: name.to_string(),
            columns,
            unique,
            anchor_page,
        });
        Ok(index_id)
    }

    pub fn drop_index(&mut self, pool: &BufferPool, name: &str) -> Result<()> {
        let meta = self
            .index(name)
            .cloned()
            .ok_or_else(|| DbError::NotFound(format!("索引 {name}")))?;
        if meta.is_implicit() {
            return Err(DbError::Unsupported(
                "主键索引不能单独删除（随表删除）".into(),
            ));
        }
        self.delete_sys_rows_where_index(pool, meta.index_id)?;
        let tree = BTree::open(pool, meta.index_id, meta.anchor_page)?;
        tree.free_all_pages(pool)?;
        self.indexes.retain(|i| i.index_id != meta.index_id);
        Ok(())
    }

    /// 删表：先删索引树，再释放堆页链，最后清 catalog 里的记录。
    pub fn drop_table(&mut self, pool: &BufferPool, name: &str) -> Result<()> {
        let meta = self
            .table(name)
            .cloned()
            .ok_or_else(|| DbError::NotFound(format!("表 {name}")))?;
        if is_system_table(name) {
            return Err(DbError::Unsupported("系统表不能删除".into()));
        }

        let idxs: Vec<IndexMeta> = self
            .indexes
            .iter()
            .filter(|i| i.table_id == meta.table_id)
            .cloned()
            .collect();
        for idx in &idxs {
            let tree = BTree::open(pool, idx.index_id, idx.anchor_page)?;
            tree.free_all_pages(pool)?;
        }

        if let Some(heap) = self.heaps.get(&meta.table_id) {
            for page_id in heap.page_ids(pool)? {
                pool.free_page(page_id)?;
            }
        }

        // 清理系统表里的记录（先收集 rid 再删，避免在同一页上边扫边写）
        self.delete_sys_rows_for_table(pool, meta.table_id)?;

        self.heaps.remove(&meta.table_id);
        self.indexes.retain(|i| i.table_id != meta.table_id);
        self.tables.retain(|t| t.table_id != meta.table_id);
        Ok(())
    }

    fn delete_sys_rows_for_table(&mut self, pool: &BufferPool, table_id: i64) -> Result<()> {
        for which in [SysTable::Tables, SysTable::Columns, SysTable::Indexes] {
            let schema = which.schema();
            let heap = self.sys_heap_mut(which);
            let mut victims = Vec::new();
            heap.scan(pool, |rid, bytes| {
                let t = Tuple::decode(&schema, bytes)?;
                let id = match which {
                    SysTable::Tables => t.values.first(),
                    SysTable::Columns => t.values.first(),
                    SysTable::Indexes => t.values.get(1),
                };
                if matches!(id, Some(Value::Int(v)) if *v == table_id) {
                    victims.push(rid);
                }
                Ok(())
            })?;
            for rid in victims {
                heap.delete(pool, rid, 0)?;
            }
        }
        Ok(())
    }

    fn delete_sys_rows_where_index(&mut self, pool: &BufferPool, index_id: i64) -> Result<()> {
        let schema = sys_indexes_schema();
        let mut victims = Vec::new();
        self.sys_indexes.scan(pool, |rid, bytes| {
            let t = Tuple::decode(&schema, bytes)?;
            if matches!(t.values.first(), Some(Value::Int(v)) if *v == index_id) {
                victims.push(rid);
            }
            Ok(())
        })?;
        for rid in victims {
            self.sys_indexes.delete(pool, rid, 0)?;
        }
        Ok(())
    }

    fn sys_heap_mut(&mut self, which: SysTable) -> &mut TableHeap {
        match which {
            SysTable::Tables => &mut self.sys_tables,
            SysTable::Columns => &mut self.sys_columns,
            SysTable::Indexes => &mut self.sys_indexes,
        }
    }
}

/// 往 `__mini_tables` 写一行登记（自举与建表共用）。
fn insert_sys_table_row(
    heap: &mut TableHeap,
    pool: &BufferPool,
    table_id: i64,
    name: &str,
    root_page: u32,
    first_page: u32,
) -> Result<()> {
    let schema = sys_tables_schema();
    let tuple = Tuple::new(vec![
        Value::Int(table_id),
        Value::Text(name.to_string()),
        Value::Int(root_page as i64),
        Value::Int(first_page as i64),
        Value::Int(1),
    ]);
    tuple.check_constraints(&schema)?;
    let bytes = tuple.encode(&schema)?;
    heap.insert(pool, &bytes)?;
    Ok(())
}

#[derive(Clone, Copy)]
enum SysTable {
    Tables,
    Columns,
    Indexes,
}
impl SysTable {
    fn schema(self) -> Schema {
        match self {
            SysTable::Tables => sys_tables_schema(),
            SysTable::Columns => sys_columns_schema(),
            SysTable::Indexes => sys_indexes_schema(),
        }
    }
}

fn as_int(v: Option<&Value>, field: &str) -> Result<i64> {
    match v {
        Some(Value::Int(i)) => Ok(*i),
        _ => Err(DbError::Corruption {
            page_id: 0,
            reason: leak_str(format!("系统表字段 {field} 不是 INT")),
        }),
    }
}

fn bad(reason: &'static str) -> DbError {
    DbError::Corruption { page_id: 0, reason }
}

/// `DbError::Corruption.reason` 是 `&'static str`，而字段名是运行时拼出来的。
/// 类型标签/字段名只有有限几种，用 Box::leak 换静态生命周期是可接受的
/// （每条错误最多泄漏几十字节，且只发生在磁盘内容损坏的错误路径上）。
fn leak_str(s: String) -> &'static str {
    Box::leak(s.into_boxed_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::pager::Pager;
    use std::path::{Path, PathBuf};

    fn temp_path(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "minidb_catalog_{tag}_{}_{}.db",
            std::process::id(),
            nanos
        ))
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(crate::db::wal_path_for(path));
    }

    fn with_pool<T>(tag: &str, f: impl FnOnce(&BufferPool, &Path) -> T) -> T {
        let path = temp_path(tag);
        let pager = Pager::open_or_create(&path).unwrap();
        let pool = BufferPool::new(pager, 16).unwrap();
        let out = f(&pool, &path);
        cleanup(&path);
        out
    }

    fn sample_schema() -> Schema {
        Schema::new(vec![
            Column::new("id", DataType::Int).primary_key(),
            Column::new("name", DataType::Text),
        ])
        .unwrap()
    }

    #[test]
    fn bootstrap_is_idempotent() {
        with_pool("boot", |pool, path| {
            {
                let cat = Catalog::open(pool).unwrap();
                assert!(cat.table(SYS_TABLES).is_some());
                assert!(cat.table(SYS_COLUMNS).is_some());
                assert!(cat.table(SYS_INDEXES).is_some());
            }
            let cat = Catalog::open(pool).unwrap();
            assert_eq!(cat.tables().len(), 3, "重开不应重复自举");
            drop(cat);
            pool.flush_all().unwrap();
            let _ = path;
        });
    }

    #[test]
    fn create_table_and_index_survive_reopen() {
        with_pool("ddl", |pool, _| {
            {
                let mut cat = Catalog::open(pool).unwrap();
                let id = cat.create_table(pool, "users", sample_schema()).unwrap();
                cat.create_index(pool, "idx_name", id, vec![1], false)
                    .unwrap();
                // 建索引时用的列号必须落在 schema 内
                assert!(cat.create_index(pool, "bad", id, vec![9], false).is_err());
                // 重名表/重名索引都要拒绝
                assert!(matches!(
                    cat.create_table(pool, "USERS", sample_schema()),
                    Err(DbError::AlreadyExists(_))
                ));
            }
            pool.flush_all().unwrap();
            let cat = Catalog::open(pool).unwrap();
            let t = cat.table("users").expect("表必须还在");
            assert_eq!(t.schema.len(), 2);
            assert!(t.schema.columns()[0].primary_key);
            let idx = cat.index("idx_name").expect("索引必须还在");
            assert_eq!(idx.columns, vec![1]);
            assert!(!idx.unique);
        });
    }

    #[test]
    fn drop_table_frees_pages_and_rows() {
        with_pool("drop", |pool, _| {
            let mut cat = Catalog::open(pool).unwrap();
            let id = cat.create_table(pool, "t", sample_schema()).unwrap();
            cat.create_index(pool, "i", id, vec![0], true).unwrap();
            let before = pool.page_count();
            cat.drop_table(pool, "t").unwrap();
            assert!(cat.table("t").is_none());
            assert!(cat.index("i").is_none());
            // 页数不会减少（文件不缩），但空闲链表应该变长
            let after = pool.page_count();
            assert_eq!(before, after);
            assert_ne!(pool.meta().free_list_head, 0, "释放的页必须进空闲链表");
        });
    }

    #[test]
    fn system_tables_cannot_be_dropped() {
        with_pool("sysdrop", |pool, _| {
            let mut cat = Catalog::open(pool).unwrap();
            assert!(cat.drop_table(pool, SYS_TABLES).is_err());
            assert!(cat.create_table(pool, SYS_TABLES, sample_schema()).is_err());
        });
    }
}
