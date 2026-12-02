//! 索引键的**保序编码**（DESIGN §3.7）。
//!
//! 唯一目标：让 `memcmp` 的结果等于逻辑比较的结果。整棵树内部只做字节比较，
//! 一旦编码不保序，范围查询会静默给出错误结果，而且单元测试很难察觉
//! （错误只在负数、负数与正数混排、`0x00` 出现在文本里时暴露）。
//!
//! 保序手法：
//!
//! | 类型 | 编码 | 为什么保序 |
//! | --- | --- | --- |
//! | NULL | `0x00` | 单字节，天然最小 |
//! | INT | `0x01 ‖ u64_be(v ^ 0x8000…)` | 符号位取反把「负数」映射到低半区，再用大端让字节序 = 数值序 |
//! | REAL | `0x02 ‖ ordered_f64_be` | 正数翻符号位、负数全位取反（IEEE754 标准保序变换） |
//! | BOOL | `0x03 ‖ 0/1` | 0 < 1 |
//! | TEXT | `0x04 ‖ escaped ‖ 0x00` | `0x00` 转义成 `0x00 0xFF`，保证终止符唯一，且不破坏前缀序 |
//!
//! **禁止给 TEXT 加长度前缀**。`len ‖ bytes` 会让「长字符串但首字节小」排在
//! 「短字符串但首字节大」的后面（比较先看长度），这是本格式最容易写错的一处。

use crate::common::error::{DbError, Result};
use crate::record::format::Value;

pub const TAG_NULL: u8 = 0x00;
pub const TAG_INT: u8 = 0x01;
pub const TAG_REAL: u8 = 0x02;
pub const TAG_BOOL: u8 = 0x03;
pub const TAG_TEXT: u8 = 0x04;

/// 单列编码的最大长度（TEXT 最坏情况：每个字节都转义，再加标签与终止符）。
pub fn max_column_len(value: &Value) -> usize {
    match value {
        Value::Null => 1,
        Value::Int(_) | Value::Real(_) => 9,
        Value::Bool(_) => 2,
        Value::Text(s) => 1 + s.len() * 2 + 1,
    }
}

pub fn encode_null(out: &mut Vec<u8>) {
    out.push(TAG_NULL);
}

pub fn encode_int(out: &mut Vec<u8>, v: i64) {
    out.push(TAG_INT);
    // 符号位取反：i64::MIN → 0x0000…，0 → 0x8000…，i64::MAX → 0xFFFF…
    out.extend_from_slice(&((v as u64) ^ 0x8000_0000_0000_0000).to_be_bytes());
}

pub fn encode_real(out: &mut Vec<u8>, v: f64) {
    out.push(TAG_REAL);
    out.extend_from_slice(&ordered_f64(v).to_be_bytes());
}

pub fn encode_bool(out: &mut Vec<u8>, v: bool) {
    out.push(TAG_BOOL);
    out.push(u8::from(v));
}

pub fn encode_text(out: &mut Vec<u8>, s: &str) {
    out.push(TAG_TEXT);
    for &b in s.as_bytes() {
        if b == 0x00 {
            out.push(0x00);
            out.push(0xFF);
        } else {
            out.push(b);
        }
    }
    // 终止符：不被转义路径利用的 0x00，保证「一个键是另一个键的前缀」时它反而更小
    out.push(0x00);
}

fn ordered_f64(v: f64) -> u64 {
    let bits = v.to_bits();
    if bits & 0x8000_0000_0000_0000 != 0 {
        !bits
    } else {
        bits ^ 0x8000_0000_0000_0000
    }
}

fn unordered_f64(ordered: u64) -> f64 {
    let bits = if ordered & 0x8000_0000_0000_0000 != 0 {
        ordered ^ 0x8000_0000_0000_0000
    } else {
        !ordered
    };
    f64::from_bits(bits)
}

/// 多列键构造器。列顺序必须与索引定义一致。
#[derive(Debug, Default, Clone)]
pub struct KeyBuilder {
    buf: Vec<u8>,
}

impl KeyBuilder {
    pub fn new() -> Self {
        KeyBuilder { buf: Vec::new() }
    }

    pub fn push(mut self, value: &Value) -> Self {
        match value {
            Value::Null => encode_null(&mut self.buf),
            Value::Int(v) => encode_int(&mut self.buf, *v),
            Value::Real(v) => encode_real(&mut self.buf, *v),
            Value::Bool(v) => encode_bool(&mut self.buf, *v),
            Value::Text(v) => encode_text(&mut self.buf, v),
        }
        self
    }

    pub fn push_int(mut self, v: i64) -> Self {
        encode_int(&mut self.buf, v);
        self
    }

    pub fn push_real(mut self, v: f64) -> Self {
        encode_real(&mut self.buf, v);
        self
    }

    pub fn push_text(mut self, v: &str) -> Self {
        encode_text(&mut self.buf, v);
        self
    }

    pub fn push_bool(mut self, v: bool) -> Self {
        encode_bool(&mut self.buf, v);
        self
    }

    pub fn push_null(mut self) -> Self {
        encode_null(&mut self.buf);
        self
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

/// 便捷函数：把一组值编码成一个键。
pub fn encode_key(values: &[Value]) -> Vec<u8> {
    let mut b = KeyBuilder::new();
    for v in values {
        b = b.push(v);
    }
    b.finish()
}

/// 解码前 `count` 列。仅用于测试、诊断与 EXPLAIN 输出，不参与索引比较。
pub fn decode_columns(key: &[u8], count: usize) -> Result<Vec<Value>> {
    let mut out = Vec::with_capacity(count);
    let mut pos = 0usize;
    for _ in 0..count {
        let tag = *key.get(pos).ok_or(corrupt("键提前结束"))?;
        pos += 1;
        let value = match tag {
            TAG_NULL => Value::Null,
            TAG_INT => {
                let raw = take(key, &mut pos, 8)?;
                let mut b = [0u8; 8];
                b.copy_from_slice(raw);
                Value::Int((u64::from_be_bytes(b) ^ 0x8000_0000_0000_0000) as i64)
            }
            TAG_REAL => {
                let raw = take(key, &mut pos, 8)?;
                let mut b = [0u8; 8];
                b.copy_from_slice(raw);
                Value::Real(unordered_f64(u64::from_be_bytes(b)))
            }
            TAG_BOOL => {
                let raw = take(key, &mut pos, 1)?;
                match raw[0] {
                    0 => Value::Bool(false),
                    1 => Value::Bool(true),
                    other => return Err(corrupt(&format!("非法的 BOOL 编码 {other}"))),
                }
            }
            TAG_TEXT => {
                let mut buf = Vec::new();
                loop {
                    let b = *key.get(pos).ok_or(corrupt("TEXT 缺少终止符"))?;
                    pos += 1;
                    if b == 0x00 {
                        if key.get(pos) == Some(&0xFF) {
                            buf.push(0x00);
                            pos += 1;
                            continue;
                        }
                        break;
                    }
                    buf.push(b);
                }
                Value::Text(String::from_utf8(buf).map_err(|e| corrupt(&e.to_string()))?)
            }
            other => return Err(corrupt(&format!("未知的类型标签 {other}"))),
        };
        out.push(value);
    }
    if pos != key.len() {
        return Err(corrupt("键尾部有多余字节（列数与索引定义不符）"));
    }
    Ok(out)
}

fn take<'a>(key: &'a [u8], pos: &mut usize, n: usize) -> Result<&'a [u8]> {
    let end = pos.checked_add(n).ok_or_else(|| corrupt("键长度溢出"))?;
    let slice = key.get(*pos..end).ok_or_else(|| corrupt("键提前结束"))?;
    *pos = end;
    Ok(slice)
}

/// `DbError::Corruption.reason` 是 `&'static str`，这里统一成一条可搜索的文案；
/// 具体错在哪由调用方的断言消息给出。
fn corrupt(_detail: &str) -> DbError {
    DbError::Corruption {
        page_id: u32::MAX,
        reason: "索引键解码失败",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cmp::Ordering;

    fn bytes_of(values: &[Value]) -> Vec<u8> {
        encode_key(values)
    }

    #[test]
    fn int_encoding_preserves_order() {
        let samples = [
            i64::MIN,
            -1_000_000,
            -2,
            -1,
            0,
            1,
            2,
            1_000_000,
            i64::MAX,
        ];
        for w in samples.windows(2) {
            let a = bytes_of(&[Value::Int(w[0])]);
            let b = bytes_of(&[Value::Int(w[1])]);
            assert_eq!(a.cmp(&b), Ordering::Less, "{} 应小于 {}", w[0], w[1]);
            assert_eq!(b.cmp(&a), Ordering::Greater, "比较必须反对称");
        }
    }

    #[test]
    fn real_encoding_preserves_order() {
        let samples = [
            f64::NEG_INFINITY,
            -1e300,
            -1.5,
            -0.0,
            0.0,
            1.5,
            1e300,
            f64::INFINITY,
        ];
        for w in samples.windows(2) {
            let a = bytes_of(&[Value::Real(w[0])]);
            let b = bytes_of(&[Value::Real(w[1])]);
            assert_eq!(a.cmp(&b), Ordering::Less, "{} 应小于 {}", w[0], w[1]);
        }
    }

    #[test]
    fn text_encoding_preserves_order_and_escapes_nul() {
        let samples = ["", "\u{0}", "\u{0}a", "a", "a\u{0}", "aa", "ab", "b", "中"];
        for w in samples.windows(2) {
            let a = bytes_of(&[Value::Text(w[0].into())]);
            let b = bytes_of(&[Value::Text(w[1].into())]);
            assert_eq!(a.cmp(&b), Ordering::Less, "{:?} 应小于 {:?}", w[0], w[1]);
        }
        // 含 NUL 的键必须能被无损解码回来
        let key = encode_key(&[Value::Text("a\u{0}b".into())]);
        assert_eq!(
            decode_columns(&key, 1).unwrap(),
            vec![Value::Text("a\u{0}b".into())]
        );
    }

    #[test]
    fn null_sorts_first_and_bool_before_text() {
        let order = [
            Value::Null,
            Value::Int(-1),
            Value::Int(1),
            Value::Real(0.5),
            Value::Bool(false),
            Value::Bool(true),
            Value::Text(String::new()),
            Value::Text("a".into()),
        ];
        for w in order.windows(2) {
            let a = bytes_of(std::slice::from_ref(&w[0]));
            let b = bytes_of(std::slice::from_ref(&w[1]));
            assert_eq!(a.cmp(&b), Ordering::Less, "{:?} 应小于 {:?}", w[0], w[1]);
        }
    }

    #[test]
    fn multi_column_order_matches_lexicographic() {
        let rows = [
            (1i64, "b"),
            (1, "c"),
            (2, "a"),
            (-5, "z"),
            (0, ""),
            (0, "a"),
        ];
        let mut keys: Vec<Vec<u8>> = rows
            .iter()
            .map(|(i, t)| bytes_of(&[Value::Int(*i), Value::Text((*t).into())]))
            .collect();
        let mut sorted_rows = rows.to_vec();
        sorted_rows.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(b.1)));
        let expect: Vec<Vec<u8>> = sorted_rows
            .iter()
            .map(|(i, t)| bytes_of(&[Value::Int(*i), Value::Text((*t).into())]))
            .collect();
        keys.sort();
        assert_eq!(keys, expect);
    }

    #[test]
    fn decode_roundtrip() {
        let values = vec![
            Value::Null,
            Value::Int(-42),
            Value::Real(3.25),
            Value::Bool(true),
            Value::Text("你好\u{0}!".into()),
        ];
        let key = encode_key(&values);
        assert_eq!(decode_columns(&key, values.len()).unwrap(), values);
    }

    #[test]
    fn decode_rejects_truncated_and_trailing_bytes() {
        let key = encode_key(&[Value::Int(7)]);
        assert!(decode_columns(&key[..key.len() - 1], 1).is_err());
        let mut longer = key.clone();
        longer.push(0xAA);
        assert!(decode_columns(&longer, 1).is_err());
    }
}
