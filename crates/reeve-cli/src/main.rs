use std::path::PathBuf;

use anyhow::{Context as _, Result};
use clap::{Parser, Subcommand};
use reeve_core::{
    CoreError,
    board::{Board, BoardColumn, BoardEntry, classify_board},
    confine::NetworkPolicy,
    domain::{WishId, WishKind, WishPriority, WorkflowId, WorkflowStage},
    gate::{CheckKind, Gate, GateOutcome, record_user_approved, record_user_rejected, run_gate},
    layout::Root,
    short_loop::{
        AgentRuntime, Confinement, ShortLoopHandle, ShortLoopInput, ShortLoopOutcome,
        ShortTemplate, VerifyConfig, VerifyResult, accept_short_loop, reject_short_loop,
        run_short_loop,
    },
    tmux::{TmuxServer, attach_hint, recreate_session, session_name},
    wish::{CreateWishParams, create_wish},
};

/// reeve — carry a wish through a software development cycle across your
/// own Git repositories, driving coding-agent CLIs you already run.
#[derive(Parser)]
#[command(name = "reeve", version, about, long_about = None)]
struct Cli {
    /// Root storage directory.
    ///
    /// Resolution order: `--root` flag → `REEVE_ROOT` env var →
    /// `~/.local/share/reeve` (default).
    #[arg(long, global = true, env = "REEVE_ROOT")]
    root: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Capture a new wish (desired outcome) and create its on-disk record.
    WishNew(WishNewArgs),
    /// Inspect the named repository and surface ambiguities for refinement.
    Discover(DiscoverArgs),
    /// Produce the technical design, interfaces, and acceptance criteria.
    Spec(SpecArgs),
    /// Have a second agent challenge the specification.
    Review(ReviewArgs),
    /// Allocate a worktree and implement the approved specification.
    Implement(ImplementArgs),
    /// Run a quality gate: deterministic checks, then decide, then you.
    Gate(GateArgs),
    /// Route a control decision through the cheapest competent layer.
    Decide(DecideArgs),
    /// Show active wishes, running agents, and what is waiting for you.
    Status(StatusArgs),
    /// Manage the tmux session for a wish.
    Tmux(TmuxArgs),
}

/// Arguments for `reeve wish-new`.
///
/// The idea text may be supplied as a positional argument or split into
/// `--title` + `--body`.  The two modes are mutually exclusive.
#[derive(clap::Args)]
#[command(group = clap::ArgGroup::new("text")
    .required(true)
    .args(["idea", "title"]))]
struct WishNewArgs {
    /// The wish text (original idea), supplied as a single positional argument.
    ///
    /// Example: `reeve wish-new "add OAuth2 login to Supportal"`
    #[arg(
        value_name = "IDEA",
        conflicts_with_all = ["title", "body"]
    )]
    idea: Option<String>,

    /// Short title for the wish (use with `--body` for multi-part input).
    #[arg(long, conflicts_with = "idea")]
    title: Option<String>,

    /// Longer description of the wish (optional companion to `--title`).
    #[arg(long, conflicts_with = "idea")]
    body: Option<String>,

    /// Target repository to associate with the wish at creation time.
    ///
    /// Example: `--repo supportal`
    #[arg(long)]
    repo: Option<String>,

    /// Relative importance: `low`, `normal`, `high`, `critical`.
    #[arg(long, value_name = "LEVEL", default_value = "normal")]
    priority: PriorityArg,

    /// Wish kind: `one-shot` (default) or `standing`.
    #[arg(long, value_name = "KIND", default_value = "one-shot")]
    kind: KindArg,
}

/// Clap-parseable wrapper for [`WishPriority`].
#[derive(Clone, Debug, clap::ValueEnum)]
enum PriorityArg {
    Low,
    Normal,
    High,
    Critical,
}

impl From<PriorityArg> for WishPriority {
    fn from(p: PriorityArg) -> Self {
        match p {
            PriorityArg::Low => WishPriority::Low,
            PriorityArg::Normal => WishPriority::Normal,
            PriorityArg::High => WishPriority::High,
            PriorityArg::Critical => WishPriority::Critical,
        }
    }
}

/// Clap-parseable wrapper for [`WishKind`].
#[derive(Clone, Debug, clap::ValueEnum)]
enum KindArg {
    OneShot,
    Standing,
}

/// Clap-parseable wrapper for [`AgentRuntime`].
#[derive(Clone, Debug, clap::ValueEnum, Default)]
enum RuntimeArg {
    /// Claude Code (`claude`). Structured-output fast path available.
    #[default]
    Claude,
    /// OpenCode (`opencode`). Reconciliation is always from git.
    Opencode,
}

impl From<RuntimeArg> for AgentRuntime {
    fn from(r: RuntimeArg) -> Self {
        match r {
            RuntimeArg::Claude => AgentRuntime::ClaudeCode,
            RuntimeArg::Opencode => AgentRuntime::OpenCode,
        }
    }
}

impl From<KindArg> for WishKind {
    fn from(k: KindArg) -> Self {
        match k {
            KindArg::OneShot => WishKind::OneShot,
            KindArg::Standing => WishKind::Standing,
        }
    }
}

#[derive(clap::Args)]
struct DiscoverArgs {
    /// Wish identifier to run discovery for.
    #[arg(long)]
    wish: Option<String>,
}

#[derive(clap::Args)]
struct SpecArgs {
    /// Wish identifier to produce a specification for.
    #[arg(long)]
    wish: Option<String>,
}

#[derive(clap::Args)]
struct ReviewArgs {
    /// Wish identifier whose specification to review.
    #[arg(long)]
    wish: Option<String>,
}

/// Arguments for `reeve implement` — the default short loop.
///
/// Runs capture (on an existing wish) → implement → verify, then stops for your
/// acceptance. A second invocation with `--accept` or `--reject` records your
/// decision.
///
/// **Confinement is on by default.** The agent runs inside a bubblewrap
/// sandbox (ARCHITECTURE.md §11, `docs/runtime-safety.md` §7). The default
/// network policy is blocked (no egress). Pass `--proxy` to allow egress to
/// the model API through a filtering proxy.
///
/// # Usage
///
/// ```text
/// reeve implement --wish W-0001 --repo /path/to/repo \
///     [--program claude] [--budget 2.00] [--base main] \
///     [--verify "cargo test" --verify "cargo clippy"] \
///     [--proxy http://127.0.0.1:8080 --egress api.anthropic.com]
///
/// # Escape hatch (dev only — runs UNCONFINED, prints a loud warning):
/// reeve implement --wish W-0001 --repo /path/to/repo \
///     --allow-unconfined "I know this is unconfined (dev environment)"
///
/// reeve implement --wish W-0001 --workflow WF-0001 --accept
/// reeve implement --wish W-0001 --workflow WF-0001 --reject --reason "scope wrong"
/// ```
#[derive(clap::Args)]
struct ImplementArgs {
    /// Wish identifier to implement (e.g. `W-0001`).
    #[arg(long, value_name = "WISH_ID")]
    wish: String,

    /// Target repository: a path to the git repo to branch the worktree from.
    ///
    /// Required to start a run; omit it only with `--accept` / `--reject`.
    #[arg(long, value_name = "PATH")]
    repo: Option<PathBuf>,

    /// The git ref the worktree branches from.
    #[arg(long, value_name = "REF", default_value = "main")]
    base: String,

    /// The agent program to launch (overridable for tests / other CLIs).
    ///
    /// When `--runtime opencode`, this defaults to `"opencode"` and overrides
    /// the binary to use. When `--runtime claude` (the default), it defaults to
    /// `"claude"`.
    #[arg(long, value_name = "PROGRAM")]
    program: Option<String>,

    /// Which agent-CLI runtime to use (`claude` or `opencode`).
    ///
    /// Default: `claude` (Claude Code). Pass `opencode` to drive `opencode run`
    /// instead. The result is always reconciled from git commits and the exit
    /// code; for Claude the structured-output fast path is also available.
    #[arg(long, value_name = "RUNTIME", default_value = "claude")]
    runtime: RuntimeArg,

    /// Model specifier forwarded to the agent CLI (e.g. `anthropic/claude-haiku-4-5`).
    ///
    /// For `--runtime opencode`: passed as `--model <M>`.
    /// For `--runtime claude`: not used (Claude picks its model via its own config).
    /// Omit to use each CLI's configured default.
    #[arg(long, value_name = "MODEL")]
    model: Option<String>,

    /// Per-run cost ceiling in USD, forwarded to the launcher.
    #[arg(long, value_name = "USD", default_value = "2.00")]
    budget: f64,

    /// Global daily spend ceiling in USD (omit to disable the kill-switch).
    #[arg(long, value_name = "USD")]
    daily_ceiling: Option<f64>,

    /// A verify command (argv as a single quoted string, split on spaces).
    ///
    /// Repeat for multiple checks: `--verify "cargo test" --verify "cargo clippy"`.
    /// Empty (no `--verify`) means "no checks configured" → Uncertain, you decide.
    #[arg(long, value_name = "CMD")]
    verify: Vec<String>,

    /// Egress proxy URL for the sandbox network allow-list (e.g.
    /// `http://127.0.0.1:8080`). Set `HTTPS_PROXY` / `HTTP_PROXY` inside
    /// the sandbox so the agent reaches the model API through the proxy.
    ///
    /// When omitted, the network policy is `Blocked` (no egress at all).
    /// Requires at least one `--egress` endpoint when set.
    #[arg(long, value_name = "URL", requires = "egress")]
    proxy: Option<String>,

    /// Model-provider endpoint(s) the proxy permits (e.g. `api.anthropic.com`).
    ///
    /// Repeat for multiple hosts. Used to build the sandbox `NO_PROXY` bypass
    /// list. Required when `--proxy` is set.
    #[arg(long, value_name = "HOST", requires = "proxy")]
    egress: Vec<String>,

    /// Run WITHOUT confinement. Dev / CI environments only.
    ///
    /// Pass an acknowledgement string confirming you understand the risk.
    /// The engine prints a loud warning to stderr before running.
    ///
    /// Example: `--allow-unconfined "dev box, no secrets in worktree"`
    ///
    /// **WARNING:** this flag bypasses the mandatory confinement policy
    /// (ARCHITECTURE.md §11). Do NOT use in production or on a machine that
    /// holds credentials in paths reachable by the agent.
    #[arg(long, value_name = "ACK")]
    allow_unconfined: Option<String>,

    /// Workflow identifier, required with `--accept` / `--reject`.
    #[arg(long, value_name = "WF_ID")]
    workflow: Option<String>,

    /// Record your acceptance of a waiting short-loop result and complete it.
    #[arg(long, conflicts_with = "reject")]
    accept: bool,

    /// Record your rejection of a waiting short-loop result (needs `--reason`).
    #[arg(long, requires = "reason")]
    reject: bool,

    /// Reason for a rejection (used with `--reject`).
    #[arg(long, value_name = "TEXT")]
    reason: Option<String>,
}

/// Arguments for `reeve gate`.
///
/// A gate evaluates a deterministic check for a named wish/workflow and either
/// exits 0 (Pass) or exits non-zero (Fail / Uncertain), so it composes in
/// scripts and `just`-style flows.
///
/// # Usage examples
///
/// Run a command gate (exit-code judge):
///
/// ```
/// reeve gate --wish W-0001 --workflow WF-0001 run --name tests -- cargo test
/// reeve gate --wish W-0001 --workflow WF-0001 run --name lint  -- cargo clippy
/// ```
///
/// Run a diff/work-present gate:
///
/// ```
/// reeve gate --wish W-0001 --workflow WF-0001 diff --base <SHA> --worktree /path/to/repo
/// ```
///
/// Record a human decision:
///
/// ```
/// reeve gate --wish W-0001 --workflow WF-0001 approve --action specification
/// reeve gate --wish W-0001 --workflow WF-0001 reject  --action specification --reason "..."
/// ```
#[derive(clap::Args)]
struct GateArgs {
    /// Wish identifier (e.g. `W-0001`).
    #[arg(long, value_name = "WISH_ID")]
    wish: String,

    /// Workflow identifier (e.g. `WF-0001`).
    #[arg(long, value_name = "WF_ID")]
    workflow: String,

    #[command(subcommand)]
    action: GateAction,
}

/// The gate action to perform.
#[derive(clap::Subcommand)]
enum GateAction {
    /// Run a command and judge by exit code.
    ///
    /// Everything after `--` is the command vector (argv list, not a shell
    /// string). Exit 0 → Pass; non-zero → Fail.
    ///
    /// Example: `reeve gate ... run --name tests -- cargo test --workspace`
    Run {
        /// Stable gate name recorded in the event log.
        #[arg(long, value_name = "NAME")]
        name: String,

        /// Directory to run the command in (defaults to current directory).
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,

        /// The command vector: program followed by its arguments.
        #[arg(last = true, required = true, value_name = "CMD")]
        cmd: Vec<String>,
    },
    /// Check that `git diff <base>..HEAD` is non-empty (work is present).
    ///
    /// Pass: changes detected.  Uncertain (exits non-zero): no changes detected.
    Diff {
        /// Base ref to diff against (commit SHA or branch name).
        #[arg(long, value_name = "REF")]
        base: String,

        /// Path to the git worktree (defaults to current directory).
        #[arg(long, value_name = "DIR")]
        worktree: Option<PathBuf>,
    },
    /// Record an explicit human approval for a guarded action.
    Approve {
        /// The action being approved (e.g. `specification`, `merge`).
        #[arg(long, value_name = "ACTION")]
        action: String,
    },
    /// Record an explicit human rejection for a guarded action.
    Reject {
        /// The action being rejected.
        #[arg(long, value_name = "ACTION")]
        action: String,

        /// Short human-readable reason for the rejection.
        #[arg(long, value_name = "TEXT")]
        reason: String,
    },
}

#[derive(clap::Args)]
struct DecideArgs {
    /// Path to the structured state file.
    #[arg(long)]
    state: Option<PathBuf>,
    /// The question to decide (an enum of allowed answers).
    #[arg(long)]
    question: Option<String>,
    /// Comma-separated list of allowed answer options.
    #[arg(long)]
    options: Option<String>,
}

#[derive(clap::Args)]
struct StatusArgs {
    /// Show all wishes, not just active ones.
    #[arg(long)]
    all: bool,

    /// Emit the board as a JSON object instead of a human-readable layout.
    ///
    /// The output is a JSON object with three arrays (`needs_attention`,
    /// `working`, `done`), suitable for piping to `jq`.
    /// Example: `reeve status --json | jq '.needs_attention[].id'`
    #[arg(long)]
    json: bool,

    /// Show attention reasons and workflow detail for every entry.
    ///
    /// By default only the NEEDS ATTENTION section shows reasons.  With
    /// `--verbose`, reasons and stage information are shown for all sections.
    #[arg(long, short = 'v')]
    verbose: bool,
}

// ── tmux subcommand ───────────────────────────────────────────────────────────

/// Arguments for `reeve tmux`.
///
/// Provides two small operations for managing the tmux display surface of a
/// wish.  Neither routes control flow through tmux — that is forbidden by
/// ARCHITECTURE.md principle 3.
///
/// # Usage
///
/// Print the session name and an attach hint:
///
/// ```text
/// reeve tmux session --wish W-0001
/// ```
///
/// (Re)create the session and its stage windows idempotently:
///
/// ```text
/// reeve tmux ensure --wish W-0001 --stage discovery --stage specification
/// ```
#[derive(clap::Args)]
struct TmuxArgs {
    #[command(subcommand)]
    action: TmuxAction,
}

/// The tmux operation to perform.
#[derive(clap::Subcommand)]
enum TmuxAction {
    /// Print the tmux session name and the `tmux attach` command for a wish.
    ///
    /// Does not check whether the session actually exists.
    Session {
        /// Wish identifier (e.g. `W-0001`).
        #[arg(long, value_name = "WISH_ID")]
        wish: String,
    },
    /// Ensure (or recreate) the tmux session and stage windows for a wish.
    ///
    /// Idempotent: safe to call whether the session exists or not.  Pass
    /// `--stage` for each workflow stage that has already been reached so
    /// the corresponding windows are created.
    ///
    /// Example:
    /// ```text
    /// reeve tmux ensure --wish W-0001 --stage discovery --stage specification
    /// ```
    Ensure {
        /// Wish identifier (e.g. `W-0001`).
        #[arg(long, value_name = "WISH_ID")]
        wish: String,
        /// A workflow stage whose window should be created.
        ///
        /// Repeat for every stage that has been reached.
        /// Stages without a dedicated window (e.g. `capture`) are silently
        /// ignored.
        #[arg(long, value_name = "STAGE")]
        stage: Vec<StageArg>,
    },
}

/// Clap-parseable wrapper for [`WorkflowStage`].
#[derive(Clone, Debug, clap::ValueEnum)]
enum StageArg {
    Capture,
    Discovery,
    Refinement,
    Specification,
    Review,
    Approval,
    Decomposition,
    Implementation,
    Integration,
    Verification,
    Completion,
}

impl From<StageArg> for WorkflowStage {
    fn from(s: StageArg) -> Self {
        match s {
            StageArg::Capture => WorkflowStage::Capture,
            StageArg::Discovery => WorkflowStage::Discovery,
            StageArg::Refinement => WorkflowStage::Refinement,
            StageArg::Specification => WorkflowStage::Specification,
            StageArg::Review => WorkflowStage::Review,
            StageArg::Approval => WorkflowStage::Approval,
            StageArg::Decomposition => WorkflowStage::Decomposition,
            StageArg::Implementation => WorkflowStage::Implementation,
            StageArg::Integration => WorkflowStage::Integration,
            StageArg::Verification => WorkflowStage::Verification,
            StageArg::Completion => WorkflowStage::Completion,
        }
    }
}

/// Run the `reeve tmux` subcommand.
fn run_tmux(args: TmuxArgs) -> Result<()> {
    match args.action {
        TmuxAction::Session { wish } => {
            let wish_id =
                WishId::parse(&wish).with_context(|| format!("invalid wish id: {wish}"))?;
            let name = session_name(&wish_id);
            let hint = attach_hint(&wish_id);
            println!("session: {name}");
            println!("attach:  {hint}");
            Ok(())
        }
        TmuxAction::Ensure { wish, stage } => {
            let wish_id =
                WishId::parse(&wish).with_context(|| format!("invalid wish id: {wish}"))?;
            let reached: Vec<WorkflowStage> = stage.into_iter().map(WorkflowStage::from).collect();
            let server = TmuxServer::default();
            // ensure_session creates the session if absent; if only "session" is
            // wanted with no stages, recreate_session handles that too.
            let name = recreate_session(&server, &wish_id, &reached)
                .with_context(|| format!("recreating tmux session for {wish}"))?;
            println!("session: {name}");
            println!("attach:  {}", attach_hint(&wish_id));
            if reached.is_empty() {
                println!("(no stages requested; only the overview window was ensured)");
            } else {
                println!("stages ensured: {}", reached.len());
            }
            Ok(())
        }
    }
}

/// Placeholder used by every not-yet-implemented handler.
///
/// Returns a [`CoreError::InvalidTransition`] so that the dependency on
/// `reeve-core` is wired from day one and later tasks only need to replace
/// this call with a real implementation.
fn not_yet_implemented(verb: &str) -> Result<()> {
    Err(CoreError::InvalidTransition {
        reason: format!("{verb} is not yet implemented"),
    })
    .with_context(|| format!("running verb: {verb}"))
}

/// Resolve the root directory from the CLI, then fall back to
/// `~/.local/share/reeve`.
///
/// Resolution order (first wins):
/// 1. `--root` flag or `REEVE_ROOT` env var (both are handled by clap via `env`)
/// 2. `~/.local/share/reeve`
fn resolve_root(cli_root: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(r) = cli_root {
        return Ok(r);
    }

    // Default: ~/.local/share/reeve
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set; pass --root or set REEVE_ROOT")?;

    Ok(home.join(".local").join("share").join("reeve"))
}

fn run_wish_new(root_path: PathBuf, args: WishNewArgs) -> Result<()> {
    // Build the idea text: either the positional argument, or title + optional body.
    let (idea, explicit_title) = if let Some(idea_text) = args.idea {
        (idea_text, None)
    } else {
        // --title is required when --idea is not given (enforced by ArgGroup).
        let title = args
            .title
            .expect("--title required when --idea is not supplied");
        let idea = match args.body {
            Some(body) if !body.trim().is_empty() => format!("{title}\n\n{body}"),
            _ => title.clone(),
        };
        (idea, Some(title))
    };

    let params = CreateWishParams {
        idea,
        title: explicit_title,
        kind: args.kind.into(),
        priority: args.priority.into(),
        repository: args.repo,
    };

    let root = Root::new(&root_path);
    let id = create_wish(&root, params).context("creating wish")?;

    let wish_path = root.wish_dir(&id);
    println!("{}", id.as_str());
    println!("{}", wish_path.display());

    Ok(())
}

/// Exit code returned when a gate does not pass (Fail or Uncertain).
///
/// Non-zero so `gate` composes in scripts and `just`-style flows.
const GATE_NON_PASS_EXIT: i32 = 1;

/// Run the `gate` subcommand.
///
/// Resolves the wish/workflow, finds the event log, runs the check, prints
/// the outcome, and exits non-zero if the gate did not pass.
fn run_gate_cmd(root_path: PathBuf, args: GateArgs) -> Result<()> {
    let wish_id =
        WishId::parse(&args.wish).with_context(|| format!("invalid wish id: {}", args.wish))?;
    let workflow_id = WorkflowId::parse(&args.workflow)
        .with_context(|| format!("invalid workflow id: {}", args.workflow))?;

    let root = Root::new(&root_path);

    // Ensure the workflow directory exists before writing events.
    let wf_dir = root.workflow_dir(&wish_id, &workflow_id);
    std::fs::create_dir_all(&wf_dir)
        .with_context(|| format!("creating workflow dir: {}", wf_dir.display()))?;

    let event_log = root.workflow_events_jsonl(&wish_id, &workflow_id);

    // Handle human-approval actions separately — they do not run a check.
    match &args.action {
        GateAction::Approve { action } => {
            record_user_approved(&event_log, &wish_id, &workflow_id, action.clone())
                .with_context(|| format!("recording approval for action: {action}"))?;
            println!("approved: {action}");
            println!("event written to: {}", event_log.display());
            return Ok(());
        }
        GateAction::Reject { action, reason } => {
            record_user_rejected(
                &event_log,
                &wish_id,
                &workflow_id,
                action.clone(),
                reason.clone(),
            )
            .with_context(|| format!("recording rejection for action: {action}"))?;
            println!("rejected: {action}");
            println!("reason:   {reason}");
            println!("event written to: {}", event_log.display());
            return Ok(());
        }
        _ => {}
    }

    // Build the gate from the action.
    let gate = build_gate(&args.action)?;

    // Run the gate and emit the event.
    let decision = run_gate(&event_log, &wish_id, &workflow_id, &gate)
        .with_context(|| format!("running gate `{}`", gate.name))?;

    // Print the outcome clearly.
    print_gate_outcome(&gate.name, &decision.outcome);
    println!("event log: {}", event_log.display());

    // Fail toward the human: non-pass exits non-zero.
    if !decision.proceed {
        if decision.needs_user {
            eprintln!();
            eprintln!("ACTION REQUIRED: this gate needs your attention before proceeding.");
        }
        std::process::exit(GATE_NON_PASS_EXIT);
    }

    Ok(())
}

/// Construct a [`Gate`] from the parsed CLI action.
fn build_gate(action: &GateAction) -> Result<Gate> {
    match action {
        GateAction::Run { name, dir, cmd } => {
            let working_dir = dir
                .clone()
                .or_else(|| std::env::current_dir().ok())
                .context("could not determine working directory; pass --dir")?;
            Ok(Gate::new(
                name.clone(),
                CheckKind::Command {
                    argv: cmd.clone(),
                    working_dir,
                },
            ))
        }
        GateAction::Diff { base, worktree } => {
            let worktree_path = worktree
                .clone()
                .or_else(|| std::env::current_dir().ok())
                .context("could not determine worktree directory; pass --worktree")?;
            Ok(Gate::new(
                "diff-non-empty".to_owned(),
                CheckKind::DiffNonEmpty {
                    worktree: worktree_path,
                    base_ref: base.clone(),
                },
            ))
        }
        GateAction::Approve { .. } | GateAction::Reject { .. } => {
            // These are handled before reaching build_gate.
            unreachable!("approve/reject actions handled before build_gate")
        }
    }
}

/// Print the gate outcome to stdout in a clear, human-readable format.
fn print_gate_outcome(name: &str, outcome: &GateOutcome) {
    match outcome {
        GateOutcome::Pass => {
            println!("gate `{name}`: PASS");
        }
        GateOutcome::Fail { reason } => {
            println!("gate `{name}`: FAIL");
            println!("reason: {reason}");
        }
        GateOutcome::Uncertain { reason } => {
            println!("gate `{name}`: UNCERTAIN");
            println!("reason: {reason}");
        }
    }
}

/// Run the `implement` verb: the default short loop, or an accept/reject.
fn run_implement(root_path: PathBuf, args: ImplementArgs) -> Result<()> {
    let root = Root::new(&root_path);
    let wish_id =
        WishId::parse(&args.wish).with_context(|| format!("invalid wish id: {}", args.wish))?;

    // ── accept / reject paths ─────────────────────────────────────────────────
    if args.accept || args.reject {
        let workflow_raw = args
            .workflow
            .as_ref()
            .context("--workflow is required with --accept / --reject")?;
        let workflow_id = WorkflowId::parse(workflow_raw)
            .with_context(|| format!("invalid workflow id: {workflow_raw}"))?;
        // The short loop uses a single implementation task, T-001.
        let handle = ShortLoopHandle {
            wish_id: wish_id.clone(),
            workflow_id,
            task_id: reeve_core::domain::TaskId::from_number(1),
        };

        if args.accept {
            accept_short_loop(&root, &handle).context("recording acceptance")?;
            println!(
                "accepted {}/{}",
                handle.wish_id.as_str(),
                handle.workflow_id.as_str()
            );
            println!("task done, workflow completed, wish completed.");
            return Ok(());
        }

        let reason = args
            .reason
            .clone()
            .context("--reason is required with --reject")?;
        reject_short_loop(&root, &handle, reason.clone()).context("recording rejection")?;
        println!(
            "rejected {}/{}",
            handle.wish_id.as_str(),
            handle.workflow_id.as_str()
        );
        println!("reason: {reason}");
        println!("workflow left waiting for you; the wish is NOT completed.");
        return Ok(());
    }

    // ── start a new short loop ────────────────────────────────────────────────
    let repo = args
        .repo
        .clone()
        .context("--repo <path> is required to start a run")?;

    // Build the verify config: each --verify string is split into an argv list.
    let verify = VerifyConfig::new(
        args.verify
            .iter()
            .map(|s| s.split_whitespace().map(str::to_owned).collect::<Vec<_>>())
            .filter(|v| !v.is_empty())
            .collect(),
    );

    // Resolve the confinement policy.
    //
    // Default: Required with the network policy derived from --proxy / --egress.
    // If --proxy is given, AllowList; otherwise Blocked (no egress).
    // --allow-unconfined switches to UnconfinedUnsafeOverride (dev only).
    let confinement = if let Some(ack) = args.allow_unconfined.clone() {
        if ack.trim().is_empty() {
            anyhow::bail!(
                "--allow-unconfined requires a non-empty acknowledgement string; \
                 e.g. --allow-unconfined \"dev box, no secrets in worktree\""
            );
        }
        Confinement::UnconfinedUnsafeOverride { ack }
    } else {
        let network = if let Some(proxy) = args.proxy.clone() {
            NetworkPolicy::AllowList {
                proxy,
                endpoints: args.egress.clone(),
            }
        } else {
            NetworkPolicy::Blocked
        };
        Confinement::Required {
            network,
            bwrap_program: None,
        }
    };

    // Resolve the runtime and default program name.
    let runtime: AgentRuntime = args.runtime.clone().into();
    let program = args.program.clone().unwrap_or_else(|| match runtime {
        AgentRuntime::ClaudeCode => "claude".to_owned(),
        AgentRuntime::OpenCode => "opencode".to_owned(),
    });

    let mut input = ShortLoopInput {
        root: root.clone(),
        template: ShortTemplate::default(),
        wish_id,
        repo_path: repo,
        base_ref: args.base.clone(),
        program,
        runtime,
        model: args.model.clone(),
        max_budget_usd: args.budget,
        daily_ceiling_usd: args.daily_ceiling,
        verify,
        confinement,
        clock: None,
    };

    let outcome = run_short_loop(&mut input).context("running short loop")?;
    print_short_loop_outcome(&outcome);

    // Fail toward the human: a non-waiting-for-acceptance terminal exits non-zero.
    match outcome {
        ShortLoopOutcome::WaitingForAcceptance { .. } => Ok(()),
        ShortLoopOutcome::FailedTowardHuman { .. } | ShortLoopOutcome::KillSwitchEngaged { .. } => {
            std::process::exit(GATE_NON_PASS_EXIT);
        }
    }
}

/// Print a short-loop outcome: the diff summary, verify results, and the
/// waiting-for-acceptance or fail-toward-human message.
fn print_short_loop_outcome(outcome: &ShortLoopOutcome) {
    match outcome {
        ShortLoopOutcome::WaitingForAcceptance {
            handle,
            diff,
            verify,
        } => {
            println!(
                "short loop: {}/{} (task {})",
                handle.wish_id.as_str(),
                handle.workflow_id.as_str(),
                handle.task_id.as_str()
            );
            print_diff_summary(diff);
            print_verify_results(verify);
            println!();
            println!("VERIFY PASSED. Waiting for your acceptance.");
            println!(
                "  accept: reeve implement --wish {} --workflow {} --accept",
                handle.wish_id.as_str(),
                handle.workflow_id.as_str()
            );
            println!(
                "  reject: reeve implement --wish {} --workflow {} --reject --reason \"...\"",
                handle.wish_id.as_str(),
                handle.workflow_id.as_str()
            );
        }
        ShortLoopOutcome::FailedTowardHuman {
            handle,
            reason,
            verify,
            diff,
        } => {
            println!(
                "short loop: {}/{} (task {})",
                handle.wish_id.as_str(),
                handle.workflow_id.as_str(),
                handle.task_id.as_str()
            );
            if let Some(d) = diff {
                print_diff_summary(d);
            }
            print_verify_results(verify);
            println!();
            println!("STOPPED — fail toward the human.");
            println!("reason: {reason}");
            println!("the workflow is waiting for you; nothing was completed.");
        }
        ShortLoopOutcome::KillSwitchEngaged {
            handle,
            spent,
            ceiling,
        } => {
            println!(
                "short loop: {}/{}",
                handle.wish_id.as_str(),
                handle.workflow_id.as_str()
            );
            println!();
            println!("KILL-SWITCH ENGAGED — today's spend ${spent:.2} >= ceiling ${ceiling:.2}.");
            println!("no agent ran. Raise the daily ceiling to allow more runs today.");
        }
    }
}

fn print_diff_summary(diff: &reeve_core::short_loop::DiffSummary) {
    println!();
    println!("DIFF SUMMARY:");
    if diff.commit_subjects.is_empty() {
        println!("  (no commits)");
    } else {
        println!("  commits:");
        for s in &diff.commit_subjects {
            println!("    - {s}");
        }
    }
    if diff.changed_files.is_empty() {
        println!("  changed files: (none)");
    } else {
        println!("  changed files:");
        for f in &diff.changed_files {
            println!("    {f}");
        }
    }
}

fn print_verify_results(verify: &[VerifyResult]) {
    println!();
    println!("VERIFY:");
    if verify.is_empty() {
        println!("  (no verify gates ran)");
        return;
    }
    for r in verify {
        let label = match &r.outcome {
            GateOutcome::Pass => "PASS".to_owned(),
            GateOutcome::Fail { reason } => format!("FAIL — {reason}"),
            GateOutcome::Uncertain { reason } => format!("UNCERTAIN — {reason}"),
        };
        println!("  {}: {label}", r.gate);
    }
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let root_path = resolve_root(cli.root).context("resolving root directory")?;

    match cli.command {
        Command::WishNew(args) => run_wish_new(root_path, args),
        Command::Discover(_args) => not_yet_implemented("discover"),
        Command::Spec(_args) => not_yet_implemented("spec"),
        Command::Review(_args) => not_yet_implemented("review"),
        Command::Implement(args) => run_implement(root_path, args),
        Command::Gate(args) => run_gate_cmd(root_path, args),
        Command::Decide(_args) => not_yet_implemented("decide"),
        Command::Status(args) => run_status(root_path, args),
        Command::Tmux(args) => run_tmux(args),
    }
}

fn run_status(root_path: PathBuf, args: StatusArgs) -> Result<()> {
    let root = Root::new(&root_path);
    let board = classify_board(&root).context("reading status board")?;

    if board.is_empty() {
        println!("No wishes found. Create one with: reeve wish-new \"your idea here\"");
        return Ok(());
    }

    if args.json {
        let json = serde_json::to_string_pretty(&board).context("serialising board to JSON")?;
        println!("{json}");
        return Ok(());
    }

    print_board(&board, args.verbose);
    Ok(())
}

// ── Board rendering ───────────────────────────────────────────────────────────

/// Print the three-column board in a compact, `watch`-friendly layout.
///
/// NEEDS ATTENTION is printed first and most prominently because it is what
/// the user scans for.  Counts are shown for each section.  The attention
/// reason is always shown for NEEDS ATTENTION entries; `--verbose` adds it to
/// the other sections too.
fn print_board(board: &Board, verbose: bool) {
    let total = board.total();

    // Section: NEEDS ATTENTION.
    if !board.needs_attention.is_empty() {
        let n = board.needs_attention.len();
        println!("┌─────────────────────────────────────────────────────────────────────┐");
        println!(
            "│  NEEDS ATTENTION  ({n} of {total})                                           │"
        );
        println!("└─────────────────────────────────────────────────────────────────────┘");
        for entry in &board.needs_attention {
            print_entry(entry, true);
        }
        println!();
    }

    // Section: WORKING.
    {
        let n = board.working.len();
        println!("WORKING  ({n} of {total})");
        println!("{}", "─".repeat(72));
        if board.working.is_empty() {
            println!("  (none)");
        } else {
            for entry in &board.working {
                print_entry(entry, verbose);
            }
        }
        println!();
    }

    // Section: DONE.
    {
        let n = board.done.len();
        println!("DONE  ({n} of {total})");
        println!("{}", "─".repeat(72));
        if board.done.is_empty() {
            println!("  (none)");
        } else {
            for entry in &board.done {
                print_entry(entry, verbose);
            }
        }
    }
}

/// Print one board entry.
///
/// When `show_detail` is true, the attention reason and stage are shown on a
/// second line indented under the entry.
fn print_entry(entry: &BoardEntry, show_detail: bool) {
    let stage_str = entry
        .workflow_stage
        .map(stage_label)
        .unwrap_or("-")
        .to_owned();

    let run_indicator = if entry.run_in_progress {
        " [running]"
    } else {
        ""
    };

    let col_indicator = match entry.column {
        BoardColumn::NeedsAttention => "!",
        BoardColumn::Working => " ",
        BoardColumn::Done => " ",
    };

    // Truncate title to keep lines readable in a terminal.
    let title = truncate(&entry.title, 44);

    println!(
        "{col_indicator} {:<8}  {:<14}  {}{}",
        entry.id, stage_str, title, run_indicator
    );

    // Detail line: attention reason when present, or stage when verbose.
    if let Some(reason) = &entry.attention_reason {
        if show_detail {
            println!("           reason: {}", reason.description());
        }
    } else if show_detail {
        // For Working/Done, verbose shows the stage inline; nothing extra needed
        // unless we add more detail in the future.
    }
}

fn stage_label(s: WorkflowStage) -> &'static str {
    match s {
        WorkflowStage::Capture => "capture",
        WorkflowStage::Discovery => "discovery",
        WorkflowStage::Refinement => "refinement",
        WorkflowStage::Specification => "specification",
        WorkflowStage::Review => "review",
        WorkflowStage::Approval => "approval",
        WorkflowStage::Decomposition => "decomposition",
        WorkflowStage::Implementation => "implementation",
        WorkflowStage::Integration => "integration",
        WorkflowStage::Verification => "verification",
        WorkflowStage::Completion => "completion",
    }
}

fn truncate(s: &str, max_chars: usize) -> &str {
    if s.chars().count() <= max_chars {
        return s;
    }
    // Find the byte boundary at max_chars chars.
    s.char_indices()
        .nth(max_chars)
        .map(|(i, _)| &s[..i])
        .unwrap_or(s)
}
