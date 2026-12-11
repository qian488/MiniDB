//! 运行时配置。全部可通过环境变量覆盖，便于测试小 buffer pool 逼出淘汰路径。

use std::path::PathBuf;

use crate::common::consts::{DEFAULT_BUFFER_FRAMES, MIN_BUFFER_FRAMES};
use crate::common::error::{DbError, Result};

#[derive(Clone, Debug)]
pub struct Config {
    /// 数据库文件路径。
    pub db_path: PathBuf,
    /// Buffer pool 帧数（每帧 4KB）。
    pub buffer_frames: usize,
    /// 是否在 COMMIT 时 fsync（测试崩溃恢复时可关掉以加速）。
    pub sync_on_commit: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            db_path: PathBuf::from("./minidb.db"),
            buffer_frames: DEFAULT_BUFFER_FRAMES,
            sync_on_commit: true,
        }
    }
}

impl Config {
    /// 从环境变量读取：`MINIDB_DB`、`MINIDB_BUFFER_FRAMES`、`MINIDB_SYNC=0`。
    pub fn from_env() -> Result<Self> {
        let mut cfg = Config::default();

        if let Ok(path) = std::env::var("MINIDB_DB") {
            cfg.db_path = PathBuf::from(path);
        }

        if let Ok(raw) = std::env::var("MINIDB_BUFFER_FRAMES") {
            let frames = raw
                .trim()
                .parse::<usize>()
                .map_err(|_| DbError::Internal("MINIDB_BUFFER_FRAMES 必须是正整数"))?;
            cfg.buffer_frames = frames;
        }

        if let Ok(raw) = std::env::var("MINIDB_SYNC") {
            cfg.sync_on_commit = raw.trim() != "0";
        }

        cfg.validate()?;
        Ok(cfg)
    }

    pub fn with_db_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.db_path = path.into();
        self
    }

    pub fn validate(&self) -> Result<()> {
        if self.buffer_frames < MIN_BUFFER_FRAMES {
            return Err(DbError::Unsupported(format!(
                "buffer_frames 至少为 {MIN_BUFFER_FRAMES}（当前 {}）",
                self.buffer_frames
            )));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_valid() {
        assert!(Config::default().validate().is_ok());
    }

    #[test]
    fn too_few_frames_rejected() {
        let cfg = Config {
            buffer_frames: 2,
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }
}
