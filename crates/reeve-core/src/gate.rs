//! Quality-gate mechanism: deterministic checks + fail-toward-human.
//!
//! # Design (ARCHITECTURE.md §6, §10; docs/verification-and-evaluation.md §10)
//!
//! Every transition between workflow stages carries a gate. A gate is a
//! deterministic check: either a command that must exit 0, or a structural
//! invariant over the repository (e.g. "work is present"). The gate runner
//! evaluates the check and emits one of three outcomes:
//!
//! - **Pass** – the check succeeded; the workflow may continue.
//! - **Fail** – the check failed for a known, stated reason; stop and surface
//!   to the user (principle 10: fail toward the human).
//! - **Uncertain** – the check could not reach a verdict; the safe default is
//!   to stop and ask the user, never to auto-proceed.
//!
//! # M2 scope
//!
//! In M2 there is **no model in the control flow**. `Uncertain` and `Fail`
//! both set `proceed = false` and `needs_user = true`/`true`. The model tier
//! (`decide`) is M3.
//!
//! # State-hole invariant
//!
//! Every gate evaluation emits an event (docs/verification-and-evaluation.md §2).
//! A `GatePassed` event is emitted on Pass; a `GateFailed` event on Fail or
//! Uncertain. `Uncertain` never emits a "passed" event.
//!
//! # Deterministic checks
//!
//! Two building blocks are provided:
//!
//! | Check | Description |
//! |---|---|
//! | [`CheckKind::Command`] | Run a command vector; exit 0 → Pass, non-zero → Fail |
//! | [`CheckKind::DiffNonEmpty`] | `git diff <base>..HEAD` is non-empty → Pass, empty → Uncertain |
//!
//! The command check is intentionally generic: the short-loop verify step
//! (tests, linters, type-checkers) is composed from multiple `Command` gates,
//! one per tool.  Argv lists, never `sh -c`.
//!
//! # Human-approval helpers
//!
//! [`record_user_approved`] and [`record_user_rejected`] append the
//! corresponding `UserApproved` / `UserRejected` events (the "you at the key
//! points" part of ARCHITECTURE.md §6). They do not build a UI; they just
//! record the decision once you have obtained it by other means.

use std::{
    path::Path,
    process::{Command, Stdio},
};

use crate::{
    CoreError,
    domain::{WishId, WorkflowId},
    store::events::{Event, EventKind, append_event},
};

// ── Outcome types ─────────────────────────────────────────────────────────────

/// The result of evaluating a deterministic gate check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateOutcome {
    /// The check passed; the workflow may proceed.
    Pass,
    /// The check failed for a stated reason; stop and surface to the user.
    Fail {
        /// Human-readable reason for the failure (e.g. captured stderr tail).
        reason: String,
    },
    /// The check could not reach a verdict; the safe default is to stop and ask.
    ///
    /// Example: `git diff` produced no output but we cannot confirm the state
    /// is intentionally empty vs. something going wrong upstream.
    Uncertain {
        /// Human-readable explanation of why the outcome is uncertain.
        reason: String,
    },
}

impl GateOutcome {
    /// Return `true` only for [`GateOutcome::Pass`].
    pub fn is_pass(&self) -> bool {
        matches!(self, GateOutcome::Pass)
    }

    /// Return the reason string for `Fail` or `Uncertain`, or `None` for `Pass`.
    pub fn reason(&self) -> Option<&str> {
        match self {
            GateOutcome::Pass => None,
            GateOutcome::Fail { reason } | GateOutcome::Uncertain { reason } => Some(reason),
        }
    }
}

/// The gate runner's verdict after evaluating a check.
///
/// - `proceed` is `true` **only** when the outcome is `Pass`. On `Fail` or
///   `Uncertain`, the caller must stop and surface to the user.
/// - `needs_user` is `true` for both `Fail` and `Uncertain`; in M2 there is no
///   intermediate model tier (principle 10 / ARCHITECTURE.md §7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateDecision {
    /// The raw outcome of the check.
    pub outcome: GateOutcome,
    /// Whether the workflow may proceed: `true` only on `Pass`.
    pub proceed: bool,
    /// Whether the user must be consulted before anything else can happen.
    pub needs_user: bool,
}

impl GateDecision {
    fn pass() -> Self {
        Self {
            outcome: GateOutcome::Pass,
            proceed: true,
            needs_user: false,
        }
    }

    fn fail(reason: String) -> Self {
        Self {
            outcome: GateOutcome::Fail { reason },
            proceed: false,
            needs_user: true,
        }
    }

    fn uncertain(reason: String) -> Self {
        Self {
            outcome: GateOutcome::Uncertain { reason },
            proceed: false,
            needs_user: true,
        }
    }
}

// ── Check definitions ─────────────────────────────────────────────────────────

/// A deterministic gate check.
///
/// Each variant is a self-contained description of one check. The runner
/// ([`run_gate`]) evaluates the check and returns a [`GateDecision`].
///
/// # Naming convention
///
/// Pass a short `name` string with every check. The name is recorded in the
/// `GatePassed` / `GateFailed` event, so it must be stable and meaningful
/// (e.g. `"tests"`, `"lint"`, `"diff-non-empty"`).
#[derive(Debug, Clone)]
pub enum CheckKind {
    /// Run a command vector in a given working directory.
    ///
    /// - Exit 0 → [`GateOutcome::Pass`].
    /// - Non-zero exit → [`GateOutcome::Fail`] with the last
    ///   [`STDERR_TAIL_LINES`] lines of stderr as the reason.
    ///
    /// **Argv list, never `sh -c`** (`.claude/rules/io-and-processes.md`).
    Command {
        /// The program and its arguments as a list.  The first element is the
        /// program name; the rest are arguments.  Never pass `["sh", "-c",
        /// "<interpolated>"]` here — split the command properly.
        argv: Vec<String>,
        /// Directory to run the command in.
        working_dir: std::path::PathBuf,
    },
    /// Check that `git diff <base_ref>..HEAD` is non-empty (i.e. there is work
    /// to show between `base_ref` and the current `HEAD`).
    ///
    /// - Diff non-empty → [`GateOutcome::Pass`] (there are changes).
    /// - Diff empty → [`GateOutcome::Uncertain`] with a message explaining that
    ///   no work was detected; the user must confirm whether this is intended.
    ///
    /// Uses [`crate::git::Git`] internally to avoid shell interpolation.
    DiffNonEmpty {
        /// The git worktree to inspect.
        worktree: std::path::PathBuf,
        /// The base ref to diff against (e.g. a commit SHA or `"main"`).
        base_ref: String,
    },
}

/// A named gate check: a [`CheckKind`] paired with a stable name.
#[derive(Debug, Clone)]
pub struct Gate {
    /// Stable identifier used in event payloads and CLI output.
    pub name: String,
    /// The deterministic check to run.
    pub check: CheckKind,
}

impl Gate {
    /// Construct a new gate.
    pub fn new(name: impl Into<String>, check: CheckKind) -> Self {
        Self {
            name: name.into(),
            check,
        }
    }
}

// ── Runner ────────────────────────────────────────────────────────────────────

/// How many lines of stderr to capture as the failure reason.
const STDERR_TAIL_LINES: usize = 20;

/// Evaluate a gate and emit the corresponding event to the event log.
///
/// # Fail toward the human (principle 10)
///
/// - `Fail` → `GateDecision { proceed: false, needs_user: true }` + `GateFailed` event.
/// - `Uncertain` → `GateDecision { proceed: false, needs_user: true }` + `GateFailed` event.
/// - `Pass` → `GateDecision { proceed: true, needs_user: false }` + `GatePassed` event.
///
/// A `GatePassed` event is **never** emitted for a non-pass outcome.
///
/// # State-hole invariant
///
/// The event log path must exist (or be creatable) before calling this
/// function. An error appending the event is returned to the caller — the gate
/// outcome is computed but the state-hole invariant requires the event write to
/// succeed.
///
/// # Arguments
///
/// - `event_log` – path to the `events.jsonl` file to append the event to.
/// - `wish_id` / `workflow_id` – identifiers for the event payload.
/// - `gate` – the gate to evaluate.
pub fn run_gate(
    event_log: &Path,
    wish_id: &WishId,
    workflow_id: &WorkflowId,
    gate: &Gate,
) -> Result<GateDecision, CoreError> {
    let decision = evaluate_check(&gate.check)?;

    let event = build_gate_event(wish_id, workflow_id, gate, &decision);
    append_event(event_log, &event)?;

    Ok(decision)
}

/// Evaluate the check without touching the event log.
///
/// Separated from [`run_gate`] so the core logic is independently testable
/// without an event log on disk.
fn evaluate_check(check: &CheckKind) -> Result<GateDecision, CoreError> {
    match check {
        CheckKind::Command { argv, working_dir } => evaluate_command(argv, working_dir),
        CheckKind::DiffNonEmpty { worktree, base_ref } => {
            evaluate_diff_non_empty(worktree, base_ref)
        }
    }
}

/// Run a command vector and judge by exit code.
fn evaluate_command(
    argv: &[String],
    working_dir: &std::path::PathBuf,
) -> Result<GateDecision, CoreError> {
    if argv.is_empty() {
        return Ok(GateDecision::fail(
            "empty argv — no command to run".to_owned(),
        ));
    }

    let program = &argv[0];
    let args = &argv[1..];

    let result = Command::new(program)
        .args(args)
        .current_dir(working_dir)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|child| child.wait_with_output());

    match result {
        Err(e) => {
            // Spawn failure (binary not found, permission denied, …).
            // This is a Fail, not an I/O error escalation, so the gate still
            // emits a GateFailed event and returns proceed=false.
            Ok(GateDecision::fail(format!(
                "failed to run `{}`: {}",
                program, e
            )))
        }
        Ok(output) => {
            if output.status.success() {
                Ok(GateDecision::pass())
            } else {
                let stderr_text = String::from_utf8_lossy(&output.stderr);
                let reason = tail_lines(&stderr_text, STDERR_TAIL_LINES);
                let code = output
                    .status
                    .code()
                    .map(|c| format!(" (exit {c})"))
                    .unwrap_or_default();
                Ok(GateDecision::fail(format!(
                    "command `{}`{code} failed: {reason}",
                    program
                )))
            }
        }
    }
}

/// Check that `git diff <base_ref>..HEAD` is non-empty.
fn evaluate_diff_non_empty(
    worktree: &std::path::PathBuf,
    base_ref: &str,
) -> Result<GateDecision, CoreError> {
    use crate::git::Git;

    let git = Git::new(worktree);
    let changed = git.changed_files(base_ref).map_err(CoreError::from)?;

    if changed.is_empty() {
        Ok(GateDecision::uncertain(format!(
            "no changes detected between {base_ref} and HEAD — \
             confirm whether this is intentional before proceeding"
        )))
    } else {
        Ok(GateDecision::pass())
    }
}

/// Return the last `n` lines of a string, trimmed of leading/trailing whitespace.
fn tail_lines(s: &str, n: usize) -> String {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return "(no output)".to_owned();
    }
    let lines: Vec<&str> = trimmed.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].join("\n")
}

/// Construct the appropriate gate event for `decision`.
fn build_gate_event(
    wish_id: &WishId,
    workflow_id: &WorkflowId,
    gate: &Gate,
    decision: &GateDecision,
) -> Event {
    match &decision.outcome {
        GateOutcome::Pass => Event::new(EventKind::GatePassed {
            wish_id: wish_id.clone(),
            workflow_id: workflow_id.clone(),
            gate: gate.name.clone(),
        }),
        GateOutcome::Fail { reason } => Event::new(EventKind::GateFailed {
            wish_id: wish_id.clone(),
            workflow_id: workflow_id.clone(),
            gate: gate.name.clone(),
            reason: reason.clone(),
        }),
        GateOutcome::Uncertain { reason } => Event::new(EventKind::GateFailed {
            wish_id: wish_id.clone(),
            workflow_id: workflow_id.clone(),
            gate: gate.name.clone(),
            reason: format!("[uncertain] {reason}"),
        }),
    }
}

// ── Human-approval helpers ────────────────────────────────────────────────────

/// Record an explicit human approval decision as a `UserApproved` event.
///
/// This is the "you at the key points" primitive from ARCHITECTURE.md §6.
/// It appends a [`EventKind::UserApproved`] event to the event log.
/// The interactive flow that prompts the user is built separately (later work);
/// this function records the approval once you have obtained consent.
///
/// # Arguments
///
/// - `event_log` – path to the `events.jsonl` file.
/// - `wish_id` / `workflow_id` – identifiers for the event payload.
/// - `action` – a short, stable name for the guarded action being approved
///   (e.g. `"specification"`, `"merge-to-main"`).
pub fn record_user_approved(
    event_log: &Path,
    wish_id: &WishId,
    workflow_id: &WorkflowId,
    action: impl Into<String>,
) -> Result<(), CoreError> {
    let event = Event::new(EventKind::UserApproved {
        wish_id: wish_id.clone(),
        workflow_id: workflow_id.clone(),
        action: action.into(),
    });
    append_event(event_log, &event)
}

/// Record an explicit human rejection decision as a `UserRejected` event.
///
/// Symmetric to [`record_user_approved`]. The interactive flow is built
/// separately; this function records the rejection and its reason once
/// you have received it.
///
/// # Arguments
///
/// - `event_log` – path to the `events.jsonl` file.
/// - `wish_id` / `workflow_id` – identifiers for the event payload.
/// - `action` – the same stable name used in the corresponding approval gate.
/// - `reason` – a short human-readable explanation for the rejection.
pub fn record_user_rejected(
    event_log: &Path,
    wish_id: &WishId,
    workflow_id: &WorkflowId,
    action: impl Into<String>,
    reason: impl Into<String>,
) -> Result<(), CoreError> {
    let event = Event::new(EventKind::UserRejected {
        wish_id: wish_id.clone(),
        workflow_id: workflow_id.clone(),
        action: action.into(),
        reason: reason.into(),
    });
    append_event(event_log, &event)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{WishId, WorkflowId},
        store::events::{EventKind, read_events},
    };
    use std::fs;
    use std::process::Command as StdCommand;
    use tempfile::TempDir;

    // ── Test helpers ──────────────────────────────────────────────────────

    fn w1() -> WishId {
        WishId::from_number(1)
    }
    fn wf1() -> WorkflowId {
        WorkflowId::from_number(1)
    }

    fn event_log(dir: &TempDir) -> std::path::PathBuf {
        dir.path().join("events.jsonl")
    }

    /// Create an initialised git repo with a base commit, returning the
    /// tempdir and base SHA.
    fn init_git_repo() -> (TempDir, String) {
        let dir = TempDir::new().expect("tempdir");
        let p = dir.path();

        fn git(p: &Path, args: &[&str]) {
            let status = StdCommand::new("git")
                .arg("-C")
                .arg(p)
                .args(args)
                .output()
                .expect("spawn git");
            assert!(
                status.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&status.stderr)
            );
        }

        git(p, &["init", "-q"]);
        git(p, &["config", "user.email", "test@reeve.invalid"]);
        git(p, &["config", "user.name", "Reeve Test"]);
        git(p, &["checkout", "-q", "-b", "main"]);
        fs::write(p.join("README.md"), "base\n").expect("write");
        git(p, &["add", "README.md"]);
        git(p, &["commit", "-q", "-m", "base commit"]);

        let sha_out = StdCommand::new("git")
            .arg("-C")
            .arg(p)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("rev-parse");
        let sha = String::from_utf8_lossy(&sha_out.stdout).trim().to_owned();

        (dir, sha)
    }

    // ── Command gate: passing command ─────────────────────────────────────

    /// A command that exits 0 → Pass + GatePassed event + proceed=true.
    #[test]
    fn command_gate_exit_zero_passes() {
        let dir = TempDir::new().unwrap();
        let log = event_log(&dir);

        let gate = Gate::new(
            "true",
            CheckKind::Command {
                argv: vec!["true".to_owned()],
                working_dir: dir.path().to_owned(),
            },
        );

        let decision = run_gate(&log, &w1(), &wf1(), &gate).expect("run_gate");
        assert!(decision.proceed, "exit-0 must set proceed=true");
        assert!(!decision.needs_user, "exit-0 must not need user");
        assert_eq!(decision.outcome, GateOutcome::Pass);

        // State-hole: a GatePassed event must exist.
        let events = read_events(&log).expect("read events");
        assert_eq!(events.len(), 1);
        match &events[0].kind {
            EventKind::GatePassed {
                wish_id,
                workflow_id,
                gate: gate_name,
            } => {
                assert_eq!(wish_id, &w1());
                assert_eq!(workflow_id, &wf1());
                assert_eq!(gate_name, "true");
            }
            other => panic!("expected GatePassed, got: {other:?}"),
        }
    }

    // ── Command gate: failing command ─────────────────────────────────────

    /// A command that exits non-zero → Fail + GateFailed event +
    /// proceed=false + reason captured.
    #[test]
    fn command_gate_exit_nonzero_fails() {
        let dir = TempDir::new().unwrap();
        let log = event_log(&dir);

        let gate = Gate::new(
            "false",
            CheckKind::Command {
                argv: vec!["false".to_owned()],
                working_dir: dir.path().to_owned(),
            },
        );

        let decision = run_gate(&log, &w1(), &wf1(), &gate).expect("run_gate");
        assert!(!decision.proceed, "exit non-zero must set proceed=false");
        assert!(decision.needs_user, "exit non-zero must need user");
        match &decision.outcome {
            GateOutcome::Fail { .. } => {}
            other => panic!("expected Fail, got: {other:?}"),
        }

        // State-hole: a GateFailed event must exist.
        let events = read_events(&log).expect("read events");
        assert_eq!(events.len(), 1);
        match &events[0].kind {
            EventKind::GateFailed {
                gate: gate_name,
                reason,
                ..
            } => {
                assert_eq!(gate_name, "false");
                // reason must carry *something* (may be empty stderr from `false`)
                assert!(
                    !reason.is_empty(),
                    "GateFailed reason must not be empty: {reason:?}"
                );
            }
            other => panic!("expected GateFailed, got: {other:?}"),
        }
    }

    // ── Command gate with stderr capture ─────────────────────────────────

    /// A command that emits stderr before exiting non-zero has its stderr
    /// captured in the failure reason.
    #[test]
    fn command_gate_captures_stderr_on_failure() {
        let dir = TempDir::new().unwrap();
        let log = event_log(&dir);

        // `sh -c` is used here only in the TEST SETUP (the bash script text is
        // a constant in the test, not from untrusted input).
        // We use `sh` to produce a known stderr message.
        let gate = Gate::new(
            "stderr-test",
            CheckKind::Command {
                argv: vec![
                    "sh".to_owned(),
                    "-c".to_owned(),
                    "echo 'gate error msg' >&2; exit 1".to_owned(),
                ],
                working_dir: dir.path().to_owned(),
            },
        );

        let decision = run_gate(&log, &w1(), &wf1(), &gate).expect("run_gate");
        assert!(!decision.proceed);
        let reason = decision.outcome.reason().expect("reason on failure");
        assert!(
            reason.contains("gate error msg"),
            "stderr must appear in reason: {reason}"
        );
    }

    // ── Diff gate: no changes → Uncertain ────────────────────────────────

    /// A repo with no commits after base → Uncertain + proceed=false +
    /// needs_user=true + GateFailed event emitted.
    #[test]
    fn diff_gate_no_changes_is_uncertain() {
        let (repo_dir, base_sha) = init_git_repo();
        let log_dir = TempDir::new().unwrap();
        let log = event_log(&log_dir);

        let gate = Gate::new(
            "diff-non-empty",
            CheckKind::DiffNonEmpty {
                worktree: repo_dir.path().to_owned(),
                base_ref: base_sha.clone(),
            },
        );

        let decision = run_gate(&log, &w1(), &wf1(), &gate).expect("run_gate");
        assert!(!decision.proceed, "no diff must not proceed");
        assert!(decision.needs_user, "no diff must need user");
        match &decision.outcome {
            GateOutcome::Uncertain { .. } => {}
            other => panic!("expected Uncertain, got: {other:?}"),
        }

        // State-hole: a GateFailed event must be emitted (not GatePassed).
        let events = read_events(&log).expect("read");
        assert_eq!(events.len(), 1);
        match &events[0].kind {
            EventKind::GateFailed { .. } => {}
            other => panic!("expected GateFailed for Uncertain, got: {other:?}"),
        }
    }

    // ── Diff gate: changes present → Pass ────────────────────────────────

    /// After committing a new file, the diff gate passes.
    #[test]
    fn diff_gate_changes_present_passes() {
        let (repo_dir, base_sha) = init_git_repo();
        let p = repo_dir.path();
        let log_dir = TempDir::new().unwrap();
        let log = event_log(&log_dir);

        // Add a commit after base.
        fn git(p: &Path, args: &[&str]) {
            StdCommand::new("git")
                .arg("-C")
                .arg(p)
                .args(args)
                .output()
                .expect("git");
        }
        fs::write(p.join("new.txt"), "work\n").expect("write");
        git(p, &["add", "new.txt"]);
        git(p, &["commit", "-q", "-m", "add work"]);

        let gate = Gate::new(
            "diff-non-empty",
            CheckKind::DiffNonEmpty {
                worktree: p.to_owned(),
                base_ref: base_sha,
            },
        );

        let decision = run_gate(&log, &w1(), &wf1(), &gate).expect("run_gate");
        assert!(decision.proceed, "changes present must proceed");
        assert!(!decision.needs_user);
        assert_eq!(decision.outcome, GateOutcome::Pass);

        let events = read_events(&log).expect("read");
        assert_eq!(events.len(), 1);
        match &events[0].kind {
            EventKind::GatePassed { .. } => {}
            other => panic!("expected GatePassed, got: {other:?}"),
        }
    }

    // ── Fail toward the human: Uncertain does not emit GatePassed ────────

    /// An Uncertain outcome never emits a GatePassed event (state-hole
    /// invariant: a claimed pass must have a record, and uncertain is not a pass).
    #[test]
    fn uncertain_does_not_emit_gate_passed() {
        let (repo_dir, base_sha) = init_git_repo();
        let log_dir = TempDir::new().unwrap();
        let log = event_log(&log_dir);

        // No new commits → Uncertain.
        let gate = Gate::new(
            "diff-non-empty",
            CheckKind::DiffNonEmpty {
                worktree: repo_dir.path().to_owned(),
                base_ref: base_sha,
            },
        );

        let decision = run_gate(&log, &w1(), &wf1(), &gate).expect("run_gate");
        assert!(!decision.proceed);
        assert!(decision.needs_user);

        let events = read_events(&log).expect("read");
        for ev in &events {
            assert!(
                !matches!(ev.kind, EventKind::GatePassed { .. }),
                "GatePassed must NOT be emitted for Uncertain: {ev:?}"
            );
        }
    }

    // ── Every non-pass path emits an event ───────────────────────────────

    /// Fail outcome → GateFailed emitted (state-hole: non-pass must record).
    #[test]
    fn fail_emits_gate_failed_event() {
        let dir = TempDir::new().unwrap();
        let log = event_log(&dir);

        let gate = Gate::new(
            "always-fail",
            CheckKind::Command {
                argv: vec!["false".to_owned()],
                working_dir: dir.path().to_owned(),
            },
        );

        run_gate(&log, &w1(), &wf1(), &gate).expect("run_gate");

        let events = read_events(&log).expect("read");
        assert_eq!(events.len(), 1, "exactly one event for one gate run");
        assert!(
            matches!(events[0].kind, EventKind::GateFailed { .. }),
            "Fail must produce a GateFailed event"
        );
    }

    // ── Human approval helpers ────────────────────────────────────────────

    /// record_user_approved appends a UserApproved event.
    #[test]
    fn record_user_approved_appends_event() {
        let dir = TempDir::new().unwrap();
        let log = event_log(&dir);

        record_user_approved(&log, &w1(), &wf1(), "specification").expect("record");

        let events = read_events(&log).expect("read");
        assert_eq!(events.len(), 1);
        match &events[0].kind {
            EventKind::UserApproved {
                wish_id,
                workflow_id,
                action,
            } => {
                assert_eq!(wish_id, &w1());
                assert_eq!(workflow_id, &wf1());
                assert_eq!(action, "specification");
            }
            other => panic!("expected UserApproved, got: {other:?}"),
        }
    }

    /// record_user_rejected appends a UserRejected event.
    #[test]
    fn record_user_rejected_appends_event() {
        let dir = TempDir::new().unwrap();
        let log = event_log(&dir);

        record_user_rejected(&log, &w1(), &wf1(), "specification", "scope is too broad")
            .expect("record");

        let events = read_events(&log).expect("read");
        assert_eq!(events.len(), 1);
        match &events[0].kind {
            EventKind::UserRejected { action, reason, .. } => {
                assert_eq!(action, "specification");
                assert_eq!(reason, "scope is too broad");
            }
            other => panic!("expected UserRejected, got: {other:?}"),
        }
    }

    // ── tail_lines helper ─────────────────────────────────────────────────

    #[test]
    fn tail_lines_fewer_than_n() {
        let s = "line 1\nline 2";
        assert_eq!(tail_lines(s, 20), "line 1\nline 2");
    }

    #[test]
    fn tail_lines_more_than_n() {
        let lines: Vec<String> = (1..=30).map(|i| format!("line {i}")).collect();
        let s = lines.join("\n");
        let tail = tail_lines(&s, 5);
        let tail_lines_vec: Vec<&str> = tail.lines().collect();
        assert_eq!(tail_lines_vec.len(), 5);
        assert_eq!(tail_lines_vec[0], "line 26");
        assert_eq!(tail_lines_vec[4], "line 30");
    }

    #[test]
    fn tail_lines_empty_returns_placeholder() {
        assert_eq!(tail_lines("", 5), "(no output)");
        assert_eq!(tail_lines("   \n  ", 5), "(no output)");
    }
}
