//! Three-state status board: NeedsAttention / Working / Done.
//!
//! # Design
//!
//! Every wish lands in exactly one column.  The classification is derived from
//! the wish snapshot + the latest workflow state + the per-workflow event log.
//! Snapshots are preferred for speed; the event log is the fall-back and the
//! tie-breaker (ARCHITECTURE.md §12).
//!
//! ## Decision table (applied in order; first match wins)
//!
//! | Condition | Column | Reason |
//! |---|---|---|
//! | wish.status == WaitingForUser | NeedsAttention | "waiting for user" |
//! | latest workflow event log has an unresolved GateFailed | NeedsAttention | "gate failed: <reason>" |
//! | latest workflow event log has a TaskWaiting with no subsequent TaskStarted/Completed/Cancelled | NeedsAttention | "task waiting: <reason>" |
//! | wish.status == Completed \| Cancelled | Done | — |
//! | active workflow with execution Waiting | NeedsAttention | "waiting on you" |
//! | active workflow with execution Running/Queued | Working | — |
//! | wish.status == Active \| Open | Working | — |
//! | ambiguous / unknown | NeedsAttention | "unknown state" (fail toward human) |
//!
//! ## Fail-safe default (principle 10)
//!
//! When the state cannot be determined — corrupt snapshot, missing event log,
//! or any other read error — the wish is placed in **NeedsAttention** with the
//! reason `"unreadable state"`.  It is never silently placed in Working or Done.
//!
//! # Public API
//!
//! | Item | Purpose |
//! |---|---|
//! | [`Board`] | Three-column typed board |
//! | [`BoardEntry`] | One wish with its column, reason, and detail |
//! | [`BoardColumn`] | The three columns |
//! | [`AttentionReason`] | Structured reason for a NeedsAttention entry |
//! | [`classify_board`] | Build the board from a root directory |

use std::fs;

use serde::{Deserialize, Serialize};

use crate::{
    CoreError,
    domain::{Wish, WishId, WishStatus, WorkflowExecution, WorkflowId, WorkflowStage},
    layout::Root,
    status::collect_wish_ids_pub,
    store::events::{EventKind, read_events, read_snapshot},
};

// ── Column enum ───────────────────────────────────────────────────────────────

/// Which of the three board columns a wish occupies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoardColumn {
    /// Something requires the user's attention before work can continue.
    NeedsAttention,
    /// Work is in progress; no user action required right now.
    Working,
    /// The wish is completed or cancelled.
    Done,
}

// ── Attention reason ──────────────────────────────────────────────────────────

/// Structured reason explaining why a wish is in [`BoardColumn::NeedsAttention`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AttentionReason {
    /// The wish's own status is `waiting_for_user`.
    WaitingForUser,
    /// A quality gate failed.
    GateFailed {
        /// Name of the gate.
        gate: String,
        /// Failure reason as recorded in the event.
        reason: String,
    },
    /// A task entered the waiting state and nothing resolved it.
    TaskWaiting {
        /// Reason as recorded in the TaskWaiting event.
        reason: String,
    },
    /// The workflow execution is `waiting` — blocked on a human decision
    /// (e.g. awaiting acceptance or approval at a gate). Per domain-model §4 a
    /// wish may be `active` while its workflow `waiting` for you.
    WorkflowWaiting,
    /// The wish snapshot could not be read; fail-safe toward human.
    UnreadableState {
        /// Brief description of the read error.
        detail: String,
    },
    /// None of the above but the state does not clearly indicate Working or Done.
    UnknownState,
}

impl AttentionReason {
    /// A short human-readable description suitable for the board display.
    pub fn description(&self) -> String {
        match self {
            Self::WaitingForUser => "waiting for user".to_owned(),
            Self::GateFailed { gate, reason } => format!("gate failed: {gate} — {reason}"),
            Self::TaskWaiting { reason } => format!("task waiting: {reason}"),
            Self::WorkflowWaiting => "waiting on you".to_owned(),
            Self::UnreadableState { detail } => format!("unreadable state: {detail}"),
            Self::UnknownState => "unknown state".to_owned(),
        }
    }
}

// ── Board entry ───────────────────────────────────────────────────────────────

/// One entry on the board, representing a single wish.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoardEntry {
    /// Wish identifier.
    pub id: String,
    /// Short title.
    pub title: String,
    /// Board column this wish belongs to.
    pub column: BoardColumn,
    /// Structured reason when `column == NeedsAttention`; `None` otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attention_reason: Option<AttentionReason>,
    /// Current pipeline stage of the active workflow, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow_stage: Option<WorkflowStage>,
    /// Whether an agent run is currently in progress.
    pub run_in_progress: bool,
}

// ── Board ─────────────────────────────────────────────────────────────────────

/// The three-column status board.
///
/// Every wish appears in exactly one column.  The counts are derived from the
/// vec lengths; callers should not assume any particular ordering within a
/// column beyond the stable sort guarantee: sorted by wish number so `watch`
/// does not jitter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Board {
    /// Wishes that need the user's attention — shown first.
    pub needs_attention: Vec<BoardEntry>,
    /// Wishes where work is in progress.
    pub working: Vec<BoardEntry>,
    /// Completed and cancelled wishes.
    pub done: Vec<BoardEntry>,
}

impl Board {
    /// Total number of wishes across all columns.
    pub fn total(&self) -> usize {
        self.needs_attention.len() + self.working.len() + self.done.len()
    }

    /// True when all three columns are empty.
    pub fn is_empty(&self) -> bool {
        self.total() == 0
    }
}

// ── Public entry point ────────────────────────────────────────────────────────

/// Build the status board from every wish under `root`.
///
/// # Strategy
///
/// 1. Scan `wishes/` for `W-NNNN` subdirectories.
/// 2. For each, attempt to read `wish.yaml` and the per-workflow event log.
/// 3. Classify the wish into a column using the decision table in the module
///    doc comment.
/// 4. Any wish that cannot be read at all is placed in `NeedsAttention` with
///    reason `UnreadableState` (fail-safe; principle 10).
///
/// An empty root returns an empty board without error.
///
/// # Errors
///
/// Returns [`CoreError::Io`] only if `wishes/` exists but cannot be opened.
/// Per-wish read failures are absorbed and become `NeedsAttention` entries.
pub fn classify_board(root: &Root) -> Result<Board, CoreError> {
    let wishes_dir = root.wishes_dir();
    if !wishes_dir.exists() {
        return Ok(Board {
            needs_attention: Vec::new(),
            working: Vec::new(),
            done: Vec::new(),
        });
    }

    let wish_ids = collect_wish_ids_pub(&wishes_dir)?;

    let mut needs_attention: Vec<BoardEntry> = Vec::new();
    let mut working: Vec<BoardEntry> = Vec::new();
    let mut done: Vec<BoardEntry> = Vec::new();

    for id in &wish_ids {
        let entry = classify_one(root, id);
        match entry.column {
            BoardColumn::NeedsAttention => needs_attention.push(entry),
            BoardColumn::Working => working.push(entry),
            BoardColumn::Done => done.push(entry),
        }
    }

    // Stable ordering within each column: by wish id string (lexicographic =
    // numeric for W-NNNN since widths are fixed).
    needs_attention.sort_by(|a, b| a.id.cmp(&b.id));
    working.sort_by(|a, b| a.id.cmp(&b.id));
    done.sort_by(|a, b| a.id.cmp(&b.id));

    Ok(Board {
        needs_attention,
        working,
        done,
    })
}

// ── Per-wish classification ───────────────────────────────────────────────────

/// Classify one wish.  Never returns an error; on failure, falls back to
/// `NeedsAttention { UnreadableState }`.
fn classify_one(root: &Root, id: &WishId) -> BoardEntry {
    match try_classify_one(root, id) {
        Ok(entry) => entry,
        Err(e) => BoardEntry {
            id: id.as_str().to_owned(),
            title: id.as_str().to_owned(),
            column: BoardColumn::NeedsAttention,
            attention_reason: Some(AttentionReason::UnreadableState {
                detail: e.to_string(),
            }),
            workflow_stage: None,
            run_in_progress: false,
        },
    }
}

/// Try to classify one wish; returns an error only on irrecoverable I/O.
fn try_classify_one(root: &Root, id: &WishId) -> Result<BoardEntry, CoreError> {
    let yaml_path = root.wish_yaml(id);

    // ── Read the wish snapshot ────────────────────────────────────────────────
    let wish_opt: Option<Wish> = try_read_wish(root, id)?;

    // If we cannot read the snapshot at all, fail toward human.
    let wish = match wish_opt {
        Some(w) => w,
        None => {
            return Ok(BoardEntry {
                id: id.as_str().to_owned(),
                title: id.as_str().to_owned(),
                column: BoardColumn::NeedsAttention,
                attention_reason: Some(AttentionReason::UnreadableState {
                    detail: format!("no snapshot at {}", yaml_path.display()),
                }),
                workflow_stage: None,
                run_in_progress: false,
            });
        }
    };

    // ── Scan per-workflow event logs ──────────────────────────────────────────
    let workflow_state = latest_workflow_state(root, id);

    // ── Apply the decision table ──────────────────────────────────────────────
    let (column, reason) = classify_wish(&wish, &workflow_state);

    Ok(BoardEntry {
        id: id.as_str().to_owned(),
        title: wish.title.clone(),
        column,
        attention_reason: reason,
        workflow_stage: workflow_state.stage,
        run_in_progress: workflow_state.run_in_progress,
    })
}

// ── Wish snapshot helper ──────────────────────────────────────────────────────

/// Try to read the wish YAML snapshot.
///
/// Returns `Ok(None)` on deserialisation failure (with a stderr warning) so
/// the caller can decide how to handle it.  Returns `Err` only on irrecoverable
/// I/O on the wishes directory itself.
fn try_read_wish(root: &Root, id: &WishId) -> Result<Option<Wish>, CoreError> {
    let path = root.wish_yaml(id);
    if !path.exists() {
        return Ok(None);
    }
    match read_snapshot::<Wish>(&path) {
        Ok(opt) => Ok(opt),
        Err(e) => {
            eprintln!(
                "reeve: warning: could not parse {}: {e} — treating as unreadable",
                path.display()
            );
            Ok(None)
        }
    }
}

// ── Workflow state scan ───────────────────────────────────────────────────────

/// A lightweight summary of the latest workflow's state derived from the
/// event log.
#[derive(Debug, Default)]
struct WorkflowState {
    stage: Option<WorkflowStage>,
    execution: Option<WorkflowExecution>,
    run_in_progress: bool,
    /// Unresolved GateFailed event (gate name + reason).
    unresolved_gate_failure: Option<(String, String)>,
    /// Unresolved TaskWaiting event.
    unresolved_task_waiting: Option<String>,
}

/// Scan all per-workflow event logs for `wish_id` and return the aggregate
/// state of the most recent (or most concerning) workflow.
///
/// We consider all workflows for the wish and pick the most concerning one:
/// any unresolved gate failure or task-waiting trumps a clean running workflow.
fn latest_workflow_state(root: &Root, wish_id: &WishId) -> WorkflowState {
    let workflows_dir = root.workflows_dir(wish_id);
    if !workflows_dir.exists() {
        return WorkflowState::default();
    }

    let entries = match fs::read_dir(&workflows_dir) {
        Ok(e) => e,
        Err(_) => return WorkflowState::default(),
    };

    let mut best = WorkflowState::default();
    let mut found_any = false;

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let wf_id = match WorkflowId::parse(&name_str) {
            Ok(id) => id,
            Err(_) => continue,
        };

        let state = workflow_state_from_events(root, wish_id, &wf_id);

        // Merge: unresolved failures take priority; otherwise prefer the most
        // recently active workflow by keeping the last one with execution state.
        // Priority: gate failure > task waiting > execution present > first seen.
        let replace = !found_any
            || (state.unresolved_gate_failure.is_some() && best.unresolved_gate_failure.is_none())
            || (state.unresolved_task_waiting.is_some()
                && best.unresolved_task_waiting.is_none()
                && best.unresolved_gate_failure.is_none())
            || (state.execution.is_some()
                && best.execution.is_none()
                && best.unresolved_gate_failure.is_none()
                && best.unresolved_task_waiting.is_none());
        if replace {
            best = state;
            found_any = true;
        }
    }

    best
}

/// Derive a [`WorkflowState`] by replaying the event log for one workflow.
fn workflow_state_from_events(root: &Root, wish_id: &WishId, wf_id: &WorkflowId) -> WorkflowState {
    let log_path = root.workflow_events_jsonl(wish_id, wf_id);

    // Try the workflow.yaml snapshot first for execution/stage.
    let (snap_stage, snap_exec) = {
        let snap_path = root.workflow_yaml(wish_id, wf_id);
        if snap_path.exists() {
            match read_snapshot::<crate::domain::Workflow>(&snap_path) {
                Ok(Some(wf)) => (Some(wf.stage), Some(wf.execution)),
                _ => (None, None),
            }
        } else {
            (None, None)
        }
    };

    if !log_path.exists() {
        return WorkflowState {
            stage: snap_stage,
            execution: snap_exec,
            ..Default::default()
        };
    }

    let events = match read_events(&log_path) {
        Ok(e) => e,
        Err(_) => {
            return WorkflowState {
                stage: snap_stage,
                execution: snap_exec,
                ..Default::default()
            };
        }
    };

    // Replay events to find unresolved gate failures and task-waiting states.
    let mut state = WorkflowState {
        stage: snap_stage,
        execution: snap_exec,
        ..Default::default()
    };

    // Track whether the latest run is in progress (RunStarted without a
    // corresponding RunSucceeded/RunFailed/RunKilled).
    let mut active_runs: std::collections::HashSet<String> = Default::default();

    // Track pending gate failures: gate name → reason.
    // A GatePassed or UserApproved with the same gate/action clears it.
    let mut pending_gate_failures: std::collections::HashMap<String, String> = Default::default();

    // Track pending task-waiting: task id → reason.
    // A subsequent TaskStarted, TaskCompleted, or TaskCancelled clears it.
    let mut pending_task_waiting: std::collections::HashMap<String, String> = Default::default();

    for ev in &events {
        match &ev.kind {
            EventKind::WorkflowStageChanged { payload, .. } => {
                state.stage = Some(payload.to);
            }
            EventKind::WorkflowExecutionChanged { payload, .. } => {
                state.execution = Some(payload.to);
            }
            EventKind::WorkflowFinished { execution, .. } => {
                state.execution = Some(*execution);
            }

            EventKind::RunStarted { run_id, .. } => {
                active_runs.insert(run_id.as_str().to_owned());
            }
            EventKind::RunSucceeded { run_id, .. }
            | EventKind::RunFailed { run_id, .. }
            | EventKind::RunKilled { run_id, .. } => {
                active_runs.remove(run_id.as_str());
            }

            EventKind::GateFailed { gate, reason, .. } => {
                pending_gate_failures.insert(gate.clone(), reason.clone());
            }
            EventKind::GatePassed { gate, .. } => {
                pending_gate_failures.remove(gate);
            }
            EventKind::UserApproved { action, .. } => {
                // A user approval resolves a gate failure for the same action.
                pending_gate_failures.remove(action);
            }

            EventKind::TaskWaiting {
                task_id, reason, ..
            } => {
                pending_task_waiting.insert(task_id.as_str().to_owned(), reason.clone());
            }
            EventKind::TaskStarted { task_id, .. }
            | EventKind::TaskCompleted { task_id, .. }
            | EventKind::TaskCancelled { task_id, .. } => {
                pending_task_waiting.remove(task_id.as_str());
            }

            _ => {}
        }
    }

    state.run_in_progress = !active_runs.is_empty();

    if let Some((gate, reason)) = pending_gate_failures.into_iter().next() {
        state.unresolved_gate_failure = Some((gate, reason));
    }
    if let Some((_task_id, reason)) = pending_task_waiting.into_iter().next() {
        state.unresolved_task_waiting = Some(reason);
    }

    state
}

// ── Classification decision table ─────────────────────────────────────────────

/// Apply the decision table and return `(column, reason)`.
///
/// The fail-safe default is `NeedsAttention { UnknownState }`.
fn classify_wish(wish: &Wish, wf: &WorkflowState) -> (BoardColumn, Option<AttentionReason>) {
    // 1. Terminal wish status wins over everything: once the human has completed
    //    or cancelled the wish, earlier gate failures / waits are resolved by that
    //    decision (e.g. accepting a result despite a failed verify gate). A
    //    completed wish is Done, not NeedsAttention.
    if matches!(wish.status, WishStatus::Completed | WishStatus::Cancelled) {
        return (BoardColumn::Done, None);
    }

    // 2. Wish-level waiting for user.
    if wish.status == WishStatus::WaitingForUser {
        return (
            BoardColumn::NeedsAttention,
            Some(AttentionReason::WaitingForUser),
        );
    }

    // 3. Unresolved gate failure in the event log.
    if let Some((gate, reason)) = &wf.unresolved_gate_failure {
        return (
            BoardColumn::NeedsAttention,
            Some(AttentionReason::GateFailed {
                gate: gate.clone(),
                reason: reason.clone(),
            }),
        );
    }

    // 4. Task waiting in the event log.
    if let Some(reason) = &wf.unresolved_task_waiting {
        return (
            BoardColumn::NeedsAttention,
            Some(AttentionReason::TaskWaiting {
                reason: reason.clone(),
            }),
        );
    }

    // 5. Workflow execution `waiting` means blocked on the human (domain-model §4:
    //    "a wish can be active while its workflow is waiting for your approval").
    if wf.execution == Some(WorkflowExecution::Waiting) {
        return (
            BoardColumn::NeedsAttention,
            Some(AttentionReason::WorkflowWaiting),
        );
    }

    // 6. Active workflow still queued or running → Working.
    if let Some(exec) = wf.execution {
        if matches!(exec, WorkflowExecution::Queued | WorkflowExecution::Running) {
            return (BoardColumn::Working, None);
        }
        // Succeeded/Failed/Cancelled execution but wish is not yet terminal:
        // the user may need to act.
        if matches!(
            exec,
            WorkflowExecution::Succeeded | WorkflowExecution::Failed | WorkflowExecution::Cancelled
        ) && matches!(wish.status, WishStatus::Active | WishStatus::Open)
        {
            return (
                BoardColumn::NeedsAttention,
                Some(AttentionReason::UnknownState),
            );
        }
    }

    // 6. Wish is Open or Active and no blocking condition was found → Working.
    if matches!(wish.status, WishStatus::Active | WishStatus::Open) {
        return (BoardColumn::Working, None);
    }

    // 7. Fail-safe: everything else → NeedsAttention (principle 10).
    (
        BoardColumn::NeedsAttention,
        Some(AttentionReason::UnknownState),
    )
}

// ── Re-export helper used by status.rs ───────────────────────────────────────

// The `collect_wish_ids` function in status.rs is private.  Rather than
// duplicating it, we expose a thin public shim from status.rs.  See the
// `collect_wish_ids_pub` function declared there.

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{
            WishKind, WishPriority, WishStatus, WorkflowExecution, WorkflowId, WorkflowStage,
        },
        store::events::{
            Event, EventKind, WorkflowExecutionChangedPayload, WorkflowStageChangedPayload,
            append_event, write_snapshot,
        },
        wish::{CreateWishParams, create_wish},
    };
    use tempfile::TempDir;

    // ── Helpers ───────────────────────────────────────────────────────────────

    fn make_root() -> (TempDir, Root) {
        let tmp = TempDir::new().unwrap();
        let root = Root::new(tmp.path());
        (tmp, root)
    }

    fn default_params(title: &str) -> CreateWishParams {
        CreateWishParams {
            idea: title.to_owned(),
            title: Some(title.to_owned()),
            kind: WishKind::OneShot,
            priority: WishPriority::Normal,
            repository: None,
        }
    }

    fn set_wish_status(root: &Root, id: &WishId, status: WishStatus) {
        let path = root.wish_yaml(id);
        let mut wish: Wish = read_snapshot(&path).unwrap().unwrap();
        wish.status = status;
        write_snapshot(&path, &wish).unwrap();
    }

    fn make_workflow_dir(root: &Root, wish_id: &WishId, wf_id: &WorkflowId) {
        let dir = root.workflow_dir(wish_id, wf_id);
        std::fs::create_dir_all(&dir).unwrap();
    }

    fn wf1() -> WorkflowId {
        WorkflowId::from_number(1)
    }

    // ── Test: empty root returns empty board ──────────────────────────────────

    #[test]
    fn empty_root_returns_empty_board() {
        let (_tmp, root) = make_root();
        let board = classify_board(&root).expect("board should not fail on empty root");
        assert!(board.is_empty());
        assert_eq!(board.total(), 0);
    }

    // ── Test: WaitingForUser → NeedsAttention ─────────────────────────────────

    #[test]
    fn waiting_for_user_lands_in_needs_attention() {
        let (_tmp, root) = make_root();
        let id = create_wish(&root, default_params("awaiting approval")).unwrap();
        set_wish_status(&root, &id, WishStatus::WaitingForUser);

        let board = classify_board(&root).unwrap();
        assert_eq!(board.needs_attention.len(), 1);
        assert_eq!(board.working.len(), 0);
        assert_eq!(board.done.len(), 0);

        let entry = &board.needs_attention[0];
        assert_eq!(entry.id, id.as_str());
        assert_eq!(entry.column, BoardColumn::NeedsAttention);
        assert_eq!(
            entry.attention_reason,
            Some(AttentionReason::WaitingForUser)
        );
    }

    // ── Test: GateFailed event → NeedsAttention ───────────────────────────────

    #[test]
    fn gate_failed_event_lands_in_needs_attention() {
        let (_tmp, root) = make_root();
        let id = create_wish(&root, default_params("gate test")).unwrap();
        // Keep wish status as Active (not waiting).
        set_wish_status(&root, &id, WishStatus::Active);

        // Write a GateFailed event to the workflow event log.
        make_workflow_dir(&root, &id, &wf1());
        let log_path = root.workflow_events_jsonl(&id, &wf1());
        append_event(
            &log_path,
            &Event::with_ts(
                "2026-12-26T10:00:00Z",
                EventKind::GateFailed {
                    wish_id: id.clone(),
                    workflow_id: wf1(),
                    gate: "verify".to_owned(),
                    reason: "tests failed: 3 failures".to_owned(),
                },
            ),
        )
        .unwrap();

        let board = classify_board(&root).unwrap();
        assert_eq!(
            board.needs_attention.len(),
            1,
            "should be in NeedsAttention"
        );

        let entry = &board.needs_attention[0];
        assert_eq!(entry.column, BoardColumn::NeedsAttention);
        match &entry.attention_reason {
            Some(AttentionReason::GateFailed { gate, reason }) => {
                assert_eq!(gate, "verify");
                assert!(reason.contains("tests failed"));
            }
            other => panic!("unexpected reason: {other:?}"),
        }
    }

    // ── Test: a completed wish wins over an earlier unresolved gate failure ───

    #[test]
    fn completed_wish_with_prior_gate_failure_is_done() {
        let (_tmp, root) = make_root();
        let id = create_wish(&root, default_params("accepted over failed gate")).unwrap();

        // An earlier verify gate failed and was never resolved by a GatePassed…
        make_workflow_dir(&root, &id, &wf1());
        let log_path = root.workflow_events_jsonl(&id, &wf1());
        append_event(
            &log_path,
            &Event::with_ts(
                "2026-12-26T10:00:00Z",
                EventKind::GateFailed {
                    wish_id: id.clone(),
                    workflow_id: wf1(),
                    gate: "verify".to_owned(),
                    reason: "tests failed".to_owned(),
                },
            ),
        )
        .unwrap();

        // …but the human inspected the result and accepted it, completing the wish.
        set_wish_status(&root, &id, WishStatus::Completed);

        let board = classify_board(&root).unwrap();
        assert_eq!(board.done.len(), 1, "completed wish must be Done");
        assert!(
            board.needs_attention.is_empty(),
            "a completed wish must not linger in NeedsAttention"
        );
        assert_eq!(board.done[0].column, BoardColumn::Done);
    }

    // ── Test: GateFailed then GatePassed → resolved, no longer NeedsAttention ─

    #[test]
    fn gate_failed_resolved_by_gate_passed() {
        let (_tmp, root) = make_root();
        let id = create_wish(&root, default_params("gate resolved")).unwrap();
        set_wish_status(&root, &id, WishStatus::Active);

        make_workflow_dir(&root, &id, &wf1());
        let log_path = root.workflow_events_jsonl(&id, &wf1());

        append_event(
            &log_path,
            &Event::with_ts(
                "2026-12-26T10:00:00Z",
                EventKind::GateFailed {
                    wish_id: id.clone(),
                    workflow_id: wf1(),
                    gate: "lint".to_owned(),
                    reason: "clippy found issues".to_owned(),
                },
            ),
        )
        .unwrap();
        // Workflow transitions to running.
        append_event(
            &log_path,
            &Event::with_ts(
                "2026-12-26T10:01:00Z",
                EventKind::GatePassed {
                    wish_id: id.clone(),
                    workflow_id: wf1(),
                    gate: "lint".to_owned(),
                },
            ),
        )
        .unwrap();
        // Also record a running execution so it falls into Working.
        append_event(
            &log_path,
            &Event::with_ts(
                "2026-12-26T10:02:00Z",
                EventKind::WorkflowExecutionChanged {
                    wish_id: id.clone(),
                    workflow_id: wf1(),
                    payload: WorkflowExecutionChangedPayload {
                        from: WorkflowExecution::Queued,
                        to: WorkflowExecution::Running,
                    },
                },
            ),
        )
        .unwrap();

        let board = classify_board(&root).unwrap();
        // Gate was resolved → not in NeedsAttention.
        assert_eq!(
            board.needs_attention.len(),
            0,
            "gate was resolved; should not be in NeedsAttention"
        );
        assert_eq!(board.working.len(), 1);
    }

    // ── Test: active running workflow → Working ───────────────────────────────

    #[test]
    fn active_running_workflow_lands_in_working() {
        let (_tmp, root) = make_root();
        let id = create_wish(&root, default_params("running work")).unwrap();
        set_wish_status(&root, &id, WishStatus::Active);

        make_workflow_dir(&root, &id, &wf1());
        let log_path = root.workflow_events_jsonl(&id, &wf1());

        append_event(
            &log_path,
            &Event::with_ts(
                "2026-12-26T10:00:00Z",
                EventKind::WorkflowExecutionChanged {
                    wish_id: id.clone(),
                    workflow_id: wf1(),
                    payload: WorkflowExecutionChangedPayload {
                        from: WorkflowExecution::Queued,
                        to: WorkflowExecution::Running,
                    },
                },
            ),
        )
        .unwrap();
        append_event(
            &log_path,
            &Event::with_ts(
                "2026-12-26T10:01:00Z",
                EventKind::WorkflowStageChanged {
                    wish_id: id.clone(),
                    workflow_id: wf1(),
                    payload: WorkflowStageChangedPayload {
                        from: WorkflowStage::Capture,
                        to: WorkflowStage::Implementation,
                    },
                },
            ),
        )
        .unwrap();

        let board = classify_board(&root).unwrap();
        assert_eq!(board.working.len(), 1);
        assert_eq!(board.needs_attention.len(), 0);
        assert_eq!(board.done.len(), 0);

        let entry = &board.working[0];
        assert_eq!(entry.workflow_stage, Some(WorkflowStage::Implementation));
        assert!(entry.attention_reason.is_none());
    }

    // ── Test: completed wish → Done ───────────────────────────────────────────

    #[test]
    fn completed_wish_lands_in_done() {
        let (_tmp, root) = make_root();
        let id = create_wish(&root, default_params("done wish")).unwrap();
        set_wish_status(&root, &id, WishStatus::Completed);

        let board = classify_board(&root).unwrap();
        assert_eq!(board.done.len(), 1);
        assert_eq!(board.needs_attention.len(), 0);
        assert_eq!(board.working.len(), 0);
    }

    // ── Test: cancelled wish → Done ───────────────────────────────────────────

    #[test]
    fn cancelled_wish_lands_in_done() {
        let (_tmp, root) = make_root();
        let id = create_wish(&root, default_params("cancelled wish")).unwrap();
        set_wish_status(&root, &id, WishStatus::Cancelled);

        let board = classify_board(&root).unwrap();
        assert_eq!(board.done.len(), 1);
        assert_eq!(board.needs_attention.len(), 0);
    }

    // ── Test: counts add up and no wish is in two columns ─────────────────────

    #[test]
    fn counts_add_up_and_every_wish_in_exactly_one_column() {
        let (_tmp, root) = make_root();

        // Create four wishes in different states.
        let id_waiting = create_wish(&root, default_params("waiting")).unwrap();
        let id_running = create_wish(&root, default_params("running")).unwrap();
        let id_done = create_wish(&root, default_params("done")).unwrap();
        let id_cancelled = create_wish(&root, default_params("cancelled")).unwrap();

        set_wish_status(&root, &id_waiting, WishStatus::WaitingForUser);
        set_wish_status(&root, &id_running, WishStatus::Active);
        set_wish_status(&root, &id_done, WishStatus::Completed);
        set_wish_status(&root, &id_cancelled, WishStatus::Cancelled);

        let board = classify_board(&root).unwrap();
        assert_eq!(board.total(), 4, "every wish must appear");

        // Collect all ids across columns and check for uniqueness.
        let mut all_ids: Vec<String> = board
            .needs_attention
            .iter()
            .chain(board.working.iter())
            .chain(board.done.iter())
            .map(|e| e.id.clone())
            .collect();
        all_ids.sort();
        all_ids.dedup();
        assert_eq!(all_ids.len(), 4, "each wish should appear exactly once");

        // Verify specific placements.
        assert!(
            board
                .needs_attention
                .iter()
                .any(|e| e.id == id_waiting.as_str())
        );
        assert!(board.working.iter().any(|e| e.id == id_running.as_str()));
        assert!(board.done.iter().any(|e| e.id == id_done.as_str()));
        assert!(board.done.iter().any(|e| e.id == id_cancelled.as_str()));
    }

    // ── Test: corrupt snapshot does not crash and is NOT silently Done ─────────

    #[test]
    fn corrupt_snapshot_does_not_crash_and_is_not_silently_done() {
        let (_tmp, root) = make_root();

        // Create a valid wish so its directory exists.
        let id = create_wish(&root, default_params("corrupt")).unwrap();

        // Overwrite the snapshot with invalid YAML.
        let path = root.wish_yaml(&id);
        std::fs::write(&path, b"not: valid: yaml: [[[").unwrap();

        let board = classify_board(&root).unwrap();

        // The corrupt wish must NOT appear in Done (fail-safe).
        let in_done = board.done.iter().any(|e| e.id == id.as_str());
        assert!(!in_done, "corrupt wish must not be silently placed in Done");

        // It must appear in NeedsAttention.
        let in_attention = board.needs_attention.iter().any(|e| e.id == id.as_str());
        assert!(
            in_attention,
            "corrupt wish must be placed in NeedsAttention"
        );

        // The attention reason should indicate an unreadable state.
        let entry = board
            .needs_attention
            .iter()
            .find(|e| e.id == id.as_str())
            .unwrap();
        assert!(
            matches!(
                entry.attention_reason,
                Some(AttentionReason::UnreadableState { .. })
            ),
            "corrupt wish should have UnreadableState reason, got: {:?}",
            entry.attention_reason
        );
    }

    // ── Test: open wish (no workflow yet) → Working ───────────────────────────

    #[test]
    fn open_wish_with_no_workflow_lands_in_working() {
        let (_tmp, root) = make_root();
        let _id = create_wish(&root, default_params("brand new")).unwrap();

        let board = classify_board(&root).unwrap();
        assert_eq!(board.working.len(), 1);
        assert_eq!(board.needs_attention.len(), 0);
    }

    // ── Test: TaskWaiting event → NeedsAttention ─────────────────────────────

    #[test]
    fn task_waiting_event_lands_in_needs_attention() {
        let (_tmp, root) = make_root();
        let id = create_wish(&root, default_params("task waiting")).unwrap();
        set_wish_status(&root, &id, WishStatus::Active);

        make_workflow_dir(&root, &id, &wf1());
        let log_path = root.workflow_events_jsonl(&id, &wf1());

        // Emit a WorkflowCreated + TaskWaiting.
        append_event(
            &log_path,
            &Event::with_ts(
                "2026-12-26T10:00:00Z",
                EventKind::WorkflowCreated {
                    wish_id: id.clone(),
                    workflow_id: wf1(),
                },
            ),
        )
        .unwrap();
        append_event(
            &log_path,
            &Event::with_ts(
                "2026-12-26T10:01:00Z",
                EventKind::TaskWaiting {
                    wish_id: id.clone(),
                    workflow_id: wf1(),
                    task_id: crate::domain::TaskId::from_number(1),
                    reason: "needs your input on spec ambiguity".to_owned(),
                },
            ),
        )
        .unwrap();

        let board = classify_board(&root).unwrap();
        assert_eq!(
            board.needs_attention.len(),
            1,
            "task waiting should trigger NeedsAttention"
        );
        match &board.needs_attention[0].attention_reason {
            Some(AttentionReason::TaskWaiting { reason }) => {
                assert!(reason.contains("spec ambiguity"));
            }
            other => panic!("unexpected reason: {other:?}"),
        }
    }
}
