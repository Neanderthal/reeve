pub mod budget;
pub mod decide;
pub mod domain;
pub mod reconcile;
pub mod store;

use thiserror::Error;

/// Top-level error type for reeve-core.
///
/// Each variant carries enough context to act on: which wish, which path,
/// which run was involved. Fields are added as the relevant modules are
/// implemented in later tasks.
#[derive(Debug, Error)]
pub enum CoreError {
    #[error("I/O error at {path}: {source}")]
    Io {
        path: std::path::PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("wish not found: {id}")]
    WishNotFound { id: String },

    #[error("invalid state transition: {reason}")]
    InvalidTransition { reason: String },

    #[error("event log error: {reason}")]
    EventLog { reason: String },

    #[error("decision error: {reason}")]
    Decision { reason: String },

    #[error("budget exceeded: {reason}")]
    BudgetExceeded { reason: String },
}
