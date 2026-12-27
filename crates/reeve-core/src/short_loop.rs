//! Short-template engine: capture → implement → verify → accept.
//!
//! This is the M2 keystone (issue #12): the **default short loop**, end to end.
//! It composes the modules already built — [`crate::wish`], [`crate::workspace`],
//! [`crate::launch`], [`crate::reconcile`], and [`crate::gate`] — rather than
//! reinventing any of them.
//!
//! # The workflow is a template, not hard-coded logic (ARCHITECTURE.md §6)
//!
//! The short loop is expressed as **data**: an ordered list of [`TemplateStep`]s
//! that the engine interprets. The default sequence is
//! [`ShortTemplate::default`] = `[Capture, Implement, Verify, Accept]`. A later
//! full-cycle template (discovery, spec, review, …) can be expressed the same
//! way by extending the [`TemplateStep`] enum and the walk in
//! [`run_short_loop`]. The data-driven shape is real: the engine walks the
//! steps and does nothing a step does not name.
//!
//! # What the short loop does (ARCHITECTURE.md §6)
//!
//! > "For a small fix or a documentation change, capture → implement → verify →
//! > you accept. Here 'verify' is deterministic — run the repo's tests,
//! > linters, and type checks and show you the diff — and the only gate is your
//! > acceptance; the short loop does not invoke the pass^k or judge machinery."
//!
//! - **CAPTURE** — the wish already exists (created by `wish-new`); the engine
//!   loads it. It then creates a [`Workflow`] (`WF-NNNN`) and a single
//!   implementation [`Task`] (`T-NNN`), writing their snapshots and emitting
//!   `WorkflowCreated`, `TaskCreated`, and the `capture → implementation` stage
//!   transition as events.
//! - **IMPLEMENT** — allocate a worktree + branch via
//!   [`crate::workspace::add_task_worktree`], assemble a prompt from the wish,
//!   launch the agent with [`crate::launch::launch_run`] (program injectable;
//!   confinement REQUIRED by default via [`Confinement`]), then
//!   [`crate::reconcile::reconcile_run`] the result.
//! - **VERIFY** (deterministic) — run the per-repo configured verify commands as
//!   gate [`crate::gate::CheckKind::Command`] checks in the worktree, plus a
//!   [`crate::gate::CheckKind::DiffNonEmpty`] check to confirm there is work to
//!   show. Each gate emits its event.
//! - **ACCEPT** — the only human gate. The engine **never self-accepts**: it
//!   stops at [`ShortLoopOutcome::WaitingForAcceptance`] when verify fully
//!   passed, or at [`ShortLoopOutcome::FailedTowardHuman`] when it did not. A
//!   separate call — [`accept_short_loop`] or [`reject_short_loop`] — records the
//!   human's decision.
//!
//! # Confinement is mandatory for code-modifying wishes (ARCHITECTURE.md §11,
//! `docs/runtime-safety.md` §7, issue #13)
//!
//! The short loop modifies code, so the [`Confinement`] policy defaults to
//! [`Confinement::Required`]. The engine builds the [`crate::confine::ConfineProfile`]
//! itself from the run's facts:
//!
//! - Worktree: **read-write** bind.
//! - Wishes dir + memory dir: **read-only** binds (from [`crate::layout::Root`]).
//! - Network policy: configured via [`Confinement::Required::network`].
//!   The default is [`crate::confine::NetworkPolicy::Blocked`] unless a proxy
//!   is configured via [`Confinement::Required`] with an allow-list.
//!
//! Before launching, the engine probes bubblewrap availability. If the probe
//! fails and the policy is [`Confinement::Required`], the engine returns
//! [`ShortLoopOutcome::FailedTowardHuman`] with a clear reason — it **never**
//! silently falls back to an unconfined run.
//!
//! The only way to run unconfined is [`Confinement::UnconfinedUnsafeOverride`],
//! which requires an explicit acknowledgement string and logs loudly.
//!
//! # Fail toward the human (ARCHITECTURE.md principle 10)
//!
//! Every transition emits its event (the state-hole invariant). On any failure —
//! the run failed, a verify gate failed, the diff was empty, or no verify
//! commands were configured — the engine stops and marks the workflow
//! `waiting_for_user`. It never auto-completes and never silently proceeds.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::{
    CoreError,
    confine::{ConfineProfile, NetworkPolicy, bwrap_available},
    daily_budget::DayClock,
    domain::{
        Task, TaskAgent, TaskId, TaskLimits, TaskStatus, TaskWorkspace, Wish, WishId, WishStatus,
        Workflow, WorkflowExecution, WorkflowId, WorkflowStage,
    },
    gate::{CheckKind, Gate, GateOutcome, record_user_approved, record_user_rejected, run_gate},
    ids::task_branch_name,
    launch::{
        AgentCommand, ClaudeCodeConfig, LaunchInput, LaunchOutcome, NoWatchdog, OpenCodeConfig,
        launch_run,
    },
    layout::Root,
    reconcile::{ReconciledRun, reconcile_run},
    store::events::{
        Event, EventKind, WorkflowStageChangedPayload, append_event, read_snapshot, write_snapshot,
    },
    workspace::add_task_worktree,
};

// ── Confinement policy ─────────────────────────────────────────────────────────

/// Confinement policy for a short-loop run.
///
/// The short loop modifies code, so confinement is **required by default**
/// (ARCHITECTURE.md §11, `docs/runtime-safety.md` §7). The engine builds the
/// [`ConfineProfile`] itself from the run's facts; the caller configures the
/// network policy and, optionally, the bwrap program name.
///
/// # Default
///
/// [`Confinement::Required`] with [`NetworkPolicy::Blocked`] is the zero-config
/// default: the safest posture, with no network access inside the sandbox.
/// Pass `network: NetworkPolicy::AllowList { proxy, endpoints }` to allow
/// egress to the model API through a filtering proxy.
///
/// # Escape hatch
///
/// [`Confinement::UnconfinedUnsafeOverride`] is the **only** path to running
/// without bubblewrap. It requires an explicit acknowledgement string so a
/// caller cannot accidentally opt out without reading the warning, and the
/// engine logs the override loudly.
///
/// # bwrap probe injection (testing)
///
/// [`Confinement::Required`] carries an optional `bwrap_program` override.
/// Production code leaves it `None` (uses the default `bwrap` on `PATH`).
/// Tests pass `Some("definitely-not-a-real-bwrap")` to simulate an unavailable
/// bubblewrap without disabling user namespaces on the host.
#[derive(Debug, Clone)]
pub enum Confinement {
    /// Confinement is required. The engine builds the profile and probes bwrap
    /// before launching. If bwrap is unavailable, the engine returns
    /// [`ShortLoopOutcome::FailedTowardHuman`] — it never falls back to
    /// running unconfined.
    Required {
        /// Network policy inside the sandbox.
        ///
        /// Default: [`NetworkPolicy::Blocked`] — no network at all (hard,
        /// kernel-enforced). Use [`NetworkPolicy::AllowList`] to allow egress
        /// to the model API endpoint through a filtering proxy.
        network: NetworkPolicy,

        /// Override the bwrap binary name or path.
        ///
        /// `None` → use the default `"bwrap"` on `PATH` (production).
        /// `Some("definitely-not-real")` → simulate unavailable bwrap (tests).
        bwrap_program: Option<String>,
    },

    /// Explicit opt-out from confinement. **Dev / test use only.**
    ///
    /// The `ack` field must carry a non-empty acknowledgement string; the
    /// engine logs a prominent warning (to stderr) before running. This is
    /// the ONLY path that runs without bubblewrap, by design.
    ///
    /// Example acknowledgement:
    /// `"I know this run is unconfined and accept the risk (dev environment)"`
    UnconfinedUnsafeOverride {
        /// Non-empty acknowledgement string confirming the caller read the
        /// warning. The engine refuses to run if this is empty.
        ack: String,
    },
}

impl Default for Confinement {
    /// The default is `Required` with `NetworkPolicy::Blocked` and the system
    /// bwrap binary — the safest zero-config posture.
    fn default() -> Self {
        Self::Required {
            network: NetworkPolicy::Blocked,
            bwrap_program: None,
        }
    }
}

// ── Template data representation ───────────────────────────────────────────────

/// One step of a workflow template.
///
/// The template is **data**: the engine walks an ordered list of these and
/// interprets each. The short loop uses exactly `[Capture, Implement, Verify,
/// Accept]`; a later full-cycle template adds variants here (e.g. `Discovery`,
/// `Specification`, `Review`) and the engine learns to interpret them, rather
/// than branching on hard-coded control flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TemplateStep {
    /// Load the existing wish, create the workflow + task, move to
    /// implementation.
    Capture,
    /// Allocate a worktree, launch the agent, reconcile the result.
    Implement,
    /// Run the deterministic verify gates (configured commands + diff-non-empty).
    Verify,
    /// Stop for the human's explicit acceptance (the only human gate).
    Accept,
}

/// An ordered, named sequence of [`TemplateStep`]s the engine interprets.
///
/// This is the "the workflow is a template, not hard-coded logic" principle made
/// concrete. [`ShortTemplate::default`] is the short loop.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortTemplate {
    /// Stable template name, written into the [`Workflow`] record.
    pub name: String,
    /// The ordered steps the engine walks.
    pub steps: Vec<TemplateStep>,
}

impl Default for ShortTemplate {
    /// The default short loop: `capture → implement → verify → accept`.
    fn default() -> Self {
        Self {
            name: "short".to_owned(),
            steps: vec![
                TemplateStep::Capture,
                TemplateStep::Implement,
                TemplateStep::Verify,
                TemplateStep::Accept,
            ],
        }
    }
}

// ── Verify configuration ───────────────────────────────────────────────────────

/// Per-repo / per-wish verify configuration.
///
/// Each entry in `commands` is an **argv list** (program + args), run as a
/// [`crate::gate::CheckKind::Command`] gate in the task worktree. Exit 0 passes;
/// non-zero fails.
///
/// The default is **empty**, which the engine treats as
/// [`GateOutcome::Uncertain`] — "no checks configured → ask the user" — never a
/// silent pass (ARCHITECTURE.md principle 10).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifyConfig {
    /// Verify commands as argv lists (e.g. `[["cargo","test"],["cargo","clippy"]]`).
    #[serde(default)]
    pub commands: Vec<Vec<String>>,
}

impl VerifyConfig {
    /// Construct from a list of argv vectors.
    pub fn new(commands: Vec<Vec<String>>) -> Self {
        Self { commands }
    }

    /// Whether any verify commands are configured.
    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }
}

// ── Runtime selection ──────────────────────────────────────────────────────────

/// Which agent-CLI runtime the short loop should use.
///
/// `ClaudeCode` (the default) drives `claude` and uses reeve's structured
/// output fast path. `OpenCode` drives `opencode` and relies entirely on the
/// filesystem reconciliation path (git commits + exit code) because OpenCode's
/// JSON output does not match reeve's envelope schema
/// (`docs/runtime-adapters.md` §1, `ARCHITECTURE.md` §9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgentRuntime {
    /// Use Claude Code (`claude`). Structured output fast path is available.
    #[default]
    ClaudeCode,
    /// Use OpenCode (`opencode`). Reconciliation is always from git.
    OpenCode,
}

// ── Engine input ───────────────────────────────────────────────────────────────

/// Everything the short-loop engine needs for one run.
///
/// The agent program is injectable (via `program`) exactly as in
/// [`crate::launch`], so tests drive a fake binary. Confinement is
/// **required by default** via the [`Confinement`] policy: code-modifying
/// wishes must not run unconfined (ARCHITECTURE.md §11, issue #13).
pub struct ShortLoopInput {
    /// The reeve root for all path helpers.
    pub root: Root,
    /// The template to interpret (use [`ShortTemplate::default`] for the short
    /// loop).
    pub template: ShortTemplate,
    /// The existing wish to operate on (created by `wish-new`).
    pub wish_id: WishId,
    /// Absolute path to the target repository to branch the worktree from.
    pub repo_path: PathBuf,
    /// The git ref the worktree branches from (e.g. `"main"`).
    pub base_ref: String,
    /// The agent program (`"claude"` / `"opencode"`, or a fake binary path in tests).
    pub program: String,
    /// Which agent-CLI runtime to use. Default: [`AgentRuntime::ClaudeCode`].
    pub runtime: AgentRuntime,
    /// Model specifier passed to the agent CLI (e.g. `"anthropic/claude-haiku-4-5"`).
    ///
    /// For OpenCode, forwarded as `--model <M>`. For Claude Code, unused for now
    /// (Claude picks its model via its own config; a future flag may be added).
    /// `None` lets each CLI use its configured default.
    pub model: Option<String>,
    /// Per-run cost ceiling forwarded to the launcher.
    pub max_budget_usd: f64,
    /// Global daily spend ceiling forwarded to the launcher (`None` disables it).
    pub daily_ceiling_usd: Option<f64>,
    /// The deterministic verify commands (empty → Uncertain, ask the user).
    pub verify: VerifyConfig,
    /// Confinement policy (default: [`Confinement::Required`] with
    /// [`NetworkPolicy::Blocked`]). The engine builds the profile from the
    /// run's facts; the caller configures the network policy and optionally
    /// injects a bwrap program name for testing.
    pub confinement: Confinement,
    /// Injectable clock for the daily-ledger "today" date (`None` → system clock).
    pub clock: Option<Box<dyn DayClock>>,
}

// ── Engine output ──────────────────────────────────────────────────────────────

/// One verify gate's result, surfaced for display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyResult {
    /// The gate name (e.g. `"tests"`, `"diff-non-empty"`).
    pub gate: String,
    /// The gate outcome.
    pub outcome: GateOutcome,
}

impl VerifyResult {
    /// Whether this verify gate passed.
    pub fn is_pass(&self) -> bool {
        self.outcome.is_pass()
    }
}

/// A readable summary of what the implementation produced, collected from git.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffSummary {
    /// Commit subjects the run made, newest first.
    pub commit_subjects: Vec<String>,
    /// Changed file paths with a single-letter status prefix (`A`/`M`/`D`).
    pub changed_files: Vec<String>,
    /// The full unified `git diff base..HEAD` text (may be empty).
    pub diff_text: String,
}

/// Identifiers that pin a short-loop run so a later accept/reject call can find
/// the same workflow and event log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortLoopHandle {
    pub wish_id: WishId,
    pub workflow_id: WorkflowId,
    pub task_id: TaskId,
}

/// The terminal state of one [`run_short_loop`] call.
///
/// The engine **never self-accepts**. It returns `WaitingForAcceptance` only
/// when verify fully passed, and `FailedTowardHuman` otherwise. A separate call
/// records the human's decision.
#[derive(Debug, Clone)]
pub enum ShortLoopOutcome {
    /// Verify passed; the engine stopped and is waiting for the human's explicit
    /// acceptance. Nothing is completed yet.
    WaitingForAcceptance {
        handle: ShortLoopHandle,
        diff: DiffSummary,
        verify: Vec<VerifyResult>,
    },
    /// Something failed; the engine stopped and marked the workflow
    /// `waiting_for_user`. No acceptance is offered.
    FailedTowardHuman {
        handle: ShortLoopHandle,
        /// A short, stated reason for the human.
        reason: String,
        /// The verify results gathered before the stop (may be empty).
        verify: Vec<VerifyResult>,
        /// The diff summary gathered before the stop (may be empty / `None`).
        diff: Option<DiffSummary>,
    },
    /// The daily kill-switch engaged before any agent ran (ARCHITECTURE.md §13).
    /// No run was spawned.
    KillSwitchEngaged {
        handle: ShortLoopHandle,
        spent: f64,
        ceiling: f64,
    },
}

// ── Constants ──────────────────────────────────────────────────────────────────

/// The schema version written into workflow / task snapshots.
const SCHEMA_VERSION: u32 = 1;

/// The stable action name used for the acceptance gate's user events.
const ACCEPT_ACTION: &str = "short-loop-acceptance";

/// The agent profile name recorded for the implementation run.
const AGENT_PROFILE: &str = "developer";

// ── Entry point ───────────────────────────────────────────────────────────────

/// Run the short template for `input.wish_id` against the target repository.
///
/// Walks `input.template.steps` in order, interpreting each. Returns a
/// [`ShortLoopOutcome`] describing the terminal state; it **never** completes the
/// wish on its own — that requires an explicit [`accept_short_loop`] call.
///
/// # Errors
///
/// Returns [`CoreError`] only for infrastructure failures (I/O, git, event-log,
/// or a missing wish). A failed run, a failed verify gate, an empty diff, or an
/// empty verify config are **not** errors — they are a
/// [`ShortLoopOutcome::FailedTowardHuman`].
pub fn run_short_loop(input: &mut ShortLoopInput) -> Result<ShortLoopOutcome, CoreError> {
    // ── CAPTURE: load the wish, create the workflow + task ────────────────────
    let wish = load_wish(&input.root, &input.wish_id)?;

    let workflow_id = allocate_workflow_id(&input.root, &input.wish_id)?;
    let task_id = TaskId::from_number(1);
    let handle = ShortLoopHandle {
        wish_id: input.wish_id.clone(),
        workflow_id: workflow_id.clone(),
        task_id: task_id.clone(),
    };

    let event_log = scaffold_workflow(
        &input.root,
        &wish,
        &workflow_id,
        &task_id,
        &input.template,
        input.runtime,
    )?;

    // Walk the template. The data drives the engine; a step the template does
    // not name is not run.
    for step in &input.template.steps {
        match step {
            // CAPTURE already happened above (it allocates the ids the rest of
            // the walk needs); nothing further to do for this step.
            TemplateStep::Capture => {}

            TemplateStep::Implement => {
                let outcome = do_implement(input, &wish, &handle, &event_log)?;
                match outcome {
                    ImplementOutcome::Reconciled(reconciled, worktree) => {
                        // Stash the reconcile + worktree for the verify step via
                        // locals returned below. We continue the walk.
                        return finish_after_implement(
                            input,
                            &handle,
                            &event_log,
                            *reconciled,
                            worktree,
                        );
                    }
                    ImplementOutcome::KillSwitch { spent, ceiling } => {
                        // No run spawned. Mark waiting_for_user and stop.
                        mark_waiting(
                            &input.root,
                            &handle,
                            &event_log,
                            WorkflowStage::Implementation,
                        )?;
                        return Ok(ShortLoopOutcome::KillSwitchEngaged {
                            handle,
                            spent,
                            ceiling,
                        });
                    }
                    ImplementOutcome::ConfinementRefused { reason } => {
                        // Confinement required but bwrap unavailable. Fail
                        // toward the human — no run was spawned, no I/O was
                        // done beyond scaffolding the workflow above, so we
                        // just mark waiting and return the reason.
                        mark_waiting(
                            &input.root,
                            &handle,
                            &event_log,
                            WorkflowStage::Implementation,
                        )?;
                        // Emit a synthetic GateFailed event so the event log
                        // records the confinement refusal (state-hole
                        // invariant: a stop must leave a trace).
                        let _ = append_event(
                            &event_log,
                            &Event::new(EventKind::GateFailed {
                                wish_id: handle.wish_id.clone(),
                                workflow_id: handle.workflow_id.clone(),
                                gate: "confinement-preflight".to_owned(),
                                reason: reason.clone(),
                            }),
                        );
                        return Ok(ShortLoopOutcome::FailedTowardHuman {
                            handle,
                            reason,
                            verify: Vec::new(),
                            diff: None,
                        });
                    }
                }
            }

            // Verify and Accept are handled inside `finish_after_implement`,
            // which is reached from the Implement arm above. Reaching them here
            // would mean a template with no Implement step; that is not the short
            // loop, so stop toward the human rather than guess.
            TemplateStep::Verify | TemplateStep::Accept => {
                mark_waiting(
                    &input.root,
                    &handle,
                    &event_log,
                    WorkflowStage::Implementation,
                )?;
                return Ok(ShortLoopOutcome::FailedTowardHuman {
                    handle,
                    reason: "template reached verify/accept without an implement step".to_owned(),
                    verify: Vec::new(),
                    diff: None,
                });
            }
        }
    }

    // A template with no Implement step falls through here.
    mark_waiting(
        &input.root,
        &handle,
        &event_log,
        WorkflowStage::Implementation,
    )?;
    Ok(ShortLoopOutcome::FailedTowardHuman {
        handle,
        reason: "template did not include an implement step".to_owned(),
        verify: Vec::new(),
        diff: None,
    })
}

/// The result of the IMPLEMENT step.
enum ImplementOutcome {
    /// The run completed (success or non-zero) and was reconciled. Carries the
    /// reconciled facts and the worktree path the verify step runs in.
    ///
    /// `ReconciledRun` is boxed because it dwarfs the other variant
    /// (clippy::large_enum_variant); the indirection keeps the enum small.
    Reconciled(Box<ReconciledRun>, PathBuf),
    /// The daily kill-switch engaged; no run was spawned.
    KillSwitch { spent: f64, ceiling: f64 },
    /// Confinement is required but bubblewrap is unavailable; no run was
    /// spawned and no I/O was performed. Fail toward the human.
    ConfinementRefused { reason: String },
}

/// IMPLEMENT: worktree + launch + reconcile.
///
/// Before launching, the engine resolves the confinement policy:
///
/// - [`Confinement::Required`]: builds the [`ConfineProfile`] from the run's
///   facts (worktree read-write; wishes dir + memory dir read-only), then
///   probes bwrap. If bwrap is unavailable, returns
///   [`ImplementOutcome::ConfinementRefused`] with a clear reason — never
///   falls back to an unconfined run.
/// - [`Confinement::UnconfinedUnsafeOverride`]: logs a prominent stderr
///   warning and runs without bwrap. Only this variant skips the probe.
fn do_implement(
    input: &mut ShortLoopInput,
    wish: &Wish,
    handle: &ShortLoopHandle,
    event_log: &Path,
) -> Result<ImplementOutcome, CoreError> {
    // ── Resolve confinement BEFORE allocating the worktree so a refused
    //    launch leaves no partial state. ────────────────────────────────────────
    //
    // The worktree path is not yet known at this point; we pass a placeholder
    // to build_confinement_profile and patch the real path in after the
    // worktree is created (the profile's inner_argv is always overwritten by
    // the launcher anyway; only the bind paths matter here).
    //
    // We probe bwrap *before* doing any I/O (worktree allocation, event
    // emission) so a refusal is clean — no RunStarted is emitted, no worktree
    // directory is created.
    let confinement_check = preflight_confinement(&input.confinement);
    if let Some(refused_reason) = confinement_check {
        return Ok(ImplementOutcome::ConfinementRefused {
            reason: refused_reason,
        });
    }

    // ── Allocate a worktree + branch from the target repo ─────────────────────
    let worktree = add_task_worktree(
        &input.repo_path,
        &input.root,
        &handle.wish_id,
        &handle.workflow_id,
        &handle.task_id,
    )
    .map_err(CoreError::from)?;

    // Record the task's workspace now that the branch exists.
    update_task_workspace(
        &input.root,
        &handle.wish_id,
        &handle.workflow_id,
        &handle.task_id,
        &input.base_ref,
    )?;

    // ── TaskStarted is emitted by the launcher as RunStarted; we additionally
    //    mark the task running via a TaskStatusChanged so the projection moves. ─
    emit_task_status(event_log, handle, TaskStatus::Pending, TaskStatus::Running)?;

    // ── Assemble the prompt from the wish ─────────────────────────────────────
    let prompt = build_prompt(wish);

    // ── Resolve the confinement profile for this specific worktree ────────────
    // Now that the worktree path is known, build the full ConfineProfile.
    // For UnconfinedUnsafeOverride we emit a loud stderr warning here.
    let confine =
        resolve_confine_profile(&input.confinement, &worktree, &input.root, &handle.wish_id);

    // ── Build the agent command for the selected runtime ──────────────────────
    let agent_command = match input.runtime {
        AgentRuntime::ClaudeCode => AgentCommand::Claude(ClaudeCodeConfig {
            program: input.program.clone(),
            prompt,
            schema_path: None,
            max_budget_usd: input.max_budget_usd,
            worktree: worktree.clone(),
            add_dirs: vec![input.root.wish_dir(&handle.wish_id)],
        }),
        AgentRuntime::OpenCode => AgentCommand::OpenCode(OpenCodeConfig {
            program: input.program.clone(),
            prompt,
            model: input.model.clone(),
            worktree: worktree.clone(),
        }),
    };

    // ── Launch the agent ──────────────────────────────────────────────────────
    let mut launch_input = LaunchInput {
        command: agent_command,
        wish_id: handle.wish_id.clone(),
        workflow_id: handle.workflow_id.clone(),
        task_id: Some(handle.task_id.clone()),
        agent_profile: AGENT_PROFILE.to_owned(),
        event_log: event_log.to_owned(),
        root: input.root.clone(),
        base_ref: input.base_ref.clone(),
        daily_ceiling_usd: input.daily_ceiling_usd,
        clock: input.clock.take(),
        confine,
    };

    let outcome = launch_run(&mut launch_input, &mut NoWatchdog)?;

    match outcome {
        LaunchOutcome::KillSwitchEngaged { spent, ceiling } => {
            Ok(ImplementOutcome::KillSwitch { spent, ceiling })
        }
        LaunchOutcome::Completed(launch_output) => {
            // Reconcile what the run actually did from git + events + exit code.
            let reconcile_input = launch_output.reconcile_input(
                &worktree,
                &input.base_ref,
                event_log,
                handle.workflow_id.clone(),
            );
            let reconciled = reconcile_run(&reconcile_input)?;
            Ok(ImplementOutcome::Reconciled(Box::new(reconciled), worktree))
        }
    }
}

/// Pre-flight confinement check: returns `Some(reason)` if the launch must be
/// refused, or `None` if it may proceed.
///
/// For `Required`: probes bwrap with the configured (or default) program name.
/// If the probe fails, the run is refused with a human-readable reason.
///
/// For `UnconfinedUnsafeOverride`: always permits the launch (the caller logs
/// the warning separately in [`resolve_confine_profile`]).
///
/// This is called **before** any I/O so a refusal is clean.
fn preflight_confinement(confinement: &Confinement) -> Option<String> {
    match confinement {
        Confinement::Required { bwrap_program, .. } => {
            let prog = bwrap_program
                .as_deref()
                .unwrap_or(crate::confine::BWRAP_PROGRAM);
            if !bwrap_available(prog) {
                Some(format!(
                    "confinement required but bubblewrap is unavailable \
                     (tried {:?}); refusing to run a code-modifying wish \
                     unconfined. Install bubblewrap, enable user namespaces, \
                     or pass the explicit UnconfinedUnsafeOverride with an \
                     acknowledgement string to run without confinement.",
                    prog
                ))
            } else {
                None
            }
        }
        Confinement::UnconfinedUnsafeOverride { .. } => None,
    }
}

/// Build the [`ConfineProfile`] (or `None`) for the launcher from the
/// resolved confinement policy and the now-known worktree path.
///
/// For [`Confinement::UnconfinedUnsafeOverride`] this writes a loud warning
/// to stderr.
fn resolve_confine_profile(
    confinement: &Confinement,
    worktree: &Path,
    root: &Root,
    wish_id: &WishId,
) -> Option<ConfineProfile> {
    match confinement {
        Confinement::Required {
            network,
            bwrap_program,
        } => {
            let prog = bwrap_program
                .as_deref()
                .unwrap_or(crate::confine::BWRAP_PROGRAM);
            let mut profile = ConfineProfile::new(
                worktree,
                vec![root.wishes_dir(), root.memory_dir()],
                network.clone(),
                Vec::new(), // inner_argv filled in by the launcher
            );
            // Override the bwrap program name if injected (for tests /
            // non-standard installs).
            profile.bwrap_program = prog.to_owned();
            // Also bind the specific wish dir read-only so the agent can read
            // its instructions.
            profile.read_only_dirs.push(root.wish_dir(wish_id));
            Some(profile)
        }
        Confinement::UnconfinedUnsafeOverride { ack } => {
            // Loud, unavoidable warning — this is the only unconfined path.
            eprintln!(
                "\n\
                 !!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!\n\
                 WARNING: running a code-modifying short loop UNCONFINED.\n\
                 Confinement is mandatory by policy (ARCHITECTURE.md §11).\n\
                 Override acknowledged: {ack:?}\n\
                 This run is NOT sandboxed. Use only in controlled dev envs.\n\
                 !!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!\n"
            );
            None
        }
    }
}

/// VERIFY + ACCEPT: run the deterministic gates, then stop toward the human.
fn finish_after_implement(
    input: &ShortLoopInput,
    handle: &ShortLoopHandle,
    event_log: &Path,
    reconciled: ReconciledRun,
    worktree: PathBuf,
) -> Result<ShortLoopOutcome, CoreError> {
    let diff = collect_diff_summary(&worktree, &input.base_ref, &reconciled);

    // If the run itself failed outright, fail toward the human before verify.
    if reconciled.outcome == crate::domain::RunOutcome::Failed {
        emit_task_status(event_log, handle, TaskStatus::Running, TaskStatus::Failed)?;
        mark_waiting(
            &input.root,
            handle,
            event_log,
            WorkflowStage::Implementation,
        )?;
        return Ok(ShortLoopOutcome::FailedTowardHuman {
            handle: handle.clone(),
            reason: format!(
                "implementation run did not succeed (exit {:?}); nothing verified",
                reconciled.exit_code
            ),
            verify: Vec::new(),
            diff: Some(diff),
        });
    }

    // Move the workflow stage to verification before running the gates.
    transition_stage(
        &input.root,
        handle,
        event_log,
        WorkflowStage::Implementation,
        WorkflowStage::Verification,
    )?;

    // ── VERIFY: deterministic gates ───────────────────────────────────────────
    let (verify, verify_passed) = run_verify(input, handle, event_log, &worktree)?;

    if !verify_passed {
        // Fail toward the human: do NOT auto-complete, do NOT offer acceptance.
        emit_task_status(event_log, handle, TaskStatus::Running, TaskStatus::Waiting)?;
        mark_waiting(&input.root, handle, event_log, WorkflowStage::Verification)?;
        return Ok(ShortLoopOutcome::FailedTowardHuman {
            handle: handle.clone(),
            reason: "verify did not fully pass; stopped for you to decide".to_owned(),
            verify,
            diff: Some(diff),
        });
    }

    // ── ACCEPT: the only human gate. Stop and wait; never self-accept. ────────
    // The task stays Running / workflow stays in verification until the human
    // accepts. We mark the workflow waiting (execution) so status surfaces it.
    mark_workflow_waiting_execution(&input.root, handle, event_log)?;

    Ok(ShortLoopOutcome::WaitingForAcceptance {
        handle: handle.clone(),
        diff,
        verify,
    })
}

/// Run the configured verify commands plus the diff-non-empty check.
///
/// Returns the per-gate results and whether **every** gate passed. An empty
/// verify config yields a single synthetic `Uncertain` result (ask the user),
/// never a pass.
fn run_verify(
    input: &ShortLoopInput,
    handle: &ShortLoopHandle,
    event_log: &Path,
    worktree: &Path,
) -> Result<(Vec<VerifyResult>, bool), CoreError> {
    let mut results: Vec<VerifyResult> = Vec::new();
    let mut all_pass = true;

    // DiffNonEmpty first: confirm there is work to show.
    let diff_gate = Gate::new(
        "diff-non-empty",
        CheckKind::DiffNonEmpty {
            worktree: worktree.to_owned(),
            base_ref: input.base_ref.clone(),
        },
    );
    let diff_decision = run_gate(event_log, &handle.wish_id, &handle.workflow_id, &diff_gate)?;
    if !diff_decision.proceed {
        all_pass = false;
    }
    results.push(VerifyResult {
        gate: diff_gate.name.clone(),
        outcome: diff_decision.outcome,
    });

    // No verify commands configured → Uncertain (ask the user), never a pass.
    if input.verify.is_empty() {
        // Emit a GateFailed[uncertain] via a trivially-failing check would be
        // wrong (it would run a command). Instead synthesize the Uncertain
        // result and emit the event directly.
        let reason = "no verify commands configured — confirm this change by hand".to_owned();
        append_event(
            event_log,
            &Event::new(EventKind::GateFailed {
                wish_id: handle.wish_id.clone(),
                workflow_id: handle.workflow_id.clone(),
                gate: "verify-config".to_owned(),
                reason: format!("[uncertain] {reason}"),
            }),
        )?;
        results.push(VerifyResult {
            gate: "verify-config".to_owned(),
            outcome: GateOutcome::Uncertain { reason },
        });
        all_pass = false;
        return Ok((results, all_pass));
    }

    // Each configured command becomes a Command gate run in the worktree.
    for (i, argv) in input.verify.commands.iter().enumerate() {
        let name = verify_gate_name(argv, i);
        let gate = Gate::new(
            name,
            CheckKind::Command {
                argv: argv.clone(),
                working_dir: worktree.to_owned(),
            },
        );
        let decision = run_gate(event_log, &handle.wish_id, &handle.workflow_id, &gate)?;
        if !decision.proceed {
            all_pass = false;
        }
        results.push(VerifyResult {
            gate: gate.name.clone(),
            outcome: decision.outcome,
        });
    }

    Ok((results, all_pass))
}

/// Derive a stable, readable gate name from a verify command's argv.
fn verify_gate_name(argv: &[String], index: usize) -> String {
    match argv.first() {
        Some(prog) if !prog.is_empty() => format!("verify-{prog}"),
        _ => format!("verify-{index}"),
    }
}

// ── Acceptance API ──────────────────────────────────────────────────────────────

/// Record the human's **acceptance** of a short-loop result.
///
/// Appends `UserApproved`, marks the task done, the workflow completed, and the
/// wish completed — each via an event, preserving the state-hole invariant.
///
/// This is the engine's only path to completion; [`run_short_loop`] never calls
/// it. Call it after the human has explicitly accepted the diff.
///
/// # Errors
///
/// Returns [`CoreError`] on I/O / event-log / snapshot failures or if the
/// workflow or wish snapshot cannot be found.
pub fn accept_short_loop(root: &Root, handle: &ShortLoopHandle) -> Result<(), CoreError> {
    let event_log = root.workflow_events_jsonl(&handle.wish_id, &handle.workflow_id);

    // 1. UserApproved (the human gate).
    record_user_approved(
        &event_log,
        &handle.wish_id,
        &handle.workflow_id,
        ACCEPT_ACTION,
    )?;

    // 2. Task done.
    emit_task_status(&event_log, handle, TaskStatus::Running, TaskStatus::Done)?;
    append_event(
        &event_log,
        &Event::new(EventKind::TaskCompleted {
            wish_id: handle.wish_id.clone(),
            workflow_id: handle.workflow_id.clone(),
            task_id: handle.task_id.clone(),
            // A completion with no live run id references the task's run slot;
            // reconcile reads the real run from git. Use RUN-000000 as the
            // "no specific run" sentinel the projection tolerates.
            run_id: crate::domain::RunId::from_number(0),
        }),
    )?;

    // 3. Workflow → completion stage + succeeded execution + finished.
    transition_stage(
        root,
        handle,
        &event_log,
        WorkflowStage::Verification,
        WorkflowStage::Completion,
    )?;
    set_workflow_execution(root, handle, &event_log, WorkflowExecution::Succeeded)?;
    append_event(
        &event_log,
        &Event::new(EventKind::WorkflowFinished {
            wish_id: handle.wish_id.clone(),
            workflow_id: handle.workflow_id.clone(),
            execution: WorkflowExecution::Succeeded,
        }),
    )?;

    // 4. Wish completed (system-wide log of record + wish snapshot).
    complete_wish(root, &handle.wish_id)?;

    Ok(())
}

/// Record the human's **rejection** of a short-loop result.
///
/// Per ARCHITECTURE.md §6 the user decides fix-forward or reopen; for M2 we only
/// record the rejection (a `UserRejected` event with the reason) and leave the
/// workflow `waiting_for_user`. We do **not** build the fix-forward loop here and
/// we do **not** complete the wish.
///
/// # Errors
///
/// Returns [`CoreError`] on I/O / event-log / snapshot failures.
pub fn reject_short_loop(
    root: &Root,
    handle: &ShortLoopHandle,
    reason: impl Into<String>,
) -> Result<(), CoreError> {
    let event_log = root.workflow_events_jsonl(&handle.wish_id, &handle.workflow_id);

    record_user_rejected(
        &event_log,
        &handle.wish_id,
        &handle.workflow_id,
        ACCEPT_ACTION,
        reason,
    )?;

    // The workflow stays waiting for the user; mark it explicitly so status
    // surfaces it. The wish is NOT completed.
    mark_workflow_waiting_execution(root, handle, &event_log)?;
    Ok(())
}

// ── CAPTURE helpers ──────────────────────────────────────────────────────────────

/// Load the existing wish snapshot, erroring if it is missing.
fn load_wish(root: &Root, wish_id: &WishId) -> Result<Wish, CoreError> {
    let path = root.wish_yaml(wish_id);
    match read_snapshot::<Wish>(&path)? {
        Some(w) => Ok(w),
        None => Err(CoreError::WishNotFound {
            id: wish_id.as_str().to_owned(),
        }),
    }
}

/// Allocate the next `WF-NNNN` within the wish by scanning its workflows dir.
fn allocate_workflow_id(root: &Root, wish_id: &WishId) -> Result<WorkflowId, CoreError> {
    let dir = root.workflows_dir(wish_id);
    let entries = match std::fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(WorkflowId::from_number(1));
        }
        Err(source) => {
            return Err(CoreError::Io {
                path: dir.clone(),
                source,
            });
        }
    };
    let mut max: u32 = 0;
    for entry in entries {
        let entry = entry.map_err(|source| CoreError::Io {
            path: dir.clone(),
            source,
        })?;
        let name = entry.file_name();
        if let Ok(id) = WorkflowId::parse(&name.to_string_lossy())
            && let Some(digits) = id.as_str().strip_prefix("WF-")
            && let Ok(n) = digits.parse::<u32>()
            && n > max
        {
            max = n;
        }
    }
    Ok(WorkflowId::from_number(max.saturating_add(1).max(1)))
}

/// Create the workflow directory tree, write the workflow + task snapshots, and
/// emit `WorkflowCreated`, `TaskCreated`, and the `capture → implementation`
/// stage transition. Returns the workflow event-log path.
fn scaffold_workflow(
    root: &Root,
    wish: &Wish,
    workflow_id: &WorkflowId,
    task_id: &TaskId,
    template: &ShortTemplate,
    runtime: AgentRuntime,
) -> Result<PathBuf, CoreError> {
    let wish_id = &wish.id;

    // Directory tree.
    ensure_dir(&root.workflow_dir(wish_id, workflow_id))?;
    ensure_dir(&root.tasks_dir(wish_id, workflow_id))?;
    ensure_dir(&root.artifacts_dir(wish_id, workflow_id))?;

    let event_log = root.workflow_events_jsonl(wish_id, workflow_id);
    let now = now_date_string();

    // ── WorkflowCreated (event first) ─────────────────────────────────────────
    append_event(
        &event_log,
        &Event::new(EventKind::WorkflowCreated {
            wish_id: wish_id.clone(),
            workflow_id: workflow_id.clone(),
        }),
    )?;

    // Workflow starts at capture / queued (mirrors the replay default).
    let mut workflow = Workflow {
        schema_version: SCHEMA_VERSION,
        id: workflow_id.clone(),
        wish: wish_id.clone(),
        template: template.name.clone(),
        stage: WorkflowStage::Capture,
        execution: WorkflowExecution::Queued,
        created_at: now.clone(),
        updated_at: now.clone(),
    };
    write_snapshot(&root.workflow_yaml(wish_id, workflow_id), &workflow)?;

    // ── TaskCreated ───────────────────────────────────────────────────────────
    let task_title = format!("Implement: {}", wish.title);
    append_event(
        &event_log,
        &Event::new(EventKind::TaskCreated {
            wish_id: wish_id.clone(),
            workflow_id: workflow_id.clone(),
            task_id: task_id.clone(),
            title: task_title.clone(),
        }),
    )?;

    let runtime_name = match runtime {
        AgentRuntime::ClaudeCode => "claude-code",
        AgentRuntime::OpenCode => "opencode",
    };
    let task = Task {
        id: task_id.clone(),
        title: task_title,
        status: TaskStatus::Pending,
        agent: TaskAgent {
            profile: AGENT_PROFILE.to_owned(),
            runtime: runtime_name.to_owned(),
            model: None,
        },
        dependencies: Vec::new(),
        workspace: None,
        inputs: Vec::new(),
        outputs: Vec::new(),
        limits: default_task_limits(wish),
    };
    write_snapshot(&root.task_yaml(wish_id, workflow_id, task_id), &task)?;

    // ── Stage transition capture → implementation ─────────────────────────────
    append_event(
        &event_log,
        &Event::new(EventKind::WorkflowStageChanged {
            wish_id: wish_id.clone(),
            workflow_id: workflow_id.clone(),
            payload: WorkflowStageChangedPayload {
                from: WorkflowStage::Capture,
                to: WorkflowStage::Implementation,
            },
        }),
    )?;
    // Also move execution to running now that work begins.
    append_event(
        &event_log,
        &Event::new(EventKind::WorkflowExecutionChanged {
            wish_id: wish_id.clone(),
            workflow_id: workflow_id.clone(),
            payload: crate::store::events::WorkflowExecutionChangedPayload {
                from: WorkflowExecution::Queued,
                to: WorkflowExecution::Running,
            },
        }),
    )?;
    workflow.stage = WorkflowStage::Implementation;
    workflow.execution = WorkflowExecution::Running;
    workflow.updated_at = now;
    write_snapshot(&root.workflow_yaml(wish_id, workflow_id), &workflow)?;

    Ok(event_log)
}

/// Derive per-task limits from the wish, with sane defaults.
fn default_task_limits(_wish: &Wish) -> TaskLimits {
    TaskLimits {
        max_attempts: 1,
        timeout_minutes: 30,
        token_budget: 0,
        cost_budget_usd: 0.0,
        max_tool_repeats: 10,
    }
}

/// Build the agent prompt from the wish.
fn build_prompt(wish: &Wish) -> String {
    format!(
        "# Task\n\n\
         {title}\n\n\
         {body}\n\n\
         # Instructions\n\n\
         Implement this. Make focused commits in this worktree. Keep the change \
         minimal and reviewable. Do not push; the orchestrator reads your commits \
         from git.\n",
        title = wish.title,
        body = wish.description,
    )
}

// ── Transition helpers (each emits its event) ────────────────────────────────────

/// Record the task's workspace (branch) in its snapshot. Best-effort snapshot
/// update — the branch already exists in git regardless.
fn update_task_workspace(
    root: &Root,
    wish_id: &WishId,
    workflow_id: &WorkflowId,
    task_id: &TaskId,
    _base_ref: &str,
) -> Result<(), CoreError> {
    let path = root.task_yaml(wish_id, workflow_id, task_id);
    if let Some(mut task) = read_snapshot::<Task>(&path)? {
        task.workspace = Some(TaskWorkspace {
            repository: wish_id.as_str().to_owned(),
            branch: task_branch_name(wish_id, &task_id.as_str().to_lowercase()),
        });
        write_snapshot(&path, &task)?;
    }
    Ok(())
}

/// Emit a `TaskStatusChanged` event (state-hole invariant).
fn emit_task_status(
    event_log: &Path,
    handle: &ShortLoopHandle,
    from: TaskStatus,
    to: TaskStatus,
) -> Result<(), CoreError> {
    append_event(
        event_log,
        &Event::new(EventKind::TaskStatusChanged {
            wish_id: handle.wish_id.clone(),
            workflow_id: handle.workflow_id.clone(),
            task_id: handle.task_id.clone(),
            payload: crate::store::events::TaskStatusChangedPayload { from, to },
        }),
    )
}

/// Move the workflow stage and update its snapshot, emitting the stage event.
fn transition_stage(
    root: &Root,
    handle: &ShortLoopHandle,
    event_log: &Path,
    from: WorkflowStage,
    to: WorkflowStage,
) -> Result<(), CoreError> {
    append_event(
        event_log,
        &Event::new(EventKind::WorkflowStageChanged {
            wish_id: handle.wish_id.clone(),
            workflow_id: handle.workflow_id.clone(),
            payload: WorkflowStageChangedPayload { from, to },
        }),
    )?;
    if let Some(mut wf) =
        read_snapshot::<Workflow>(&root.workflow_yaml(&handle.wish_id, &handle.workflow_id))?
    {
        wf.stage = to;
        wf.updated_at = now_date_string();
        write_snapshot(
            &root.workflow_yaml(&handle.wish_id, &handle.workflow_id),
            &wf,
        )?;
    }
    Ok(())
}

/// Set the workflow execution status and update its snapshot, emitting the event.
fn set_workflow_execution(
    root: &Root,
    handle: &ShortLoopHandle,
    event_log: &Path,
    to: WorkflowExecution,
) -> Result<(), CoreError> {
    let from =
        read_snapshot::<Workflow>(&root.workflow_yaml(&handle.wish_id, &handle.workflow_id))?
            .map(|w| w.execution)
            .unwrap_or(WorkflowExecution::Running);
    append_event(
        event_log,
        &Event::new(EventKind::WorkflowExecutionChanged {
            wish_id: handle.wish_id.clone(),
            workflow_id: handle.workflow_id.clone(),
            payload: crate::store::events::WorkflowExecutionChangedPayload { from, to },
        }),
    )?;
    if let Some(mut wf) =
        read_snapshot::<Workflow>(&root.workflow_yaml(&handle.wish_id, &handle.workflow_id))?
    {
        wf.execution = to;
        wf.updated_at = now_date_string();
        write_snapshot(
            &root.workflow_yaml(&handle.wish_id, &handle.workflow_id),
            &wf,
        )?;
    }
    Ok(())
}

/// Mark the workflow `waiting` (execution) — the "fail toward the human" state.
fn mark_workflow_waiting_execution(
    root: &Root,
    handle: &ShortLoopHandle,
    event_log: &Path,
) -> Result<(), CoreError> {
    set_workflow_execution(root, handle, event_log, WorkflowExecution::Waiting)
}

/// Mark the workflow waiting-for-user at `stage` and the wish waiting-for-user.
///
/// This is the fail-toward-human terminal state: the workflow execution becomes
/// `waiting`, the wish status becomes `waiting_for_user`, each via an event.
fn mark_waiting(
    root: &Root,
    handle: &ShortLoopHandle,
    event_log: &Path,
    stage: WorkflowStage,
) -> Result<(), CoreError> {
    // Ensure the stage snapshot reflects where we stopped (no-op if already there).
    if let Some(mut wf) =
        read_snapshot::<Workflow>(&root.workflow_yaml(&handle.wish_id, &handle.workflow_id))?
    {
        if wf.stage != stage {
            wf.stage = stage;
        }
        wf.updated_at = now_date_string();
        write_snapshot(
            &root.workflow_yaml(&handle.wish_id, &handle.workflow_id),
            &wf,
        )?;
    }
    set_workflow_execution(root, handle, event_log, WorkflowExecution::Waiting)?;
    set_wish_status(root, &handle.wish_id, WishStatus::WaitingForUser)?;
    Ok(())
}

/// Mark the wish completed: emit `WishStatusChanged` + `WishCompleted` to the
/// orchestrator log and update the wish snapshot.
fn complete_wish(root: &Root, wish_id: &WishId) -> Result<(), CoreError> {
    set_wish_status(root, wish_id, WishStatus::Completed)?;
    append_event(
        &root.orchestrator_log(),
        &Event::new(EventKind::WishCompleted {
            wish_id: wish_id.clone(),
        }),
    )
}

/// Update the wish status, emitting a `WishStatusChanged` to the orchestrator log
/// and writing the wish snapshot.
fn set_wish_status(root: &Root, wish_id: &WishId, to: WishStatus) -> Result<(), CoreError> {
    let path = root.wish_yaml(wish_id);
    let mut wish = match read_snapshot::<Wish>(&path)? {
        Some(w) => w,
        None => {
            return Err(CoreError::WishNotFound {
                id: wish_id.as_str().to_owned(),
            });
        }
    };
    let from = wish.status;
    if from == to {
        return Ok(());
    }
    ensure_dir(&root.logs_dir())?;
    append_event(
        &root.orchestrator_log(),
        &Event::new(EventKind::WishStatusChanged {
            wish_id: wish_id.clone(),
            from,
            to,
        }),
    )?;
    wish.status = to;
    wish.updated_at = now_date_string();
    write_snapshot(&path, &wish)?;
    Ok(())
}

// ── Diff summary ─────────────────────────────────────────────────────────────────

/// Collect a readable summary of the implementation's work from git + reconcile.
fn collect_diff_summary(
    worktree: &Path,
    base_ref: &str,
    reconciled: &ReconciledRun,
) -> DiffSummary {
    let commit_subjects = reconciled
        .commits
        .iter()
        .map(|c| c.subject.clone())
        .collect();
    let changed_files = reconciled
        .changed_files
        .iter()
        .map(|c| format!("{} {}", c.status.code(), c.path))
        .collect();
    // Full `git diff base..HEAD` text, best-effort: an error here downgrades to
    // an empty string rather than failing the whole loop (the commit subjects
    // and changed-file list already summarise the work).
    let diff_text = git_diff_text(worktree, base_ref).unwrap_or_default();
    DiffSummary {
        commit_subjects,
        changed_files,
        diff_text,
    }
}

/// Run `git -C <worktree> diff <base_ref>..HEAD` and return its stdout.
///
/// Argv list, never `sh -c`. A non-zero exit returns `None` (best-effort).
fn git_diff_text(worktree: &Path, base_ref: &str) -> Option<String> {
    let range = format!("{base_ref}..HEAD");
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(worktree)
        .args(["diff", &range])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).into_owned())
}

// ── Small shared helpers ──────────────────────────────────────────────────────────

fn ensure_dir(path: &Path) -> Result<(), CoreError> {
    std::fs::create_dir_all(path).map_err(|source| CoreError::Io {
        path: path.to_owned(),
        source,
    })
}

/// Today's date as `YYYY-MM-DD` (UTC). Mirrors the helper in `wish.rs`; kept
/// local so this module has no cross-module private dependency.
fn now_date_string() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let days = secs / 86400;
    let (y, m, d) = days_to_ymd(days);
    format!("{y:04}-{m:02}-{d:02}")
}

fn days_to_ymd(days: u64) -> (u64, u64, u64) {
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

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        domain::{RunOutcome, WishKind, WishPriority},
        store::events::read_events,
        wish::{CreateWishParams, create_wish},
    };
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::process::Command as StdCommand;
    use tempfile::TempDir;

    // ── Fake agent helpers ────────────────────────────────────────────────────

    /// Write a fake `claude` that makes a REAL git commit in its worktree (the
    /// process cwd) and writes a `result.json` to stdout.  The commit means
    /// reconcile sees work and DiffNonEmpty passes.
    fn write_fake_committer(dir: &Path, file_name: &str) -> PathBuf {
        let script_path = dir.join("fake_committer");
        // $PWD is the worktree (the launcher sets current_dir to it). We write a
        // file, configure identity (the worktree may not inherit it), commit,
        // then emit a valid structured envelope on stdout.
        let script = format!(
            "#!/bin/sh\n\
             set -e\n\
             printf 'agent work\\n' > {file}\n\
             git add -A\n\
             git -c user.email=agent@reeve.invalid -c user.name='Reeve Agent' commit -q -m 'implement the thing'\n\
             printf '%s' '{envelope}'\n\
             exit 0\n",
            file = file_name,
            envelope = r#"{"is_error":false,"structured_output":{"status":"completed","summary":"did it","artifacts":[]}}"#,
        );
        fs::write(&script_path, script.as_bytes()).expect("write fake_committer");
        let mut perms = fs::metadata(&script_path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod");
        script_path
    }

    /// Write a fake `claude` that makes NO commit (no work) but exits 0 with a
    /// valid envelope.  Used for the no-work path.
    fn write_fake_noop(dir: &Path) -> PathBuf {
        let script_path = dir.join("fake_noop");
        let script = format!(
            "#!/bin/sh\nprintf '%s' '{}'\nexit 0\n",
            r#"{"is_error":false,"structured_output":{"status":"completed","summary":"nothing","artifacts":[]}}"#,
        );
        fs::write(&script_path, script.as_bytes()).expect("write fake_noop");
        let mut perms = fs::metadata(&script_path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod");
        script_path
    }

    /// Initialise a git repo with one base commit on `main`.
    fn init_git_repo(dir: &Path) {
        let run = |args: &[&str]| {
            let status = StdCommand::new("git")
                .arg("-C")
                .arg(dir)
                .args(args)
                .status()
                .expect("spawn git");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["init", "-q"]);
        run(&["config", "user.email", "test@reeve.invalid"]);
        run(&["config", "user.name", "Reeve Test"]);
        run(&["checkout", "-q", "-b", "main"]);
        fs::write(dir.join("README.md"), "base\n").expect("write README");
        run(&["add", "-A"]);
        run(&["commit", "-q", "-m", "base"]);
    }

    /// Scaffold: a reeve root with a created wish, a target git repo, and a
    /// bin dir.  Returns (tempdir, root, repo_path, bin_dir, wish_id).
    fn scaffold(idea: &str) -> (TempDir, Root, PathBuf, PathBuf, WishId) {
        let tmp = TempDir::new().expect("tempdir");
        let root = Root::new(tmp.path().join("reeve"));
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).expect("repo dir");
        init_git_repo(&repo);
        let bin = tmp.path().join("bin");
        fs::create_dir_all(&bin).expect("bin dir");

        let wish_id = create_wish(
            &root,
            CreateWishParams {
                idea: idea.to_owned(),
                title: None,
                kind: WishKind::OneShot,
                priority: WishPriority::Normal,
                repository: None,
            },
        )
        .expect("create_wish");

        (tmp, root, repo, bin, wish_id)
    }

    /// Build a [`ShortLoopInput`] with [`Confinement::UnconfinedUnsafeOverride`]
    /// so composition tests run without needing bubblewrap to be available.
    ///
    /// **Why approach (a)?**  The composition tests (happy path, verify-fails,
    /// no-work, etc.) drive a fake agent binary and test ENGINE LOGIC: event
    /// emission, the state machine, reconcile integration.  Making them run
    /// under bwrap+git-in-sandbox would require the fake-committer script to
    /// work inside the sandbox's gitdir binding, adding fragile OS-namespace
    /// dependencies to deterministic control-plane tests.  The confinement
    /// POLICY is covered by dedicated, focused tests in the policy section
    /// below, which do not require a full short-loop execution.
    fn make_input(
        root: &Root,
        repo: &Path,
        wish_id: &WishId,
        program: &Path,
        verify: VerifyConfig,
    ) -> ShortLoopInput {
        ShortLoopInput {
            root: root.clone(),
            template: ShortTemplate::default(),
            wish_id: wish_id.clone(),
            repo_path: repo.to_owned(),
            base_ref: "main".to_owned(),
            program: program.to_string_lossy().into_owned(),
            runtime: AgentRuntime::ClaudeCode,
            model: None,
            max_budget_usd: 2.00,
            daily_ceiling_usd: None,
            verify,
            confinement: Confinement::UnconfinedUnsafeOverride {
                ack: "test override — engine logic tests do not require bwrap".to_owned(),
            },
            clock: None,
        }
    }

    fn event_kinds(root: &Root, handle: &ShortLoopHandle) -> Vec<String> {
        let log = root.workflow_events_jsonl(&handle.wish_id, &handle.workflow_id);
        read_events(&log)
            .expect("read events")
            .into_iter()
            .map(|e| match &e.kind {
                EventKind::WorkflowCreated { .. } => "WorkflowCreated".to_owned(),
                EventKind::WorkflowStageChanged { payload, .. } => {
                    format!("WorkflowStageChanged:{:?}->{:?}", payload.from, payload.to)
                }
                EventKind::WorkflowExecutionChanged { payload, .. } => {
                    format!(
                        "WorkflowExecutionChanged:{:?}->{:?}",
                        payload.from, payload.to
                    )
                }
                EventKind::WorkflowFinished { execution, .. } => {
                    format!("WorkflowFinished:{execution:?}")
                }
                EventKind::TaskCreated { .. } => "TaskCreated".to_owned(),
                EventKind::TaskStatusChanged { payload, .. } => {
                    format!("TaskStatusChanged:{:?}->{:?}", payload.from, payload.to)
                }
                EventKind::TaskCompleted { .. } => "TaskCompleted".to_owned(),
                EventKind::RunStarted { .. } => "RunStarted".to_owned(),
                EventKind::RunSucceeded { .. } => "RunSucceeded".to_owned(),
                EventKind::RunFailed { .. } => "RunFailed".to_owned(),
                EventKind::GatePassed { gate, .. } => format!("GatePassed:{gate}"),
                EventKind::GateFailed { gate, .. } => format!("GateFailed:{gate}"),
                EventKind::UserApproved { .. } => "UserApproved".to_owned(),
                EventKind::UserRejected { .. } => "UserRejected".to_owned(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    fn handle_of(outcome: &ShortLoopOutcome) -> ShortLoopHandle {
        match outcome {
            ShortLoopOutcome::WaitingForAcceptance { handle, .. }
            | ShortLoopOutcome::FailedTowardHuman { handle, .. }
            | ShortLoopOutcome::KillSwitchEngaged { handle, .. } => handle.clone(),
        }
    }

    // ── Template data representation ───────────────────────────────────────────

    #[test]
    fn short_template_is_data_capture_implement_verify_accept() {
        let t = ShortTemplate::default();
        assert_eq!(t.name, "short");
        assert_eq!(
            t.steps,
            vec![
                TemplateStep::Capture,
                TemplateStep::Implement,
                TemplateStep::Verify,
                TemplateStep::Accept,
            ]
        );
    }

    #[test]
    fn verify_config_default_is_empty() {
        assert!(VerifyConfig::default().is_empty());
        assert!(!VerifyConfig::new(vec![vec!["true".to_owned()]]).is_empty());
    }

    // ── 1. Happy path → waiting for acceptance, no auto-complete ───────────────

    #[test]
    fn happy_path_reaches_waiting_for_acceptance_then_accept_completes() {
        let (_tmp, root, repo, bin, wish_id) = scaffold("add a greeting");
        let fake = write_fake_committer(&bin, "greeting.txt");
        // verify command = `true` passes.
        let verify = VerifyConfig::new(vec![vec!["true".to_owned()]]);
        let mut input = make_input(&root, &repo, &wish_id, &fake, verify);

        let outcome = run_short_loop(&mut input).expect("short loop");
        let handle = handle_of(&outcome);

        // Must reach WAITING-FOR-ACCEPTANCE (not auto-accepted).
        match &outcome {
            ShortLoopOutcome::WaitingForAcceptance { diff, verify, .. } => {
                assert!(
                    !diff.commit_subjects.is_empty(),
                    "diff must show the commit"
                );
                assert!(
                    verify.iter().all(|r| r.is_pass()),
                    "all verify gates must pass: {verify:?}"
                );
            }
            other => panic!("expected WaitingForAcceptance, got {other:?}"),
        }

        // Event log shows the expected prefix, GatePassed(s), and NO completion yet.
        let kinds = event_kinds(&root, &handle);
        assert!(kinds.contains(&"WorkflowCreated".to_owned()), "{kinds:?}");
        assert!(kinds.contains(&"TaskCreated".to_owned()), "{kinds:?}");
        assert!(
            kinds
                .iter()
                .any(|k| k.starts_with("WorkflowStageChanged:Capture->Implementation")),
            "{kinds:?}"
        );
        assert!(kinds.contains(&"RunStarted".to_owned()), "{kinds:?}");
        assert!(kinds.contains(&"RunSucceeded".to_owned()), "{kinds:?}");
        assert!(
            kinds.iter().any(|k| k == "GatePassed:diff-non-empty"),
            "{kinds:?}"
        );
        assert!(
            kinds.iter().any(|k| k == "GatePassed:verify-true"),
            "{kinds:?}"
        );
        assert!(
            !kinds.contains(&"UserApproved".to_owned()),
            "must NOT be approved yet: {kinds:?}"
        );
        assert!(
            !kinds.contains(&"TaskCompleted".to_owned()),
            "must NOT be completed yet: {kinds:?}"
        );

        // The wish is not yet completed.
        let wish = load_wish(&root, &wish_id).expect("wish");
        assert_ne!(wish.status, WishStatus::Completed);

        // ── Record acceptance → completes workflow + wish, emits UserApproved ──
        accept_short_loop(&root, &handle).expect("accept");

        let kinds2 = event_kinds(&root, &handle);
        assert!(kinds2.contains(&"UserApproved".to_owned()), "{kinds2:?}");
        assert!(kinds2.contains(&"TaskCompleted".to_owned()), "{kinds2:?}");
        assert!(
            kinds2
                .iter()
                .any(|k| k.contains("WorkflowFinished:Succeeded")),
            "{kinds2:?}"
        );

        let wish = load_wish(&root, &wish_id).expect("wish");
        assert_eq!(wish.status, WishStatus::Completed, "wish must be completed");

        // WishCompleted in the orchestrator log.
        let orch = read_events(&root.orchestrator_log()).expect("orch events");
        assert!(
            orch.iter()
                .any(|e| matches!(e.kind, EventKind::WishCompleted { .. })),
            "orchestrator log must record WishCompleted"
        );
    }

    // ── 2. Verify fails → fail toward the human, no acceptance ────────────────

    #[test]
    fn verify_fails_path_fails_toward_human() {
        let (_tmp, root, repo, bin, wish_id) = scaffold("add a thing");
        let fake = write_fake_committer(&bin, "thing.txt");
        // verify command = `false` → GateFailed.
        let verify = VerifyConfig::new(vec![vec!["false".to_owned()]]);
        let mut input = make_input(&root, &repo, &wish_id, &fake, verify);

        let outcome = run_short_loop(&mut input).expect("short loop");
        let handle = handle_of(&outcome);

        match &outcome {
            ShortLoopOutcome::FailedTowardHuman { verify, .. } => {
                assert!(
                    verify.iter().any(|r| !r.is_pass()),
                    "a verify gate must have failed: {verify:?}"
                );
            }
            other => panic!("expected FailedTowardHuman, got {other:?}"),
        }

        let kinds = event_kinds(&root, &handle);
        assert!(
            kinds.iter().any(|k| k == "GateFailed:verify-false"),
            "{kinds:?}"
        );
        assert!(
            !kinds.contains(&"UserApproved".to_owned()),
            "no acceptance offered: {kinds:?}"
        );
        assert!(
            !kinds.contains(&"TaskCompleted".to_owned()),
            "must not complete: {kinds:?}"
        );

        // Workflow is waiting, wish is waiting_for_user, not completed.
        let wish = load_wish(&root, &wish_id).expect("wish");
        assert_eq!(wish.status, WishStatus::WaitingForUser);
    }

    // ── 3. No work → DiffNonEmpty uncertain → fail toward the human ───────────

    #[test]
    fn no_work_path_fails_toward_human() {
        let (_tmp, root, repo, bin, wish_id) = scaffold("do nothing");
        let fake = write_fake_noop(&bin);
        // Even with a passing command, no commit means DiffNonEmpty is Uncertain.
        let verify = VerifyConfig::new(vec![vec!["true".to_owned()]]);
        let mut input = make_input(&root, &repo, &wish_id, &fake, verify);

        let outcome = run_short_loop(&mut input).expect("short loop");
        let handle = handle_of(&outcome);

        match &outcome {
            ShortLoopOutcome::FailedTowardHuman { verify, .. } => {
                let diff = verify
                    .iter()
                    .find(|r| r.gate == "diff-non-empty")
                    .expect("diff gate");
                assert!(
                    matches!(diff.outcome, GateOutcome::Uncertain { .. }),
                    "diff gate must be Uncertain with no work: {:?}",
                    diff.outcome
                );
            }
            other => panic!("expected FailedTowardHuman, got {other:?}"),
        }

        let kinds = event_kinds(&root, &handle);
        assert!(
            kinds.iter().any(|k| k == "GateFailed:diff-non-empty"),
            "{kinds:?}"
        );
        assert!(!kinds.contains(&"UserApproved".to_owned()), "{kinds:?}");
        let wish = load_wish(&root, &wish_id).expect("wish");
        assert_eq!(wish.status, WishStatus::WaitingForUser);
    }

    // ── 4. No verify config → Uncertain (ask the user), not a silent pass ─────

    #[test]
    fn no_verify_config_is_uncertain_not_silent_pass() {
        let (_tmp, root, repo, bin, wish_id) = scaffold("change something");
        let fake = write_fake_committer(&bin, "changed.txt");
        // Empty verify config.
        let verify = VerifyConfig::default();
        let mut input = make_input(&root, &repo, &wish_id, &fake, verify);

        let outcome = run_short_loop(&mut input).expect("short loop");
        let handle = handle_of(&outcome);

        match &outcome {
            ShortLoopOutcome::FailedTowardHuman { verify, .. } => {
                // The diff gate passes (there IS a commit), but the verify-config
                // gate is Uncertain — so the loop does NOT reach acceptance.
                let cfg = verify
                    .iter()
                    .find(|r| r.gate == "verify-config")
                    .expect("verify-config result present");
                assert!(
                    matches!(cfg.outcome, GateOutcome::Uncertain { .. }),
                    "empty verify config must be Uncertain: {:?}",
                    cfg.outcome
                );
            }
            other => panic!("expected FailedTowardHuman for empty verify config, got {other:?}"),
        }

        let kinds = event_kinds(&root, &handle);
        assert!(
            kinds.iter().any(|k| k == "GateFailed:verify-config"),
            "an Uncertain verify-config must emit GateFailed: {kinds:?}"
        );
        assert!(
            !kinds.contains(&"UserApproved".to_owned()),
            "no silent pass / acceptance: {kinds:?}"
        );
    }

    // ── 5. Rejection records UserRejected and does not complete the wish ──────

    #[test]
    fn rejection_records_and_does_not_complete_wish() {
        let (_tmp, root, repo, bin, wish_id) = scaffold("add a greeting");
        let fake = write_fake_committer(&bin, "greeting.txt");
        let verify = VerifyConfig::new(vec![vec!["true".to_owned()]]);
        let mut input = make_input(&root, &repo, &wish_id, &fake, verify);

        let outcome = run_short_loop(&mut input).expect("short loop");
        let handle = handle_of(&outcome);
        assert!(matches!(
            outcome,
            ShortLoopOutcome::WaitingForAcceptance { .. }
        ));

        reject_short_loop(&root, &handle, "not what I meant").expect("reject");

        let kinds = event_kinds(&root, &handle);
        assert!(kinds.contains(&"UserRejected".to_owned()), "{kinds:?}");
        assert!(
            !kinds.contains(&"UserApproved".to_owned()),
            "rejection must not approve: {kinds:?}"
        );

        // The reason is recorded.
        let log = root.workflow_events_jsonl(&handle.wish_id, &handle.workflow_id);
        let evs = read_events(&log).expect("events");
        let rejected = evs
            .iter()
            .find_map(|e| match &e.kind {
                EventKind::UserRejected { reason, .. } => Some(reason.clone()),
                _ => None,
            })
            .expect("UserRejected present");
        assert_eq!(rejected, "not what I meant");

        // The wish is NOT completed.
        let wish = load_wish(&root, &wish_id).expect("wish");
        assert_ne!(wish.status, WishStatus::Completed);
    }

    // ── Reconcile sees the work (sanity, ties run to task) ────────────────────

    #[test]
    fn implementation_run_is_reconciled_as_success_with_commit() {
        let (_tmp, root, repo, bin, wish_id) = scaffold("sanity");
        let fake = write_fake_committer(&bin, "s.txt");
        let verify = VerifyConfig::new(vec![vec!["true".to_owned()]]);
        let mut input = make_input(&root, &repo, &wish_id, &fake, verify);

        let outcome = run_short_loop(&mut input).expect("short loop");
        match outcome {
            ShortLoopOutcome::WaitingForAcceptance { diff, .. } => {
                assert_eq!(diff.commit_subjects, vec!["implement the thing".to_owned()]);
                assert!(diff.changed_files.iter().any(|f| f.ends_with("s.txt")));
            }
            other => panic!("expected waiting, got {other:?}"),
        }
        // RunOutcome type is reachable (keeps the import used in a meaningful way).
        let _ = RunOutcome::Success;
    }

    // ══════════════════════════════════════════════════════════════════════════
    // Confinement policy tests (issue #13)
    //
    // These tests prove the POLICY layer, not the full engine execution.
    // They do not require bwrap to be installed; bwrap availability is made
    // injectable via Confinement::Required { bwrap_program: Some("...") }.
    // ══════════════════════════════════════════════════════════════════════════

    // ── P1. Default Confinement is Required, not UnconfinedUnsafeOverride ──────

    #[test]
    fn default_confinement_is_required() {
        let c = Confinement::default();
        assert!(
            matches!(c, Confinement::Required { .. }),
            "default Confinement must be Required, got {c:?}"
        );
    }

    #[test]
    fn default_confinement_has_blocked_network() {
        let c = Confinement::default();
        match c {
            Confinement::Required { network, .. } => {
                assert_eq!(
                    network,
                    NetworkPolicy::Blocked,
                    "default network policy must be Blocked"
                );
            }
            Confinement::UnconfinedUnsafeOverride { .. } => {
                panic!("default must be Required, not UnconfinedUnsafeOverride");
            }
        }
    }

    // ── P2. Required + bwrap unavailable → FailedTowardHuman, NO run spawned ───

    /// Uses a fake-binary marker to prove no run was spawned.
    #[test]
    fn required_confinement_bwrap_unavailable_fails_toward_human_no_run() {
        let (_tmp, root, repo, bin, wish_id) = scaffold("confine test");

        // The marker file: its presence proves the fake binary was executed.
        let marker = _tmp.path().join("AGENT_RAN");

        // Write a fake agent that creates the marker then exits 0.
        let fake = {
            let script_path = bin.join("fake_agent_marker");
            let script = format!(
                "#!/bin/sh\ntouch {}\nprintf '%s' '{}'\nexit 0\n",
                marker.display(),
                r#"{"is_error":false,"structured_output":{"status":"completed","summary":"ran","artifacts":[]}}"#,
            );
            fs::write(&script_path, script.as_bytes()).expect("write");
            let mut perms = fs::metadata(&script_path).expect("meta").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script_path, perms).expect("chmod");
            script_path
        };

        let verify = VerifyConfig::new(vec![vec!["true".to_owned()]]);
        let mut input = ShortLoopInput {
            root: root.clone(),
            template: ShortTemplate::default(),
            wish_id: wish_id.clone(),
            repo_path: repo.clone(),
            base_ref: "main".to_owned(),
            program: fake.to_string_lossy().into_owned(),
            runtime: AgentRuntime::ClaudeCode,
            model: None,
            max_budget_usd: 2.00,
            daily_ceiling_usd: None,
            verify,
            // Inject a definitely-nonexistent bwrap program so the probe always
            // returns false without disabling user namespaces on this host.
            confinement: Confinement::Required {
                network: NetworkPolicy::Blocked,
                bwrap_program: Some("definitely-not-a-real-bwrap-binary-xyz".to_owned()),
            },
            clock: None,
        };

        let outcome = run_short_loop(&mut input).expect("short loop must not error");

        // Must be FailedTowardHuman with the confinement refusal reason.
        match &outcome {
            ShortLoopOutcome::FailedTowardHuman {
                reason,
                verify,
                diff,
                ..
            } => {
                assert!(
                    reason.contains("confinement required"),
                    "reason must mention confinement: {reason:?}"
                );
                assert!(
                    reason.contains("bubblewrap"),
                    "reason must mention bubblewrap: {reason:?}"
                );
                assert!(verify.is_empty(), "no verify should have run: {verify:?}");
                assert!(diff.is_none(), "no diff before confinement refusal");
            }
            other => panic!("expected FailedTowardHuman, got {other:?}"),
        }

        // The agent marker must NOT exist — no run was spawned.
        assert!(
            !marker.exists(),
            "the agent marker exists — the fake binary ran when confinement should have blocked it"
        );

        // The event log must contain a GateFailed event for the confinement preflight.
        let handle = handle_of(&outcome);
        let kinds = event_kinds(&root, &handle);
        assert!(
            kinds
                .iter()
                .any(|k| k == "GateFailed:confinement-preflight"),
            "GateFailed:confinement-preflight must be in the event log: {kinds:?}"
        );
        // No RunStarted must have been emitted.
        assert!(
            !kinds.contains(&"RunStarted".to_owned()),
            "RunStarted must NOT appear when confinement is refused: {kinds:?}"
        );
    }

    // ── P3. Built ConfineProfile has the right binds and network policy ────────

    #[test]
    fn required_confinement_builds_profile_with_correct_binds() {
        use crate::confine::build_bwrap_argv;

        let tmp = tempfile::TempDir::new().expect("tempdir");
        let root = Root::new(tmp.path().join("reeve"));
        let worktree = tmp.path().join("worktree");
        let wish_id = WishId::from_number(1);

        let confinement = Confinement::Required {
            network: NetworkPolicy::Blocked,
            bwrap_program: None,
        };

        // Build the profile as the engine would.
        let profile = resolve_confine_profile(&confinement, &worktree, &root, &wish_id)
            .expect("Required confinement must yield Some(profile)");

        // Worktree must be the read-write bind.
        assert_eq!(profile.worktree, worktree, "worktree must match");

        // Wishes dir + memory dir must be in read_only_dirs.
        let wishes = root.wishes_dir();
        let memory = root.memory_dir();
        assert!(
            profile.read_only_dirs.contains(&wishes),
            "wishes dir must be a read-only bind: {:?} not in {:?}",
            wishes,
            profile.read_only_dirs
        );
        assert!(
            profile.read_only_dirs.contains(&memory),
            "memory dir must be a read-only bind: {:?} not in {:?}",
            memory,
            profile.read_only_dirs
        );

        // Network policy must be Blocked.
        assert_eq!(
            profile.network,
            NetworkPolicy::Blocked,
            "network must be Blocked"
        );

        // Verify via build_bwrap_argv that the worktree is --bind (rw) and
        // the wishes/memory dirs are --ro-bind (ro).
        let profile_with_inner = crate::confine::ConfineProfile {
            inner_argv: vec!["true".to_owned()],
            ..profile.clone()
        };
        let argv = build_bwrap_argv(&profile_with_inner);

        // Worktree must appear after --bind (not --ro-bind).
        let bind_pos = argv
            .iter()
            .position(|a| a == "--bind")
            .expect("--bind must be present");
        let wt_str = worktree.to_string_lossy().into_owned();
        assert_eq!(argv[bind_pos + 1], wt_str, "worktree source under --bind");
        assert_eq!(argv[bind_pos + 2], wt_str, "worktree dest under --bind");

        // Wishes dir must appear after --ro-bind.
        let wishes_str = wishes.to_string_lossy().into_owned();
        let ro_binds: Vec<(&String, &String)> = argv
            .windows(3)
            .filter(|w| w[0] == "--ro-bind")
            .map(|w| (&w[1], &w[2]))
            .collect();
        assert!(
            ro_binds
                .iter()
                .any(|(s, d)| s.as_str() == wishes_str && d.as_str() == wishes_str),
            "wishes dir must be a --ro-bind: {ro_binds:?}"
        );
    }

    #[test]
    fn required_confinement_allowlist_policy_propagated() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let root = Root::new(tmp.path().join("reeve"));
        let worktree = tmp.path().join("worktree");
        let wish_id = WishId::from_number(1);

        let confinement = Confinement::Required {
            network: NetworkPolicy::AllowList {
                proxy: "http://127.0.0.1:8080".to_owned(),
                endpoints: vec!["api.anthropic.com".to_owned()],
            },
            bwrap_program: None,
        };

        let profile = resolve_confine_profile(&confinement, &worktree, &root, &wish_id)
            .expect("Required confinement must yield Some(profile)");

        match &profile.network {
            NetworkPolicy::AllowList { proxy, endpoints } => {
                assert_eq!(proxy, "http://127.0.0.1:8080");
                assert_eq!(endpoints, &["api.anthropic.com".to_owned()]);
            }
            other => panic!("expected AllowList, got {other:?}"),
        }
    }

    // ── P4. UnconfinedUnsafeOverride is the ONLY path without bwrap ───────────

    #[test]
    fn unconfined_override_yields_none_profile() {
        let tmp = tempfile::TempDir::new().expect("tempdir");
        let root = Root::new(tmp.path().join("reeve"));
        let worktree = tmp.path().join("worktree");
        let wish_id = WishId::from_number(1);

        let confinement = Confinement::UnconfinedUnsafeOverride {
            ack: "test-ack".to_owned(),
        };

        let profile = resolve_confine_profile(&confinement, &worktree, &root, &wish_id);
        assert!(
            profile.is_none(),
            "UnconfinedUnsafeOverride must yield None (no bwrap sandbox)"
        );
    }

    #[test]
    fn preflight_allows_unconfined_override_regardless_of_bwrap() {
        // Even with a fake bwrap that cannot work, the override should pass.
        let confinement = Confinement::UnconfinedUnsafeOverride {
            ack: "acknowledged".to_owned(),
        };
        let result = preflight_confinement(&confinement);
        assert!(
            result.is_none(),
            "UnconfinedUnsafeOverride must pass preflight regardless of bwrap: {result:?}"
        );
    }

    #[test]
    fn preflight_refuses_required_with_fake_bwrap() {
        let confinement = Confinement::Required {
            network: NetworkPolicy::Blocked,
            bwrap_program: Some("definitely-not-a-real-bwrap-binary-xyz".to_owned()),
        };
        let result = preflight_confinement(&confinement);
        assert!(
            result.is_some(),
            "Required confinement with unavailable bwrap must be refused"
        );
        let reason = result.unwrap();
        assert!(reason.contains("confinement required"), "{reason:?}");
        assert!(reason.contains("bubblewrap"), "{reason:?}");
    }

    // ══════════════════════════════════════════════════════════════════════════
    // OpenCode short-loop tests (issue #25)
    // ══════════════════════════════════════════════════════════════════════════

    /// Write a fake `opencode` that makes a git commit (so DiffNonEmpty passes)
    /// and prints OpenCode's own JSON shape (not reeve's envelope) to stdout.
    fn write_fake_opencode_committer(dir: &Path, file_name: &str) -> PathBuf {
        let script_path = dir.join("fake_opencode_committer");
        // OpenCode's output has "type":"message", NOT "is_error"/"structured_output".
        let opencode_json = r#"{"type":"message","content":"done"}"#;
        let script = format!(
            "#!/bin/sh\n\
             set -e\n\
             printf 'opencode work\\n' > {file}\n\
             git add -A\n\
             git -c user.email=agent@reeve.invalid -c user.name='Reeve Agent' \
             commit -q -m 'opencode implements the thing'\n\
             printf '%s' '{json}'\n\
             exit 0\n",
            file = file_name,
            json = opencode_json,
        );
        fs::write(&script_path, script.as_bytes()).expect("write fake_opencode_committer");
        let mut perms = fs::metadata(&script_path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&script_path, perms).expect("chmod");
        script_path
    }

    // ── OpenCode short loop: reaches WaitingForAcceptance, diff surfaced ──────

    #[test]
    fn opencode_short_loop_reaches_waiting_for_acceptance_with_diff() {
        let (_tmp, root, repo, bin, wish_id) = scaffold("opencode task");
        let fake = write_fake_opencode_committer(&bin, "opencode_work.txt");
        let verify = VerifyConfig::new(vec![vec!["true".to_owned()]]);

        let mut input = ShortLoopInput {
            root: root.clone(),
            template: ShortTemplate::default(),
            wish_id: wish_id.clone(),
            repo_path: repo,
            base_ref: "main".to_owned(),
            program: fake.to_string_lossy().into_owned(),
            // Drive the opencode runtime path.
            runtime: AgentRuntime::OpenCode,
            model: Some("anthropic/claude-haiku-4-5".to_owned()),
            max_budget_usd: 2.00,
            daily_ceiling_usd: None,
            verify,
            // No bwrap needed: unconfined for engine logic tests.
            confinement: Confinement::UnconfinedUnsafeOverride {
                ack: "test override — opencode engine logic test".to_owned(),
            },
            clock: None,
        };

        let outcome = run_short_loop(&mut input).expect("opencode short loop");

        // Must reach WAITING-FOR-ACCEPTANCE, same as the Claude path.
        match &outcome {
            ShortLoopOutcome::WaitingForAcceptance { diff, verify, .. } => {
                // The commit made by the fake opencode IS surfaced (filesystem path).
                assert!(
                    !diff.commit_subjects.is_empty(),
                    "diff must show the opencode commit: {diff:?}"
                );
                assert!(
                    diff.commit_subjects.iter().any(|s| s.contains("opencode")),
                    "commit subject must mention opencode: {:?}",
                    diff.commit_subjects
                );
                assert!(
                    verify.iter().all(|r| r.is_pass()),
                    "all verify gates must pass: {verify:?}"
                );
            }
            other => panic!("expected WaitingForAcceptance, got {other:?}"),
        }

        // The event log must contain RunStarted and RunSucceeded.
        let handle = handle_of(&outcome);
        let kinds = event_kinds(&root, &handle);
        assert!(kinds.contains(&"RunStarted".to_owned()), "{kinds:?}");
        assert!(kinds.contains(&"RunSucceeded".to_owned()), "{kinds:?}");
        assert!(
            kinds.iter().any(|k| k == "GatePassed:diff-non-empty"),
            "diff-non-empty gate must pass: {kinds:?}"
        );
        // The engine must NOT have self-accepted.
        assert!(
            !kinds.contains(&"UserApproved".to_owned()),
            "must NOT be auto-approved: {kinds:?}"
        );
    }
}
