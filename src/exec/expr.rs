//! 绑定后的表达式：列已解析成行内下标，类型已检查（DESIGN §8.5）。
//!
//! 三值逻辑在此实现：任何比较/算术碰到 `NULL` 都产出 `NULL`，`AND`/`OR` 按
//! SQL 真值表短路。`WHERE` 只放行 `TRUE`——把 `NULL` 当假，是 SQL 与
//! 命令式语言最容易混淆的一处。

use std::cmp::Ordering;

use crate::common::error::{DbError, Result};
use crate::record::format::Value;
use crate::record::schema::DataType;
use crate::sql::ast::{BinOp, UnaryOp};

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Const(Value),
    /// 输入行的槽位下标（由 binder 解析）。
    Column {
        idx: usize,
        name: String,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
}

impl Expr {
    pub fn eval(&self, row: &[Value]) -> Result<Value> {
        match self {
            Expr::Const(v) => Ok(v.clone()),
            Expr::Column { idx, name } => row
                .get(*idx)
                .cloned()
                .ok_or(DbError::Internal("列下标越界（binder 与执行器不一致）"))
                .map_err(|e| match e {
                    DbError::Internal(m) => DbError::Eval(format!("列 {name} {m}")),
                    other => other,
                }),
            Expr::Unary { op, expr } => {
                let v = expr.eval(row)?;
                if v.is_null() {
                    return Ok(Value::Null);
                }
                match (op, v) {
                    (UnaryOp::Neg, Value::Int(i)) => i
                        .checked_neg()
                        .map(Value::Int)
                        .ok_or_else(|| DbError::Eval("整数取负溢出".into())),
                    (UnaryOp::Neg, Value::Real(f)) => Ok(Value::Real(-f)),
                    (UnaryOp::Not, Value::Bool(b)) => Ok(Value::Bool(!b)),
                    (op, v) => Err(DbError::Eval(format!(
                        "运算符 {op:?} 不能作用于 {}",
                        v.type_name()
                    ))),
                }
            }
            Expr::Binary { op, left, right } => {
                match op {
                    BinOp::And | BinOp::Or => {
                        let l = as_bool(left.eval(row)?)?;
                        // 短路：AND 遇 false、OR 遇 true 时不再求值右边
                        if *op == BinOp::And && l == Some(false) {
                            return Ok(Value::Bool(false));
                        }
                        if *op == BinOp::Or && l == Some(true) {
                            return Ok(Value::Bool(true));
                        }
                        let r = as_bool(right.eval(row)?)?;
                        Ok(match op {
                            BinOp::And => match (l, r) {
                                (Some(false), _) | (_, Some(false)) => Value::Bool(false),
                                (Some(true), Some(true)) => Value::Bool(true),
                                _ => Value::Null,
                            },
                            _ => match (l, r) {
                                (Some(true), _) | (_, Some(true)) => Value::Bool(true),
                                (Some(false), Some(false)) => Value::Bool(false),
                                _ => Value::Null,
                            },
                        })
                    }
                    _ => {
                        let l = left.eval(row)?;
                        let r = right.eval(row)?;
                        if l.is_null() || r.is_null() {
                            return Ok(Value::Null);
                        }
                        apply_binary(*op, l, r)
                    }
                }
            }
            Expr::IsNull { expr, negated } => {
                let is_null = expr.eval(row)?.is_null();
                Ok(Value::Bool(is_null != *negated))
            }
        }
    }

    /// 该表达式是否为常量（用于谓词下推与索引匹配）。
    pub fn is_const(&self) -> bool {
        matches!(self, Expr::Const(_))
    }

    /// 求值为 `bool`：`TRUE` 才返回 `true`，`FALSE`/`NULL` 都返回 `false`。
    pub fn eval_predicate(&self, row: &[Value]) -> Result<bool> {
        match self.eval(row)? {
            Value::Bool(b) => Ok(b),
            Value::Null => Ok(false),
            other => Err(DbError::Eval(format!(
                "条件必须是 BOOL，实际是 {}",
                other.type_name()
            ))),
        }
    }
}

impl std::fmt::Display for Expr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Expr::Const(v) => match v {
                Value::Text(s) => write!(f, "'{s}'"),
                other => write!(f, "{other}"),
            },
            Expr::Column { name, .. } => write!(f, "{name}"),
            Expr::Unary { op, expr } => match op {
                UnaryOp::Neg => write!(f, "(-{expr})"),
                UnaryOp::Not => write!(f, "NOT {expr}"),
            },
            Expr::Binary { op, left, right } => {
                write!(f, "({left} {} {right})", op.symbol())
            }
            Expr::IsNull { expr, negated } => {
                write!(f, "({expr} IS {}NULL)", if *negated { "NOT " } else { "" })
            }
        }
    }
}

fn as_bool(v: Value) -> Result<Option<bool>> {
    match v {
        Value::Bool(b) => Ok(Some(b)),
        Value::Null => Ok(None),
        other => Err(DbError::Eval(format!(
            "逻辑运算要求 BOOL，实际是 {}",
            other.type_name()
        ))),
    }
}

pub fn apply_binary(op: BinOp, l: Value, r: Value) -> Result<Value> {
    match op {
        BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div => arith(op, l, r),
        BinOp::Eq | BinOp::NotEq | BinOp::Lt | BinOp::LtEq | BinOp::Gt | BinOp::GtEq => {
            let ord = compare(&l, &r)?;
            let b = match op {
                BinOp::Eq => ord == Ordering::Equal,
                BinOp::NotEq => ord != Ordering::Equal,
                BinOp::Lt => ord == Ordering::Less,
                BinOp::LtEq => ord != Ordering::Greater,
                BinOp::Gt => ord == Ordering::Greater,
                _ => ord != Ordering::Less,
            };
            Ok(Value::Bool(b))
        }
        BinOp::And | BinOp::Or => Err(DbError::Internal("AND/OR 已在 eval 里单独特化")),
    }
}

fn arith(op: BinOp, l: Value, r: Value) -> Result<Value> {
    match (&l, &r) {
        (Value::Int(a), Value::Int(b)) => {
            let out = match op {
                BinOp::Add => a.checked_add(*b),
                BinOp::Sub => a.checked_sub(*b),
                BinOp::Mul => a.checked_mul(*b),
                BinOp::Div => {
                    if *b == 0 {
                        return Err(DbError::Eval("整数除以 0".into()));
                    }
                    a.checked_div(*b)
                }
                _ => None,
            };
            out.map(Value::Int)
                .ok_or_else(|| DbError::Eval("整数运算溢出".into()))
        }
        (Value::Int(_), Value::Real(_))
        | (Value::Real(_), Value::Int(_))
        | (Value::Real(_), Value::Real(_)) => {
            let a = as_f64(&l)?;
            let b = as_f64(&r)?;
            let out = match op {
                BinOp::Add => a + b,
                BinOp::Sub => a - b,
                BinOp::Mul => a * b,
                BinOp::Div => {
                    if b == 0.0 {
                        return Err(DbError::Eval("实数除以 0".into()));
                    }
                    a / b
                }
                _ => return Err(DbError::Internal("算术运算符分类错误")),
            };
            Ok(Value::Real(out))
        }
        _ => Err(DbError::TypeMismatch {
            expected: "数值",
            got: l.type_name(),
        }),
    }
}

fn as_f64(v: &Value) -> Result<f64> {
    match v {
        Value::Int(i) => Ok(*i as f64),
        Value::Real(f) => Ok(*f),
        other => Err(DbError::TypeMismatch {
            expected: "数值",
            got: other.type_name(),
        }),
    }
}

/// 跨类型比较规则（DESIGN §8.5）：INT 与 REAL 互通，其余必须同类。
pub fn compare(l: &Value, r: &Value) -> Result<Ordering> {
    match (l, r) {
        (Value::Int(a), Value::Int(b)) => Ok(a.cmp(b)),
        (Value::Real(a), Value::Real(b)) => a
            .partial_cmp(b)
            .ok_or_else(|| DbError::Eval("NaN 不能参与比较".into())),
        (Value::Int(a), Value::Real(b)) => compare_int_real(*a, *b),
        (Value::Real(a), Value::Int(b)) => compare_int_real(*b, *a).map(Ordering::reverse),
        (Value::Text(a), Value::Text(b)) => Ok(a.cmp(b)),
        (Value::Bool(a), Value::Bool(b)) => Ok(a.cmp(b)),
        (Value::Null, Value::Null) => Ok(Ordering::Equal),
        (Value::Null, _) => Ok(Ordering::Less),
        (_, Value::Null) => Ok(Ordering::Greater),
        (a, b) => Err(DbError::TypeMismatch {
            expected: type_static(a),
            got: b.type_name(),
        }),
    }
}

fn compare_int_real(int: i64, real: f64) -> Result<Ordering> {
    if real.is_nan() {
        return Err(DbError::Eval("NaN 不能参与比较".into()));
    }
    let min = i64::MIN as f64;
    if real < min {
        return Ok(Ordering::Greater);
    }
    // i64::MAX as f64 会舍入到 2^63，因此用精确的排他上界。
    if real >= -min {
        return Ok(Ordering::Less);
    }
    let truncated = real as i64;
    Ok(int.cmp(&truncated).then_with(|| {
        // 只有小于 2^52 的浮点数可能有小数部分，此时转换回 f64 保持精确。
        if real > truncated as f64 {
            Ordering::Less
        } else if real < truncated as f64 {
            Ordering::Greater
        } else {
            Ordering::Equal
        }
    }))
}

fn type_static(v: &Value) -> &'static str {
    match v {
        Value::Null => "NULL",
        Value::Int(_) => "INT",
        Value::Real(_) => "REAL",
        Value::Bool(_) => "BOOL",
        Value::Text(_) => "TEXT",
    }
}

/// 排序用的比较：`NULL` 视为最小值（ASC 时排最前），与 §8.5 的 WHERE 语义一致。
pub fn compare_for_sort(l: &Value, r: &Value) -> Result<Ordering> {
    compare(l, r)
}

pub fn same_family(a: DataType, b: DataType) -> bool {
    a == b || (is_numeric(a) && is_numeric(b))
}

pub fn is_numeric(t: DataType) -> bool {
    matches!(t, DataType::Int | DataType::Real)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(v: Value) -> Expr {
        Expr::Const(v)
    }

    fn bin(op: BinOp, l: Value, r: Value) -> Value {
        Expr::Binary {
            op,
            left: Box::new(c(l)),
            right: Box::new(c(r)),
        }
        .eval(&[])
        .unwrap()
    }

    #[test]
    fn null_propagates_through_arithmetic_and_comparison() {
        assert_eq!(bin(BinOp::Add, Value::Null, Value::Int(1)), Value::Null);
        assert_eq!(
            bin(BinOp::Eq, Value::Null, Value::Null),
            Value::Null,
            "NULL = NULL 必须是 UNKNOWN，不是 TRUE"
        );
    }

    #[test]
    fn and_or_truth_table_with_null() {
        // TRUE AND NULL = NULL；FALSE AND NULL = FALSE；TRUE OR NULL = TRUE
        assert_eq!(bin(BinOp::And, Value::Bool(true), Value::Null), Value::Null);
        assert_eq!(
            bin(BinOp::And, Value::Bool(false), Value::Null),
            Value::Bool(false)
        );
        assert_eq!(
            bin(BinOp::Or, Value::Bool(true), Value::Null),
            Value::Bool(true)
        );
        assert_eq!(bin(BinOp::Or, Value::Bool(false), Value::Null), Value::Null);
    }

    #[test]
    fn mixed_int_real_compares_numerically() {
        assert_eq!(
            bin(BinOp::Lt, Value::Int(1), Value::Real(1.5)),
            Value::Bool(true)
        );
        assert_eq!(
            bin(BinOp::Eq, Value::Int(2), Value::Real(2.0)),
            Value::Bool(true)
        );
    }

    #[test]
    fn integer_division_truncates_and_zero_errors() {
        assert_eq!(bin(BinOp::Div, Value::Int(7), Value::Int(2)), Value::Int(3));
        let e = Expr::Binary {
            op: BinOp::Div,
            left: Box::new(c(Value::Int(1))),
            right: Box::new(c(Value::Int(0))),
        }
        .eval(&[])
        .unwrap_err();
        assert!(matches!(e, DbError::Eval(_)));
    }

    #[test]
    fn is_null_negation() {
        let e = Expr::IsNull {
            expr: Box::new(c(Value::Null)),
            negated: true,
        };
        assert_eq!(e.eval(&[]).unwrap(), Value::Bool(false));
    }

    #[test]
    fn where_treats_null_as_false() {
        let e = Expr::IsNull {
            expr: Box::new(c(Value::Null)),
            negated: false,
        };
        assert!(e.eval_predicate(&[]).unwrap());
        let null_cmp = Expr::Binary {
            op: BinOp::Eq,
            left: Box::new(c(Value::Null)),
            right: Box::new(c(Value::Null)),
        };
        assert!(!null_cmp.eval_predicate(&[]).unwrap());
    }

    #[test]
    fn overflow_is_an_error_not_a_wrap() {
        let e = Expr::Binary {
            op: BinOp::Add,
            left: Box::new(c(Value::Int(i64::MAX))),
            right: Box::new(c(Value::Int(1))),
        };
        assert!(matches!(e.eval(&[]), Err(DbError::Eval(_))));
    }
}
