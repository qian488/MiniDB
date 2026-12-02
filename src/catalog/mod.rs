//! Catalog：三张系统表 + 内存索引（DESIGN §9）。

pub mod catalog;

pub use catalog::{
    is_system_table, Catalog, IndexMeta, TableMeta, PK_INDEX_PREFIX, SYS_COLUMNS, SYS_INDEXES,
    SYS_TABLES,
};
