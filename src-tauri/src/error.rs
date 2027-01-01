//! 错误处理模块

use serde::Serialize;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum VoloError {
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Tauri error: {0}")]
    Tauri(#[from] tauri::Error),

    #[error("Database error: {0}")]
    Database(#[from] rusqlite::Error),

    #[error("Plugin error: {0}")]
    Plugin(String),

    #[error("Shortcut parse error: {0}")]
    ShortcutParse(String),

    #[error("Not found: {0}")]
    NotFound(String),

    #[error("Permission denied: {0}")]
    PermissionDenied(String),

    /// A side effect may have happened, but its acknowledgement was lost.
    /// Retrying automatically can duplicate the operation.
    #[error("结果未知，请先核实，不要自动重试: {0}")]
    OutcomeUnknown(String),

    /// The failing step already performed work. Only static explanations
    /// belong in history, never provider content or plugin exceptions.
    #[error("{0}。为避免重复，本次不自动重试。")]
    FailedAfterEffect(&'static str),

    #[error("{0}")]
    Other(String),
}

impl Serialize for VoloError {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

pub type Result<T> = std::result::Result<T, VoloError>;
