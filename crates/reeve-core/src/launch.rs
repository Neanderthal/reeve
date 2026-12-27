//! Launch: spawn a Claude Code (or any injectable CLI) run as a child process.
//!
//! This is the M1 headless launcher: **no tmux**, **no watchdog** (§13 budget
//! watchdog is issue #8 — a clear seam is left below). The truth channel is
//! the filesystem (principle 4); structured output is the fast path on top.
//!
//! # What this module provides
//!
//! - [`RuntimeCapabilities`] — a typed declaration of what a launch script's
//!   CLI supports (resume, structured output, mid-run messaging). The Claude
//!   Code capabilities are in [`CLAUDE_CODE_CAPABILITIES`]; the OpenCode
//!   capabilities are in [`OPENCODE_CAPABILITIES`].
//! - [`ClaudeCodeConfig`] / [`OpenCodeConfig`] — the knobs needed to build
//!   each CLI's argv.
//! - [`AgentCommand`] — a typed union of the two CLI configs, with methods to
//!   build the argv, query capabilities, and name the runtime.
//! - [`build_argv`] — assemble the `Vec<String>` argv from a [`ClaudeCodeConfig`];
//!   no shell string is ever used (`.claude/rules/io-and-processes.md`).
//! - [`build_opencode_argv`] — the same for [`OpenCodeConfig`].
//! - [`LaunchInput`] — everything the launcher needs for one run: command,
//!   workflow context, and the paths the run record will reference.
//! - [`LaunchOutput`] — what the launcher returns: the allocated [`RunId`],
//!   the run directory, and a ready-made [`ReconcileInput`] the caller passes
//!   to [`reconcile_run`] to learn what the run did.
//! - [`launch_run`] — the entry point: allocate a [`RunId`], create the run
//!   directory, write `prompt.md`, emit `RunStarted`, spawn the process with
//!   `std::process::Command` (never `sh -c`), capture stdout → `stdout.log`
//!   and stderr → `stderr.log`, write `result.json` from stdout, write
//!   `run.yaml`, then emit `RunSucceeded` or `RunFailed`. Returns a
//!   [`LaunchOutput`] ready for reconciliation.
//!
//! # Watchdog seam (issue #8)
//!
//! The watchdog will attach *between* the spawn and the wait. The seam is
//! [`WatchdogHook`]: a trait the caller passes in. For now the only
//! implementation is [`NoWatchdog`], which does nothing. Issue #8 replaces it
//! with a live watchdog that reads streamed token usage and signals the process
//! when a cap is crossed (`docs/runtime-safety.md` §2, `ARCHITECTURE.md` §13).
//!
//! # RunId allocation
//!
//! Like [`create_wish`], allocation scans `runs/` for the highest `RUN-NNNNNN`
//! directory and returns `max + 1`, under an exclusive `flock` on the
//! directory. The lock is released after the directory is created so the new
//! ID is visible before the lock drops.
//!
//! # Write order
//!
//! 1. Lock `runs/`, allocate ID, create `runs/RUN-NNNNNN/`, unlock.
//! 2. Write `prompt.md` verbatim (before the process starts — a crash here
//!    leaves the event un-emitted and the directory empty, which is clean).
//! 3. Append `RunStarted` to the workflow event log (event first — log of
//!    record).
//! 4. Spawn the process, capturing stdout and stderr into files.
//! 5. Wait for exit (watchdog seam here).
//! 6. Write `result.json` from stdout (the CLI's JSON envelope).
//! 7. Write `run.yaml` atomically.
//! 8. Append `RunSucceeded` or `RunFailed` to the event log.

use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use serde::{Deserialize, Serialize};

use crate::{
    CoreError,
    budget::{TripInfo, WatchdogGuard, new_trip_info},
    confine::{ConfineProfile, build_bwrap_argv, confined_env},
    daily_budget::{
        DailyLimitOutcome, DayClock, SystemDayClock, check_daily_ceiling, record_run_cost,
    },
    domain::{RunId, TaskId, WishId, WorkflowId},
    layout::Root,
    reconcile::ReconcileInput,
    store::{Event, EventKind, append_event, write_snapshot},
    workspace::starved_env,
};

// ── Capability declaration ────────────────────────────────────────────────────

/// What a particular CLI's launch script supports.
///
/// The glue reads this before relying on a feature; a missing capability
/// means the feature is unavailable, never that it silently fails
/// (`docs/runtime-adapters.md` §4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeCapabilities {
    /// The CLI can resume a previous session rather than restarting from scratch.
    pub resume: bool,
    /// The CLI writes a schema-validated result to its JSON envelope, so the
    /// structured fast path is available.
    pub structured_output: bool,
    /// The caller can send a programmatic message to the running process (e.g.
    /// answer a mid-run question) without restarting it.
    pub mid_run_messaging: bool,
    /// The CLI streams per-token usage events that the watchdog can read to
    /// enforce a budget cap (`docs/runtime-safety.md` §2).
    pub streaming_usage_events: bool,
}

/// Capabilities for Claude Code (`claude`).
///
/// Values are based on the verified invocation in `ARCHITECTURE.md` §9.
/// `resume` and `mid_run_messaging` are not used in the headless
/// `--bare` invocation targeted by issue #7; both are `false` here.
/// `streaming_usage_events` is deferred to issue #8.
pub const CLAUDE_CODE_CAPABILITIES: RuntimeCapabilities = RuntimeCapabilities {
    resume: false,
    structured_output: true,
    mid_run_messaging: false,
    streaming_usage_events: false,
};

/// Capabilities for OpenCode (`opencode`).
///
/// `structured_output` is `false`: OpenCode's `--format json` output is
/// OpenCode's own schema, not reeve's `is_error`/`structured_output` envelope.
/// The launcher still writes stdout to `result.json` verbatim, but
/// [`crate::reconcile::reconcile_run`] will not find a matching schema and will
/// fall back to the filesystem path (git commits + changed files + exit code)
/// automatically — this is the baseline path, not second-class
/// (`docs/runtime-adapters.md` §1, `ARCHITECTURE.md` §9).
///
/// `resume` is `true`: OpenCode supports `--continue`/`--session` for resuming
/// a previous session (not yet wired into the short loop, deferred).
///
/// `--auto` (auto-approve permissions) is REQUIRED for unattended runs.
/// Reeve's confinement and credential-starvation are what bound the agent;
/// without `--auto`, OpenCode prompts interactively and blocks the run.
pub const OPENCODE_CAPABILITIES: RuntimeCapabilities = RuntimeCapabilities {
    resume: true,
    structured_output: false,
    mid_run_messaging: false,
    streaming_usage_events: false,
};

// ── Claude Code argv builder ──────────────────────────────────────────────────

/// Configuration for one Claude Code invocation.
///
/// Every field that varies between runs is here; the flags that are always
/// constant (`--bare`, `--output-format json`) are added by [`build_argv`].
///
/// The `program` field defaults to `"claude"` but is overridable, which is
/// the injection point for tests (a fake binary) and for future multi-CLI
/// support.
#[derive(Debug, Clone)]
pub struct ClaudeCodeConfig {
    /// Path to the `claude` binary, or just `"claude"` to find it on `PATH`.
    ///
    /// **Override this in tests** to inject a fake binary; never build a shell
    /// string from it (`io-and-processes.md`).
    pub program: String,

    /// The assembled prompt text. Passed as the `-p` argument.
    pub prompt: String,

    /// Path to the JSON schema file for `--json-schema`.  `None` omits the
    /// flag (useful when the caller has no schema to enforce yet).
    pub schema_path: Option<PathBuf>,

    /// Per-run cost ceiling for `--max-budget-usd`.
    ///
    /// This is the CLI's own innermost cap (`ARCHITECTURE.md` §13). The budget
    /// watchdog (issue #8) enforces the outer per-task / per-wish caps on top.
    pub max_budget_usd: f64,

    /// The git worktree the agent should work in.  Passed as the process's
    /// working directory, **not** as an argument.
    pub worktree: PathBuf,

    /// Directories added with `--add-dir` (wishes dir, memory dir, etc.).
    pub add_dirs: Vec<PathBuf>,
}

/// Configuration for one OpenCode invocation.
///
/// Every field that varies between runs is here; the flags that are always
/// constant (`run`, `--auto`, `--format json`) are added by
/// [`build_opencode_argv`].
///
/// Unlike Claude Code, OpenCode has no `--max-budget-usd` flag and no
/// `--add-dir` flag. The per-run cost cap is enforced only by reeve's external
/// watchdog (issue #8). The worktree and read-only dirs are bound by the
/// confinement profile (bubblewrap), not by CLI flags.
///
/// **`--auto` is required for unattended runs**: without it, OpenCode prompts
/// interactively and blocks. Reeve's confinement and credential-starvation
/// provide the actual security boundary — `--auto` only controls OpenCode's
/// internal permission prompts.
#[derive(Debug, Clone)]
pub struct OpenCodeConfig {
    /// Path to the `opencode` binary, or just `"opencode"` to find it on `PATH`.
    ///
    /// **Override this in tests** to inject a fake binary; never build a shell
    /// string from it (`io-and-processes.md`).
    pub program: String,

    /// The assembled prompt text. Passed as the trailing positional message.
    pub prompt: String,

    /// Model specifier forwarded to `--model` (e.g. `"anthropic/claude-haiku-4-5"`,
    /// `"deepseek/deepseek-flash"`). `None` omits the flag and lets OpenCode use
    /// its configured default.
    pub model: Option<String>,

    /// The git worktree the agent should work in. Used as the process's working
    /// directory (OpenCode operates in the CWD); **not** passed as an argument.
    pub worktree: PathBuf,
}

/// Build the `Vec<String>` argv for an OpenCode invocation.
///
/// The first element is the program itself (`config.program`), so this slice
/// is suitable for `std::process::Command::new(argv[0]).args(&argv[1..])`.
///
/// # Guarantees
///
/// - `run` subcommand is always present.
/// - `--auto` is **always** included (required for unattended runs).
/// - `--format json` is **always** included (machine-readable output).
/// - `--model <M>` is added only when `model` is `Some`.
/// - The prompt is the **last** element (trailing positional message).
/// - **No shell string** is ever constructed; the result is a list of tokens.
///
/// # OpenCode and reeve's structured result
///
/// OpenCode's JSON output is its own schema, not reeve's `is_error`/
/// `structured_output` envelope. The launcher writes stdout to `result.json`
/// verbatim, and [`crate::reconcile::reconcile_run`] will not find a matching
/// schema — it falls back to the filesystem path automatically (git commits +
/// changed files + exit code). This is the baseline path documented in
/// `ARCHITECTURE.md` §9 and is not second-class.
pub fn build_opencode_argv(config: &OpenCodeConfig) -> Vec<String> {
    // Fixed prefix: program + subcommand + always-on flags.
    let mut argv = vec![
        config.program.clone(),
        "run".to_owned(),
        "--auto".to_owned(),
        "--format".to_owned(),
        "json".to_owned(),
    ];

    // Model specifier (optional).
    if let Some(model) = &config.model {
        argv.push("--model".to_owned());
        argv.push(model.clone());
    }

    // Prompt as the LAST element (trailing positional message).
    argv.push(config.prompt.clone());

    argv
}

// ── Unified agent command ─────────────────────────────────────────────────────

/// A typed union of the CLI configs for the two supported agent runtimes.
///
/// Pass this as [`LaunchInput::command`] to [`launch_run`]. The enum provides
/// a uniform interface (`build_argv`, `capabilities`, `program`, `prompt`,
/// `worktree`, `runtime_name`) so the launcher does not need to know which
/// runtime is in use.
///
/// Adding a third runtime means adding a new variant here and implementing
/// the methods — the launcher itself is unchanged.
#[derive(Debug, Clone)]
pub enum AgentCommand {
    /// A Claude Code invocation.
    Claude(ClaudeCodeConfig),
    /// An OpenCode invocation.
    OpenCode(OpenCodeConfig),
}

impl AgentCommand {
    /// Build the full argv list for this command.
    ///
    /// `argv[0]` is the program; `argv[1..]` are its arguments.
    /// No shell string is ever constructed.
    pub fn build_argv(&self) -> Vec<String> {
        match self {
            Self::Claude(c) => build_argv(c),
            Self::OpenCode(c) => build_opencode_argv(c),
        }
    }

    /// Capability declaration for this runtime.
    pub fn capabilities(&self) -> RuntimeCapabilities {
        match self {
            Self::Claude(_) => CLAUDE_CODE_CAPABILITIES,
            Self::OpenCode(_) => OPENCODE_CAPABILITIES,
        }
    }

    /// The program name / path (argv[0] before wrapping in bwrap).
    pub fn program(&self) -> &str {
        match self {
            Self::Claude(c) => &c.program,
            Self::OpenCode(c) => &c.program,
        }
    }

    /// The assembled prompt text.
    pub fn prompt(&self) -> &str {
        match self {
            Self::Claude(c) => &c.prompt,
            Self::OpenCode(c) => &c.prompt,
        }
    }

    /// The git worktree the agent should work in (process CWD).
    pub fn worktree(&self) -> &Path {
        match self {
            Self::Claude(c) => &c.worktree,
            Self::OpenCode(c) => &c.worktree,
        }
    }

    /// A stable string identifying the runtime (written into `run.yaml`).
    pub fn runtime_name(&self) -> &'static str {
        match self {
            Self::Claude(_) => "claude-code",
            Self::OpenCode(_) => "opencode",
        }
    }
}

/// Build the `Vec<String>` argv for a Claude Code invocation.
///
/// The first element is the program itself (`config.program`), so this slice
/// is suitable for `std::process::Command::new(argv[0]).args(&argv[1..])`.
///
/// # Guarantees
///
/// - `--bare` is **always** included (untrusted repo; `ARCHITECTURE.md` §9,
///   principle 7).
/// - `--output-format json` is **always** included (the JSON envelope is how
///   the glue reads the structured result).
/// - `--max-budget-usd <value>` is always included with the configured cap.
/// - `-p <prompt>` is always included.
/// - Each path in `add_dirs` becomes `--add-dir <path>` (paths not shell-escaped,
///   passed as separate arguments).
/// - `--json-schema <path>` is added only when `schema_path` is `Some`.
/// - **No shell string** is ever constructed; the result is a list of tokens.
pub fn build_argv(config: &ClaudeCodeConfig) -> Vec<String> {
    let mut argv = Vec::new();

    // Program name / path — the injection point for tests.
    argv.push(config.program.clone());

    // Prompt (-p): the assembled instruction to the agent.
    argv.push("-p".to_owned());
    argv.push(config.prompt.clone());

    // Always: headless structured-output flags.
    argv.push("--bare".to_owned());
    argv.push("--output-format".to_owned());
    argv.push("json".to_owned());

    // Per-run cost ceiling.
    argv.push("--max-budget-usd".to_owned());
    argv.push(format!("{:.2}", config.max_budget_usd));

    // JSON schema (optional).
    if let Some(schema) = &config.schema_path {
        argv.push("--json-schema".to_owned());
        argv.push(schema.to_string_lossy().into_owned());
    }

    // Added directories (wishes, memory, …).
    for dir in &config.add_dirs {
        argv.push("--add-dir".to_owned());
        argv.push(dir.to_string_lossy().into_owned());
    }

    argv
}

// ── Watchdog types are defined in budget.rs; re-exported here for callers ─────
//
// Issue #8 moved WatchdogHook, NoWatchdog, LiveWatchdog, and the budget cap
// types to `crate::budget`.  They are imported at the top of this file and
// re-exported below so callers that import from `crate::launch` continue to
// work without changes.

pub use crate::budget::{
    Caps, LiveWatchdog, NoWatchdog, TripRecord, UsageSample, UsageSink, WatchdogConfig,
    WatchdogHook,
};
// WatchdogGuard, TripInfo, and new_trip_info are used internally by
// launch_run; callers can import them from crate::budget directly.

// ── Run record ────────────────────────────────────────────────────────────────

/// The `run.yaml` record written alongside logs and `result.json`.
///
/// Mirrors `docs/storage-format.md` §6 and §8.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub schema_version: u32,
    pub id: RunId,
    /// Task this run belongs to, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<TaskId>,
    pub workflow_id: WorkflowId,
    pub wish_id: WishId,
    pub agent_profile: String,
    pub runtime: String,
    pub started_at: String,
    pub ended_at: String,
    pub exit_code: i32,
    /// Program + argv used to launch the CLI, without secrets.
    pub argv: Vec<String>,
}

// ── Launcher input / output ────────────────────────────────────────────────────

/// Everything the launcher needs to execute one run.
pub struct LaunchInput {
    /// The agent command: which runtime to use and all its per-run parameters.
    ///
    /// Use [`AgentCommand::Claude`] for Claude Code and
    /// [`AgentCommand::OpenCode`] for OpenCode.
    pub command: AgentCommand,

    /// Workflow context, used to attribute events and write the run record.
    pub wish_id: WishId,
    pub workflow_id: WorkflowId,
    /// Task this run belongs to, if known.
    pub task_id: Option<TaskId>,
    /// Agent profile name (e.g. `"developer"`), written into the run record.
    pub agent_profile: String,

    /// The workflow event log to append `RunStarted` / `RunSucceeded` /
    /// `RunFailed` events to.
    pub event_log: PathBuf,

    /// The reeve root used for path helpers and ID allocation.
    pub root: Root,

    /// The git `base_ref` the worktree branched from, forwarded into the
    /// [`ReconcileInput`] the launcher returns.
    pub base_ref: String,

    /// Global daily spend ceiling (USD).
    ///
    /// When `Some(c)`, the launcher checks today's accumulated spend before
    /// spawning; if spend >= `c`, it returns [`LaunchOutcome::KillSwitchEngaged`]
    /// without starting any child process.
    ///
    /// `None` disables the global kill-switch (default — no daily limit).
    pub daily_ceiling_usd: Option<f64>,

    /// Injectable clock for "today" date.  Pass `None` to use the system clock.
    ///
    /// Tests inject a [`crate::daily_budget::FixedDayClock`] to avoid waiting
    /// for real clock ticks.
    pub clock: Option<Box<dyn DayClock>>,

    /// Optional confinement profile (`ARCHITECTURE.md` §11, issue #11).
    ///
    /// When `Some`, the CLI argv is wrapped in a bubblewrap sandbox
    /// ([`build_bwrap_argv`]) and the inner environment is
    /// [`confined_env`] (credential-starved **and** confined, with proxy
    /// variables when the policy is an allow-list). When `None`, the run is
    /// unconfined — allowed only for read-only inspection wishes.
    ///
    /// **TODO (issue #13, M2):** confinement is mandatory, not opt-in, for any
    /// wish that modifies code or touches infrastructure. The mechanism lives
    /// here; issue #13 enforces it at the policy layer so no code-modifying
    /// launch path can leave this `None`.
    pub confine: Option<ConfineProfile>,
}

/// What the launcher returns after the run finishes.
pub struct LaunchOutput {
    /// The allocated run ID.
    pub run_id: RunId,
    /// The run directory (`runs/RUN-NNNNNN/`).
    pub run_dir: PathBuf,
    /// Exit code the child process returned.
    pub exit_code: i32,
}

/// Typed outcome of [`launch_run`].
///
/// Callers check this before proceeding.  `Completed` carries the [`LaunchOutput`];
/// `KillSwitchEngaged` means no process was spawned and no event was emitted.
pub enum LaunchOutcome {
    /// The run was executed (successfully or with a non-zero exit).
    Completed(LaunchOutput),
    /// The global daily ceiling was at or above today's accumulated spend.
    ///
    /// **No child process was spawned.**  No `RunStarted` event was emitted.
    /// The human must raise the ceiling to allow more runs today.
    KillSwitchEngaged {
        /// Today's accumulated spend (USD).
        spent: f64,
        /// The configured ceiling (USD).
        ceiling: f64,
    },
}

impl LaunchOutput {
    /// Build a [`ReconcileInput`] pointing at the finished run's directory.
    ///
    /// Pass the returned value to [`crate::reconcile::reconcile_run`] to learn
    /// what the run actually did.
    pub fn reconcile_input<'a>(
        &'a self,
        worktree: &'a Path,
        base_ref: &'a str,
        event_log: &'a Path,
        workflow_id: WorkflowId,
    ) -> ReconcileInput<'a> {
        ReconcileInput {
            worktree,
            base_ref,
            exit_code: Some(self.exit_code),
            run_dir: &self.run_dir,
            event_log,
            run_id: Some(self.run_id.clone()),
            workflow_id: Some(workflow_id),
        }
    }
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// Launch one agent run as a child process and record everything on disk.
///
/// # Steps (see module docs for detail)
///
/// 0. **Kill-switch check** (issue #9): if a daily ceiling is configured and
///    today's accumulated spend is at/above it, return
///    [`LaunchOutcome::KillSwitchEngaged`] immediately.  **No process is spawned
///    and no event is emitted.**
/// 1. Allocate a [`RunId`] under a directory lock.
/// 2. Create the run directory and write `prompt.md`.
/// 3. Append `RunStarted` to the event log.
/// 4. Build argv with [`build_argv`] and spawn with `std::process::Command`.
/// 5. Call `watchdog.on_spawn(pid)` (no-op in M1; replaced in issue #8).
/// 6. Wait for the child. Capture stdout → `stdout.log`, stderr → `stderr.log`.
/// 7. Parse the CLI's stdout as `result.json`.
/// 8. Write `run.yaml` atomically.
/// 9. Append `RunSucceeded` or `RunFailed` to the event log.
/// 10. Record the run's cost into the daily ledger (best-effort; errors are
///     soft — they do not roll back the run).
///
/// # Errors
///
/// Returns [`CoreError::Io`] on filesystem or process failures. The event log
/// is best-effort: a failure to append the final event is returned, but the
/// run record and logs are still written.
pub fn launch_run(
    input: &mut LaunchInput,
    watchdog: &mut dyn WatchdogHook,
) -> Result<LaunchOutcome, CoreError> {
    // ── 0. Global daily kill-switch check ─────────────────────────────────────
    // Performed before allocating a RunId or emitting any event so that a
    // refused launch leaves no trace (no RunStarted, no run directory).
    let ledger_path = input.root.daily_spend_yaml();
    let system_clock = SystemDayClock;
    // Use the injected clock if present, otherwise fall back to the system clock.
    let clock_ref: &dyn DayClock = match &input.clock {
        Some(c) => c.as_ref(),
        None => &system_clock,
    };

    match check_daily_ceiling(&ledger_path, clock_ref, input.daily_ceiling_usd)? {
        DailyLimitOutcome::KillSwitchEngaged { spent, ceiling } => {
            return Ok(LaunchOutcome::KillSwitchEngaged { spent, ceiling });
        }
        DailyLimitOutcome::Allowed => {}
    }

    // ── 1. Allocate RunId ─────────────────────────────────────────────────────
    let run_id = allocate_run_id(&input.root)?;
    let run_dir = input.root.run_dir(&run_id);
    ensure_dir(&run_dir)?;

    // ── 2. Write prompt.md verbatim ───────────────────────────────────────────
    let prompt_path = input.root.run_prompt_md(&run_id);
    write_file_atomic(&prompt_path, input.command.prompt().as_bytes())?;

    // ── 3. Append RunStarted (event first — log of record) ───────────────────
    let started_at = now_utc_rfc3339();
    append_event(
        &input.event_log,
        &Event::new(EventKind::RunStarted {
            wish_id: input.wish_id.clone(),
            workflow_id: input.workflow_id.clone(),
            task_id: input
                .task_id
                .clone()
                .unwrap_or_else(|| TaskId::from_number(0)),
            run_id: run_id.clone(),
            agent_profile: input.agent_profile.clone(),
        }),
    )?;

    // ── 4. Build argv and spawn ───────────────────────────────────────────────
    // The inner CLI argv. When a confinement profile is present, this is wrapped
    // in a bubblewrap sandbox below (ARCHITECTURE.md §11, issue #11).
    let inner_argv = input.command.build_argv();

    // ── Confinement (ARCHITECTURE.md §11, issue #11) + credential starvation ──
    // - Unconfined (confine = None): credential-starved env only. Allowed for
    //   read-only inspection wishes.
    // - Confined (confine = Some): wrap the inner argv with bwrap and use the
    //   confined env (starved + proxy vars for an allow-list policy). The inner
    //   process is BOTH confined AND credential-starved.
    //
    // TODO (issue #13, M2): a code-modifying / infra-touching short loop MUST
    // pass a confine profile; enforcement of "mandatory, not opt-in" lives in
    // the policy layer, not here.
    let (argv, agent_env) = match &input.confine {
        Some(profile) => {
            // Wrap the real CLI argv as the inner argv of the sandbox.
            let mut profile = profile.clone();
            profile.inner_argv = inner_argv.clone();
            let wrapped = build_bwrap_argv(&profile);
            let env = confined_env(&profile.network);
            (wrapped, env)
        }
        None => (inner_argv.clone(), starved_env()),
    };

    // argv[0] is the program (bwrap, or the CLI directly); argv[1..] its args.
    let (program, args) = argv
        .split_first()
        .expect("argv always has at least the program name");

    let mut child = Command::new(program)
        .args(args)
        .current_dir(input.command.worktree())
        .env_clear()
        .envs(&agent_env)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| CoreError::Io {
            path: PathBuf::from(program),
            source: e,
        })?;

    // ── 5. Watchdog seam ─────────────────────────────────────────────────────
    let pid = child.id();
    // Create the shared trip-info slot before calling on_spawn so the monitor
    // thread and the launch_run caller share the same Arc.
    let trip_info: TripInfo = new_trip_info();
    // Watchdog errors are soft: continue to wait() for the child rather than
    // aborting. Failing forward here would leave the child running with no
    // one waiting, which is worse than a missed cap. Fail toward the human
    // (ARCHITECTURE.md principle 10).
    let watchdog_guard: Option<WatchdogGuard> = watchdog.on_spawn(pid, &trip_info).ok();

    // ── 6. Wait for the child, capturing stdout and stderr ───────────────────
    // Take the piped handles before wait() consumes the child.
    let mut stdout_handle = child.stdout.take().expect("stdout was piped");
    let mut stderr_handle = child.stderr.take().expect("stderr was piped");

    let mut stdout_bytes = Vec::new();
    stdout_handle
        .read_to_end(&mut stdout_bytes)
        .map_err(|e| CoreError::Io {
            path: run_dir.join("stdout.log"),
            source: e,
        })?;

    let mut stderr_bytes = Vec::new();
    stderr_handle
        .read_to_end(&mut stderr_bytes)
        .map_err(|e| CoreError::Io {
            path: run_dir.join("stderr.log"),
            source: e,
        })?;

    let status = child.wait().map_err(|e| CoreError::Io {
        path: PathBuf::from(program),
        source: e,
    })?;

    // Signal the watchdog that the child has exited so the monitor thread
    // stops cleanly and cannot race against PID reuse.
    if let Some(guard) = watchdog_guard {
        watchdog.finish(guard);
    }

    let exit_code = status.code().unwrap_or(-1);

    let ended_at = now_utc_rfc3339();

    // ── Write stdout.log and stderr.log ───────────────────────────────────────
    write_file_atomic(&input.root.run_stdout_log(&run_id), &stdout_bytes)?;
    write_file_atomic(&input.root.run_stderr_log(&run_id), &stderr_bytes)?;

    // ── 7. Write result.json from stdout ──────────────────────────────────────
    // The CLI writes its JSON envelope to stdout. Write it verbatim — parsing /
    // validation happens later in reconcile_run (the fast path).
    // Only write if there is content; an empty stdout is a missing result
    // (filesystem fallback path in reconcile.rs).
    if !stdout_bytes.is_empty() {
        write_file_atomic(&input.root.run_result_json(&run_id), &stdout_bytes)?;
    }

    // ── 8. Write run.yaml atomically ──────────────────────────────────────────
    let run_record = RunRecord {
        schema_version: 1,
        id: run_id.clone(),
        task_id: input.task_id.clone(),
        workflow_id: input.workflow_id.clone(),
        wish_id: input.wish_id.clone(),
        agent_profile: input.agent_profile.clone(),
        runtime: input.command.runtime_name().to_owned(),
        started_at: started_at.clone(),
        ended_at: ended_at.clone(),
        exit_code,
        argv: argv.clone(),
    };
    write_snapshot(&input.root.run_yaml(&run_id), &run_record)?;

    // ── 9. Append RunSucceeded or RunFailed ───────────────────────────────────
    let final_event = if status.success() {
        Event::new(EventKind::RunSucceeded {
            wish_id: input.wish_id.clone(),
            workflow_id: input.workflow_id.clone(),
            task_id: input
                .task_id
                .clone()
                .unwrap_or_else(|| TaskId::from_number(0)),
            run_id: run_id.clone(),
            exit_code,
        })
    } else {
        Event::new(EventKind::RunFailed {
            wish_id: input.wish_id.clone(),
            workflow_id: input.workflow_id.clone(),
            task_id: input
                .task_id
                .clone()
                .unwrap_or_else(|| TaskId::from_number(0)),
            run_id: run_id.clone(),
            exit_code,
            reason: format!("process exited with code {exit_code}"),
        })
    };
    append_event(&input.event_log, &final_event)?;

    // ── 10. Record cost into the daily ledger (best-effort) ───────────────────
    // Errors here are soft: we do not roll back a completed run just because
    // the ledger write failed.  The run is done; fail toward the human means
    // surfacing the error but not undoing the completed work.
    // Cost metadata is not available from the stub launcher (the real usage
    // comes from the streaming reader in issue #8); record zero tokens and
    // zero cost so the ledger entry exists and future runs can compare.
    // When the usage reader (issue #8) is wired in, it will pass real values
    // here via the LaunchInput.
    let _ = record_run_cost(
        &ledger_path,
        clock_ref,
        0.0, // cost_usd: filled in by the usage reader once available
        0,   // input_tokens
        0,   // output_tokens
        0,   // reasoning_tokens
    );

    Ok(LaunchOutcome::Completed(LaunchOutput {
        run_id,
        run_dir,
        exit_code,
    }))
}

// ── RunId allocation ──────────────────────────────────────────────────────────

/// Allocate the next system-wide [`RunId`] by scanning `runs/` and returning
/// `max + 1`, under an exclusive `flock` on the directory.
///
/// Mirrors the WishId allocation in `wish.rs`.
fn allocate_run_id(root: &Root) -> Result<RunId, CoreError> {
    let runs_dir = root.runs_dir();
    ensure_dir(&runs_dir)?;

    let lock_file = open_dir_for_lock(&runs_dir)?;
    lock_exclusive_file(&lock_file, &runs_dir)?;

    let id = highest_existing_run_number(&runs_dir)
        .map(|max| RunId::from_number(max.saturating_add(1).max(1)));

    // Create the directory while still holding the lock, so a concurrent
    // allocator sees the new RUN-NNNNNN before the lock drops.
    let id = id?;
    let run_dir = root.run_dir(&id);
    let create_result = ensure_dir(&run_dir);

    unlock_file(&lock_file, &runs_dir)?;
    create_result?;

    Ok(id)
}

/// Return the highest `RUN-NNNNNN` number in `runs_dir`, or `0` if none exist.
fn highest_existing_run_number(runs_dir: &Path) -> Result<u32, CoreError> {
    let entries = match fs::read_dir(runs_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => {
            return Err(CoreError::Io {
                path: runs_dir.to_owned(),
                source: e,
            });
        }
    };

    let mut max: u32 = 0;
    for entry in entries {
        let entry = entry.map_err(|e| CoreError::Io {
            path: runs_dir.to_owned(),
            source: e,
        })?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if let Ok(id) = RunId::parse(&name_str)
            && let Some(digits) = id.as_str().strip_prefix("RUN-")
            && let Ok(n) = digits.parse::<u32>()
            && n > max
        {
            max = n;
        }
    }
    Ok(max)
}

// ── Filesystem helpers ────────────────────────────────────────────────────────

fn ensure_dir(path: &Path) -> Result<(), CoreError> {
    fs::create_dir_all(path).map_err(|e| CoreError::Io {
        path: path.to_owned(),
        source: e,
    })
}

/// Write `bytes` to `path` atomically (temp file + rename in same directory).
fn write_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), CoreError> {
    let dir = path.parent().ok_or_else(|| CoreError::Io {
        path: path.to_owned(),
        source: std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path has no parent directory",
        ),
    })?;

    let stem = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");

    for i in 0u32..1024 {
        let tmp_path = dir.join(format!(".{stem}.tmp.{i}"));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(mut f) => {
                f.write_all(bytes).map_err(|e| CoreError::Io {
                    path: tmp_path.clone(),
                    source: e,
                })?;
                f.flush().map_err(|e| CoreError::Io {
                    path: tmp_path.clone(),
                    source: e,
                })?;
                drop(f);
                fs::rename(&tmp_path, path).map_err(|e| CoreError::Io {
                    path: path.to_owned(),
                    source: e,
                })?;
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(CoreError::Io {
                    path: tmp_path,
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

fn open_dir_for_lock(dir: &Path) -> Result<fs::File, CoreError> {
    fs::File::open(dir).map_err(|e| CoreError::Io {
        path: dir.to_owned(),
        source: e,
    })
}

fn lock_exclusive_file(file: &fs::File, path: &Path) -> Result<(), CoreError> {
    use rustix::fd::AsFd as _;
    rustix::fs::flock(file.as_fd(), rustix::fs::FlockOperation::LockExclusive).map_err(|e| {
        CoreError::Io {
            path: path.to_owned(),
            source: std::io::Error::from_raw_os_error(e.raw_os_error()),
        }
    })
}

fn unlock_file(file: &fs::File, path: &Path) -> Result<(), CoreError> {
    use rustix::fd::AsFd as _;
    rustix::fs::flock(file.as_fd(), rustix::fs::FlockOperation::Unlock).map_err(|e| CoreError::Io {
        path: path.to_owned(),
        source: std::io::Error::from_raw_os_error(e.raw_os_error()),
    })
}

/// Return the current UTC time formatted as an RFC 3339 string.
///
/// Duplicated from `store/events.rs` to avoid making that function `pub(crate)`.
/// See that module for the implementation rationale (no external time crate).
fn now_utc_rfc3339() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};

    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let sec = secs % 60;
    let min = (secs / 60) % 60;
    let hour = (secs / 3600) % 24;
    let days = secs / 86400;

    let (year, month, day) = days_to_ymd(days);

    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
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
        daily_budget::{FixedDayClock, record_run_cost},
        domain::{RunId, RunOutcome, WishId, WorkflowId},
        reconcile::{FallbackReason, ResultSource, reconcile_run},
        store::read_events,
    };
    use std::process::Command as StdCommand;
    use tempfile::TempDir;

    // ── Test helpers ──────────────────────────────────────────────────────────

    /// Write a small shell script that acts as a fake `claude` binary.
    ///
    /// The script writes `json_output` to stdout, optionally writes
    /// `stderr_text` to stderr, and exits with `exit_code`.
    fn write_fake_claude(
        dir: &Path,
        json_output: &str,
        stderr_text: &str,
        exit_code: i32,
    ) -> PathBuf {
        let script_path = dir.join("fake_claude");
        let script = format!(
            "#!/bin/sh\nprintf '%s' {}\nprintf '%s' {} >&2\nexit {}\n",
            shell_quote(json_output),
            shell_quote(stderr_text),
            exit_code
        );
        fs::write(&script_path, script.as_bytes()).expect("write fake_claude");
        // Make executable.
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mut perms = fs::metadata(&script_path).expect("meta").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script_path, perms).expect("chmod");
        }
        script_path
    }

    /// Single-quote a string for shell use.  Only used in test scripts written
    /// to temp files — never in the production argv path.
    fn shell_quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', "'\"'\"'"))
    }

    /// A minimal valid git repo with one base commit.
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

    fn w1() -> WishId {
        WishId::from_number(1)
    }
    fn wf1() -> WorkflowId {
        WorkflowId::from_number(1)
    }

    /// Build a minimal [`LaunchInput`] pointing at a fake Claude binary and a temp root.
    /// No daily ceiling; uses the system clock (safe in tests with no ceiling set).
    fn make_input(
        program: &str,
        prompt: &str,
        worktree: PathBuf,
        root: Root,
        event_log: PathBuf,
    ) -> LaunchInput {
        LaunchInput {
            command: AgentCommand::Claude(ClaudeCodeConfig {
                program: program.to_owned(),
                prompt: prompt.to_owned(),
                schema_path: None,
                max_budget_usd: 2.00,
                worktree,
                add_dirs: vec![],
            }),
            wish_id: w1(),
            workflow_id: wf1(),
            task_id: None,
            agent_profile: "developer".to_owned(),
            event_log,
            root,
            base_ref: "main".to_owned(),
            daily_ceiling_usd: None,
            clock: None,
            confine: None,
        }
    }

    /// Unwrap a [`LaunchOutcome::Completed`], panicking on `KillSwitchEngaged`.
    fn expect_completed(outcome: LaunchOutcome) -> LaunchOutput {
        match outcome {
            LaunchOutcome::Completed(o) => o,
            LaunchOutcome::KillSwitchEngaged { spent, ceiling } => {
                panic!(
                    "expected Completed, got KillSwitchEngaged (spent={spent}, ceiling={ceiling})"
                );
            }
        }
    }

    // ── 1. Capability declaration ─────────────────────────────────────────────

    #[test]
    fn claude_code_capabilities_declare_structured_output() {
        const {
            assert!(
                CLAUDE_CODE_CAPABILITIES.structured_output,
                "Claude Code must declare structured_output = true"
            );
        }
        // The other flags are false in M1; assert they are explicitly set.
        const { assert!(!CLAUDE_CODE_CAPABILITIES.resume) }
        const { assert!(!CLAUDE_CODE_CAPABILITIES.mid_run_messaging) }
    }

    #[test]
    fn opencode_capabilities_structured_output_is_false() {
        // OpenCode's JSON output is its own schema, not reeve's envelope.
        // The launcher falls back to filesystem reconciliation for all opencode runs.
        const {
            assert!(
                !OPENCODE_CAPABILITIES.structured_output,
                "OpenCode must declare structured_output = false"
            );
        }
        const { assert!(OPENCODE_CAPABILITIES.resume) }
        const { assert!(!OPENCODE_CAPABILITIES.mid_run_messaging) }
        const { assert!(!OPENCODE_CAPABILITIES.streaming_usage_events) }
    }

    // ── 2. argv construction ──────────────────────────────────────────────────

    #[test]
    fn argv_contains_required_flags_no_schema() {
        let config = ClaudeCodeConfig {
            program: "claude".to_owned(),
            prompt: "do the thing".to_owned(),
            schema_path: None,
            max_budget_usd: 2.00,
            worktree: PathBuf::from("/tmp/wt"),
            add_dirs: vec![PathBuf::from("/data/wishes"), PathBuf::from("/data/memory")],
        };
        let argv = build_argv(&config);

        assert_eq!(argv[0], "claude", "program is first element");
        assert!(argv.contains(&"-p".to_owned()), "must contain -p");
        assert!(
            argv.contains(&"do the thing".to_owned()),
            "prompt follows -p"
        );
        assert!(argv.contains(&"--bare".to_owned()), "--bare always present");
        assert!(
            argv.contains(&"--output-format".to_owned()),
            "--output-format present"
        );
        assert!(
            argv.contains(&"json".to_owned()),
            "json follows --output-format"
        );
        assert!(
            argv.contains(&"--max-budget-usd".to_owned()),
            "--max-budget-usd present"
        );
        assert!(argv.contains(&"2.00".to_owned()), "budget value present");

        // --add-dir for each path.
        let add_dir_count = argv.iter().filter(|a| a.as_str() == "--add-dir").count();
        assert_eq!(add_dir_count, 2, "one --add-dir per path");
        assert!(argv.contains(&"/data/wishes".to_owned()));
        assert!(argv.contains(&"/data/memory".to_owned()));

        // No --json-schema when schema_path is None.
        assert!(
            !argv.contains(&"--json-schema".to_owned()),
            "--json-schema must be absent when schema_path is None"
        );
    }

    #[test]
    fn argv_contains_json_schema_when_set() {
        let config = ClaudeCodeConfig {
            program: "claude".to_owned(),
            prompt: "x".to_owned(),
            schema_path: Some(PathBuf::from("/data/answer.json")),
            max_budget_usd: 1.0,
            worktree: PathBuf::from("/tmp/wt"),
            add_dirs: vec![],
        };
        let argv = build_argv(&config);

        assert!(argv.contains(&"--json-schema".to_owned()));
        assert!(argv.contains(&"/data/answer.json".to_owned()));
    }

    #[test]
    fn argv_program_is_injectable() {
        let config = ClaudeCodeConfig {
            program: "/usr/local/bin/fake-claude".to_owned(),
            prompt: "x".to_owned(),
            schema_path: None,
            max_budget_usd: 1.0,
            worktree: PathBuf::from("/tmp/wt"),
            add_dirs: vec![],
        };
        let argv = build_argv(&config);
        assert_eq!(argv[0], "/usr/local/bin/fake-claude");
    }

    // ── 2b. OpenCode argv construction ────────────────────────────────────────

    #[test]
    fn opencode_argv_contains_required_flags_no_model() {
        let config = OpenCodeConfig {
            program: "opencode".to_owned(),
            prompt: "do X".to_owned(),
            model: None,
            worktree: PathBuf::from("/tmp/wt"),
        };
        let argv = build_opencode_argv(&config);

        assert_eq!(argv[0], "opencode", "program is argv[0]");
        assert!(argv.contains(&"run".to_owned()), "run subcommand present");
        assert!(argv.contains(&"--auto".to_owned()), "--auto always present");
        assert!(
            argv.contains(&"--format".to_owned()),
            "--format always present"
        );
        assert!(
            argv.contains(&"json".to_owned()),
            "json format value present"
        );
        // No --model when model is None.
        assert!(
            !argv.contains(&"--model".to_owned()),
            "--model must be absent when model is None"
        );
        // Prompt is the LAST element.
        assert_eq!(
            argv.last().map(String::as_str),
            Some("do X"),
            "prompt must be the last element"
        );
    }

    #[test]
    fn opencode_argv_includes_model_when_set() {
        let config = OpenCodeConfig {
            program: "opencode".to_owned(),
            prompt: "do X".to_owned(),
            model: Some("anthropic/claude-haiku-4-5".to_owned()),
            worktree: PathBuf::from("/tmp/wt"),
        };
        let argv = build_opencode_argv(&config);

        assert!(argv.contains(&"--model".to_owned()), "--model flag present");
        assert!(
            argv.contains(&"anthropic/claude-haiku-4-5".to_owned()),
            "model value present"
        );
        // Prompt is still the LAST element (after the model).
        assert_eq!(
            argv.last().map(String::as_str),
            Some("do X"),
            "prompt must still be the last element when --model is set"
        );
    }

    #[test]
    fn opencode_argv_program_is_injectable() {
        let config = OpenCodeConfig {
            program: "/usr/local/bin/fake-opencode".to_owned(),
            prompt: "x".to_owned(),
            model: None,
            worktree: PathBuf::from("/tmp/wt"),
        };
        let argv = build_opencode_argv(&config);
        assert_eq!(argv[0], "/usr/local/bin/fake-opencode");
    }

    #[test]
    fn opencode_argv_sample_matches_expected_shape() {
        // Demonstrate the exact argv produced for the documented sample.
        // program="opencode", model=Some("anthropic/claude-haiku-4-5"), prompt="do X"
        let config = OpenCodeConfig {
            program: "opencode".to_owned(),
            prompt: "do X".to_owned(),
            model: Some("anthropic/claude-haiku-4-5".to_owned()),
            worktree: PathBuf::from("/tmp/wt"),
        };
        let argv = build_opencode_argv(&config);
        assert_eq!(
            argv,
            vec![
                "opencode",
                "run",
                "--auto",
                "--format",
                "json",
                "--model",
                "anthropic/claude-haiku-4-5",
                "do X",
            ]
        );
    }

    // ── 3. Successful launch ──────────────────────────────────────────────────

    #[test]
    fn successful_launch_writes_all_artifacts_and_emits_events() {
        let tmp = TempDir::new().expect("tempdir");
        let root_dir = tmp.path().join("reeve");
        let root = Root::new(&root_dir);

        // A minimal worktree with a git repo.
        let wt_dir = tmp.path().join("wt");
        fs::create_dir_all(&wt_dir).expect("wt");
        init_git_repo(&wt_dir);

        // Event log directory.
        let log_dir = root_dir.join("wishes/W-0001/workflows/WF-0001");
        fs::create_dir_all(&log_dir).expect("log dir");
        let event_log = log_dir.join("events.jsonl");

        // Fake binary directory.
        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("bin dir");

        let valid_envelope = r#"{"is_error":false,"structured_output":{"status":"completed","summary":"ok","artifacts":[]}}"#;
        let fake = write_fake_claude(&bin_dir, valid_envelope, "some stderr", 0);

        let mut input = make_input(
            fake.to_str().expect("path"),
            "implement the feature",
            wt_dir.clone(),
            root.clone(),
            event_log.clone(),
        );

        let output = expect_completed(launch_run(&mut input, &mut NoWatchdog).expect("launch"));

        // ── result.json written and readable ──────────────────────────────────
        let result_json = root.run_result_json(&output.run_id);
        assert!(result_json.exists(), "result.json must be written");
        let raw = fs::read_to_string(&result_json).expect("read result.json");
        assert!(raw.contains("completed"), "result.json contains envelope");

        // ── stdout.log and stderr.log written ─────────────────────────────────
        let stdout_log = root.run_stdout_log(&output.run_id);
        let stderr_log = root.run_stderr_log(&output.run_id);
        assert!(stdout_log.exists(), "stdout.log written");
        assert!(stderr_log.exists(), "stderr.log written");
        assert!(
            fs::read_to_string(&stderr_log)
                .expect("read stderr")
                .contains("some stderr")
        );

        // ── run.yaml written and parses ───────────────────────────────────────
        let run_yaml_path = root.run_yaml(&output.run_id);
        assert!(run_yaml_path.exists(), "run.yaml written");
        let record: RunRecord =
            serde_yaml::from_str(&fs::read_to_string(&run_yaml_path).expect("read"))
                .expect("parse run.yaml");
        assert_eq!(record.exit_code, 0);
        assert_eq!(record.id, output.run_id);
        assert!(
            record.argv.contains(&"--bare".to_owned()),
            "run.yaml argv must include --bare"
        );

        // ── prompt.md written verbatim ────────────────────────────────────────
        let prompt_path = root.run_prompt_md(&output.run_id);
        assert!(prompt_path.exists(), "prompt.md written");
        assert_eq!(
            fs::read_to_string(&prompt_path).expect("read prompt"),
            "implement the feature"
        );

        // ── events: RunStarted then RunSucceeded ──────────────────────────────
        let events = read_events(&event_log).expect("read events");
        assert_eq!(events.len(), 2, "RunStarted + RunSucceeded");
        assert!(
            matches!(&events[0].kind, EventKind::RunStarted { run_id, .. } if run_id == &output.run_id),
            "first event is RunStarted"
        );
        assert!(
            matches!(&events[1].kind, EventKind::RunSucceeded { run_id, exit_code: 0, .. } if run_id == &output.run_id),
            "second event is RunSucceeded with exit_code 0"
        );

        // ── exit_code ─────────────────────────────────────────────────────────
        assert_eq!(output.exit_code, 0);
    }

    // ── 4. Failing launch ─────────────────────────────────────────────────────

    #[test]
    fn failing_launch_emits_run_failed_and_records_nonzero_exit() {
        let tmp = TempDir::new().expect("tempdir");
        let root_dir = tmp.path().join("reeve");
        let root = Root::new(&root_dir);

        let wt_dir = tmp.path().join("wt");
        fs::create_dir_all(&wt_dir).expect("wt");
        init_git_repo(&wt_dir);

        let log_dir = root_dir.join("wishes/W-0001/workflows/WF-0001");
        fs::create_dir_all(&log_dir).expect("log dir");
        let event_log = log_dir.join("events.jsonl");

        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("bin dir");
        let fake = write_fake_claude(&bin_dir, "", "agent crashed", 1);

        let mut input = make_input(
            fake.to_str().expect("path"),
            "do something",
            wt_dir.clone(),
            root.clone(),
            event_log.clone(),
        );

        let output = expect_completed(
            launch_run(&mut input, &mut NoWatchdog)
                .expect("launch (failure is handled, not an Err)"),
        );

        // Non-zero exit recorded.
        assert_eq!(output.exit_code, 1);

        // run.yaml records the non-zero exit.
        let run_yaml_path = root.run_yaml(&output.run_id);
        let record: RunRecord =
            serde_yaml::from_str(&fs::read_to_string(&run_yaml_path).expect("read"))
                .expect("parse");
        assert_eq!(record.exit_code, 1);

        // Events: RunStarted then RunFailed.
        let events = read_events(&event_log).expect("events");
        assert_eq!(events.len(), 2, "RunStarted + RunFailed");
        assert!(
            matches!(&events[0].kind, EventKind::RunStarted { run_id, .. } if run_id == &output.run_id),
        );
        assert!(
            matches!(&events[1].kind, EventKind::RunFailed { run_id, exit_code: 1, .. } if run_id == &output.run_id),
            "second event is RunFailed with exit_code 1"
        );
    }

    // ── 5. reconcile_run over the produced run_dir takes the FAST PATH ────────

    #[test]
    fn reconcile_over_successful_run_takes_fast_path() {
        let tmp = TempDir::new().expect("tempdir");
        let root_dir = tmp.path().join("reeve");
        let root = Root::new(&root_dir);

        let wt_dir = tmp.path().join("wt");
        fs::create_dir_all(&wt_dir).expect("wt");
        init_git_repo(&wt_dir);

        let log_dir = root_dir.join("wishes/W-0001/workflows/WF-0001");
        fs::create_dir_all(&log_dir).expect("log dir");
        let event_log = log_dir.join("events.jsonl");

        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("bin dir");
        let valid_envelope = r#"{"is_error":false,"structured_output":{"status":"completed","summary":"done","artifacts":[]}}"#;
        let fake = write_fake_claude(&bin_dir, valid_envelope, "", 0);

        let mut input = LaunchInput {
            command: AgentCommand::Claude(ClaudeCodeConfig {
                program: fake.to_str().expect("path").to_owned(),
                prompt: "implement it".to_owned(),
                schema_path: None,
                max_budget_usd: 2.00,
                worktree: wt_dir.clone(),
                add_dirs: vec![],
            }),
            wish_id: w1(),
            workflow_id: wf1(),
            task_id: None,
            agent_profile: "developer".to_owned(),
            event_log: event_log.clone(),
            root: root.clone(),
            base_ref: "main".to_owned(),
            daily_ceiling_usd: None,
            clock: None,
            confine: None,
        };

        let output = expect_completed(launch_run(&mut input, &mut NoWatchdog).expect("launch"));

        // Build the ReconcileInput using the helper method.
        let ri = output.reconcile_input(&wt_dir, "main", &event_log, wf1());
        let reconciled = reconcile_run(&ri).expect("reconcile");

        // Fast path taken: result.json existed with is_error=false + structured_output.
        assert_eq!(
            reconciled.source,
            ResultSource::StructuredOutput,
            "fast path expected for a successful structured run"
        );
        assert_eq!(reconciled.outcome, RunOutcome::Success);
        let sr = reconciled
            .structured
            .expect("structured present on fast path");
        assert_eq!(sr.status, "completed");
    }

    // ── 6. reconcile_run over a failing run takes the FILESYSTEM FALLBACK ─────

    #[test]
    fn reconcile_over_failing_run_takes_filesystem_fallback() {
        let tmp = TempDir::new().expect("tempdir");
        let root_dir = tmp.path().join("reeve");
        let root = Root::new(&root_dir);

        let wt_dir = tmp.path().join("wt");
        fs::create_dir_all(&wt_dir).expect("wt");
        init_git_repo(&wt_dir);

        let log_dir = root_dir.join("wishes/W-0001/workflows/WF-0001");
        fs::create_dir_all(&log_dir).expect("log dir");
        let event_log = log_dir.join("events.jsonl");

        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("bin dir");
        // No stdout → no result.json → filesystem fallback.
        let fake = write_fake_claude(&bin_dir, "", "", 2);

        let mut input = make_input(
            fake.to_str().expect("path"),
            "do something",
            wt_dir.clone(),
            root.clone(),
            event_log.clone(),
        );

        let output = expect_completed(launch_run(&mut input, &mut NoWatchdog).expect("launch"));

        let ri = output.reconcile_input(&wt_dir, "main", &event_log, wf1());
        let reconciled = reconcile_run(&ri).expect("reconcile");

        // No stdout → no result.json → filesystem fallback.
        assert_eq!(
            reconciled.source,
            ResultSource::FilesystemFallback {
                reason: FallbackReason::NoResultFile
            },
            "filesystem fallback expected when no result.json"
        );
        // Non-zero exit → Failed.
        assert_eq!(reconciled.outcome, RunOutcome::Failed);
    }

    // ── 7. RunId allocation is monotonically increasing ───────────────────────

    #[test]
    fn run_id_allocation_is_monotonically_increasing() {
        let tmp = TempDir::new().expect("tempdir");
        let root = Root::new(tmp.path().join("reeve"));

        let wt_dir = tmp.path().join("wt");
        fs::create_dir_all(&wt_dir).expect("wt");
        init_git_repo(&wt_dir);

        let log_dir = tmp.path().join("reeve/wishes/W-0001/workflows/WF-0001");
        fs::create_dir_all(&log_dir).expect("log dir");
        let event_log = log_dir.join("events.jsonl");

        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("bin dir");
        let valid_envelope = r#"{"is_error":false,"structured_output":{"status":"completed","summary":"ok","artifacts":[]}}"#;
        let fake = write_fake_claude(&bin_dir, valid_envelope, "", 0);
        let prog = fake.to_str().expect("path");

        let mk = || make_input(prog, "p", wt_dir.clone(), root.clone(), event_log.clone());

        let o1 = expect_completed(launch_run(&mut mk(), &mut NoWatchdog).expect("run 1"));
        let o2 = expect_completed(launch_run(&mut mk(), &mut NoWatchdog).expect("run 2"));
        let o3 = expect_completed(launch_run(&mut mk(), &mut NoWatchdog).expect("run 3"));

        assert_eq!(o1.run_id, RunId::from_number(1));
        assert_eq!(o2.run_id, RunId::from_number(2));
        assert_eq!(o3.run_id, RunId::from_number(3));
    }

    // ══════════════════════════════════════════════════════════════════════════
    // Kill-switch integration tests (issue #9)
    // ══════════════════════════════════════════════════════════════════════════

    // ── 8. No ceiling configured → launches normally ───────────────────────────

    #[test]
    fn no_ceiling_launches_normally() {
        let tmp = TempDir::new().expect("tempdir");
        let root_dir = tmp.path().join("reeve");
        let root = Root::new(&root_dir);

        let wt_dir = tmp.path().join("wt");
        fs::create_dir_all(&wt_dir).expect("wt");
        init_git_repo(&wt_dir);

        let log_dir = root_dir.join("wishes/W-0001/workflows/WF-0001");
        fs::create_dir_all(&log_dir).expect("log dir");
        let event_log = log_dir.join("events.jsonl");

        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("bin dir");
        let valid_envelope = r#"{"is_error":false,"structured_output":{"status":"completed","summary":"ok","artifacts":[]}}"#;
        let fake = write_fake_claude(&bin_dir, valid_envelope, "", 0);

        // daily_ceiling_usd = None → kill-switch disabled.
        let mut input = make_input(
            fake.to_str().expect("path"),
            "prompt",
            wt_dir.clone(),
            root.clone(),
            event_log.clone(),
        );
        input.daily_ceiling_usd = None;
        input.clock = Some(Box::new(FixedDayClock::new("2026-12-26")));

        let outcome = launch_run(&mut input, &mut NoWatchdog).expect("launch");
        assert!(
            matches!(outcome, LaunchOutcome::Completed(_)),
            "no ceiling should produce Completed"
        );
    }

    // ── 9. Ceiling exceeded before launch → KillSwitchEngaged, NO process spawned

    /// We prove no process ran by writing a fake that creates a marker file.
    /// If the kill-switch is correctly enforced, the marker will be absent.
    #[test]
    fn ceiling_exceeded_refuses_launch_no_process_spawned() {
        let tmp = TempDir::new().expect("tempdir");
        let root_dir = tmp.path().join("reeve");
        let root = Root::new(&root_dir);

        let wt_dir = tmp.path().join("wt");
        fs::create_dir_all(&wt_dir).expect("wt");
        init_git_repo(&wt_dir);

        let log_dir = root_dir.join("wishes/W-0001/workflows/WF-0001");
        fs::create_dir_all(&log_dir).expect("log dir");
        let event_log = log_dir.join("events.jsonl");

        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("bin dir");

        // The marker file: its existence proves the fake binary ran.
        let marker = tmp.path().join("PROCESS_RAN");
        assert!(!marker.exists(), "marker must not exist before test");

        // Write a fake that touches the marker file then exits 0.
        let fake = {
            let script_path = bin_dir.join("fake_marker");
            let script = format!("#!/bin/sh\ntouch {}\nexit 0\n", marker.display());
            fs::write(&script_path, script.as_bytes()).expect("write script");
            use std::os::unix::fs::PermissionsExt as _;
            let mut perms = fs::metadata(&script_path).expect("meta").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script_path, perms).expect("chmod");
            script_path
        };

        // Pre-load the ledger with spend that exceeds the ceiling.
        let ledger_path = root.daily_spend_yaml();
        fs::create_dir_all(ledger_path.parent().expect("parent")).expect("logs dir");
        let clock = FixedDayClock::new("2026-12-26");
        record_run_cost(&ledger_path, &clock, 5.00, 0, 0, 0).expect("pre-seed ledger");

        // Launch with a ceiling below the already-recorded spend.
        let mut input = LaunchInput {
            command: AgentCommand::Claude(ClaudeCodeConfig {
                program: fake.to_str().expect("path").to_owned(),
                prompt: "should not run".to_owned(),
                schema_path: None,
                max_budget_usd: 2.00,
                worktree: wt_dir.clone(),
                add_dirs: vec![],
            }),
            wish_id: w1(),
            workflow_id: wf1(),
            task_id: None,
            agent_profile: "developer".to_owned(),
            event_log: event_log.clone(),
            root: root.clone(),
            base_ref: "main".to_owned(),
            daily_ceiling_usd: Some(1.00), // ceiling = $1, spent = $5
            clock: Some(Box::new(clock)),
            confine: None,
        };

        let outcome = launch_run(&mut input, &mut NoWatchdog).expect("launch_run itself succeeds");

        // Must be KillSwitchEngaged.
        match outcome {
            LaunchOutcome::KillSwitchEngaged { spent, ceiling } => {
                assert!(
                    spent >= ceiling,
                    "spent ({spent}) must be >= ceiling ({ceiling})"
                );
            }
            LaunchOutcome::Completed(_) => {
                panic!("expected KillSwitchEngaged but got Completed");
            }
        }

        // No process ran: the marker file must be absent.
        assert!(
            !marker.exists(),
            "the marker file exists — the fake binary ran when it should not have"
        );

        // No RunStarted event was emitted.
        let events = read_events(&event_log).expect("read events");
        assert!(
            events.is_empty(),
            "no events should have been emitted for a refused launch; got: {events:?}"
        );
    }

    // ── 10. Headroom available → launches, then cost is recorded ─────────────

    #[test]
    fn ceiling_with_headroom_launches_and_records_cost() {
        let tmp = TempDir::new().expect("tempdir");
        let root_dir = tmp.path().join("reeve");
        let root = Root::new(&root_dir);

        let wt_dir = tmp.path().join("wt");
        fs::create_dir_all(&wt_dir).expect("wt");
        init_git_repo(&wt_dir);

        let log_dir = root_dir.join("wishes/W-0001/workflows/WF-0001");
        fs::create_dir_all(&log_dir).expect("log dir");
        let event_log = log_dir.join("events.jsonl");

        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("bin dir");

        let valid_envelope = r#"{"is_error":false,"structured_output":{"status":"completed","summary":"ok","artifacts":[]}}"#;
        let fake = write_fake_claude(&bin_dir, valid_envelope, "", 0);

        // Pre-seed with spend below the ceiling.
        let ledger_path = root.daily_spend_yaml();
        fs::create_dir_all(ledger_path.parent().expect("parent")).expect("logs dir");
        let clock = FixedDayClock::new("2026-12-26");
        record_run_cost(&ledger_path, &clock, 0.50, 0, 0, 0).expect("pre-seed");

        let mut input = LaunchInput {
            command: AgentCommand::Claude(ClaudeCodeConfig {
                program: fake.to_str().expect("path").to_owned(),
                prompt: "run me".to_owned(),
                schema_path: None,
                max_budget_usd: 2.00,
                worktree: wt_dir.clone(),
                add_dirs: vec![],
            }),
            wish_id: w1(),
            workflow_id: wf1(),
            task_id: None,
            agent_profile: "developer".to_owned(),
            event_log: event_log.clone(),
            root: root.clone(),
            base_ref: "main".to_owned(),
            daily_ceiling_usd: Some(2.00), // ceiling $2, spent $0.50 → headroom
            clock: Some(Box::new(clock)),
            confine: None,
        };

        let outcome = launch_run(&mut input, &mut NoWatchdog).expect("launch");
        assert!(
            matches!(outcome, LaunchOutcome::Completed(_)),
            "expected Completed with headroom"
        );

        // The ledger must have been updated (the launcher records 0.0 for now,
        // so the total stays at $0.50 but the entry exists for today).
        let ledger_path2 = root.daily_spend_yaml();
        let content = fs::read_to_string(&ledger_path2).expect("read ledger");
        assert!(
            content.contains("2026-12-26"),
            "ledger must contain today's date: {content}"
        );
    }

    // ── 11. launch_run spawns child with starved env (credential starvation) ───
    //
    // We write a fake binary that dumps its own environment to a file (one
    // KEY=VALUE per line using `env`), then assert that credential variables
    // are absent from what the child saw.

    #[test]
    fn launch_run_child_sees_starved_env() {
        let tmp = TempDir::new().expect("tempdir");
        let root_dir = tmp.path().join("reeve");
        let root = Root::new(&root_dir);

        let wt_dir = tmp.path().join("wt");
        fs::create_dir_all(&wt_dir).expect("wt");
        init_git_repo(&wt_dir);

        let log_dir = root_dir.join("wishes/W-0001/workflows/WF-0001");
        fs::create_dir_all(&log_dir).expect("log dir");
        let event_log = log_dir.join("events.jsonl");

        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("bin dir");

        // The env dump file: the child writes here, we read it back.
        let env_dump = tmp.path().join("child_env.txt");

        // Write a fake binary that dumps its environment to env_dump, writes
        // a minimal JSON envelope to stdout, and exits 0.
        let valid_envelope = r#"{"is_error":false,"structured_output":{"status":"completed","summary":"ok","artifacts":[]}}"#;
        let script_path = bin_dir.join("env_dumper");
        let script = format!(
            "#!/bin/sh\nenv > {}\nprintf '%s' {}\nexit 0\n",
            env_dump.display(),
            shell_quote(valid_envelope),
        );
        fs::write(&script_path, script.as_bytes()).expect("write env_dumper");
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mut perms = fs::metadata(&script_path).expect("meta").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script_path, perms).expect("chmod");
        }

        // Inject a credential variable into the CURRENT process environment so
        // we can verify the child does NOT inherit it.  Use std::env::set_var
        // so the host process has the var; the child must not.
        let test_token = "REEVE_TEST_SHOULD_NOT_PASS_TO_CHILD_TOKEN";
        // SAFETY: Test-only env mutation.  Cargo runs each `#[test]` in its own
        // thread but the process env is global.  The token name is unique and
        // does not appear in SAFE_VARS, so it will be stripped by starved_env().
        // We restore it immediately after the launch so other tests are not
        // affected.  The alternative (a subprocess) would be disproportionate.
        unsafe {
            std::env::set_var(test_token, "supersecret");
        }

        let mut input = make_input(
            script_path.to_str().expect("path"),
            "dump env",
            wt_dir.clone(),
            root.clone(),
            event_log.clone(),
        );

        let _ = expect_completed(launch_run(&mut input, &mut NoWatchdog).expect("launch"));

        // Clean up: remove the injected var from the host env.
        // SAFETY: Symmetric with the set_var above; restores pre-test state.
        unsafe {
            std::env::remove_var(test_token);
        }

        // Read the dump the child wrote.
        let dump = fs::read_to_string(&env_dump).expect("read env dump");

        // The injected credential token must NOT appear in the child's env.
        assert!(
            !dump.contains(test_token),
            "credential variable {test_token:?} leaked into child environment:\n{dump}"
        );

        // Standard credential variables must be absent.
        for var in &[
            "GITHUB_TOKEN",
            "GH_TOKEN",
            "SSH_AUTH_SOCK",
            "GIT_SSH_COMMAND",
            "GIT_SSH",
        ] {
            assert!(
                !dump.lines().any(|l| l.starts_with(&format!("{var}="))),
                "credential variable {var:?} found in child environment:\n{dump}"
            );
        }

        // GIT_TERMINAL_PROMPT=0 must be present.
        assert!(
            dump.contains("GIT_TERMINAL_PROMPT=0"),
            "GIT_TERMINAL_PROMPT=0 must be in child env:\n{dump}"
        );
    }

    // ══════════════════════════════════════════════════════════════════════════
    // OpenCode integration tests (issue #25)
    // ══════════════════════════════════════════════════════════════════════════
    //
    // These tests prove:
    //   (a) build_opencode_argv produces the right argv shape.
    //   (b) OPENCODE_CAPABILITIES.structured_output is false.
    //   (c) A fake opencode binary (shell script) that makes a git commit and
    //       prints NON-schema JSON → launch_run succeeds, result.json written,
    //       but reconcile_run takes FilesystemFallback (not StructuredOutput)
    //       and still surfaces the commit.
    //
    // No real `opencode` binary is called anywhere.

    /// Write a fake `opencode` script that:
    ///   - prints OpenCode's own JSON shape (NOT reeve's envelope) to stdout,
    ///   - exits 0.
    ///
    /// Note: this script does NOT make a git commit. The launch tests run in a
    /// repo where HEAD == base_ref (the worktree IS `main`), so `git diff
    /// main..HEAD` is always empty regardless of commits made on `main`.  The
    /// purpose of this test is to prove the filesystem fallback path is taken
    /// for opencode, not to test commit surfacing (that is covered by the
    /// short-loop test `opencode_short_loop_reaches_waiting_for_acceptance_with_diff`
    /// which uses a proper git worktree on a task branch).
    fn write_fake_opencode(dir: &Path) -> PathBuf {
        let script_path = dir.join("fake_opencode");
        // OpenCode's real output shape contains a "type":"message" wrapper;
        // it deliberately LACKS "is_error" and "structured_output".
        let opencode_json =
            r#"{"type":"message","content":"done","model":"anthropic/claude-haiku-4-5"}"#;
        let script = format!("#!/bin/sh\nprintf '%s' '{}'\nexit 0\n", opencode_json,);
        fs::write(&script_path, script.as_bytes()).expect("write fake_opencode");
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mut perms = fs::metadata(&script_path).expect("meta").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&script_path, perms).expect("chmod");
        }
        script_path
    }

    // ── 12. OpenCode launch → reconcile takes filesystem fallback, commit surfaced

    #[test]
    fn opencode_launch_reconciles_via_filesystem_fallback_not_structured_output() {
        let tmp = TempDir::new().expect("tempdir");
        let root_dir = tmp.path().join("reeve");
        let root = Root::new(&root_dir);

        let wt_dir = tmp.path().join("wt");
        fs::create_dir_all(&wt_dir).expect("wt");
        init_git_repo(&wt_dir);

        let log_dir = root_dir.join("wishes/W-0001/workflows/WF-0001");
        fs::create_dir_all(&log_dir).expect("log dir");
        let event_log = log_dir.join("events.jsonl");

        let bin_dir = tmp.path().join("bin");
        fs::create_dir_all(&bin_dir).expect("bin dir");

        let fake = write_fake_opencode(&bin_dir);

        let mut input = LaunchInput {
            command: AgentCommand::OpenCode(OpenCodeConfig {
                program: fake.to_str().expect("path").to_owned(),
                prompt: "implement the opencode thing".to_owned(),
                model: Some("anthropic/claude-haiku-4-5".to_owned()),
                worktree: wt_dir.clone(),
            }),
            wish_id: w1(),
            workflow_id: wf1(),
            task_id: None,
            agent_profile: "developer".to_owned(),
            event_log: event_log.clone(),
            root: root.clone(),
            base_ref: "main".to_owned(),
            daily_ceiling_usd: None,
            clock: None,
            confine: None,
        };

        let output =
            expect_completed(launch_run(&mut input, &mut NoWatchdog).expect("opencode launch"));

        // ── result.json written (verbatim opencode stdout) ───────────────────
        let result_json = root.run_result_json(&output.run_id);
        assert!(result_json.exists(), "result.json must be written");
        let raw = fs::read_to_string(&result_json).expect("read result.json");
        // The file contains OpenCode's shape, not reeve's envelope.
        assert!(
            raw.contains("type"),
            "result.json should contain opencode's json"
        );
        assert!(
            !raw.contains("structured_output"),
            "result.json must NOT contain reeve's structured_output field"
        );

        // ── run.yaml records "opencode" as the runtime ───────────────────────
        let run_yaml_path = root.run_yaml(&output.run_id);
        let record: RunRecord =
            serde_yaml::from_str(&fs::read_to_string(&run_yaml_path).expect("read"))
                .expect("parse run.yaml");
        assert_eq!(
            record.runtime, "opencode",
            "run.yaml runtime must be opencode"
        );
        assert_eq!(record.exit_code, 0);

        // ── argv contains opencode-specific flags ────────────────────────────
        assert!(
            record.argv.contains(&"run".to_owned()),
            "run.yaml argv must include 'run' subcommand"
        );
        assert!(
            record.argv.contains(&"--auto".to_owned()),
            "run.yaml argv must include --auto"
        );
        assert!(
            !record.argv.contains(&"--bare".to_owned()),
            "run.yaml argv must NOT include --bare (Claude-only flag)"
        );

        // ── reconcile takes the FILESYSTEM FALLBACK, not the structured path ─
        // This is the key assertion: OpenCode's JSON does not match reeve's
        // schema, so reconcile falls back to git.
        let ri = output.reconcile_input(&wt_dir, "main", &event_log, wf1());
        let reconciled = reconcile_run(&ri).expect("reconcile");

        // OpenCode's JSON has no "is_error" field → serde defaults it to true
        // (fail-closed per principle 10) → FilesystemFallback::IsError.
        // The important invariant is that it is NOT StructuredOutput.
        assert!(
            matches!(reconciled.source, ResultSource::FilesystemFallback { .. }),
            "opencode runs must use FilesystemFallback, not StructuredOutput; got {:?}",
            reconciled.source
        );

        // ── Run outcome is Success (exit 0 → Success on the filesystem path) ──
        use crate::domain::RunOutcome;
        assert_eq!(
            reconciled.outcome,
            RunOutcome::Success,
            "exit 0 → Success even on the filesystem path"
        );

        // Note: commit surfacing is proven by the short-loop integration test
        // `opencode_short_loop_reaches_waiting_for_acceptance_with_diff`, which
        // uses a proper git worktree on a task branch (where `base..HEAD`
        // includes the agent's commits). In a bare launch test the worktree IS
        // `main`, so `main..HEAD` is always empty regardless of commits.
    }

    // ── 13. AgentCommand::OpenCode runtime_name and capabilities ─────────────

    #[test]
    fn agent_command_opencode_runtime_name_and_capabilities() {
        let cmd = AgentCommand::OpenCode(OpenCodeConfig {
            program: "opencode".to_owned(),
            prompt: "x".to_owned(),
            model: None,
            worktree: PathBuf::from("/tmp/wt"),
        });
        assert_eq!(cmd.runtime_name(), "opencode");
        assert!(!cmd.capabilities().structured_output);
        assert!(cmd.capabilities().resume);
    }

    #[test]
    fn agent_command_claude_runtime_name_and_capabilities() {
        let cmd = AgentCommand::Claude(ClaudeCodeConfig {
            program: "claude".to_owned(),
            prompt: "x".to_owned(),
            schema_path: None,
            max_budget_usd: 2.0,
            worktree: PathBuf::from("/tmp/wt"),
            add_dirs: vec![],
        });
        assert_eq!(cmd.runtime_name(), "claude-code");
        assert!(cmd.capabilities().structured_output);
    }
}
