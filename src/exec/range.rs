//! 谓词 → 索引字节区间（DESIGN §8.4 规则 4）。
//!
//! 这里是 M7 唯一「容易静默出错」的地方：边界差一个字节，查询结果就少一行或多一行，
//! 而全表扫描永远看不出来。所以整个翻译只用一种形式表达——**半开区间** `[lower, upper)`：
//!
//! | SQL | 下界 | 上界 |
//! | --- | --- | --- |
//! | `a = 1`（索引第一列） | `encode(1)` | `succ(encode(1))` |
//! | `a >= 1` | `encode(1)` | — |
//! | `a > 1` | `succ(encode(1))` | — |
//! | `a <= 1` | — | `succ(encode(1))` |
//! | `a < 1`  | — | `encode(1)` |
//!
//! `succ(k)` 是「字节串 k 的后继」：末尾字节 +1，满 0xFF 则进位、必要时截断。
//! 它的关键性质是 **所有以 `k` 为前缀的键都 `< succ(k)`，而不以 `k` 为前缀的键都
//! `>= succ(k)`**——于是「等值前缀」用一对 `[k, succ(k))` 就精确表达了。
//!
//! # 为什么 `>` 不能写成 `[encode(v), ...)` 配开区间
//!
//! 因为多列索引的键是拼接的：`(a,b)` 上 `a=1 AND b>5`，形如 `encode([1,5,c])` 的键
//! **以** `encode([1,5])` 为前缀，按字节比它更大。用开区间下界 `> encode([1,5])` 会把
//! `b=5` 的行全放进来。正确做法是对 `encode([1,5])` 这个前缀块取后继。
//!
//! 这也是执行器宁可「区间放宽 + 保留原谓词再过滤一次」的原因：区间算宽了只损失性能，
//! 算窄了丢数据。真正决定对错的仍然是那一份残余谓词。

use crate::btree::key::encode_key;
use crate::record::format::Value;

/// 编码后的键区间：`[lower, upper)`，`None` 表示该端无界。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct KeyBounds {
    pub lower: Option<Vec<u8>>,
    pub upper: Option<Vec<u8>>,
}

impl KeyBounds {
    /// 空区间。`upper = Some(vec![])` 让扫描在第一条条目处就停下——
    /// 只在「字节后继不存在」（整串 0xFF，本格式不可能出现）时用到。
    fn empty() -> Self {
        KeyBounds {
            lower: None,
            upper: Some(Vec::new()),
        }
    }
}

/// 字节串的**宽松后继**：`key` 的最后一个字节加 1，满则向前进位；进位溢出则截短。
///
/// 不存在的只有「全 0xFF」这一种情况（返回 `None`）：此时没有任何字节串大于它。
/// 本库的键一定以类型标签（0x00–0x04）开头，因此实际永远不会返回 `None`。
pub fn prefix_successor(key: &[u8]) -> Option<Vec<u8>> {
    let mut out = key.to_vec();
    while let Some(last) = out.last_mut() {
        if *last == 0xFF {
            out.pop();
        } else {
            *last += 1;
            return Some(out);
        }
    }
    None
}

/// 把「等值前缀 + 紧随其后的一个范围」翻译成字节区间。
///
/// - `eq`：索引左起连续列的等值常量（可以为空）。
/// - `lower` / `upper`：紧随 `eq` 之后那一列的界，`bool` 表示是否含端点。
///
/// 调用方保证这三者里至少有一项非空，且 `eq` 里不含 `NULL`
/// （`col = NULL` 在 SQL 里恒为 UNKNOWN，不能拿来做索引定位）。
/// REAL 等值前缀含零时，区间覆盖两种零的编码，调用方需继续检查原谓词。
pub fn bounds_of(
    eq: &[Value],
    lower: Option<(Value, bool)>,
    upper: Option<(Value, bool)>,
) -> KeyBounds {
    // 索引中 -0.0 与 +0.0 分别编码，而 SQL 比较把它们视为相等。
    // 等值前缀出现零时，两种编码后的列继续由残余谓词过滤。
    if let Some(zero) = eq.iter().position(|v| matches!(v, Value::Real(0.0))) {
        return bounds_of(
            &eq[..zero],
            Some((Value::Real(-0.0), true)),
            Some((Value::Real(0.0), true)),
        );
    }
    let base = encode_key(eq);
    let mut out = KeyBounds {
        lower: Some(base.clone()),
        upper: prefix_successor(&base),
    };

    if let Some((v, inclusive)) = lower {
        let v = match v {
            Value::Real(0.0) => Value::Real(if inclusive { -0.0 } else { 0.0 }),
            _ => v,
        };
        let mut k = base.clone();
        k.extend_from_slice(&encode_key(&[v]));
        if inclusive {
            out.lower = Some(k);
        } else {
            // `> v`：跳过整个 (eq, v) 前缀块
            match prefix_successor(&k) {
                Some(s) => out.lower = Some(s),
                None => return KeyBounds::empty(),
            }
        }
    }

    if let Some((v, inclusive)) = upper {
        let v = match v {
            Value::Real(0.0) => Value::Real(if inclusive { 0.0 } else { -0.0 }),
            _ => v,
        };
        let mut k = base;
        k.extend_from_slice(&encode_key(&[v]));
        if inclusive {
            // `<= v`：整个 (eq, v) 前缀块都要，所以上界取它的后继
            out.upper = prefix_successor(&k);
        } else {
            out.upper = Some(k);
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Value {
        Value::Text(s.to_string())
    }

    /// 判定 `key` 是否落在区间内——所有断言都走这一个入口，避免「用同一份
    /// 有 bug 的逻辑验证自己」。
    fn inside(b: &KeyBounds, key: &[u8]) -> bool {
        if let Some(lo) = &b.lower {
            if key < lo.as_slice() {
                return false;
            }
        }
        if let Some(hi) = &b.upper {
            if key >= hi.as_slice() {
                return false;
            }
        }
        true
    }

    fn keys(rows: &[Vec<Value>]) -> Vec<Vec<u8>> {
        rows.iter().map(|r| encode_key(r)).collect()
    }

    #[test]
    fn successor_matches_byte_order() {
        assert_eq!(prefix_successor(&[0x01, 0x05]), Some(vec![0x01, 0x06]));
        // 进位
        assert_eq!(prefix_successor(&[0x01, 0xFF]), Some(vec![0x02]));
        assert_eq!(prefix_successor(&[0xFF, 0xFF]), None);
        // 后继严格大于原串，且原串的任何延长串都小于后继
        let p = encode_key(&[Value::Int(1)]);
        let s = prefix_successor(&p).unwrap();
        assert!(s > p);
        let extended = encode_key(&[Value::Int(1), t("zzz")]);
        assert!(extended.as_slice() < s.as_slice());
    }

    #[test]
    fn equality_prefix_covers_exactly_one_block() {
        let rows = [
            vec![Value::Int(1)],
            vec![Value::Int(2)],
            vec![Value::Int(-1)],
        ];
        let ks = keys(&rows);
        let b = bounds_of(&[Value::Int(1)], None, None);
        assert!(inside(&b, &ks[0]));
        assert!(!inside(&b, &ks[1]), "a=1 不能包含 a=2");
        assert!(!inside(&b, &ks[2]));
        // 多列：所有以 [1, *] 开头的键都命中
        let multi = keys(&[
            vec![Value::Int(1), t("a")],
            vec![Value::Int(1), Value::Int(9)],
            vec![Value::Int(2), t("a")],
        ]);
        assert!(inside(&bounds_of(&[Value::Int(1)], None, None), &multi[0]));
        assert!(inside(&bounds_of(&[Value::Int(1)], None, None), &multi[1]));
        assert!(!inside(&bounds_of(&[Value::Int(1)], None, None), &multi[2]));
    }

    #[test]
    fn range_bounds_are_exact_on_the_boundary() {
        let ks = keys(&[
            vec![Value::Int(4)],
            vec![Value::Int(5)],
            vec![Value::Int(6)],
        ]);
        // > 5 必须排除 5
        let gt = bounds_of(&[], Some((Value::Int(5), false)), None);
        assert!(!inside(&gt, &ks[1]), "b > 5 不能包含 5");
        assert!(inside(&gt, &ks[2]));
        // >= 5 必须包含 5
        let ge = bounds_of(&[], Some((Value::Int(5), true)), None);
        assert!(inside(&ge, &ks[1]));
        // < 5 必须排除 5
        let lt = bounds_of(&[], None, Some((Value::Int(5), false)));
        assert!(!inside(&lt, &ks[1]));
        assert!(inside(&lt, &ks[0]));
        // <= 5 必须包含 5
        let le = bounds_of(&[], None, Some((Value::Int(5), true)));
        assert!(inside(&le, &ks[1]) && inside(&le, &ks[0]));
        assert!(!inside(&le, &ks[2]));
    }

    #[test]
    fn range_after_equality_prefix_skips_the_whole_block() {
        // (a,b) 上 a=1 AND b>5：b=5 的整块（含 c 列延长）都不能进来
        let b = bounds_of(
            &[Value::Int(1)],
            Some((Value::Int(5), false)),
            Some((Value::Int(9), true)),
        );
        let inside_keys = keys(&[
            vec![Value::Int(1), Value::Int(6)],
            vec![Value::Int(1), Value::Int(9)],
        ]);
        let outside = keys(&[
            vec![Value::Int(1), Value::Int(5)],
            vec![Value::Int(1), Value::Int(5), t("x")],
            vec![Value::Int(1), Value::Int(10)],
            vec![Value::Int(2), Value::Int(6)],
            vec![Value::Int(0), Value::Int(9)],
        ]);
        for k in &inside_keys {
            assert!(
                inside(&b, k),
                "应命中: {:?}",
                crate::btree::key::decode_columns(k, 2)
            );
        }
        for k in &outside {
            assert!(!inside(&b, k), "不应命中");
        }
    }

    #[test]
    fn text_prefixes_are_ordered_not_length_prefixed() {
        // 'ab' 是 'abc' 的前缀：等值 'ab' 不能把 'abc' 放进来
        let b = bounds_of(&[t("ab")], None, None);
        assert!(inside(&b, &encode_key(&[t("ab")])));
        assert!(!inside(&b, &encode_key(&[t("abc")])));
        assert!(!inside(&b, &encode_key(&[t("b")])));
        // 后缀范围：'ab' <= x < 'b'
        let r = bounds_of(&[], Some((t("ab"), true)), Some((t("b"), false)));
        assert!(inside(&r, &encode_key(&[t("ab")])));
        assert!(inside(&r, &encode_key(&[t("abc")])));
        assert!(inside(&r, &encode_key(&[t("az")])));
        assert!(!inside(&r, &encode_key(&[t("b")])));
        assert!(!inside(&r, &encode_key(&[t("aa")])));
    }

    #[test]
    fn negative_numbers_keep_numeric_order() {
        let b = bounds_of(
            &[],
            Some((Value::Int(-10), true)),
            Some((Value::Int(0), false)),
        );
        for v in [-10i64, -9, -1] {
            assert!(inside(&b, &encode_key(&[Value::Int(v)])), "{v} 应命中");
        }
        for v in [0i64, 1, -11] {
            assert!(!inside(&b, &encode_key(&[Value::Int(v)])), "{v} 不应命中");
        }
    }
}
