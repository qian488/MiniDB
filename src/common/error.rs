//! 统一错误类型（DESIGN §10）。
//!
//! 原则：`Corruption` 不允许被吞掉——页校验失败意味着磁盘内容已不可信，
//! 静默修复只会把污染扩散到更多页。

use std::fmt;

pub type Result<T> = std::result::Result<T, DbError>;

#[derive(Debug)]
pub enum DbError {
    /// 底层文件 IO 失败。
    Io(std::io::Error),
    /// 页校验失败或结构不合法。出现后应停止写入并提示用户。
    Corruption { page_id: u32, reason: &'static str },
    /// 对象不存在（表、索引、列）。
    NotFound(String),
    /// 对象已存在。
    AlreadyExists(String),
    /// 类型不匹配（binder 阶段）。
    TypeMismatch {
        expected: &'static str,
        got: &'static str,
    },
    /// 单行超过页大小限制。
    RowTooLarge(usize),
    /// 页内空间不足，需要上层分裂或换页。
    PageFull,
    /// 写写冲突（first-updater-wins）。
    WriteConflict,
    /// 事务已被回滚。
    TxnAborted,
    /// 事务号达到磁盘格式的上限。
    TransactionIdExhausted,
    /// 表达式求值期的错误（除以 0 等），与语法/类型错误区分开。
    Eval(String),
    /// 约束冲突（NOT NULL 等），带列名等上下文。
    Constraint(String),
    /// SQL 语法/词法错误。
    Parse {
        line: usize,
        col: usize,
        msg: String,
    },
    /// 尚未实现或明确不支持的特性。
    Unsupported(String),
    /// 库文件已被另一个进程/句柄持有排他锁。
    Locked(String),
    /// 不变量被破坏，属于程序 bug。
    Internal(&'static str),
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DbError::Io(e) => write!(f, "IO 错误: {e}"),
            DbError::Corruption { page_id, reason } => {
                write!(f, "页损坏 (page_id={page_id}): {reason}")
            }
            DbError::NotFound(what) => write!(f, "不存在: {what}"),
            DbError::AlreadyExists(what) => write!(f, "已存在: {what}"),
            DbError::TypeMismatch { expected, got } => {
                write!(f, "类型不匹配: 期望 {expected}, 实际 {got}")
            }
            DbError::RowTooLarge(n) => {
                write!(f, "数据过大: {n} 字节（单行上限 1024，单字段上限 4000）")
            }
            DbError::PageFull => write!(f, "页内空间不足"),
            DbError::WriteConflict => write!(f, "写写冲突，事务已回滚"),
            DbError::TxnAborted => write!(f, "事务已回滚"),
            DbError::TransactionIdExhausted => write!(f, "事务号已耗尽，请导出数据并重建数据库"),
            DbError::Eval(msg) => write!(f, "求值错误: {msg}"),
            DbError::Constraint(msg) => write!(f, "约束冲突: {msg}"),
            DbError::Parse { line, col, msg } => {
                write!(f, "语法错误 (行 {line}, 列 {col}): {msg}")
            }
            DbError::Unsupported(what) => write!(f, "暂不支持: {what}"),
            DbError::Locked(what) => write!(
                f,
                "数据库已被另一个进程打开（或同一进程里已有一个句柄）：{what}"
            ),
            DbError::Internal(msg) => write!(f, "内部错误: {msg}"),
        }
    }
}

impl std::error::Error for DbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            DbError::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for DbError {
    fn from(e: std::io::Error) -> Self {
        DbError::Io(e)
    }
}
