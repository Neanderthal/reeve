use std::path::PathBuf;

use anyhow::{Context as _, Result};
use clap::{Parser, Subcommand};
use reeve_core::{
    CoreError,
    domain::{WishKind, WishPriority, WishStatus, WorkflowStage},
    layout::Root,
    status::{WishSummary, overview},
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

#[derive(clap::Args)]
struct ImplementArgs {
    /// Wish identifier to implement.
    #[arg(long)]
    wish: Option<String>,
}

#[derive(clap::Args)]
struct GateArgs {
    /// Wish identifier to run a gate for.
    #[arg(long)]
    wish: Option<String>,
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

    /// Emit the summary as a JSON array instead of a human-readable table.
    ///
    /// The output is a JSON array of objects — one per wish — suitable for
    /// piping to `jq`.  Example: `reeve status --json | jq '.[] | .id'`
    #[arg(long)]
    json: bool,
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

fn main() -> Result<()> {
    let cli = Cli::parse();
    let root_path = resolve_root(cli.root).context("resolving root directory")?;

    match cli.command {
        Command::WishNew(args) => run_wish_new(root_path, args),
        Command::Discover(_args) => not_yet_implemented("discover"),
        Command::Spec(_args) => not_yet_implemented("spec"),
        Command::Review(_args) => not_yet_implemented("review"),
        Command::Implement(_args) => not_yet_implemented("implement"),
        Command::Gate(_args) => not_yet_implemented("gate"),
        Command::Decide(_args) => not_yet_implemented("decide"),
        Command::Status(args) => run_status(root_path, args),
    }
}

fn run_status(root_path: PathBuf, args: StatusArgs) -> Result<()> {
    let root = Root::new(&root_path);
    let summaries = overview(&root).context("reading wish overview")?;

    if summaries.is_empty() {
        println!("No wishes found. Create one with: reeve wish-new \"your idea here\"");
        return Ok(());
    }

    if args.json {
        let json =
            serde_json::to_string_pretty(&summaries).context("serialising overview to JSON")?;
        println!("{json}");
        return Ok(());
    }

    print_status_table(&summaries);
    Ok(())
}

/// Print a compact, column-aligned, watch-friendly status table.
///
/// Groups wishes by attention priority: items waiting for the user come first
/// (marked with `!`), then active/open ones, then completed and cancelled.
fn print_status_table(summaries: &[WishSummary]) {
    // Separate into three buckets.
    let waiting: Vec<&WishSummary> = summaries.iter().filter(|s| s.waiting_for_you).collect();
    let working: Vec<&WishSummary> = summaries
        .iter()
        .filter(|s| !s.waiting_for_you && matches!(s.status, WishStatus::Active | WishStatus::Open))
        .collect();
    let done: Vec<&WishSummary> = summaries
        .iter()
        .filter(|s| matches!(s.status, WishStatus::Completed | WishStatus::Cancelled))
        .collect();

    // Compute column widths.
    let id_w = summaries
        .iter()
        .map(|s| s.id.len())
        .max()
        .unwrap_or(6)
        .max(6);
    let status_w = 16usize; // "waiting_for_user" is 16 chars
    let stage_w = 14usize; // "decomposition" is 13 chars

    // Header.
    println!(
        "{:<id_w$}  {:<status_w$}  {:<stage_w$}  TITLE",
        "ID",
        "STATUS",
        "STAGE",
        id_w = id_w,
        status_w = status_w,
        stage_w = stage_w,
    );
    println!("{}", "-".repeat(id_w + 2 + status_w + 2 + stage_w + 2 + 32));

    if !waiting.is_empty() {
        println!("WAITING FOR YOU:");
        for s in &waiting {
            print_row(s, "!", id_w, status_w, stage_w);
        }
    }

    if !working.is_empty() {
        if !waiting.is_empty() {
            println!();
        }
        println!("WORKING:");
        for s in &working {
            print_row(s, " ", id_w, status_w, stage_w);
        }
    }

    if !done.is_empty() {
        if !waiting.is_empty() || !working.is_empty() {
            println!();
        }
        println!("DONE:");
        for s in &done {
            print_row(s, " ", id_w, status_w, stage_w);
        }
    }
}

fn print_row(s: &WishSummary, marker: &str, id_w: usize, status_w: usize, stage_w: usize) {
    let status_str = status_label(s.status);
    let stage_str = s.workflow_stage.map(stage_label).unwrap_or("-");
    // Truncate title so lines stay manageable for `watch`.
    let title = truncate(&s.title, 48);
    println!(
        "{marker}{:<id_w$}  {:<status_w$}  {:<stage_w$}  {}",
        s.id,
        status_str,
        stage_str,
        title,
        id_w = id_w,
        status_w = status_w,
        stage_w = stage_w,
    );
}

fn status_label(s: WishStatus) -> &'static str {
    match s {
        WishStatus::Open => "open",
        WishStatus::Active => "active",
        WishStatus::WaitingForUser => "waiting_for_user",
        WishStatus::Completed => "completed",
        WishStatus::Cancelled => "cancelled",
    }
}

fn stage_label(s: WorkflowStage) -> &'static str {
    use reeve_core::domain::WorkflowStage;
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
