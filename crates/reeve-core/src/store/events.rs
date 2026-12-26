// Append-only event log backed by `events.jsonl`.
//
// Every state transition emits an event here. On restart the glue reads
// the current snapshots and reconciles them against this log and the live
// processes.
//
// Implementation is added in later milestones.
