pub mod board;
pub mod budget;
pub mod confine;
pub mod daily_budget;
pub mod decide;
pub mod domain;
pub mod domain_serde_tests;
pub mod gate;
pub mod git;
pub mod ids;
pub mod launch;
pub mod layout;
pub mod reconcile;
pub mod short_loop;
pub mod status;
pub mod store;
pub mod tmux;
pub mod wish;
pub mod workspace;

use thiserror::Error;

/// Top-level error type for reeve-core.
///
/// Each variant carries enough context to act on: which wish, which path,
/// which run was involved.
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

    #[error("git error: {reason}")]
    Git { reason: String },

    #[error("tmux error: {reason}")]
    Tmux { reason: String },

    #[error("decision error: {reason}")]
    Decision { reason: String },

    #[error("budget exceeded: {reason}")]
    BudgetExceeded { reason: String },

    /// Returned by id-parsing helpers when the input does not match the
    /// expected format (e.g. `W-NNNN`, `RUN-NNNNNN`).
    #[error("invalid identifier {raw:?}: expected format {expected}")]
    InvalidId { raw: String, expected: String },

    #[error("YAML error: {source}")]
    Yaml {
        #[from]
        source: serde_yaml::Error,
    },

    #[error("JSON error: {source}")]
    Json {
        #[from]
        source: serde_json::Error,
    },
}
