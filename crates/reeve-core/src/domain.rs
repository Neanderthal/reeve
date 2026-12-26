//! Domain model: wish, workflow, task, run, artifact, memory.
//!
//! Detailed types are added as later milestones are implemented.
//! Workflow stages and run outcomes are modelled as enums so that an
//! unhandled transition is a compile error, not a runtime surprise.

/// A unique wish identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WishId(pub String);

/// Lifecycle stage of a wish, tracking it through the full workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WishStage {
    Captured,
    Discovery,
    Refinement,
    Specification,
    Review,
    Approved,
    Implementation,
    Verification,
    Complete,
}

/// Outcome of a single agent run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    /// The run produced a result and exited cleanly.
    Success,
    /// The run failed; the glue reads partial work from git.
    Failed,
    /// The watchdog killed the run; partial work may exist in git.
    Killed,
}
