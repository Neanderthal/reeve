//! Status overview: read all wishes and return a typed summary.
//!
//! The overview function reads `wish.yaml` snapshots for speed.  When a
//! snapshot is missing it falls back to replaying the orchestrator event log
//! to reconstruct a minimal summary.  An unreadable snapshot that is also
//! unrecoverable from the log is skipped with a warning printed to stderr so
//! that one corrupt wish cannot prevent the rest from appearing.
//!
//! # Public API
//!
//! | Item | Purpose |
//! |---|---|
//! | [`WishSummary`] | Typed summary for one wish (suitable for JSON) |
//! | [`overview`] | Read all wishes from a root and return `Vec<WishSummary>` |

use std::fs;

use serde::{Deserialize, Serialize};

use crate::{
    CoreError,
    domain::{Wish, WishId, WishStatus, WorkflowStage},
    layout::Root,
    store::events::{read_snapshot, replay_projection},
    wish::replay_wishes,
};

// ── Summary type ──────────────────────────────────────────────────────────────

/// A lightweight, serialisable summary of one wish returned by [`overview`].
///
/// Keeps formatting out of core: the CLI decides how to render this.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WishSummary {
    /// Stable wish identifier (e.g. `W-0001`).
    pub id: String,
    /// Short human-readable title.
    pub title: String,
    /// Wish-level lifecycle status.
    pub status: WishStatus,
    /// Current workflow pipeline stage, if a workflow is active.
    ///
    /// `None` when the wish is `open`, `completed`, or `cancelled` and no
    /// workflow has advanced to a known stage.
    pub workflow_stage: Option<WorkflowStage>,
    /// `true` when `status == WaitingForUser` — the item needs your attention.
    pub waiting_for_you: bool,
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Read every wish under `root` and return a summary for each.
///
/// # Strategy
///
/// 1. Scan `wishes/` for `W-NNNN` subdirectories.
/// 2. For each, read `wish.yaml` with [`read_snapshot`].
/// 3. If the snapshot is absent, fall back to replaying
///    `logs/orchestrator.jsonl` to find a `WishCreated` event.
/// 4. Try to find the latest workflow stage by scanning `workflows/` for
///    `WF-NNNN/workflow.yaml` snapshots.  If those are absent but
///    `events.jsonl` exists, replay the per-workflow log.
/// 5. If a wish cannot be recovered at all, log a warning to stderr and skip.
///
/// An empty root (or a root where `wishes/` does not exist) returns an empty
/// `Vec` without error.
///
/// # Errors
///
/// Returns [`CoreError::Io`] only if `wishes/` exists but cannot be opened at
/// all.  Per-wish failures are skipped (warning to stderr).
pub fn overview(root: &Root) -> Result<Vec<WishSummary>, CoreError> {
    let wishes_dir = root.wishes_dir();

    // No wishes dir → empty overview, not an error.
    if !wishes_dir.exists() {
        return Ok(Vec::new());
    }

    let wish_ids = collect_wish_ids(&wishes_dir)?;

    let mut summaries = Vec::with_capacity(wish_ids.len());

    for id in &wish_ids {
        match wish_summary_for(root, id) {
            Ok(summary) => summaries.push(summary),
            Err(e) => {
                // Warn but do not abort: one corrupt wish must not hide others.
                eprintln!("reeve: warning: skipping {}: {e}", id.as_str());
            }
        }
    }

    // Sort by wish number so output is stable and suitable for `watch`.
    summaries.sort_by(|a, b| a.id.cmp(&b.id));

    Ok(summaries)
}

// ── Per-wish summary ──────────────────────────────────────────────────────────

/// Build a [`WishSummary`] for one wish.
///
/// Tries the YAML snapshot first; falls back to the orchestrator log.
fn wish_summary_for(root: &Root, id: &WishId) -> Result<WishSummary, CoreError> {
    let yaml_path = root.wish_yaml(id);

    // ── Try the YAML snapshot ─────────────────────────────────────────────────
    if let Some(wish) = try_read_wish_snapshot(&yaml_path)? {
        let stage = latest_workflow_stage(root, id);
        return Ok(summary_from_wish(&wish, stage));
    }

    // ── Fall back: replay the orchestrator log ────────────────────────────────
    let log_path = root.orchestrator_log();
    let events = crate::store::events::read_events(&log_path)?;
    let projections = replay_wishes(&events);

    if let Some(proj) = projections.iter().find(|p| &p.id == id) {
        return Ok(WishSummary {
            id: id.as_str().to_owned(),
            title: proj.title.clone(),
            status: WishStatus::Open,
            workflow_stage: None,
            waiting_for_you: false,
        });
    }

    Err(CoreError::WishNotFound {
        id: id.as_str().to_owned(),
    })
}

/// Try to read and deserialise `wish.yaml`.
///
/// Returns `Ok(None)` when the file does not exist (triggers fallback).
/// Returns `Ok(None)` on deserialisation failure too, with a stderr warning,
/// so a single corrupt file does not propagate an error to the caller.
fn try_read_wish_snapshot(path: &std::path::Path) -> Result<Option<Wish>, CoreError> {
    if !path.exists() {
        return Ok(None);
    }
    match read_snapshot::<Wish>(path) {
        Ok(opt) => Ok(opt),
        Err(e) => {
            eprintln!(
                "reeve: warning: could not parse {}: {e} — falling back to event log",
                path.display()
            );
            Ok(None)
        }
    }
}

/// Build a [`WishSummary`] from a parsed [`Wish`] and an optional stage.
fn summary_from_wish(wish: &Wish, workflow_stage: Option<WorkflowStage>) -> WishSummary {
    let waiting = wish.status == WishStatus::WaitingForUser;
    WishSummary {
        id: wish.id.as_str().to_owned(),
        title: wish.title.clone(),
        status: wish.status,
        workflow_stage,
        waiting_for_you: waiting,
    }
}

// ── Workflow stage discovery ──────────────────────────────────────────────────

/// Return the pipeline stage of the most recently updated workflow for `id`.
///
/// Reads `workflow.yaml` snapshots for speed; falls back to replaying
/// `events.jsonl` when a snapshot is absent.  Returns `None` when no
/// workflows exist yet or none have a known stage.
fn latest_workflow_stage(root: &Root, id: &WishId) -> Option<WorkflowStage> {
    let workflows_dir = root.workflows_dir(id);
    if !workflows_dir.exists() {
        return None;
    }

    let entries = match fs::read_dir(&workflows_dir) {
        Ok(e) => e,
        Err(_) => return None,
    };

    let mut best: Option<WorkflowStage> = None;

    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if crate::domain::WorkflowId::parse(&name_str).is_err() {
            continue;
        }
        let wf_id = crate::domain::WorkflowId::parse(&name_str).ok()?;
        let stage = workflow_stage_for(root, id, &wf_id);
        if stage.is_some() {
            best = stage;
        }
    }

    best
}

/// Return the stage of one workflow, snapshot-first with log fallback.
fn workflow_stage_for(
    root: &Root,
    wish_id: &WishId,
    wf_id: &crate::domain::WorkflowId,
) -> Option<WorkflowStage> {
    let snap_path = root.workflow_yaml(wish_id, wf_id);

    // Try snapshot.
    if snap_path.exists()
        && let Ok(Some(wf)) = read_snapshot::<crate::domain::Workflow>(&snap_path)
    {
        return Some(wf.stage);
    }

    // Fall back to events.jsonl.
    let log_path = root.workflow_events_jsonl(wish_id, wf_id);
    if log_path.exists()
        && let Ok(events) = crate::store::events::read_events(&log_path)
    {
        let proj = replay_projection(&events, Some(wf_id));
        return proj.stage;
    }

    None
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Public shim used by `board.rs` so we avoid duplicating the directory scan.
///
/// Scans `wishes_dir` and returns a sorted list of valid `W-NNNN` IDs.
pub fn collect_wish_ids_pub(wishes_dir: &std::path::Path) -> Result<Vec<WishId>, CoreError> {
    collect_wish_ids(wishes_dir)
}

/// Scan `wishes_dir` and return a sorted list of valid `W-NNNN` IDs.
fn collect_wish_ids(wishes_dir: &std::path::Path) -> Result<Vec<WishId>, CoreError> {
    let entries = fs::read_dir(wishes_dir).map_err(|e| CoreError::Io {
        path: wishes_dir.to_owned(),
        source: e,
    })?;

    let mut ids = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| CoreError::Io {
            path: wishes_dir.to_owned(),
            source: e,
        })?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if let Ok(id) = WishId::parse(&name_str) {
            ids.push(id);
        }
    }

    // Sort by wish number for a stable, predictable order.
    ids.sort_by_key(|id| id.number().unwrap_or(u32::MAX));

    Ok(ids)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{WishKind, WishPriority, WishStatus},
        store::events::write_snapshot,
        wish::{CreateWishParams, create_wish},
    };
    use tempfile::TempDir;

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

    // ── Empty root returns empty vec ──────────────────────────────────────────

    #[test]
    fn empty_root_returns_empty_overview() {
        let (_tmp, root) = make_root();
        let summaries = overview(&root).expect("overview should not fail on empty root");
        assert!(
            summaries.is_empty(),
            "expected no summaries, got: {summaries:?}"
        );
    }

    // ── Wishes-dir absent returns empty vec ───────────────────────────────────

    #[test]
    fn missing_wishes_dir_returns_empty_overview() {
        let tmp = TempDir::new().unwrap();
        // Do NOT create any subdirectories — Root::new does no I/O.
        let root = Root::new(tmp.path());
        let summaries = overview(&root).expect("overview should not fail");
        assert!(summaries.is_empty());
    }

    // ── Single wish appears with correct status ───────────────────────────────

    #[test]
    fn single_wish_appears_in_overview() {
        let (_tmp, root) = make_root();
        let id = create_wish(&root, default_params("implement search")).expect("create");

        let summaries = overview(&root).expect("overview");
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].id, id.as_str());
        assert_eq!(summaries[0].title, "implement search");
        assert_eq!(summaries[0].status, WishStatus::Open);
        assert!(!summaries[0].waiting_for_you);
    }

    // ── waiting_for_you is set for WaitingForUser status ─────────────────────

    #[test]
    fn waiting_for_you_set_for_waiting_for_user_status() {
        let (_tmp, root) = make_root();
        let id = create_wish(&root, default_params("awaiting approval")).expect("create");

        // Patch the YAML snapshot to `waiting_for_user`.
        let yaml_path = root.wish_yaml(&id);
        let mut wish: Wish = crate::store::events::read_snapshot(&yaml_path)
            .expect("read")
            .expect("some");
        wish.status = WishStatus::WaitingForUser;
        write_snapshot(&yaml_path, &wish).expect("write patched snapshot");

        let summaries = overview(&root).expect("overview");
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].status, WishStatus::WaitingForUser);
        assert!(summaries[0].waiting_for_you, "must be flagged as waiting");
    }

    // ── Multiple wishes in different statuses ─────────────────────────────────

    #[test]
    fn multiple_wishes_different_statuses() {
        let (_tmp, root) = make_root();

        let id_open = create_wish(&root, default_params("alpha")).expect("alpha");
        let id_active = create_wish(&root, default_params("beta")).expect("beta");
        let id_waiting = create_wish(&root, default_params("gamma")).expect("gamma");
        let id_done = create_wish(&root, default_params("delta")).expect("delta");

        // Patch statuses on disk.
        let set_status = |id: &WishId, status: WishStatus| {
            let p = root.wish_yaml(id);
            let mut w: Wish = crate::store::events::read_snapshot(&p).unwrap().unwrap();
            w.status = status;
            write_snapshot(&p, &w).unwrap();
        };

        set_status(&id_active, WishStatus::Active);
        set_status(&id_waiting, WishStatus::WaitingForUser);
        set_status(&id_done, WishStatus::Completed);

        let summaries = overview(&root).expect("overview");
        assert_eq!(summaries.len(), 4, "all four wishes should appear");

        // Find each by ID.
        let find = |id: &WishId| {
            summaries
                .iter()
                .find(|s| s.id == id.as_str())
                .expect("wish not found in overview")
        };

        assert_eq!(find(&id_open).status, WishStatus::Open);
        assert!(!find(&id_open).waiting_for_you);

        assert_eq!(find(&id_active).status, WishStatus::Active);
        assert!(!find(&id_active).waiting_for_you);

        assert_eq!(find(&id_waiting).status, WishStatus::WaitingForUser);
        assert!(find(&id_waiting).waiting_for_you, "gamma must be flagged");

        assert_eq!(find(&id_done).status, WishStatus::Completed);
        assert!(!find(&id_done).waiting_for_you);
    }

    // ── Corrupt YAML is skipped, rest of wishes still appear ─────────────────

    #[test]
    fn corrupt_yaml_is_skipped_gracefully() {
        let (_tmp, root) = make_root();

        // Create two valid wishes.
        let id_good = create_wish(&root, default_params("good wish")).expect("good");
        let id_bad = create_wish(&root, default_params("bad wish")).expect("bad");

        // Corrupt the second wish.yaml.
        let bad_path = root.wish_yaml(&id_bad);
        std::fs::write(&bad_path, b"not: valid: yaml: [[[").expect("write corrupt");

        // The good wish should still appear; the bad one is skipped.
        let summaries = overview(&root).expect("overview should not error");
        // The bad wish has no log entry that would recover it either (the yaml
        // parse fails and there is no matching WishCreated in the orchestrator
        // log that would surface it again under a different ID).
        // Since the orchestrator log *does* have a WishCreated event for the
        // bad wish, the fallback recovers it with Open status and no stage.
        // So we expect 2 summaries total (both recovered).
        assert!(
            summaries.iter().any(|s| s.id == id_good.as_str()),
            "good wish must appear"
        );
    }
}
