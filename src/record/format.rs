//! 行（tuple）编解码（DESIGN §3.6）。
//!
//! 字节布局：
//! ```text
//! 0      4      8      10     12     16
//! +------+------+------+------+------+----------+-------------------+
//! | xmin | xmax | bmln | ncol | undo | nullmap  | col_data          |
//! +------+------+------+------+------+----------+-------------------+
//! ```
//!
//! 两条实现约定（写错会导致解码错位，且很难查）：
//! 1. NULL 列不占列数据空间，**但 TEXT 例外**：NULL 也写 2 字节 `0x0000` 长度前缀，
//!    这样解码器只需按位图分支、不必回溯。
//! 2. 位图按 `bit i = byte[i/8] 的第 (i%8) 位` 表示第 i 列为 NULL。

use crate::common::consts::MAX_ROW_SIZE;
use crate::common::error::{DbError, Result};
use crate::record::schema::{DataType, Schema};
use crate::storage::page::UNKNOWN_PAGE;

pub const TUPLE_HEADER_SIZE: usize = 16;
/// 单字段上限，避免 `u16` 长度前缀溢出。
pub const MAX_TEXT_LEN: usize = 4000;
/// `xmax = 0` 表示未被删除。
pub const XMAX_NONE: u32 = 0;
/// 「不属于任何事务」的删除者。用于直接调用堆表 API 的场景（测试、catalog 引导）。
///
/// 不能用 0：0 就是 `XMAX_NONE`，写成 0 等于没删。也不能用 `u32::MAX` 之外的
/// 大数——事务号在 `Wal::begin` 里用 `checked_add` 分配，耗尽会先报错，
/// 所以 `u32::MAX` 永远不会是一个真实事务。
pub const XMAX_NO_TXN: u32 = u32::MAX;

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Real(f64),
    Bool(bool),
    Text(String),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "NULL",
            Value::Int(_) => "INT",
            Value::Real(_) => "REAL",
            Value::Bool(_) => "BOOL",
            Value::Text(_) => "TEXT",
        }
    }

    pub fn data_type(&self) -> Option<DataType> {
        match self {
            Value::Null => None,
            Value::Int(_) => Some(DataType::Int),
            Value::Real(_) => Some(DataType::Real),
            Value::Bool(_) => Some(DataType::Bool),
            Value::Text(_) => Some(DataType::Text),
        }
    }
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Value::Null => write!(f, "NULL"),
            Value::Int(i) => write!(f, "{i}"),
            // 用最短可往返表示：`2.0` 而不是 `2`，避免与 INT 混淆
            Value::Real(v) => {
                if v.fract() == 0.0 && v.is_finite() {
                    write!(f, "{v:.1}")
                } else {
                    write!(f, "{v}")
                }
            }
            Value::Bool(b) => write!(f, "{}", if *b { "true" } else { "false" }),
            Value::Text(s) => write!(f, "{s}"),
        }
    }
}

/// 一行数据 + MVCC 头。
///
/// - `xmin`：写出这个版本的事务号（0 表示「不属于任何事务的写入」）；
/// - `xmax`：删除这个版本的事务号（0 表示未删除）；
/// - `undo_lsn`：保留字段。本版本用**日志里的 before 镜像**做 undo，
///   不维护行级 undo 链，所以这里恒为 0（见 DESIGN §7.4 的 ADR）。
///
/// 注意：任何写进堆表的字节**都必须带这 8 个字节的版本头**，
/// 否则逻辑删除与可见性判定都会把行当成损坏数据。
#[derive(Clone, Debug, PartialEq)]
pub struct Tuple {
    pub xmin: u32,
    pub xmax: u32,
    pub undo_lsn: u32,
    pub values: Vec<Value>,
}

/// 从行字节里取出 `(xmin, xmax)`，**不解码整行**。
///
/// 可见性判定只需要这 8 个字节；扫描时先看头、再决定要不要解码，能省掉
/// 不可见版本的解码开销（也避免脏数据在不可见行上触发解码错误）。
pub fn row_header(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 8 {
        return None;
    }
    Some((
        u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
    ))
}

/// 就地改写 `xmax`（逻辑删除 / 回滚用）。返回 false 表示字节长度不够。
///
/// 只动 4 个字节、不改变行长，所以一定能原地覆盖，不需要换槽位。
pub fn set_row_xmax(bytes: &mut [u8], xmax: u32) -> bool {
    if bytes.len() < 8 {
        return false;
    }
    bytes[4..8].copy_from_slice(&xmax.to_le_bytes());
    true
}

impl Tuple {
    pub fn new(values: Vec<Value>) -> Self {
        Tuple {
            xmin: 0,
            xmax: XMAX_NONE,
            undo_lsn: 0,
            values,
        }
    }

    /// 指定写入者事务号（M6：每个版本记住是谁写出来的）。
    pub fn with_xmin(mut self, xmin: u32) -> Self {
        self.xmin = xmin;
        self
    }

    pub fn is_deleted(&self) -> bool {
        self.xmax != XMAX_NONE
    }

    /// 编码为页内行格式。类型不匹配、单字段超长、整行超限都返回错误。
    pub fn encode(&self, schema: &Schema) -> Result<Vec<u8>> {
        if self.values.len() != schema.len() {
            return Err(DbError::Internal("值的数量与表结构不一致"));
        }
        if schema.len() > u16::MAX as usize {
            return Err(DbError::Internal("列数超过 u16 上限"));
        }

        let bitmap_len = schema.null_bitmap_len();
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(&self.xmin.to_le_bytes());
        buf.extend_from_slice(&self.xmax.to_le_bytes());
        buf.extend_from_slice(&(bitmap_len as u16).to_le_bytes());
        buf.extend_from_slice(&(schema.len() as u16).to_le_bytes());
        buf.extend_from_slice(&self.undo_lsn.to_le_bytes());

        let bitmap_start = buf.len();
        buf.resize(bitmap_start + bitmap_len, 0u8);

        for (i, (col, value)) in schema.columns().iter().zip(&self.values).enumerate() {
            if value.is_null() {
                buf[bitmap_start + i / 8] |= 1 << (i % 8);
            }
            match (col.ty, value) {
                (_, Value::Null) => {
                    // DESIGN §3.6 例外条款：TEXT 的 NULL 仍占长度前缀
                    if col.ty == DataType::Text {
                        buf.extend_from_slice(&0u16.to_le_bytes());
                    }
                }
                (DataType::Int, Value::Int(v)) => buf.extend_from_slice(&v.to_le_bytes()),
                (DataType::Real, Value::Real(v)) => buf.extend_from_slice(&v.to_le_bytes()),
                (DataType::Bool, Value::Bool(b)) => buf.push(*b as u8),
                (DataType::Text, Value::Text(s)) => {
                    let bytes = s.as_bytes();
                    if bytes.len() > MAX_TEXT_LEN {
                        return Err(DbError::RowTooLarge(bytes.len()));
                    }
                    buf.extend_from_slice(&(bytes.len() as u16).to_le_bytes());
                    buf.extend_from_slice(bytes);
                }
                (expected, other) => {
                    return Err(DbError::TypeMismatch {
                        expected: expected.name(),
                        got: other.type_name(),
                    })
                }
            }
        }

        if buf.len() > MAX_ROW_SIZE {
            return Err(DbError::RowTooLarge(buf.len()));
        }
        Ok(buf)
    }

    /// 从页内行格式解码。任何越界、类型错位、非法 UTF-8 都返回 `Corruption`，
    /// 绝不 panic（随机字节必须能安全走完）。
    pub fn decode(schema: &Schema, bytes: &[u8]) -> Result<Self> {
        let mut cur = Cursor::new(bytes);

        let xmin = cur.u32()?;
        let xmax = cur.u32()?;
        let bitmap_len = cur.u16()? as usize;
        let col_count = cur.u16()? as usize;
        let undo_lsn = cur.u32()?;

        if col_count != schema.len() {
            return Err(corrupt("记录列数与表结构不一致"));
        }
        if bitmap_len != schema.null_bitmap_len() {
            return Err(corrupt("NULL 位图长度不合法"));
        }
        let bitmap = cur.take(bitmap_len)?.to_vec();

        let mut values = Vec::with_capacity(col_count);
        for (i, col) in schema.columns().iter().enumerate() {
            let is_null = bitmap[i / 8] & (1 << (i % 8)) != 0;
            if is_null {
                if col.ty == DataType::Text {
                    let len = cur.u16()?;
                    if len != 0 {
                        return Err(corrupt("TEXT NULL 的长度前缀必须为 0"));
                    }
                }
                values.push(Value::Null);
                continue;
            }

            let value = match col.ty {
                DataType::Int => Value::Int(cur.i64()?),
                DataType::Real => Value::Real(cur.f64()?),
                DataType::Bool => match cur.u8()? {
                    0 => Value::Bool(false),
                    1 => Value::Bool(true),
                    _ => return Err(corrupt("BOOL 只能是 0 或 1")),
                },
                DataType::Text => {
                    let len = cur.u16()? as usize;
                    if len > MAX_TEXT_LEN {
                        return Err(corrupt("TEXT 长度超过上限"));
                    }
                    let raw = cur.take(len)?;
                    let s =
                        std::str::from_utf8(raw).map_err(|_| corrupt("TEXT 不是合法的 UTF-8"))?;
                    Value::Text(s.to_string())
                }
            };
            values.push(value);
        }

        Ok(Tuple {
            xmin,
            xmax,
            undo_lsn,
            values,
        })
    }

    /// 投影裁剪版解码（M10）：只解析 `wanted` 里的列，其余位置填 `Null`。
    ///
    /// 跳过的列**不构造 Value**：TEXT 只读长度前缀就跳过去，不解 UTF-8、不分配
    /// `String`；INT/REAL/BOOL 直接前进固定宽度。宽表上省掉的正是这部分。
    ///
    /// 调用方必须保证：此后没有任何表达式会引用没被解码的列——否则会静默读到
    /// `Null`（这是投影裁剪唯一的坑，所以只由 binder 在「整棵树引用集合」上算）。
    pub fn decode_selected(schema: &Schema, bytes: &[u8], wanted: &[u16]) -> Result<Self> {
        let mut keep = vec![false; schema.len()];
        for &i in wanted {
            if let Some(slot) = keep.get_mut(i as usize) {
                *slot = true;
            }
        }

        let mut cur = Cursor::new(bytes);

        let xmin = cur.u32()?;
        let xmax = cur.u32()?;
        let bitmap_len = cur.u16()? as usize;
        let col_count = cur.u16()? as usize;
        let undo_lsn = cur.u32()?;

        if col_count != schema.len() {
            return Err(corrupt("记录列数与表结构不一致"));
        }
        if bitmap_len != schema.null_bitmap_len() {
            return Err(corrupt("NULL 位图长度不合法"));
        }
        let bitmap = cur.take(bitmap_len)?.to_vec();

        let mut values = Vec::with_capacity(col_count);
        for (i, col) in schema.columns().iter().enumerate() {
            let is_null = bitmap[i / 8] & (1 << (i % 8)) != 0;
            if is_null {
                if col.ty == DataType::Text && cur.u16()? != 0 {
                    return Err(corrupt("TEXT NULL 的长度前缀必须为 0"));
                }
                values.push(Value::Null);
                continue;
            }
            if !keep[i] {
                skip_value(&mut cur, col.ty)?;
                values.push(Value::Null);
                continue;
            }

            let value = match col.ty {
                DataType::Int => Value::Int(cur.i64()?),
                DataType::Real => Value::Real(cur.f64()?),
                DataType::Bool => match cur.u8()? {
                    0 => Value::Bool(false),
                    1 => Value::Bool(true),
                    _ => return Err(corrupt("BOOL 只能是 0 或 1")),
                },
                DataType::Text => {
                    let len = cur.u16()? as usize;
                    if len > MAX_TEXT_LEN {
                        return Err(corrupt("TEXT 长度超过上限"));
                    }
                    let raw = cur.take(len)?;
                    let s =
                        std::str::from_utf8(raw).map_err(|_| corrupt("TEXT 不是合法的 UTF-8"))?;
                    Value::Text(s.to_string())
                }
            };
            values.push(value);
        }

        Ok(Tuple {
            xmin,
            xmax,
            undo_lsn,
            values,
        })
    }

    /// 检查 NOT NULL 约束（binder 阶段调用，编码层不强制）。
    pub fn check_constraints(&self, schema: &Schema) -> Result<()> {
        for (col, value) in schema.columns().iter().zip(&self.values) {
            if col.not_null && value.is_null() {
                return Err(DbError::TypeMismatch {
                    expected: "非 NULL",
                    got: "NULL",
                });
            }
        }
        Ok(())
    }
}

/// 跳过一列的值区（调用方已确认该列不是 NULL）。
///
/// 只做边界检查，不做解码——连 UTF-8 都不验。投影裁剪的收益全在这里：
/// 一列 200 字节的 TEXT，跳过是「读 2 字节长度 + 指针前进」，解码是「读 + 校验 + 分配」。
fn skip_value(cur: &mut Cursor<'_>, ty: DataType) -> Result<()> {
    match ty {
        DataType::Int | DataType::Real => {
            cur.take(8)?;
        }
        DataType::Bool => {
            cur.take(1)?;
        }
        DataType::Text => {
            let len = cur.u16()? as usize;
            if len > MAX_TEXT_LEN {
                return Err(corrupt("TEXT 长度超过上限"));
            }
            cur.take(len)?;
        }
    }
    Ok(())
}

fn corrupt(reason: &'static str) -> DbError {
    DbError::Corruption {
        page_id: UNKNOWN_PAGE,
        reason,
    }
}

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Cursor { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| corrupt("记录长度溢出"))?;
        if end > self.buf.len() {
            return Err(corrupt("记录解码越界"));
        }
        let out = &self.buf[self.pos..end];
        self.pos = end;
        Ok(out)
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn i64(&mut self) -> Result<i64> {
        let mut arr = [0u8; 8];
        arr.copy_from_slice(self.take(8)?);
        Ok(i64::from_le_bytes(arr))
    }

    fn f64(&mut self) -> Result<f64> {
        let mut arr = [0u8; 8];
        arr.copy_from_slice(self.take(8)?);
        Ok(f64::from_le_bytes(arr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::schema::Column;

    fn schema() -> Schema {
        Schema::new(vec![
            Column::new("id", DataType::Int).primary_key(),
            Column::new("name", DataType::Text),
            Column::new("score", DataType::Real),
            Column::new("active", DataType::Bool),
        ])
        .unwrap()
    }

    fn sample() -> Tuple {
        Tuple::new(vec![
            Value::Int(42),
            Value::Text("张三".into()),
            Value::Real(98.5),
            Value::Bool(true),
        ])
    }

    #[test]
    fn roundtrip_all_types() {
        let s = schema();
        let t = sample();
        let bytes = t.encode(&s).unwrap();
        let back = Tuple::decode(&s, &bytes).unwrap();
        assert_eq!(back, t);
    }

    #[test]
    fn decode_selected_lands_on_the_right_column_after_skipping() {
        // 跳过 TEXT 最容易错位：长度前缀读少一个字节，后面所有列都会解析到垃圾上。
        // 用一个 400 字节的 TEXT 把偏移差异放大，错一位就必然失败。
        let s = schema();
        let big = "拖".repeat(200);
        let t = Tuple::new(vec![
            Value::Int(7),
            Value::Text(big.clone()),
            Value::Real(-2.5),
            Value::Bool(true),
        ]);
        let bytes = t.encode(&s).unwrap();

        let picked = Tuple::decode_selected(&s, &bytes, &[0, 2]).unwrap();
        assert_eq!(picked.values[0], Value::Int(7));
        assert_eq!(picked.values[1], Value::Null, "没要的列必须是 Null");
        assert_eq!(picked.values[2], Value::Real(-2.5));
        assert_eq!(picked.values[3], Value::Null);
        // 行头照常解出来（可见性/回滚都靠它）
        assert_eq!((picked.xmin, picked.xmax), (t.xmin, t.xmax));

        // 只取最后一列：前面全是跳过，证明游标最后停在正确位置
        let tail = Tuple::decode_selected(&s, &bytes, &[3]).unwrap();
        assert_eq!(tail.values[3], Value::Bool(true));

        // 一列都不要也不能崩
        let none = Tuple::decode_selected(&s, &bytes, &[]).unwrap();
        assert!(none.values.iter().all(|v| *v == Value::Null));
    }

    #[test]
    fn decode_selected_sees_nulls_as_nulls() {
        let s = schema();
        let t = Tuple::new(vec![
            Value::Int(1),
            Value::Null,
            Value::Real(1.25),
            Value::Null,
        ]);
        let bytes = t.encode(&s).unwrap();
        let picked = Tuple::decode_selected(&s, &bytes, &[0, 1, 2]).unwrap();
        assert_eq!(picked.values[1], Value::Null);
        assert_eq!(picked.values[2], Value::Real(1.25));
        assert_eq!(picked.values[3], Value::Null);
    }

    #[test]
    fn null_and_empty_text_are_distinct() {
        let s = schema();
        let with_null = Tuple::new(vec![
            Value::Int(1),
            Value::Null,
            Value::Real(0.0),
            Value::Bool(false),
        ]);
        let with_empty = Tuple::new(vec![
            Value::Int(1),
            Value::Text(String::new()),
            Value::Real(0.0),
            Value::Bool(false),
        ]);

        let back_null = Tuple::decode(&s, &with_null.encode(&s).unwrap()).unwrap();
        let back_empty = Tuple::decode(&s, &with_empty.encode(&s).unwrap()).unwrap();

        assert_eq!(back_null.values[1], Value::Null);
        assert_eq!(back_empty.values[1], Value::Text(String::new()));
        assert_ne!(back_null, back_empty);
    }

    #[test]
    fn header_fields_survive() {
        let s = schema();
        let mut t = sample();
        t.xmin = 0x8000_0007;
        t.xmax = 12345;
        t.undo_lsn = 0xABCD_0001;
        let back = Tuple::decode(&s, &t.encode(&s).unwrap()).unwrap();
        assert_eq!(back.xmin, 0x8000_0007);
        assert_eq!(back.xmax, 12345);
        assert_eq!(back.undo_lsn, 0xABCD_0001);
        assert!(back.is_deleted());
    }

    #[test]
    fn extreme_integers() {
        let s = schema();
        for v in [i64::MIN, -1, 0, 1, i64::MAX] {
            let t = Tuple::new(vec![
                Value::Int(v),
                Value::Null,
                Value::Real(-0.0),
                Value::Bool(false),
            ]);
            let back = Tuple::decode(&s, &t.encode(&s).unwrap()).unwrap();
            assert_eq!(back.values[0], Value::Int(v));
        }
    }

    #[test]
    fn utf8_length_is_bytes_not_chars() {
        let s = schema();
        let text = "中".repeat(3); // 9 字节
        let t = Tuple::new(vec![
            Value::Int(0),
            Value::Text(text.clone()),
            Value::Null,
            Value::Bool(true),
        ]);
        let bytes = t.encode(&s).unwrap();
        let back = Tuple::decode(&s, &bytes).unwrap();
        assert_eq!(back.values[1], Value::Text(text));
    }

    #[test]
    fn type_mismatch_is_rejected() {
        let s = schema();
        let t = Tuple::new(vec![
            Value::Text("not an int".into()),
            Value::Null,
            Value::Null,
            Value::Null,
        ]);
        match t.encode(&s) {
            Err(DbError::TypeMismatch { expected, got }) => {
                assert_eq!(expected, "INT");
                assert_eq!(got, "TEXT");
            }
            other => panic!("期望 TypeMismatch，实际 {other:?}"),
        }
    }

    #[test]
    fn oversized_text_is_rejected() {
        let s = schema();
        let t = Tuple::new(vec![
            Value::Int(0),
            Value::Text("x".repeat(MAX_TEXT_LEN + 1)),
            Value::Null,
            Value::Null,
        ]);
        assert!(matches!(t.encode(&s), Err(DbError::RowTooLarge(_))));
    }

    #[test]
    fn oversized_row_is_rejected() {
        let cols: Vec<Column> = (0..3)
            .map(|i| Column::new(format!("c{i}"), DataType::Text))
            .collect();
        let s = Schema::new(cols).unwrap();
        let t = Tuple::new(vec![
            Value::Text("y".repeat(400)),
            Value::Text("y".repeat(400)),
            Value::Text("y".repeat(400)),
        ]);
        assert!(matches!(t.encode(&s), Err(DbError::RowTooLarge(_))));
    }

    #[test]
    fn not_null_violation_is_detected() {
        let s = schema();
        let t = Tuple::new(vec![
            Value::Null,
            Value::Text("x".into()),
            Value::Real(1.0),
            Value::Bool(true),
        ]);
        assert!(t.check_constraints(&s).is_err());
    }

    #[test]
    fn column_count_mismatch_is_rejected() {
        let s = schema();
        let t = Tuple::new(vec![Value::Int(1)]);
        assert!(t.encode(&s).is_err());

        // 手工构造 col_count 不匹配的记录
        let mut bytes = sample().encode(&s).unwrap();
        bytes[10] = 9; // col_count 字段
        assert!(Tuple::decode(&s, &bytes).is_err());
    }

    #[test]
    fn truncated_record_is_rejected() {
        let s = schema();
        let bytes = sample().encode(&s).unwrap();
        for cut in [0, 4, 15, 20, bytes.len() - 1] {
            assert!(
                Tuple::decode(&s, &bytes[..cut]).is_err(),
                "截断到 {cut} 字节时应报错"
            );
        }
    }

    #[test]
    fn invalid_bool_is_rejected() {
        let s = Schema::new(vec![Column::new("b", DataType::Bool)]).unwrap();
        let t = Tuple::new(vec![Value::Bool(true)]);
        let mut bytes = t.encode(&s).unwrap();
        let last = bytes.len() - 1;
        bytes[last] = 7;
        assert!(Tuple::decode(&s, &bytes).is_err());
    }

    #[test]
    fn invalid_utf8_is_rejected() {
        let s = Schema::new(vec![Column::new("t", DataType::Text)]).unwrap();
        let t = Tuple::new(vec![Value::Text("ab".into())]);
        let mut bytes = t.encode(&s).unwrap();
        let last = bytes.len() - 1;
        bytes[last] = 0xFF;
        assert!(Tuple::decode(&s, &bytes).is_err());
    }

    #[test]
    fn random_bytes_never_panic() {
        let s = schema();
        let mut state: u64 = 0x1234_5678_9ABC_DEF0;
        for _ in 0..3000 {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let len = (state >> 33) as usize % 200;
            let mut bytes = vec![0u8; len];
            for b in bytes.iter_mut() {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                *b = (state >> 40) as u8;
            }
            // 只要求「不 panic」，返回 Ok 或 Err 都可以
            let _ = Tuple::decode(&s, &bytes);
        }
    }

    #[test]
    fn header_size_matches_doc() {
        let s = Schema::new(vec![Column::new("a", DataType::Int)]).unwrap();
        let t = Tuple::new(vec![Value::Int(0)]);
        let bytes = t.encode(&s).unwrap();
        assert_eq!(bytes.len(), TUPLE_HEADER_SIZE + 1 + 8);
    }
}
