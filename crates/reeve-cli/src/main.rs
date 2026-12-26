use anyhow::{Context as _, Result};
use clap::{Parser, Subcommand};
use reeve_core::CoreError;

/// reeve — carry a wish through a software development cycle across your
/// own Git repositories, driving coding-agent CLIs you already run.
#[derive(Parser)]
#[command(name = "reeve", version, about, long_about = None)]
struct Cli {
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

#[derive(clap::Args)]
struct WishNewArgs {
    /// A short description of the desired outcome.
    #[arg(long)]
    description: Option<String>,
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
    state: Option<std::path::PathBuf>,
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

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::WishNew(_args) => not_yet_implemented("wish-new"),
        Command::Discover(_args) => not_yet_implemented("discover"),
        Command::Spec(_args) => not_yet_implemented("spec"),
        Command::Review(_args) => not_yet_implemented("review"),
        Command::Implement(_args) => not_yet_implemented("implement"),
        Command::Gate(_args) => not_yet_implemented("gate"),
        Command::Decide(_args) => not_yet_implemented("decide"),
        Command::Status(_args) => not_yet_implemented("status"),
    }
}
