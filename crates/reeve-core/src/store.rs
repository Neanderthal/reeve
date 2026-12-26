//! Event store: the append-only `events.jsonl` log and its YAML projection.
//!
//! `events.jsonl` is the log of record; the YAML snapshot is a projection
//! that can be deleted and rebuilt by replaying events (ARCHITECTURE.md §12).
//!
//! # Modules
//!
//! - [`events`]: the [`Event`] type, the append-only writer, the YAML
//!   snapshot writer, the replay engine, and the reconcile function.
//!
//! # Re-exports
//!
//! The most commonly used items are re-exported here for ergonomic imports:
//!
//! ```
//! use reeve_core::store::{
//!     Event, EventKind, WorkflowProjection,
//!     append_event, read_events,
//!     write_snapshot, read_snapshot,
//!     replay_projection, reconcile_snapshot,
//!     commit_state_change,
//! };
//! ```

pub mod events;

pub use events::{
    Event, EventKind, TaskStatusChangedPayload, WorkflowExecutionChangedPayload,
    WorkflowProjection, WorkflowStageChangedPayload, append_event, commit_state_change,
    read_events, read_snapshot, reconcile_snapshot, reconcile_workflow_snapshot, replay_projection,
    write_snapshot,
};
