//! Event store: the append-only `events.jsonl` log and its YAML projection.
//!
//! `events.jsonl` is the log of record; the YAML snapshot is a projection
//! that can be deleted and rebuilt by replaying events (§12 of ARCHITECTURE.md).
//!
//! Detailed implementation is added in later milestones.

pub mod events;
