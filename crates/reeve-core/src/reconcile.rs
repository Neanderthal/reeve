//! Reconcile engine: learn what a run did from the filesystem.
//!
//! This is the one path that reads a glue-launched run, a hand-run agent, and a
//! crashed or killed run **the same way** (ARCHITECTURE.md §9, principle 4). It
//! reconstructs what actually happened from durable facts:
//!
//! - the git commits a run made on top of where it started,
//! - the files it changed (added / modified / deleted),
//! - whether its worktree still has uncommitted work,
//! - the events the workflow log attributes to the run,
//! - and the process exit code (when there is one).
//!
//! # The fast path vs. the filesystem
//!
//! A CLI that returns a schema-validated result writes a `result.json` envelope
//! into the run directory. That is a **fast path layered on top of** the
//! filesystem truth, never a replacement for it
//! (`.claude/rules/io-and-processes.md`). The decision is made by
//! [`decide_result_source`]:
//!
//! - **Fast path** — taken only when `result.json` exists, parses, has
//!   `is_error == false`, **and** carries a non-null `structured_output`. The
//!   structured fields fill [`ReconciledRun::structured`], but the git/file
//!   facts are **still recorded** alongside.
//! - **Filesystem fallback** — taken when `result.json` is missing, unparseable,
//!   has `is_error == true`, or lacks `structured_output`. The run is then read
//!   purely from git + events + exit code. A hand-run agent and a crashed run
//!   are *always* this path: there is no envelope to trust.
//!
//! [`ReconciledRun::source`] records which path was taken.
//!
//! # Outcome derivation (the decision table)
//!
//! When there is no trustworthy structured result, the outcome follows
//! [`derive_outcome`] (ARCHITECTURE.md §12/§13):
//!
//! | exit code     | commits/changes | outcome                 | why |
//! |---------------|-----------------|-------------------------|-----|
//! | `Some(0)`     | any             | [`RunOutcome::Success`] | clean exit |
//! | `Some(n≠0)`   | any             | [`RunOutcome::Failed`]  | non-zero exit |
//! | `None`        | some            | [`RunOutcome::Killed`]  | killed mid-run; partial work read from git (§13) |
//! | `None`        | none            | [`RunOutcome::Killed`]  | killed, left nothing |
//!
//! A `None` exit code is the signature of a run the glue did not see finish: a
//! `SIGTERM`-killed run (no result recorded), a crashed process, or a hand-run
//! agent the glue never launched. Every one of those is [`RunOutcome::Killed`]
//! from the engine's point of view — "no clean result; read what landed on
//! disk" — and the partial commits and changed files are surfaced regardless.
//!
//! When the fast path is taken, the structured `status` maps to the outcome
//! instead (see [`outcome_from_structured`]), while the git facts are still
//! attached.
//!
//! # Usage
//!
//! ```no_run
//! use std::path::Path;
//! use reeve_core::domain::{RunId, WorkflowId};
//! use reeve_core::layout::Root;
//! use reeve_core::reconcile::{reconcile_run, ReconcileInput};
//!
//! let root = Root::new("/data/reeve");
//! let run = RunId::from_number(1);
//! let wf = WorkflowId::from_number(1);
//!
//! let run_dir = root.run_dir(&run);
//! let event_log = Path::new(
//!     "/data/reeve/wishes/W-0001/workflows/WF-0001/events.jsonl",
//! );
//!
//! // Inputs come from the run record: where it worked, what ref it branched
//! // from, its exit code (if the glue saw it exit), and where the log lives.
//! let input = ReconcileInput {
//!     worktree: Path::new("/data/reeve/workspaces/W-0001/WF-0001/T-004/repo"),
//!     base_ref: "main",
//!     exit_code: Some(0),
//!     run_dir: &run_dir,
//!     event_log,
//!     run_id: Some(run),
//!     workflow_id: Some(wf),
//! };
//!
//! let reconciled = reconcile_run(&input)?;
//! println!("outcome: {:?}", reconciled.outcome);
//! # Ok::<(), reeve_core::CoreError>(())
//! ```

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::{
    CoreError,
    domain::{RunId, RunOutcome, WorkflowId},
    git::{ChangedFile, Commit, Git},
    store::{Event, EventKind, read_events},
};

// ── Structured result (the fast-path payload) ───────────────────────────────

/// The schema-validated result a capable CLI returns, as it appears nested in
/// the `structured_output` field of the `result.json` envelope.
///
/// Mirrors the minimal shape in `docs/agent-contract.md` §3. Unknown fields are
/// ignored so a richer schema still parses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredResult {
    /// `completed`, `failed`, or `needs_input`.
    pub status: String,
    /// One-line human summary of what the run did.
    #[serde(default)]
    pub summary: String,
    /// Artifact IDs the run claims to have produced.
    #[serde(default)]
    pub artifacts: Vec<String>,
    /// Optional external link (e.g. a pull request URL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

/// The `result.json` envelope a CLI writes into the run directory.
///
/// Only the two fields the contract requires us to check are modelled:
/// `is_error` (the run's own error flag) and `structured_output` (the nested
/// schema result). Everything else in the envelope is ignored.
#[derive(Debug, Clone, Deserialize)]
struct ResultEnvelope {
    /// The CLI's own error flag. Defaults to `true` when absent, so a missing
    /// flag fails *closed* — an envelope that does not say it succeeded is not
    /// trusted (principle 10, fail toward the human).
    #[serde(default = "default_is_error")]
    is_error: bool,
    /// The nested schema-validated result, if the CLI produced one.
    #[serde(default)]
    structured_output: Option<StructuredResult>,
}

fn default_is_error() -> bool {
    true
}

// ── Result source ───────────────────────────────────────────────────────────

/// Which path produced the reconciled result.
///
/// Recorded on every [`ReconciledRun`] so callers (and the event log) can tell
/// whether the structured accelerator was used or the pure filesystem path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultSource {
    /// `result.json` existed, parsed, `is_error == false`, and carried a
    /// `structured_output`. The structured fields were used.
    StructuredOutput,
    /// Pure filesystem reconciliation — no trustworthy structured result.
    /// Carries the reason the fast path was not taken.
    FilesystemFallback { reason: FallbackReason },
}

/// Why the structured fast path was not taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackReason {
    /// No `result.json` in the run directory (hand-run agent, crash before
    /// write, or a CLI with no structured output).
    NoResultFile,
    /// `result.json` existed but could not be parsed as the expected envelope.
    Unparseable,
    /// The envelope's `is_error` flag was `true` (or absent → treated true).
    IsError,
    /// The envelope parsed and was not an error, but had no `structured_output`.
    NoStructuredOutput,
}

// ── Inputs ───────────────────────────────────────────────────────────────────

/// Everything the engine needs to reconcile one finished run.
///
/// Paths and the base ref are borrowed; the ids are owned (they are cheap
/// `String` wrappers, and owning them keeps call sites free of lifetime
/// juggling for the temporary ids a caller usually constructs on the spot).
/// The exit code is an `Option` because a killed or hand-run run may have none.
#[derive(Debug, Clone)]
pub struct ReconcileInput<'a> {
    /// The worktree the run operated in.
    pub worktree: &'a Path,
    /// The ref the run branched from (its starting point for the diff/log).
    pub base_ref: &'a str,
    /// The process exit code, or `None` if the glue did not see the run exit
    /// (killed, crashed, or hand-run).
    pub exit_code: Option<i32>,
    /// The run directory, which *may* contain `result.json`.
    pub run_dir: &'a Path,
    /// The workflow's event log (`events.jsonl`).
    pub event_log: &'a Path,
    /// The run this reconcile is for, used to filter the event log. `None`
    /// collects every run-attributable event in the log.
    pub run_id: Option<RunId>,
    /// The workflow whose events to consider. `None` accepts any workflow,
    /// which is correct for a per-workflow log.
    pub workflow_id: Option<WorkflowId>,
}

// ── Output ───────────────────────────────────────────────────────────────────

/// What a run actually did, reconciled from the filesystem.
///
/// The git facts (`head_sha`, `commits`, `changed_files`, `dirty`) and the
/// `events` are recorded on **every** reconcile, whichever path produced the
/// outcome. `structured` is `Some` only on the fast path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconciledRun {
    /// The worktree's current `HEAD` SHA after the run.
    pub head_sha: String,
    /// Commits the run made on top of `base_ref`, newest first.
    pub commits: Vec<Commit>,
    /// Files changed between `base_ref` and `HEAD`.
    pub changed_files: Vec<ChangedFile>,
    /// Whether the worktree still has uncommitted changes.
    pub dirty: bool,
    /// Events the log attributes to this run (and workflow).
    pub events: Vec<Event>,
    /// The process exit code, echoed through for the record.
    pub exit_code: Option<i32>,
    /// The derived outcome (ARCHITECTURE.md §12/§13).
    pub outcome: RunOutcome,
    /// Which path produced the result.
    pub source: ResultSource,
    /// The structured result, present only on the fast path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured: Option<StructuredResult>,
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Reconcile one finished run from git, the event log, the exit code, and
/// (optionally) a structured `result.json`.
///
/// This is the engine's single entry point. It always reads the git facts and
/// the attributed events; it then decides the outcome either from a trustworthy
/// structured result (fast path) or from the exit code + git state
/// (filesystem fallback).
///
/// # Errors
///
/// Returns [`CoreError::Git`] if a git command fails and [`CoreError::Io`] /
/// [`CoreError::EventLog`] if the event log cannot be read. A malformed
/// `result.json` is **not** an error — it is a fallback reason.
pub fn reconcile_run(input: &ReconcileInput<'_>) -> Result<ReconciledRun, CoreError> {
    // 1. Git facts — the truth channel, read unconditionally.
    let git = Git::new(input.worktree);
    let head_sha = git.head_sha()?;
    let commits = git.commits_since(input.base_ref)?;
    let changed_files = git.changed_files(input.base_ref)?;
    let dirty = git.is_dirty()?;

    // 2. Events the log attributes to this run.
    let events = attributed_events(
        input.event_log,
        input.run_id.as_ref(),
        input.workflow_id.as_ref(),
    )?;

    // 3. Fast path vs. fallback.
    let result_json_path = input.run_dir.join("result.json");
    let (source, structured) = decide_result_source(&result_json_path)?;

    // 4. Derive the outcome.
    let has_work = !commits.is_empty() || !changed_files.is_empty();
    let outcome = match &structured {
        Some(sr) => outcome_from_structured(sr, input.exit_code),
        None => derive_outcome(input.exit_code, has_work),
    };

    Ok(ReconciledRun {
        head_sha,
        commits,
        changed_files,
        dirty,
        events,
        exit_code: input.exit_code,
        outcome,
        source,
        structured,
    })
}

// ── Fast-path decision ────────────────────────────────────────────────────────

/// Decide whether to take the structured fast path, and if so extract the
/// structured result.
///
/// Reads `result.json` if present. The checks mirror the contract exactly:
/// the file must exist, parse, be `is_error == false`, and carry a
/// `structured_output`. Any miss is a [`ResultSource::FilesystemFallback`] with
/// the specific reason.
///
/// A missing file or a parse failure is **not** a [`CoreError`]: the whole point
/// of the engine is that a run with no (or a broken) envelope still reconciles.
/// Only an I/O error reading an existing, readable-in-principle file surfaces.
pub fn decide_result_source(
    result_json_path: &Path,
) -> Result<(ResultSource, Option<StructuredResult>), CoreError> {
    if !result_json_path.exists() {
        return Ok((
            ResultSource::FilesystemFallback {
                reason: FallbackReason::NoResultFile,
            },
            None,
        ));
    }

    let bytes = match std::fs::read(result_json_path) {
        Ok(b) => b,
        Err(source) => {
            return Err(CoreError::Io {
                path: result_json_path.to_owned(),
                source,
            });
        }
    };

    let envelope: ResultEnvelope = match serde_json::from_slice(&bytes) {
        Ok(e) => e,
        // Unparseable envelope → fall back to the filesystem, do not error.
        Err(_) => {
            return Ok((
                ResultSource::FilesystemFallback {
                    reason: FallbackReason::Unparseable,
                },
                None,
            ));
        }
    };

    if envelope.is_error {
        return Ok((
            ResultSource::FilesystemFallback {
                reason: FallbackReason::IsError,
            },
            None,
        ));
    }

    match envelope.structured_output {
        Some(sr) => Ok((ResultSource::StructuredOutput, Some(sr))),
        None => Ok((
            ResultSource::FilesystemFallback {
                reason: FallbackReason::NoStructuredOutput,
            },
            None,
        )),
    }
}

// ── Outcome derivation ────────────────────────────────────────────────────────

/// Derive the outcome from the exit code and whether any work exists, for the
/// pure-filesystem path.
///
/// See the module-level decision table. A `None` exit code is always
/// [`RunOutcome::Killed`] — the glue did not witness a clean exit, so the run is
/// treated as resultless and its partial work (if any) is read from git
/// (ARCHITECTURE.md §13). The `has_work` flag does not change the *outcome* for
/// a `None` exit (both arms are `Killed`); it is threaded through so the mapping
/// stays explicit and documented, and so a caller reading this function sees the
/// §12 "read partial work from git" rule is deliberate, not incidental.
pub fn derive_outcome(exit_code: Option<i32>, has_work: bool) -> RunOutcome {
    match exit_code {
        Some(0) => RunOutcome::Success,
        Some(_) => RunOutcome::Failed,
        None => {
            // Killed / crashed / hand-run: no clean result. Whether or not there
            // is partial work, the outcome is Killed; the partial commits and
            // changed files are surfaced on the ReconciledRun regardless.
            let _ = has_work;
            RunOutcome::Killed
        }
    }
}

/// Map a structured `status` to a [`RunOutcome`] on the fast path.
///
/// `completed` → [`RunOutcome::Success`]; `failed` → [`RunOutcome::Failed`];
/// `needs_input` → [`RunOutcome::Failed`] (the run did not finish its task, so
/// it is not a success; the glue routes `needs_input` through the Q&A protocol
/// separately — here it is simply "not a completed success").
///
/// Any unrecognised status falls back to the exit-code derivation so a
/// malformed-but-present status cannot silently claim success.
fn outcome_from_structured(result: &StructuredResult, exit_code: Option<i32>) -> RunOutcome {
    match result.status.as_str() {
        "completed" => RunOutcome::Success,
        "failed" | "needs_input" => RunOutcome::Failed,
        // Unknown status: do not trust it; derive from the exit code instead.
        _ => derive_outcome(exit_code, false),
    }
}

// ── Event attribution ─────────────────────────────────────────────────────────

/// Read the events the log attributes to `run_id` within `workflow_id`.
///
/// When `run_id` is `Some`, only events that name that run are returned (plus
/// nothing else — workflow/wish-level events without a run are excluded). When
/// `run_id` is `None`, every event whose workflow matches is returned, which is
/// the right default for a per-workflow log where the caller wants the full
/// picture.
///
/// A missing log is an empty list, not an error (the same convention as
/// [`read_events`]).
fn attributed_events(
    event_log: &Path,
    run_id: Option<&RunId>,
    workflow_id: Option<&WorkflowId>,
) -> Result<Vec<Event>, CoreError> {
    let all = read_events(event_log)?;
    Ok(all
        .into_iter()
        .filter(|ev| event_matches(&ev.kind, run_id, workflow_id))
        .collect())
}

/// Return true if an event should be attributed to the given run/workflow.
fn event_matches(
    kind: &EventKind,
    run_id: Option<&RunId>,
    workflow_id: Option<&WorkflowId>,
) -> bool {
    let (ev_wf, ev_run) = event_ids(kind);

    // Workflow filter: if set, the event must name the same workflow.
    if let Some(want_wf) = workflow_id
        && ev_wf != Some(want_wf)
    {
        return false;
    }

    // Run filter: if set, the event must name the same run. Events with no run
    // id are excluded when a specific run is requested.
    if let Some(want_run) = run_id {
        return ev_run == Some(want_run);
    }

    true
}

/// Extract the (workflow, run) ids an event carries, if any.
fn event_ids(kind: &EventKind) -> (Option<&WorkflowId>, Option<&RunId>) {
    match kind {
        EventKind::TaskStarted {
            workflow_id,
            run_id,
            ..
        }
        | EventKind::TaskCompleted {
            workflow_id,
            run_id,
            ..
        }
        | EventKind::TaskFailed {
            workflow_id,
            run_id,
            ..
        }
        | EventKind::RunStarted {
            workflow_id,
            run_id,
            ..
        }
        | EventKind::RunSucceeded {
            workflow_id,
            run_id,
            ..
        }
        | EventKind::RunFailed {
            workflow_id,
            run_id,
            ..
        }
        | EventKind::RunKilled {
            workflow_id,
            run_id,
            ..
        }
        | EventKind::ArtifactCreated {
            workflow_id,
            run_id,
            ..
        } => (Some(workflow_id), Some(run_id)),

        // Workflow-scoped events that carry no run id.
        EventKind::WorkflowCreated { workflow_id, .. }
        | EventKind::WorkflowStageChanged { workflow_id, .. }
        | EventKind::WorkflowExecutionChanged { workflow_id, .. }
        | EventKind::WorkflowFinished { workflow_id, .. }
        | EventKind::TaskCreated { workflow_id, .. }
        | EventKind::TaskReady { workflow_id, .. }
        | EventKind::TaskWaiting { workflow_id, .. }
        | EventKind::TaskCancelled { workflow_id, .. }
        | EventKind::TaskStatusChanged { workflow_id, .. }
        | EventKind::ArtifactApproved { workflow_id, .. }
        | EventKind::ArtifactRejected { workflow_id, .. }
        | EventKind::GatePassed { workflow_id, .. }
        | EventKind::GateFailed { workflow_id, .. }
        | EventKind::UserApproved { workflow_id, .. }
        | EventKind::UserRejected { workflow_id, .. }
        | EventKind::DecisionMade { workflow_id, .. } => (Some(workflow_id), None),

        // Wish-level events carry neither.
        EventKind::WishCreated { .. }
        | EventKind::WishStatusChanged { .. }
        | EventKind::WishCancelled { .. }
        | EventKind::WishCompleted { .. } => (None, None),
    }
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{TaskId, WishId};
    use crate::git::ChangeStatus;
    use crate::store::append_event;
    use std::fs;
    use std::path::Path;
    use std::process::Command;
    use tempfile::TempDir;

    // ── git setup helpers (real repos, not mocks) ─────────────────────────

    fn git_cmd(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("spawn git for test setup");
        assert!(
            out.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Init a repo with a throwaway identity and one base commit; return the
    /// repo path's tempdir and the base SHA.
    fn init_repo() -> (TempDir, String) {
        let dir = TempDir::new().expect("tempdir");
        let p = dir.path();
        git_cmd(p, &["init", "-q"]);
        git_cmd(p, &["config", "user.email", "test@reeve.invalid"]);
        git_cmd(p, &["config", "user.name", "Reeve Test"]);
        git_cmd(p, &["checkout", "-q", "-b", "main"]);
        fs::write(p.join("README.md"), "base\n").expect("write");
        git_cmd(p, &["add", "-A"]);
        git_cmd(p, &["commit", "-q", "-m", "base commit"]);
        let base = Git::new(p).head_sha().expect("base sha");
        (dir, base)
    }

    fn commit_file(dir: &Path, name: &str, content: &str, msg: &str) {
        fs::write(dir.join(name), content).expect("write");
        git_cmd(dir, &["add", "-A"]);
        git_cmd(dir, &["commit", "-q", "-m", msg]);
    }

    fn w1() -> WishId {
        WishId::from_number(1)
    }
    fn wf1() -> WorkflowId {
        WorkflowId::from_number(1)
    }
    fn t1() -> TaskId {
        TaskId::from_number(1)
    }
    fn run1() -> RunId {
        RunId::from_number(1)
    }
    fn run2() -> RunId {
        RunId::from_number(2)
    }

    /// Write a `result.json` into a run directory and return that directory.
    fn run_dir_with_result(json: &str) -> TempDir {
        let dir = TempDir::new().expect("run tempdir");
        fs::write(dir.path().join("result.json"), json).expect("write result.json");
        dir
    }

    fn empty_run_dir() -> TempDir {
        TempDir::new().expect("run tempdir")
    }

    fn input<'a>(
        worktree: &'a Path,
        base_ref: &'a str,
        exit_code: Option<i32>,
        run_dir: &'a Path,
        event_log: &'a Path,
        run_id: Option<RunId>,
    ) -> ReconcileInput<'a> {
        ReconcileInput {
            worktree,
            base_ref,
            exit_code,
            run_dir,
            event_log,
            run_id,
            workflow_id: None,
        }
    }

    // ── 1. Glue-launched run with a valid result.json (fast path) ─────────

    #[test]
    fn fast_path_uses_structured_result_and_still_records_git_facts() {
        let (repo, base) = init_repo();
        let p = repo.path();
        commit_file(p, "feature.rs", "fn main() {}\n", "implement feature");

        let envelope = r#"{
            "is_error": false,
            "structured_output": {
                "status": "completed",
                "summary": "Implemented the feature.",
                "artifacts": ["A-007"],
                "link": "https://example.invalid/pr/42"
            }
        }"#;
        let run_dir = run_dir_with_result(envelope);
        let log = empty_run_dir(); // reuse a tempdir for a log path
        let log_path = log.path().join("events.jsonl");

        let inp = input(p, &base, Some(0), run_dir.path(), &log_path, Some(run1()));
        let r = reconcile_run(&inp).expect("reconcile");

        // Fast path taken.
        assert_eq!(r.source, ResultSource::StructuredOutput);
        let sr = r.structured.as_ref().expect("structured present");
        assert_eq!(sr.status, "completed");
        assert_eq!(sr.summary, "Implemented the feature.");
        assert_eq!(sr.artifacts, vec!["A-007".to_owned()]);
        assert_eq!(r.outcome, RunOutcome::Success);

        // ...AND the git facts are still recorded.
        assert_eq!(r.commits.len(), 1, "the one feature commit");
        assert_eq!(r.commits[0].subject, "implement feature");
        assert_eq!(
            r.changed_files,
            vec![ChangedFile {
                path: "feature.rs".to_owned(),
                status: ChangeStatus::Added,
            }]
        );
        assert!(!r.dirty);
        assert_eq!(r.head_sha.len(), 40);
    }

    // ── 2. Missing result.json → pure filesystem reconciliation ───────────

    #[test]
    fn missing_result_json_falls_back_outcome_from_exit_code() {
        let (repo, base) = init_repo();
        let p = repo.path();
        commit_file(p, "a.rs", "x\n", "add a");

        let run_dir = empty_run_dir(); // no result.json
        let log = empty_run_dir();
        let log_path = log.path().join("events.jsonl");

        // Exit 0 → Success, read purely from filesystem.
        let inp = input(p, &base, Some(0), run_dir.path(), &log_path, Some(run1()));
        let r = reconcile_run(&inp).expect("reconcile");
        assert_eq!(
            r.source,
            ResultSource::FilesystemFallback {
                reason: FallbackReason::NoResultFile
            }
        );
        assert!(r.structured.is_none());
        assert_eq!(r.outcome, RunOutcome::Success);
        assert_eq!(r.commits.len(), 1);

        // Non-zero exit → Failed, same filesystem path.
        let inp_fail = input(p, &base, Some(2), run_dir.path(), &log_path, Some(run1()));
        let r_fail = reconcile_run(&inp_fail).expect("reconcile");
        assert_eq!(r_fail.outcome, RunOutcome::Failed);
        // The git facts are identical regardless of outcome.
        assert_eq!(r_fail.commits.len(), 1);
    }

    // ── 3a. result.json with is_error: true → fallback ────────────────────

    #[test]
    fn is_error_true_falls_back_to_filesystem() {
        let (repo, base) = init_repo();
        let p = repo.path();
        commit_file(p, "a.rs", "x\n", "add a");

        let envelope = r#"{
            "is_error": true,
            "structured_output": {"status": "completed", "summary": "lies"}
        }"#;
        let run_dir = run_dir_with_result(envelope);
        let log = empty_run_dir();
        let log_path = log.path().join("events.jsonl");

        let inp = input(p, &base, Some(0), run_dir.path(), &log_path, Some(run1()));
        let r = reconcile_run(&inp).expect("reconcile");

        assert_eq!(
            r.source,
            ResultSource::FilesystemFallback {
                reason: FallbackReason::IsError
            }
        );
        assert!(
            r.structured.is_none(),
            "an is_error envelope's structured_output must not be trusted"
        );
        // Outcome derives from exit code (0 → Success), not the envelope.
        assert_eq!(r.outcome, RunOutcome::Success);
    }

    // ── 3b. result.json with no structured_output → fallback ──────────────

    #[test]
    fn no_structured_output_falls_back_to_filesystem() {
        let (repo, base) = init_repo();
        let p = repo.path();
        commit_file(p, "a.rs", "x\n", "add a");

        let envelope = r#"{"is_error": false}"#;
        let run_dir = run_dir_with_result(envelope);
        let log = empty_run_dir();
        let log_path = log.path().join("events.jsonl");

        let inp = input(p, &base, Some(1), run_dir.path(), &log_path, Some(run1()));
        let r = reconcile_run(&inp).expect("reconcile");

        assert_eq!(
            r.source,
            ResultSource::FilesystemFallback {
                reason: FallbackReason::NoStructuredOutput
            }
        );
        assert_eq!(r.outcome, RunOutcome::Failed, "exit 1 → Failed");
    }

    // ── 3c. unparseable result.json → fallback ────────────────────────────

    #[test]
    fn unparseable_result_json_falls_back_to_filesystem() {
        let (repo, base) = init_repo();
        let p = repo.path();
        commit_file(p, "a.rs", "x\n", "add a");

        let run_dir = run_dir_with_result("this is { not valid json");
        let log = empty_run_dir();
        let log_path = log.path().join("events.jsonl");

        let inp = input(p, &base, Some(0), run_dir.path(), &log_path, Some(run1()));
        let r = reconcile_run(&inp).expect("reconcile must not error on bad json");

        assert_eq!(
            r.source,
            ResultSource::FilesystemFallback {
                reason: FallbackReason::Unparseable
            }
        );
        assert_eq!(r.outcome, RunOutcome::Success);
    }

    // ── 4. Crashed / killed run: commits, no exit code, no result.json ────

    #[test]
    fn killed_run_surfaces_partial_work_from_git() {
        let (repo, base) = init_repo();
        let p = repo.path();
        // Partial work landed as commits before the kill.
        commit_file(p, "partial1.rs", "half\n", "wip: partial one");
        commit_file(p, "partial2.rs", "more\n", "wip: partial two");
        // Plus some uncommitted work in the tree at the moment of the kill.
        fs::write(p.join("uncommitted.rs"), "dirty\n").expect("write");

        let run_dir = empty_run_dir(); // no result.json: nothing was written
        let log = empty_run_dir();
        let log_path = log.path().join("events.jsonl");

        // No exit code: SIGTERM left the turn unfinished (ARCHITECTURE.md §13).
        let inp = input(p, &base, None, run_dir.path(), &log_path, Some(run1()));
        let r = reconcile_run(&inp).expect("reconcile");

        assert_eq!(r.outcome, RunOutcome::Killed, "no exit code → Killed");
        assert_eq!(
            r.source,
            ResultSource::FilesystemFallback {
                reason: FallbackReason::NoResultFile
            }
        );
        // The partial commits are surfaced.
        assert_eq!(r.commits.len(), 2, "both wip commits visible");
        assert_eq!(r.commits[0].subject, "wip: partial two");
        assert_eq!(r.commits[1].subject, "wip: partial one");
        // The committed changed files are surfaced.
        let mut paths: Vec<&str> = r.changed_files.iter().map(|c| c.path.as_str()).collect();
        paths.sort_unstable();
        assert_eq!(paths, vec!["partial1.rs", "partial2.rs"]);
        // The uncommitted work is flagged dirty.
        assert!(r.dirty, "uncommitted work must mark the tree dirty");
    }

    #[test]
    fn killed_run_with_no_work_is_killed_empty() {
        let (repo, base) = init_repo();
        let p = repo.path();
        // No commits, no changes since base.
        let run_dir = empty_run_dir();
        let log = empty_run_dir();
        let log_path = log.path().join("events.jsonl");

        let inp = input(p, &base, None, run_dir.path(), &log_path, Some(run1()));
        let r = reconcile_run(&inp).expect("reconcile");

        assert_eq!(r.outcome, RunOutcome::Killed);
        assert!(r.commits.is_empty());
        assert!(r.changed_files.is_empty());
        assert!(!r.dirty);
    }

    // ── 5. Hand-run agent: commits made directly, no glue involvement ─────

    #[test]
    fn hand_run_agent_reconciles_identically_from_git_and_events() {
        let (repo, base) = init_repo();
        let p = repo.path();
        // A human (or a hand-launched CLI) committed directly in the worktree.
        commit_file(p, "manual.rs", "by hand\n", "fix typo by hand");

        // There is no run directory the glue created; model that as an empty
        // dir with no result.json. There is still an event log the human (or a
        // later `reeve` invocation) can append to, but the glue launched no run
        // so there is no RunStarted — we reconcile with run_id = None, taking
        // whatever the workflow log holds.
        let run_dir = empty_run_dir();
        let log = empty_run_dir();
        let log_path = log.path().join("events.jsonl");
        // A hand-run still records that a task completed, attributed to a run
        // id the human chose. Prove those events come through with run_id=None.
        append_event(
            &log_path,
            &Event::with_ts(
                "2026-12-26T10:00:00Z",
                EventKind::TaskCompleted {
                    wish_id: w1(),
                    workflow_id: wf1(),
                    task_id: t1(),
                    run_id: run1(),
                },
            ),
        )
        .expect("append");

        // The glue did not launch this run → exactly the no-result.json path.
        // Exit code is None because the glue never saw a process.
        let inp = ReconcileInput {
            worktree: p,
            base_ref: &base,
            exit_code: None,
            run_dir: run_dir.path(),
            event_log: &log_path,
            run_id: None,
            workflow_id: Some(wf1()),
        };
        let r = reconcile_run(&inp).expect("reconcile");

        // Reconciled the same way as any other run: from git + events.
        assert_eq!(
            r.source,
            ResultSource::FilesystemFallback {
                reason: FallbackReason::NoResultFile
            }
        );
        assert_eq!(r.outcome, RunOutcome::Killed, "no exit code recorded");
        assert_eq!(r.commits.len(), 1);
        assert_eq!(r.commits[0].subject, "fix typo by hand");
        assert_eq!(
            r.changed_files,
            vec![ChangedFile {
                path: "manual.rs".to_owned(),
                status: ChangeStatus::Added,
            }]
        );
        // The event the human left is attributed to the workflow.
        assert_eq!(r.events.len(), 1);
        assert!(matches!(r.events[0].kind, EventKind::TaskCompleted { .. }));
    }

    // ── Event attribution filters by run ──────────────────────────────────

    #[test]
    fn events_are_filtered_to_the_requested_run() {
        let (repo, base) = init_repo();
        let p = repo.path();

        let run_dir = empty_run_dir();
        let log = empty_run_dir();
        let log_path = log.path().join("events.jsonl");

        // Two runs' events interleaved, plus a workflow-level event with no run.
        append_event(
            &log_path,
            &Event::with_ts(
                "T1",
                EventKind::RunStarted {
                    wish_id: w1(),
                    workflow_id: wf1(),
                    task_id: t1(),
                    run_id: run1(),
                    agent_profile: "developer".to_owned(),
                },
            ),
        )
        .unwrap();
        append_event(
            &log_path,
            &Event::with_ts(
                "T2",
                EventKind::RunStarted {
                    wish_id: w1(),
                    workflow_id: wf1(),
                    task_id: t1(),
                    run_id: run2(),
                    agent_profile: "developer".to_owned(),
                },
            ),
        )
        .unwrap();
        append_event(
            &log_path,
            &Event::with_ts(
                "T3",
                EventKind::GatePassed {
                    wish_id: w1(),
                    workflow_id: wf1(),
                    gate: "spec".to_owned(),
                },
            ),
        )
        .unwrap();

        // Only run1's event comes through.
        let inp = input(p, &base, Some(0), run_dir.path(), &log_path, Some(run1()));
        let r = reconcile_run(&inp).expect("reconcile");
        assert_eq!(r.events.len(), 1);
        match &r.events[0].kind {
            EventKind::RunStarted { run_id, .. } => assert_eq!(run_id, &run1()),
            other => panic!("unexpected: {other:?}"),
        }
    }

    // ── Git command failure surfaces as a typed error, not a panic ────────

    #[test]
    fn git_failure_is_a_typed_error() {
        // A worktree that is not a git repo makes rev-parse fail non-zero.
        let not_a_repo = TempDir::new().expect("tempdir");
        let run_dir = empty_run_dir();
        let log = empty_run_dir();
        let log_path = log.path().join("events.jsonl");

        let inp = input(
            not_a_repo.path(),
            "main",
            Some(0),
            run_dir.path(),
            &log_path,
            Some(run1()),
        );
        let err = reconcile_run(&inp).expect_err("non-repo must error");
        match err {
            CoreError::Git { .. } => {}
            other => panic!("expected CoreError::Git, got: {other:?}"),
        }
    }

    // ── Pure-function decision tables ─────────────────────────────────────

    #[test]
    fn derive_outcome_decision_table() {
        assert_eq!(derive_outcome(Some(0), true), RunOutcome::Success);
        assert_eq!(derive_outcome(Some(0), false), RunOutcome::Success);
        assert_eq!(derive_outcome(Some(1), true), RunOutcome::Failed);
        assert_eq!(derive_outcome(Some(-1), false), RunOutcome::Failed);
        assert_eq!(derive_outcome(None, true), RunOutcome::Killed);
        assert_eq!(derive_outcome(None, false), RunOutcome::Killed);
    }

    #[test]
    fn structured_status_mapping() {
        let mk = |status: &str| StructuredResult {
            status: status.to_owned(),
            summary: String::new(),
            artifacts: vec![],
            link: None,
        };
        assert_eq!(
            outcome_from_structured(&mk("completed"), Some(0)),
            RunOutcome::Success
        );
        assert_eq!(
            outcome_from_structured(&mk("failed"), Some(0)),
            RunOutcome::Failed
        );
        assert_eq!(
            outcome_from_structured(&mk("needs_input"), Some(0)),
            RunOutcome::Failed
        );
        // Unknown status defers to the exit code.
        assert_eq!(
            outcome_from_structured(&mk("weird"), Some(0)),
            RunOutcome::Success
        );
        assert_eq!(
            outcome_from_structured(&mk("weird"), None),
            RunOutcome::Killed
        );
    }

    #[test]
    fn decide_result_source_variants() {
        // Missing file.
        let dir = empty_run_dir();
        let (src, sr) = decide_result_source(&dir.path().join("result.json")).expect("no error");
        assert_eq!(
            src,
            ResultSource::FilesystemFallback {
                reason: FallbackReason::NoResultFile
            }
        );
        assert!(sr.is_none());

        // A valid fast-path envelope.
        let ok = run_dir_with_result(
            r#"{"is_error": false, "structured_output": {"status": "completed"}}"#,
        );
        let (src, sr) = decide_result_source(&ok.path().join("result.json")).expect("no error");
        assert_eq!(src, ResultSource::StructuredOutput);
        assert_eq!(sr.expect("some").status, "completed");
    }

    #[test]
    fn reconciled_run_serializes() {
        // The reconciled summary must be serializable (for a debug command /
        // event payload). Round-trip a representative value through JSON.
        let r = ReconciledRun {
            head_sha: "a".repeat(40),
            commits: vec![Commit {
                sha: "b".repeat(40),
                subject: "s".to_owned(),
            }],
            changed_files: vec![ChangedFile {
                path: "f.rs".to_owned(),
                status: ChangeStatus::Modified,
            }],
            dirty: false,
            events: vec![],
            exit_code: Some(0),
            outcome: RunOutcome::Success,
            source: ResultSource::StructuredOutput,
            structured: Some(StructuredResult {
                status: "completed".to_owned(),
                summary: "ok".to_owned(),
                artifacts: vec![],
                link: None,
            }),
        };
        let json = serde_json::to_string(&r).expect("serialize");
        assert!(json.contains("\"outcome\":\"success\""));
    }
}
