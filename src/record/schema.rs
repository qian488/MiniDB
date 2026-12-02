//! 类型系统与表结构（DESIGN §3.6、§8.5）。

use crate::common::error::{DbError, Result};

/// 支持的四类值。刻意不做隐式转换：`INT` 与 `REAL` 之外一律要求类型精确匹配。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DataType {
    Int,
    Real,
    Bool,
    Text,
}

impl DataType {
    /// 写入 catalog `__mini_columns.ty` 的标签，**不可随意改动**（磁盘上有存量数据）。
    pub fn tag(self) -> u8 {
        match self {
            DataType::Int => 1,
            DataType::Real => 2,
            DataType::Bool => 3,
            DataType::Text => 4,
        }
    }

    pub fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            1 => Some(DataType::Int),
            2 => Some(DataType::Real),
            3 => Some(DataType::Bool),
            4 => Some(DataType::Text),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            DataType::Int => "INT",
            DataType::Real => "REAL",
            DataType::Bool => "BOOL",
            DataType::Text => "TEXT",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Column {
    pub name: String,
    pub ty: DataType,
    pub not_null: bool,
    pub primary_key: bool,
}

impl Column {
    pub fn new(name: impl Into<String>, ty: DataType) -> Self {
        Column {
            name: name.into(),
            ty,
            not_null: false,
            primary_key: false,
        }
    }

    pub fn not_null(mut self) -> Self {
        self.not_null = true;
        self
    }

    pub fn primary_key(mut self) -> Self {
        self.primary_key = true;
        self.not_null = true;
        self
    }
}

/// 表结构。列顺序即编码顺序，**一经建表不可变更**（本库不支持 ALTER TABLE）。
#[derive(Clone, Debug, PartialEq)]
pub struct Schema {
    columns: Vec<Column>,
}

impl Schema {
    pub fn new(columns: Vec<Column>) -> Result<Self> {
        if columns.is_empty() {
            return Err(DbError::Internal("表至少要有一列"));
        }
        for (i, col) in columns.iter().enumerate() {
            if columns[..i]
                .iter()
                .any(|c| c.name.eq_ignore_ascii_case(&col.name))
            {
                return Err(DbError::AlreadyExists(format!("列名重复: {}", col.name)));
            }
        }
        if columns.iter().filter(|c| c.primary_key).count() > 1 {
            return Err(DbError::Unsupported("仅支持单列主键".into()));
        }
        Ok(Schema { columns })
    }

    pub fn columns(&self) -> &[Column] {
        &self.columns
    }

    pub fn len(&self) -> usize {
        self.columns.len()
    }

    /// 列数恒 ≥ 1，保留此方法以符合 clippy 的 `len_without_is_empty` 约定。
    pub fn is_empty(&self) -> bool {
        self.columns.is_empty()
    }

    /// 列名查找，大小写不敏感（SQL 标识符行为）。
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    }

    pub fn primary_key_index(&self) -> Option<usize> {
        self.columns.iter().position(|c| c.primary_key)
    }

    /// NULL 位图字节数 = ceil(col_count / 8)。
    pub fn null_bitmap_len(&self) -> usize {
        self.columns.len().div_ceil(8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<Column> {
        vec![
            Column::new("id", DataType::Int).primary_key(),
            Column::new("name", DataType::Text),
            Column::new("score", DataType::Real),
        ]
    }

    #[test]
    fn type_tag_roundtrip() {
        for ty in [
            DataType::Int,
            DataType::Real,
            DataType::Bool,
            DataType::Text,
        ] {
            assert_eq!(DataType::from_tag(ty.tag()), Some(ty));
        }
        assert_eq!(DataType::from_tag(99), None);
    }

    #[test]
    fn duplicate_column_is_rejected() {
        let cols = vec![
            Column::new("ID", DataType::Int),
            Column::new("id", DataType::Int),
        ];
        assert!(matches!(
            Schema::new(cols),
            Err(DbError::AlreadyExists(_))
        ));
    }

    #[test]
    fn empty_schema_is_rejected() {
        assert!(Schema::new(vec![]).is_err());
    }

    #[test]
    fn lookup_is_case_insensitive() {
        let s = Schema::new(sample()).unwrap();
        assert_eq!(s.column_index("ID"), Some(0));
        assert_eq!(s.column_index("Name"), Some(1));
        assert_eq!(s.column_index("nope"), None);
        assert_eq!(s.primary_key_index(), Some(0));
    }

    #[test]
    fn bitmap_len_covers_partial_byte() {
        let s = Schema::new(sample()).unwrap();
        assert_eq!(s.null_bitmap_len(), 1);
        let nine = (0..9)
            .map(|i| Column::new(format!("c{i}"), DataType::Int))
            .collect();
        assert_eq!(Schema::new(nine).unwrap().null_bitmap_len(), 2);
    }
}
