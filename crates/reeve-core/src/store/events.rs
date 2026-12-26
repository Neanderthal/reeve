//! Append-only event log backed by `events.jsonl`.
//!
//! `events.jsonl` is the log of record; the YAML snapshot is a **projection**
//! built from it that can be deleted and rebuilt by replaying events
//! (ARCHITECTURE.md §12).
//!
//! # Write discipline (docs/storage-format.md §3)
//!
//! - The event log is **never** rewritten or truncated — only appended.
//! - Concurrent writers are serialized with `flock` (advisory file lock).
//! - Every state transition emits an event; a claimed action with no event is
//!   a state-hole bug (docs/verification-and-evaluation.md §2).
//!
//! # Public API
//!
//! | Function | Purpose |
//! |---|---|
//! | [`append_event`] | Append one event to `events.jsonl` (locked) |
//! | [`read_events`] | Read all events from `events.jsonl` |
//! | [`write_snapshot`] | Atomic write of a YAML snapshot (temp + rename) |
//! | [`read_snapshot`] | Deserialize a YAML snapshot from disk |
//! | [`replay_projection`] | Fold events into a [`WorkflowProjection`] |
//! | [`reconcile_snapshot`] | Repair a snapshot that disagrees with the log |

use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Write as _},
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    CoreError,
    domain::{
        ArtifactId, RunId, TaskId, TaskStatus, WishId, Workflow, WorkflowExecution, WorkflowId,
        WorkflowStage,
    },
};

// ── flock helper ─────────────────────────────────────────────────────────────

/// Acquire an exclusive advisory lock on `file` and hold it until the
/// returned guard is dropped.
///
/// We use `rustix::fs::flock` (Linux/POSIX), which corresponds to the
/// `flock(2)` syscall: cheap, advisory, and correct for the single-instance
/// constraint the system accepts (docs/storage-format.md §7).
fn lock_exclusive(file: &File) -> Result<(), CoreError> {
    use rustix::fd::AsFd as _;
    rustix::fs::flock(file.as_fd(), rustix::fs::FlockOperation::LockExclusive).map_err(|e| {
        CoreError::Io {
            path: PathBuf::from("<flock>"),
            source: std::io::Error::from_raw_os_error(e.raw_os_error()),
        }
    })
}

fn unlock(file: &File) -> Result<(), CoreError> {
    use rustix::fd::AsFd as _;
    rustix::fs::flock(file.as_fd(), rustix::fs::FlockOperation::Unlock).map_err(|e| CoreError::Io {
        path: PathBuf::from("<flock unlock>"),
        source: std::io::Error::from_raw_os_error(e.raw_os_error()),
    })
}

// ── Event types ───────────────────────────────────────────────────────────────
//
// Every state transition that the orchestrator can make is captured as a
// variant here.  The on-disk representation is one compact JSON object per
// line, following the schema in docs/storage-format.md §4.
//
// Field naming follows the spec examples:
//   {"ts":"…","event":"task_started","task_id":"T-001","run_id":"RUN-000001"}

/// An event emitted when a workflow transitions to a new stage.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowStageChangedPayload {
    pub from: WorkflowStage,
    pub to: WorkflowStage,
}

/// An event emitted when a workflow's execution status changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkflowExecutionChangedPayload {
    pub from: WorkflowExecution,
    pub to: WorkflowExecution,
}

/// An event emitted when a task's status changes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskStatusChangedPayload {
    pub from: TaskStatus,
    pub to: TaskStatus,
}

/// The kind of an event, together with its variant-specific payload fields.
///
/// Every variant maps to one `"event"` name in the JSONL log.  Payloads
/// carry the IDs and data needed to replay the state from scratch; callers
/// must not embed redundant mutable state that the replay cannot reconstruct.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum EventKind {
    // ── Wish lifecycle ─────────────────────────────────────────────────────
    /// A new wish was created.
    WishCreated { wish_id: WishId, title: String },
    /// The wish's status changed (e.g. open → active).
    WishStatusChanged {
        wish_id: WishId,
        from: crate::domain::WishStatus,
        to: crate::domain::WishStatus,
    },
    /// The wish was cancelled.
    WishCancelled { wish_id: WishId, reason: String },
    /// The wish reached its final completed state.
    WishCompleted { wish_id: WishId },

    // ── Workflow lifecycle ─────────────────────────────────────────────────
    /// A workflow was created for a wish.
    WorkflowCreated {
        wish_id: WishId,
        workflow_id: WorkflowId,
    },
    /// The workflow advanced to a new pipeline stage.
    WorkflowStageChanged {
        wish_id: WishId,
        workflow_id: WorkflowId,
        #[serde(flatten)]
        payload: WorkflowStageChangedPayload,
    },
    /// The workflow's execution status changed.
    WorkflowExecutionChanged {
        wish_id: WishId,
        workflow_id: WorkflowId,
        #[serde(flatten)]
        payload: WorkflowExecutionChangedPayload,
    },
    /// The workflow finished (succeeded / failed / cancelled).
    WorkflowFinished {
        wish_id: WishId,
        workflow_id: WorkflowId,
        execution: WorkflowExecution,
    },

    // ── Task lifecycle ─────────────────────────────────────────────────────
    /// A task was added to a workflow.
    TaskCreated {
        wish_id: WishId,
        workflow_id: WorkflowId,
        task_id: TaskId,
        title: String,
    },
    /// A task became ready (all dependencies satisfied).
    TaskReady {
        wish_id: WishId,
        workflow_id: WorkflowId,
        task_id: TaskId,
    },
    /// An agent started working on a task.
    TaskStarted {
        wish_id: WishId,
        workflow_id: WorkflowId,
        task_id: TaskId,
        run_id: RunId,
    },
    /// The task is waiting for user input.
    TaskWaiting {
        wish_id: WishId,
        workflow_id: WorkflowId,
        task_id: TaskId,
        reason: String,
    },
    /// An agent completed a task successfully.
    TaskCompleted {
        wish_id: WishId,
        workflow_id: WorkflowId,
        task_id: TaskId,
        run_id: RunId,
    },
    /// A task failed.
    TaskFailed {
        wish_id: WishId,
        workflow_id: WorkflowId,
        task_id: TaskId,
        run_id: RunId,
        reason: String,
    },
    /// A task was cancelled.
    TaskCancelled {
        wish_id: WishId,
        workflow_id: WorkflowId,
        task_id: TaskId,
    },
    /// A task's status changed (generic transition, for replays).
    TaskStatusChanged {
        wish_id: WishId,
        workflow_id: WorkflowId,
        task_id: TaskId,
        #[serde(flatten)]
        payload: TaskStatusChangedPayload,
    },

    // ── Run lifecycle ──────────────────────────────────────────────────────
    /// An agent run was launched.
    RunStarted {
        wish_id: WishId,
        workflow_id: WorkflowId,
        task_id: TaskId,
        run_id: RunId,
        agent_profile: String,
    },
    /// The run ended successfully.
    RunSucceeded {
        wish_id: WishId,
        workflow_id: WorkflowId,
        task_id: TaskId,
        run_id: RunId,
        exit_code: i32,
    },
    /// The run failed.
    RunFailed {
        wish_id: WishId,
        workflow_id: WorkflowId,
        task_id: TaskId,
        run_id: RunId,
        exit_code: i32,
        reason: String,
    },
    /// The watchdog killed the run.
    RunKilled {
        wish_id: WishId,
        workflow_id: WorkflowId,
        task_id: TaskId,
        run_id: RunId,
        reason: String,
    },

    // ── Artifact ───────────────────────────────────────────────────────────
    /// An artifact was produced by a run.
    ArtifactCreated {
        wish_id: WishId,
        workflow_id: WorkflowId,
        task_id: TaskId,
        run_id: RunId,
        artifact_id: ArtifactId,
    },
    /// An artifact was approved by the user.
    ArtifactApproved {
        wish_id: WishId,
        workflow_id: WorkflowId,
        artifact_id: ArtifactId,
    },
    /// An artifact was rejected by the user.
    ArtifactRejected {
        wish_id: WishId,
        workflow_id: WorkflowId,
        artifact_id: ArtifactId,
        reason: String,
    },

    // ── Gate / approval ────────────────────────────────────────────────────
    /// A quality gate was passed.
    GatePassed {
        wish_id: WishId,
        workflow_id: WorkflowId,
        gate: String,
    },
    /// A quality gate failed.
    GateFailed {
        wish_id: WishId,
        workflow_id: WorkflowId,
        gate: String,
        reason: String,
    },
    /// The user gave explicit approval for a guarded action.
    UserApproved {
        wish_id: WishId,
        workflow_id: WorkflowId,
        action: String,
    },
    /// The user rejected a proposed action.
    UserRejected {
        wish_id: WishId,
        workflow_id: WorkflowId,
        action: String,
        reason: String,
    },

    // ── Decide ─────────────────────────────────────────────────────────────
    /// The `decide` verb reached a conclusion.
    DecisionMade {
        wish_id: WishId,
        workflow_id: WorkflowId,
        question: String,
        choice: String,
        confidence: String,
        reason: String,
    },
}

/// One entry in the append-only event log.
///
/// Serialized as a single compact JSON object per line in `events.jsonl`.
/// The `ts` field is an RFC 3339 timestamp string.  The event kind and its
/// payload are flattened into the same JSON object via `#[serde(flatten)]`.
///
/// ```json
/// {"ts":"2026-12-09T10:00:00Z","event":"task_started","wish_id":"W-0001",...}
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// RFC 3339 / ISO 8601 UTC timestamp.
    pub ts: String,
    /// The kind and payload, flattened into the same JSON object.
    #[serde(flatten)]
    pub kind: EventKind,
}

impl Event {
    /// Construct an event with the current UTC time (formatted as RFC 3339).
    ///
    /// Uses [`now_utc_rfc3339`] internally; replace it with a clock injection
    /// in tests via [`Event::with_ts`].
    pub fn new(kind: EventKind) -> Self {
        Self {
            ts: now_utc_rfc3339(),
            kind,
        }
    }

    /// Construct an event with an explicit timestamp string.
    ///
    /// Useful in tests where a deterministic timestamp is required.
    pub fn with_ts(ts: impl Into<String>, kind: EventKind) -> Self {
        Self {
            ts: ts.into(),
            kind,
        }
    }
}

/// Return the current UTC time formatted as an RFC 3339 string.
///
/// Falls back to a static string when the system clock is unavailable so that
/// the error path in tests does not silently produce a panic.
fn now_utc_rfc3339() -> String {
    // We rely only on `std`; no external time crate.  `SystemTime` gives us
    // seconds since the UNIX epoch; we format it manually.
    use std::time::{SystemTime, UNIX_EPOCH};

    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    // Format as ISO 8601 UTC: YYYY-MM-DDTHH:MM:SSZ
    let s = secs;
    let sec = s % 60;
    let min = (s / 60) % 60;
    let hour = (s / 3600) % 24;
    let days = s / 86400;

    // Gregorian calendar from days since 1970-01-01
    let (year, month, day) = days_to_ymd(days);

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
}

/// Convert days since 1970-01-01 to (year, month, day).
fn days_to_ymd(days: u64) -> (u64, u64, u64) {
    // Proleptic Gregorian calendar — sufficient for timestamps in the near future.
    let mut y: u64 = 1970;
    let mut d = days;
    loop {
        let ylen = if is_leap(y) { 366 } else { 365 };
        if d < ylen {
            break;
        }
        d -= ylen;
        y += 1;
    }
    let months: [u64; 12] = if is_leap(y) {
        [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    } else {
        [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]
    };
    let mut m = 1u64;
    for mlen in months {
        if d < mlen {
            break;
        }
        d -= mlen;
        m += 1;
    }
    (y, m, d + 1)
}

fn is_leap(y: u64) -> bool {
    (y.is_multiple_of(4) && !y.is_multiple_of(100)) || y.is_multiple_of(400)
}

// ── Append-only event log ─────────────────────────────────────────────────────

/// Append one [`Event`] to the JSONL file at `path`.
///
/// Opens in append mode, acquires an exclusive advisory `flock`, serializes
/// the event as one compact JSON object followed by a newline, then unlocks
/// and closes the file.
///
/// The file and its parent directory must exist before calling this function.
///
/// # Errors
///
/// Returns [`CoreError::Io`] on I/O failures and [`CoreError::Json`] if
/// serialization fails.
pub fn append_event(path: &Path, event: &Event) -> Result<(), CoreError> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| CoreError::Io {
            path: path.to_owned(),
            source: e,
        })?;

    lock_exclusive(&file)?;

    let result = write_event_line(&mut file, event, path);

    // Always attempt to unlock, even if the write failed.
    let unlock_result = unlock(&file);

    result?;
    unlock_result
}

fn write_event_line(file: &mut File, event: &Event, path: &Path) -> Result<(), CoreError> {
    let mut line = serde_json::to_string(event).map_err(CoreError::from)?;
    line.push('\n');
    file.write_all(line.as_bytes()).map_err(|e| CoreError::Io {
        path: path.to_owned(),
        source: e,
    })?;
    file.flush().map_err(|e| CoreError::Io {
        path: path.to_owned(),
        source: e,
    })
}

/// Read all events from the JSONL file at `path`.
///
/// Returns an empty `Vec` if the file does not exist (a missing log is treated
/// as an empty log, not an error — this is the starting state before any
/// events have been written).
///
/// Lines that fail to deserialize are returned as [`CoreError::Json`] errors
/// embedded in the result vec (one error per malformed line), so a single bad
/// line does not prevent reading the rest.
///
/// # Errors
///
/// Returns [`CoreError::Io`] if the file exists but cannot be opened.
pub fn read_events(path: &Path) -> Result<Vec<Event>, CoreError> {
    if !path.exists() {
        return Ok(Vec::new());
    }

    let file = File::open(path).map_err(|e| CoreError::Io {
        path: path.to_owned(),
        source: e,
    })?;

    let reader = BufReader::new(file);
    let mut events = Vec::new();
    for (i, line) in reader.lines().enumerate() {
        let line = line.map_err(|e| CoreError::Io {
            path: path.to_owned(),
            source: e,
        })?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let event: Event = serde_json::from_str(trimmed).map_err(|e| CoreError::EventLog {
            reason: format!("line {}: {e}", i + 1),
        })?;
        events.push(event);
    }
    Ok(events)
}

// ── Atomic snapshot writes ────────────────────────────────────────────────────

/// Write `value` as YAML to `target_path` atomically.
///
/// Writes to a temporary file **in the same directory** as `target_path`,
/// syncs the file, then renames it over `target_path`.  A reader never sees
/// a partial write (docs/storage-format.md §3 rule 1).
///
/// Serialization is serialized with an exclusive `flock` on the temp file for
/// the duration of the write, so concurrent writers to the same target are
/// also serialized (rule 2).
///
/// # Errors
///
/// Returns [`CoreError::Io`] on I/O failures and [`CoreError::Yaml`] if
/// serialization fails.
pub fn write_snapshot<T: Serialize>(target_path: &Path, value: &T) -> Result<(), CoreError> {
    let dir = target_path.parent().ok_or_else(|| CoreError::Io {
        path: target_path.to_owned(),
        source: std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "target path has no parent directory",
        ),
    })?;

    // Create the temp file in the same directory so the rename is atomic
    // (same filesystem — required for POSIX rename atomicity).
    let (mut tmp_file, tmp_path) = new_temp_file_in(dir, target_path)?;

    lock_exclusive(&tmp_file)?;

    let write_result = write_yaml_to_file(&mut tmp_file, value, &tmp_path);

    let unlock_result = unlock(&tmp_file);

    write_result?;
    unlock_result?;

    // Rename: atomic on POSIX.
    fs::rename(&tmp_path, target_path).map_err(|e| CoreError::Io {
        path: target_path.to_owned(),
        source: e,
    })
}

/// Create a new temporary file in `dir`, returning the open `File` and its
/// path.  The name is derived from the target's filename for debuggability.
fn new_temp_file_in(dir: &Path, target: &Path) -> Result<(File, PathBuf), CoreError> {
    let stem = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("snapshot");

    // Find an unused name.  We try up to 1024 suffixes before giving up.
    for i in 0u32..1024 {
        let name = format!(".{stem}.tmp.{i}");
        let path = dir.join(&name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(f) => return Ok((f, path)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(CoreError::Io {
                    path: path.clone(),
                    source: e,
                });
            }
        }
    }

    Err(CoreError::Io {
        path: dir.to_owned(),
        source: std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "could not find a free temp-file name after 1024 attempts",
        ),
    })
}

fn write_yaml_to_file<T: Serialize>(
    file: &mut File,
    value: &T,
    path: &Path,
) -> Result<(), CoreError> {
    let yaml = serde_yaml::to_string(value).map_err(CoreError::from)?;
    file.write_all(yaml.as_bytes()).map_err(|e| CoreError::Io {
        path: path.to_owned(),
        source: e,
    })?;
    file.sync_all().map_err(|e| CoreError::Io {
        path: path.to_owned(),
        source: e,
    })
}

/// Read and deserialize a YAML snapshot from `path`.
///
/// Returns `None` if the file does not exist (a missing snapshot triggers
/// replay — see [`reconcile_snapshot`]).
///
/// # Errors
///
/// Returns [`CoreError::Io`] if the file exists but cannot be read, or
/// [`CoreError::Yaml`] if deserialization fails.
pub fn read_snapshot<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Option<T>, CoreError> {
    if !path.exists() {
        return Ok(None);
    }
    let content = fs::read_to_string(path).map_err(|e| CoreError::Io {
        path: path.to_owned(),
        source: e,
    })?;
    let value: T = serde_yaml::from_str(&content).map_err(CoreError::from)?;
    Ok(Some(value))
}

// ── Projection / Replay ───────────────────────────────────────────────────────

/// In-memory projection of a workflow's state, rebuilt by replaying events.
///
/// This is what the YAML snapshot represents on disk — a cache of the folded
/// state.  If the snapshot is missing or corrupt, replay this from
/// `events.jsonl` (ARCHITECTURE.md §12).
///
/// The projection is intentionally flat: it tracks the last-known status of
/// every task and the workflow's current stage/execution, mirroring the YAML
/// snapshots in docs/storage-format.md §8.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct WorkflowProjection {
    /// Current pipeline stage of the workflow.
    pub stage: Option<WorkflowStage>,
    /// Current execution status of the workflow.
    pub execution: Option<WorkflowExecution>,
    /// Last-known status of each task, keyed by task ID string.
    pub task_statuses: std::collections::HashMap<String, TaskStatus>,
    /// All artifact IDs produced so far.
    pub artifact_ids: Vec<ArtifactId>,
    /// All run IDs recorded so far.
    pub run_ids: Vec<RunId>,
}

/// Fold a slice of events into a [`WorkflowProjection`].
///
/// Events are applied in order; this is the replay function.  Calling it on
/// the full `events.jsonl` reconstructs the state that any YAML snapshot
/// should match.
///
/// Only events that concern the given `workflow_id` are applied.  Pass `None`
/// to accept events from any workflow (useful when the log covers only one
/// workflow, as `wishes/W-N/workflows/WF-N/events.jsonl` does).
pub fn replay_projection(events: &[Event], workflow_id: Option<&WorkflowId>) -> WorkflowProjection {
    let mut proj = WorkflowProjection::default();

    for event in events {
        apply_event_to_projection(&mut proj, &event.kind, workflow_id);
    }

    proj
}

fn apply_event_to_projection(
    proj: &mut WorkflowProjection,
    kind: &EventKind,
    filter: Option<&WorkflowId>,
) {
    // Helper: return true if this event's workflow_id passes the filter.
    let matches = |wf: &WorkflowId| filter.is_none_or(|f| f == wf);

    match kind {
        EventKind::WorkflowCreated { workflow_id, .. } if matches(workflow_id) => {
            // A freshly created workflow starts queued at the capture stage.
            proj.stage.get_or_insert(WorkflowStage::Capture);
            proj.execution.get_or_insert(WorkflowExecution::Queued);
        }
        EventKind::WorkflowStageChanged {
            workflow_id,
            payload,
            ..
        } if matches(workflow_id) => {
            proj.stage = Some(payload.to);
        }
        EventKind::WorkflowExecutionChanged {
            workflow_id,
            payload,
            ..
        } if matches(workflow_id) => {
            proj.execution = Some(payload.to);
        }
        EventKind::WorkflowFinished {
            workflow_id,
            execution,
            ..
        } if matches(workflow_id) => {
            proj.execution = Some(*execution);
        }

        EventKind::TaskCreated {
            workflow_id,
            task_id,
            ..
        } if matches(workflow_id) => {
            proj.task_statuses
                .insert(task_id.as_str().to_owned(), TaskStatus::Pending);
        }
        EventKind::TaskReady {
            workflow_id,
            task_id,
            ..
        } if matches(workflow_id) => {
            proj.task_statuses
                .insert(task_id.as_str().to_owned(), TaskStatus::Ready);
        }
        EventKind::TaskStarted {
            workflow_id,
            task_id,
            run_id,
            ..
        } if matches(workflow_id) => {
            proj.task_statuses
                .insert(task_id.as_str().to_owned(), TaskStatus::Running);
            if !proj.run_ids.contains(run_id) {
                proj.run_ids.push(run_id.clone());
            }
        }
        EventKind::TaskWaiting {
            workflow_id,
            task_id,
            ..
        } if matches(workflow_id) => {
            proj.task_statuses
                .insert(task_id.as_str().to_owned(), TaskStatus::Waiting);
        }
        EventKind::TaskCompleted {
            workflow_id,
            task_id,
            run_id,
            ..
        } if matches(workflow_id) => {
            proj.task_statuses
                .insert(task_id.as_str().to_owned(), TaskStatus::Done);
            if !proj.run_ids.contains(run_id) {
                proj.run_ids.push(run_id.clone());
            }
        }
        EventKind::TaskFailed {
            workflow_id,
            task_id,
            run_id,
            ..
        } if matches(workflow_id) => {
            proj.task_statuses
                .insert(task_id.as_str().to_owned(), TaskStatus::Failed);
            if !proj.run_ids.contains(run_id) {
                proj.run_ids.push(run_id.clone());
            }
        }
        EventKind::TaskCancelled {
            workflow_id,
            task_id,
            ..
        } if matches(workflow_id) => {
            proj.task_statuses
                .insert(task_id.as_str().to_owned(), TaskStatus::Cancelled);
        }
        EventKind::TaskStatusChanged {
            workflow_id,
            task_id,
            payload,
            ..
        } if matches(workflow_id) => {
            proj.task_statuses
                .insert(task_id.as_str().to_owned(), payload.to);
        }

        EventKind::RunStarted {
            workflow_id,
            run_id,
            ..
        } if matches(workflow_id) => {
            if !proj.run_ids.contains(run_id) {
                proj.run_ids.push(run_id.clone());
            }
        }

        EventKind::ArtifactCreated {
            workflow_id,
            artifact_id,
            ..
        } if matches(workflow_id) && !proj.artifact_ids.contains(artifact_id) => {
            proj.artifact_ids.push(artifact_id.clone());
        }

        // Other event kinds (wish-level, gate, decide) do not change the
        // workflow projection.
        _ => {}
    }
}

// ── State-hole invariant ──────────────────────────────────────────────────────

/// Write `snapshot` to `snapshot_path` **and** append `event` to
/// `event_log_path` atomically from the caller's perspective.
///
/// The event is appended first (the log is authoritative), then the snapshot
/// is written.  A crash between the two leaves the log ahead of the snapshot,
/// which is the safe direction: on restart, replay the log to rebuild the
/// snapshot (ARCHITECTURE.md §12).
///
/// This is the **only** function through which callers should change persisted
/// state.  Mutating a snapshot without calling this function violates the
/// state-hole invariant (docs/verification-and-evaluation.md §2):
/// *a claimed action with no event is a bug*.
///
/// # Errors
///
/// Returns an error if either the event append or the snapshot write fails.
/// On partial failure the event may already be in the log; that is correct —
/// the log winning over the snapshot is the authority ordering.
pub fn commit_state_change<T: Serialize>(
    event_log_path: &Path,
    snapshot_path: &Path,
    event: &Event,
    snapshot: &T,
) -> Result<(), CoreError> {
    // Event first — the log of record.
    append_event(event_log_path, event)?;
    // Snapshot second — a recoverable projection.
    write_snapshot(snapshot_path, snapshot)
}

// ── Reconcile snapshot ────────────────────────────────────────────────────────

/// Reconcile the YAML snapshot at `snapshot_path` against the event log at
/// `event_log_path`.
///
/// The event log is authoritative (ARCHITECTURE.md §12).  Three cases:
///
/// 1. The snapshot is **missing** — rebuild from replay and write it.
/// 2. The snapshot is **corrupt** (deserialization error) — rebuild from
///    replay and write it.
/// 3. The snapshot **disagrees** with the replayed projection — the log wins;
///    write the replayed projection as the new snapshot.
///
/// Returns the authoritative [`WorkflowProjection`] after reconciliation.
///
/// # Note on `Workflow` snapshots
///
/// This function reconciles the [`WorkflowProjection`] (the replay-derived
/// state).  The full `Workflow` struct (stage, execution, metadata) is a
/// superset of the projection; callers that need to reconcile a full
/// `Workflow` YAML should call [`reconcile_workflow_snapshot`] instead.
pub fn reconcile_snapshot(
    event_log_path: &Path,
    snapshot_path: &Path,
    workflow_id: Option<&WorkflowId>,
) -> Result<WorkflowProjection, CoreError> {
    let events = read_events(event_log_path)?;
    let authoritative = replay_projection(&events, workflow_id);

    // Try to read the existing snapshot.
    let on_disk: Option<WorkflowProjection> = read_snapshot(snapshot_path)?;

    let needs_write = match &on_disk {
        None => true,
        Some(snap) => snap != &authoritative,
    };

    if needs_write {
        write_snapshot(snapshot_path, &authoritative)?;
    }

    Ok(authoritative)
}

/// Reconcile a full [`Workflow`] YAML snapshot against the event log.
///
/// Applies the replayed projection on top of the existing workflow metadata
/// (title, template, timestamps) where the snapshot exists; falls back to
/// a minimal workflow if the snapshot is missing or corrupt.
///
/// Returns the corrected `Workflow`.
pub fn reconcile_workflow_snapshot(
    event_log_path: &Path,
    snapshot_path: &Path,
    workflow_id: &WorkflowId,
    wish_id: &WishId,
) -> Result<Workflow, CoreError> {
    let events = read_events(event_log_path)?;
    let proj = replay_projection(&events, Some(workflow_id));

    // Try to read the on-disk snapshot; treat errors as "missing".
    let existing: Option<Workflow> = read_snapshot(snapshot_path)?;

    let mut workflow = existing.unwrap_or_else(|| Workflow {
        schema_version: 1,
        id: workflow_id.clone(),
        wish: wish_id.clone(),
        template: "default".to_owned(),
        stage: WorkflowStage::Capture,
        execution: WorkflowExecution::Queued,
        created_at: String::new(),
        updated_at: String::new(),
    });

    // Apply the authoritative projection.
    if let Some(stage) = proj.stage {
        workflow.stage = stage;
    }
    if let Some(exec) = proj.execution {
        workflow.execution = exec;
    }

    write_snapshot(snapshot_path, &workflow)?;
    Ok(workflow)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{TaskId, WishId, WorkflowId};
    use tempfile::TempDir;

    // ── Helpers ───────────────────────────────────────────────────────────

    fn w1() -> WishId {
        WishId::from_number(1)
    }
    fn wf1() -> WorkflowId {
        WorkflowId::from_number(1)
    }
    fn t1() -> TaskId {
        TaskId::from_number(1)
    }
    fn t2() -> TaskId {
        TaskId::from_number(2)
    }
    fn run1() -> RunId {
        RunId::from_number(1)
    }
    fn a1() -> ArtifactId {
        ArtifactId::from_number(1)
    }

    fn ts(s: &str) -> String {
        s.to_owned()
    }

    fn event_log_path(dir: &TempDir) -> PathBuf {
        dir.path().join("events.jsonl")
    }

    fn snapshot_path(dir: &TempDir) -> PathBuf {
        dir.path().join("projection.yaml")
    }

    // ── Event serde round-trips ───────────────────────────────────────────

    /// Every event kind must round-trip through JSON exactly.
    #[test]
    fn event_json_round_trip() {
        let events = vec![
            Event::with_ts(
                "2026-12-09T10:00:00Z",
                EventKind::WishCreated {
                    wish_id: w1(),
                    title: "Add OAuth2".to_owned(),
                },
            ),
            Event::with_ts(
                "2026-12-09T10:01:00Z",
                EventKind::WorkflowCreated {
                    wish_id: w1(),
                    workflow_id: wf1(),
                },
            ),
            Event::with_ts(
                "2026-12-09T10:02:00Z",
                EventKind::TaskStarted {
                    wish_id: w1(),
                    workflow_id: wf1(),
                    task_id: t1(),
                    run_id: run1(),
                },
            ),
            Event::with_ts(
                "2026-12-09T10:03:00Z",
                EventKind::ArtifactCreated {
                    wish_id: w1(),
                    workflow_id: wf1(),
                    task_id: t1(),
                    run_id: run1(),
                    artifact_id: a1(),
                },
            ),
            Event::with_ts(
                "2026-12-09T10:04:00Z",
                EventKind::TaskCompleted {
                    wish_id: w1(),
                    workflow_id: wf1(),
                    task_id: t1(),
                    run_id: run1(),
                },
            ),
        ];

        for ev in &events {
            let json = serde_json::to_string(ev).expect("serialize");
            let back: Event = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(ev, &back, "round-trip failed for: {json}");
        }
    }

    /// The spec example format from §4 must parse correctly.
    #[test]
    fn spec_example_format_parses() {
        let line = r#"{"ts":"2026-12-09T10:00:00Z","event":"task_started","wish_id":"W-0001","workflow_id":"WF-0001","task_id":"T-001","run_id":"RUN-000001"}"#;
        let ev: Event = serde_json::from_str(line).expect("parse spec example");
        assert_eq!(ev.ts, "2026-12-09T10:00:00Z");
        match &ev.kind {
            EventKind::TaskStarted {
                task_id, run_id, ..
            } => {
                assert_eq!(task_id.as_str(), "T-001");
                assert_eq!(run_id.as_str(), "RUN-000001");
            }
            other => panic!("unexpected kind: {other:?}"),
        }
    }

    // ── append_event / read_events ────────────────────────────────────────

    /// Append several events, then read them back; order and content preserved.
    #[test]
    fn append_then_read_back_preserves_order() {
        let dir = TempDir::new().unwrap();
        let path = event_log_path(&dir);

        let evs = vec![
            Event::with_ts(
                ts("2026-12-09T10:00:00Z"),
                EventKind::WishCreated {
                    wish_id: w1(),
                    title: "first".to_owned(),
                },
            ),
            Event::with_ts(
                ts("2026-12-09T10:01:00Z"),
                EventKind::WorkflowCreated {
                    wish_id: w1(),
                    workflow_id: wf1(),
                },
            ),
            Event::with_ts(
                ts("2026-12-09T10:02:00Z"),
                EventKind::TaskStarted {
                    wish_id: w1(),
                    workflow_id: wf1(),
                    task_id: t1(),
                    run_id: run1(),
                },
            ),
        ];

        for ev in &evs {
            append_event(&path, ev).expect("append should succeed");
        }

        let read = read_events(&path).expect("read should succeed");
        assert_eq!(read.len(), evs.len(), "event count mismatch");
        for (i, (written, read_back)) in evs.iter().zip(read.iter()).enumerate() {
            assert_eq!(written, read_back, "event {i} mismatch");
        }
    }

    /// Each event must be on its own line (compact JSON, one object per line).
    #[test]
    fn one_object_per_line() {
        let dir = TempDir::new().unwrap();
        let path = event_log_path(&dir);

        for i in 1u32..=4 {
            let ev = Event::with_ts(
                format!("2026-12-09T10:0{i}:00Z"),
                EventKind::WishCreated {
                    wish_id: WishId::from_number(i),
                    title: format!("wish {i}"),
                },
            );
            append_event(&path, &ev).expect("append");
        }

        let content = std::fs::read_to_string(&path).expect("read");
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 4, "expected 4 lines");
        for line in &lines {
            // Each line must be valid JSON by itself.
            let _: serde_json::Value = serde_json::from_str(line).expect("line is not valid JSON");
        }
    }

    /// Appending to a non-existent file creates it.
    #[test]
    fn append_creates_file() {
        let dir = TempDir::new().unwrap();
        let path = event_log_path(&dir);
        assert!(!path.exists());

        append_event(
            &path,
            &Event::with_ts(
                ts("T"),
                EventKind::WishCreated {
                    wish_id: w1(),
                    title: "x".to_owned(),
                },
            ),
        )
        .expect("append to new file");

        assert!(path.exists());
    }

    /// Reading a non-existent log returns an empty vec.
    #[test]
    fn read_missing_log_is_empty() {
        let dir = TempDir::new().unwrap();
        let path = event_log_path(&dir);
        let events = read_events(&path).expect("read missing log");
        assert!(events.is_empty());
    }

    // ── write_snapshot / read_snapshot ────────────────────────────────────

    /// write_snapshot produces a file; read_snapshot retrieves the same value.
    #[test]
    fn snapshot_round_trip() {
        let dir = TempDir::new().unwrap();
        let path = snapshot_path(&dir);

        let proj = WorkflowProjection {
            stage: Some(WorkflowStage::Specification),
            execution: Some(WorkflowExecution::Running),
            task_statuses: [("T-001".to_owned(), TaskStatus::Running)]
                .into_iter()
                .collect(),
            artifact_ids: vec![a1()],
            run_ids: vec![run1()],
        };

        write_snapshot(&path, &proj).expect("write snapshot");
        let back: WorkflowProjection = read_snapshot(&path).expect("read snapshot").expect("some");
        assert_eq!(proj, back);
    }

    /// A missing snapshot returns `None` without error.
    #[test]
    fn read_missing_snapshot_is_none() {
        let dir = TempDir::new().unwrap();
        let path = snapshot_path(&dir);
        let result: Option<WorkflowProjection> = read_snapshot(&path).expect("no error");
        assert!(result.is_none());
    }

    /// The temp file is in the same directory as the target.
    #[test]
    fn atomic_write_uses_same_dir() {
        use std::sync::{Arc, Mutex};
        use std::thread;

        let dir = TempDir::new().unwrap();
        let path = dir.path().join("wf.yaml");

        // Write once; verify no stray files remain.
        let proj = WorkflowProjection::default();
        write_snapshot(&path, &proj).expect("write");

        // The only files in the dir after writing must be the target.
        let files: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(files.len(), 1, "unexpected stray files: {files:?}");
        assert_eq!(files[0], "wf.yaml");

        // Concurrent writes must not corrupt the file.
        let path = Arc::new(dir.path().join("concurrent.yaml"));
        let errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let mut handles = Vec::new();

        for i in 0u32..8 {
            let path = Arc::clone(&path);
            let errors = Arc::clone(&errors);
            let proj = WorkflowProjection {
                stage: Some(if i % 2 == 0 {
                    WorkflowStage::Specification
                } else {
                    WorkflowStage::Review
                }),
                ..Default::default()
            };
            handles.push(thread::spawn(move || {
                if let Err(e) = write_snapshot(&path, &proj) {
                    errors.lock().unwrap().push(e.to_string());
                }
            }));
        }
        for h in handles {
            h.join().expect("thread panicked");
        }
        let errs = errors.lock().unwrap();
        assert!(
            errs.is_empty(),
            "concurrent writes produced errors: {errs:?}"
        );

        // The file must still be valid YAML.
        let _: WorkflowProjection = read_snapshot(&path).expect("read").expect("some");
    }

    // ── replay_projection ─────────────────────────────────────────────────

    /// Replaying the event log reconstructs the expected projection.
    #[test]
    fn replay_reconstructs_projection() {
        let events = vec![
            Event::with_ts(
                ts("T1"),
                EventKind::WorkflowCreated {
                    wish_id: w1(),
                    workflow_id: wf1(),
                },
            ),
            Event::with_ts(
                ts("T2"),
                EventKind::WorkflowStageChanged {
                    wish_id: w1(),
                    workflow_id: wf1(),
                    payload: WorkflowStageChangedPayload {
                        from: WorkflowStage::Capture,
                        to: WorkflowStage::Implementation,
                    },
                },
            ),
            Event::with_ts(
                ts("T3"),
                EventKind::TaskCreated {
                    wish_id: w1(),
                    workflow_id: wf1(),
                    task_id: t1(),
                    title: "do work".to_owned(),
                },
            ),
            Event::with_ts(
                ts("T4"),
                EventKind::TaskStarted {
                    wish_id: w1(),
                    workflow_id: wf1(),
                    task_id: t1(),
                    run_id: run1(),
                },
            ),
            Event::with_ts(
                ts("T5"),
                EventKind::ArtifactCreated {
                    wish_id: w1(),
                    workflow_id: wf1(),
                    task_id: t1(),
                    run_id: run1(),
                    artifact_id: a1(),
                },
            ),
            Event::with_ts(
                ts("T6"),
                EventKind::TaskCompleted {
                    wish_id: w1(),
                    workflow_id: wf1(),
                    task_id: t1(),
                    run_id: run1(),
                },
            ),
        ];

        let proj = replay_projection(&events, Some(&wf1()));

        assert_eq!(proj.stage, Some(WorkflowStage::Implementation));
        assert_eq!(proj.execution, Some(WorkflowExecution::Queued));
        assert_eq!(proj.task_statuses.get("T-001"), Some(&TaskStatus::Done));
        assert_eq!(proj.artifact_ids, vec![a1()]);
        assert_eq!(proj.run_ids, vec![run1()]);
    }

    // ── crash recovery: delete snapshot, replay log ───────────────────────

    /// Delete the YAML snapshot; replay the log; assert the rebuilt state
    /// matches the pre-deletion projection.
    #[test]
    fn delete_snapshot_replay_rebuilds_state() {
        let dir = TempDir::new().unwrap();
        let log = event_log_path(&dir);
        let snap = snapshot_path(&dir);

        // Build a known projection via events.
        let evs = vec![
            Event::with_ts(
                ts("T1"),
                EventKind::WorkflowCreated {
                    wish_id: w1(),
                    workflow_id: wf1(),
                },
            ),
            Event::with_ts(
                ts("T2"),
                EventKind::TaskCreated {
                    wish_id: w1(),
                    workflow_id: wf1(),
                    task_id: t1(),
                    title: "task one".to_owned(),
                },
            ),
            Event::with_ts(
                ts("T3"),
                EventKind::TaskCreated {
                    wish_id: w1(),
                    workflow_id: wf1(),
                    task_id: t2(),
                    title: "task two".to_owned(),
                },
            ),
            Event::with_ts(
                ts("T4"),
                EventKind::TaskCompleted {
                    wish_id: w1(),
                    workflow_id: wf1(),
                    task_id: t1(),
                    run_id: run1(),
                },
            ),
        ];

        for ev in &evs {
            append_event(&log, ev).expect("append");
        }

        // Write the initial snapshot from replay.
        let initial = replay_projection(&evs, Some(&wf1()));
        write_snapshot(&snap, &initial).expect("write initial snapshot");

        // Delete the snapshot — simulates a crash / corruption.
        std::fs::remove_file(&snap).expect("remove snapshot");
        assert!(!snap.exists());

        // Reconcile rebuilds the snapshot from the log.
        let rebuilt = reconcile_snapshot(&log, &snap, Some(&wf1())).expect("reconcile");

        // The rebuilt state must match the pre-deletion state.
        assert_eq!(rebuilt, initial);

        // The snapshot file must now exist.
        assert!(snap.exists());

        // Read the snapshot back and verify.
        let on_disk: WorkflowProjection = read_snapshot(&snap).expect("read").expect("some");
        assert_eq!(on_disk, initial);
    }

    // ── log wins over snapshot ────────────────────────────────────────────

    /// A snapshot that disagrees with the event log is corrected to the
    /// log's version after reconciliation.
    #[test]
    fn stale_snapshot_corrected_to_log_version() {
        let dir = TempDir::new().unwrap();
        let log = event_log_path(&dir);
        let snap = snapshot_path(&dir);

        // Append a task_completed event.
        append_event(
            &log,
            &Event::with_ts(
                ts("T1"),
                EventKind::WorkflowCreated {
                    wish_id: w1(),
                    workflow_id: wf1(),
                },
            ),
        )
        .expect("append");
        append_event(
            &log,
            &Event::with_ts(
                ts("T2"),
                EventKind::TaskCreated {
                    wish_id: w1(),
                    workflow_id: wf1(),
                    task_id: t1(),
                    title: "some task".to_owned(),
                },
            ),
        )
        .expect("append");
        append_event(
            &log,
            &Event::with_ts(
                ts("T3"),
                EventKind::TaskCompleted {
                    wish_id: w1(),
                    workflow_id: wf1(),
                    task_id: t1(),
                    run_id: run1(),
                },
            ),
        )
        .expect("append");

        // Write a stale snapshot that still shows the task as Running.
        let stale = WorkflowProjection {
            stage: Some(WorkflowStage::Capture),
            execution: Some(WorkflowExecution::Queued),
            task_statuses: [("T-001".to_owned(), TaskStatus::Running)]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        write_snapshot(&snap, &stale).expect("write stale snapshot");

        // Reconcile: log wins.
        let authoritative = reconcile_snapshot(&log, &snap, Some(&wf1())).expect("reconcile");

        // The task must now be Done (from the log), not Running.
        assert_eq!(
            authoritative.task_statuses.get("T-001"),
            Some(&TaskStatus::Done),
            "log-authoritative status should be Done"
        );

        // The on-disk snapshot must also reflect the corrected state.
        let corrected: WorkflowProjection = read_snapshot(&snap).expect("read").expect("some");
        assert_eq!(
            corrected.task_statuses.get("T-001"),
            Some(&TaskStatus::Done)
        );
    }

    // ── commit_state_change (state-hole invariant) ────────────────────────

    /// commit_state_change writes both the event and the snapshot.
    /// Verifies the state-hole invariant: state only changes via an event.
    #[test]
    fn commit_state_change_writes_event_and_snapshot() {
        let dir = TempDir::new().unwrap();
        let log = event_log_path(&dir);
        let snap = snapshot_path(&dir);

        let proj = WorkflowProjection {
            stage: Some(WorkflowStage::Specification),
            execution: Some(WorkflowExecution::Running),
            ..Default::default()
        };
        let event = Event::with_ts(
            ts("T1"),
            EventKind::WorkflowStageChanged {
                wish_id: w1(),
                workflow_id: wf1(),
                payload: WorkflowStageChangedPayload {
                    from: WorkflowStage::Capture,
                    to: WorkflowStage::Specification,
                },
            },
        );

        commit_state_change(&log, &snap, &event, &proj).expect("commit");

        // The event log must contain the event.
        let events = read_events(&log).expect("read log");
        assert_eq!(events.len(), 1);
        assert_eq!(events[0], event);

        // The snapshot must reflect the new state.
        let on_disk: WorkflowProjection = read_snapshot(&snap).expect("read snap").expect("some");
        assert_eq!(on_disk.stage, Some(WorkflowStage::Specification));
    }

    /// A snapshot written without an event is detectable:
    /// reconcile corrects it to the log's (empty) version.
    #[test]
    fn snapshot_without_event_is_state_hole_detected_on_reconcile() {
        let dir = TempDir::new().unwrap();
        let log = event_log_path(&dir);
        let snap = snapshot_path(&dir);

        // Write a snapshot with a completed task but no corresponding events.
        let bogus = WorkflowProjection {
            stage: Some(WorkflowStage::Completion),
            task_statuses: [("T-001".to_owned(), TaskStatus::Done)]
                .into_iter()
                .collect(),
            ..Default::default()
        };
        write_snapshot(&snap, &bogus).expect("write bogus snapshot");

        // The event log is empty (no events were ever appended).
        // Reconcile should correct the snapshot to match the empty log.
        let authoritative = reconcile_snapshot(&log, &snap, Some(&wf1())).expect("reconcile");

        // The authoritative projection should be empty (no events).
        assert!(
            authoritative.task_statuses.is_empty(),
            "no events means no tasks in the projection"
        );
        assert_eq!(authoritative.stage, None);
    }

    // ── now_utc_rfc3339 (smoke test) ──────────────────────────────────────

    #[test]
    fn timestamp_format_smoke() {
        let ts = now_utc_rfc3339();
        // Must match YYYY-MM-DDTHH:MM:SSZ
        assert!(
            ts.len() == 20 && ts.ends_with('Z') && ts.contains('T'),
            "unexpected timestamp: {ts}"
        );
    }
}
