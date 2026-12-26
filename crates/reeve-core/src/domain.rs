//! Domain model: wish, workflow, task, run, artifact, memory.
//!
//! Every lifecycle stage and run outcome is a Rust enum, so an unhandled
//! transition is a compile error rather than a runtime surprise.
//!
//! Types that are persisted to disk derive `serde::Serialize` /
//! `serde::Deserialize`.  The on-disk string representations follow
//! `docs/storage-format.md` §8 and `docs/domain-model.md`.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

// ── Identifiers ──────────────────────────────────────────────────────────────
//
// See docs/domain-model.md §11 for the full identifier conventions.
// The low-level formatting/parsing helpers live in `crate::ids`.

/// Stable wish identifier.  Format: `W-NNNN` (four-digit, zero-padded).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WishId(pub String);

/// Workflow identifier.  Format: `WF-NNNN`, unique within a wish.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WorkflowId(pub String);

/// Task identifier.  Format: `T-NNN`, unique within a workflow.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TaskId(pub String);

/// Agent-run identifier.  Format: `RUN-NNNNNN`, system-wide unique.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RunId(pub String);

/// Artifact identifier.  Format: `A-NNN`, unique within a workflow.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ArtifactId(pub String);

/// Memory-proposal identifier.  Format: `MP-NNN`, system-wide unique.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct MemoryProposalId(pub String);

// ── Wish ─────────────────────────────────────────────────────────────────────

/// Whether a wish is a one-time request or an ongoing standing policy.
///
/// On-disk values: `one_shot`, `standing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WishKind {
    OneShot,
    Standing,
}

/// Lifecycle status of a wish.
///
/// On-disk values: `open`, `active`, `waiting_for_user`, `completed`,
/// `cancelled`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WishStatus {
    Open,
    Active,
    WaitingForUser,
    Completed,
    Cancelled,
}

/// User-facing priority of a wish.
///
/// On-disk values: `low`, `normal`, `high`, `critical`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WishPriority {
    Low,
    Normal,
    High,
    Critical,
}

/// How much autonomy the orchestrator has for this wish.
///
/// On-disk values: `supervised`, `semi`, `autonomous`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutonomyMode {
    Supervised,
    Semi,
    Autonomous,
}

/// Which activities require explicit user approval.
///
/// On-disk values match the snake_case variant name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalGate {
    RepositoryCreation,
    SpecificationApproval,
    DestructiveOperations,
    ProductionDeployment,
}

/// Execution and approval preferences for a wish.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WishPreferences {
    pub autonomy: AutonomyMode,
    #[serde(default)]
    pub require_approval: Vec<ApprovalGate>,
}

/// Decision state of a repository link added during discovery.
///
/// On-disk values: `proposed`, `confirmed`, `rejected`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkDecision {
    Proposed,
    Confirmed,
    Rejected,
}

/// Role a repository plays in fulfilling a wish.
///
/// On-disk values: `primary`, `related`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepositoryRole {
    Primary,
    Related,
}

/// One entry in the wish's list of associated repositories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryLink {
    pub repository_id: String,
    pub role: RepositoryRole,
    pub decision: LinkDecision,
}

/// How a standing wish decides when to start the next workflow.
///
/// On-disk values: `manual`, `schedule`, `event`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerType {
    Manual,
    Schedule,
    Event,
}

/// Trigger policy for a standing wish.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trigger {
    #[serde(rename = "type")]
    pub kind: TriggerType,
    pub enabled: bool,
}

/// The main wish object, as stored in `wishes/W-NNNN/wish.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wish {
    pub schema_version: u32,
    pub id: WishId,
    pub title: String,
    pub description: String,
    pub kind: WishKind,
    pub status: WishStatus,
    pub priority: WishPriority,
    pub created_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub constraints: Vec<String>,
    pub preferences: WishPreferences,
    #[serde(default)]
    pub repository_links: Vec<RepositoryLink>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<Trigger>,
}

// ── Workflow ──────────────────────────────────────────────────────────────────

/// Pipeline stage of a workflow, following ARCHITECTURE.md §6.
///
/// On-disk values match the snake_case variant name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowStage {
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

/// Execution status of a workflow, independent of its pipeline stage.
///
/// On-disk values: `queued`, `running`, `waiting`, `succeeded`, `failed`,
/// `cancelled`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkflowExecution {
    Queued,
    Running,
    Waiting,
    Succeeded,
    Failed,
    Cancelled,
}

/// One attempt to fulfil a wish.
/// Stored at `wishes/W-NNNN/workflows/WF-NNNN/workflow.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workflow {
    pub schema_version: u32,
    pub id: WorkflowId,
    pub wish: WishId,
    pub template: String,
    pub stage: WorkflowStage,
    pub execution: WorkflowExecution,
    pub created_at: String,
    pub updated_at: String,
}

// ── Task ──────────────────────────────────────────────────────────────────────

/// Status of a task within a workflow.
///
/// On-disk values: `pending`, `ready`, `running`, `waiting`, `done`,
/// `failed`, `cancelled`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Ready,
    Running,
    Waiting,
    Done,
    Failed,
    Cancelled,
}

/// Agent profile and runtime configuration for a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskAgent {
    pub profile: String,
    pub runtime: String,
    /// `None` means use the template default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// The git workspace a task operates in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskWorkspace {
    pub repository: String,
    pub branch: String,
}

/// Type of an output a task is expected to produce.
///
/// On-disk values match the snake_case variant name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputType {
    CodeChanges,
    TestReport,
    Specification,
    ReviewComments,
    ResearchFindings,
    Adr,
    Patch,
}

/// One expected output declared by a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskOutput {
    #[serde(rename = "type")]
    pub kind: OutputType,
}

/// Hard limits enforced by the orchestrator for one task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskLimits {
    pub max_attempts: u32,
    pub timeout_minutes: u32,
    /// Summed across runs; hard stop.
    pub token_budget: u64,
    /// USD hard stop; escalates when exceeded.
    pub cost_budget_usd: f64,
    pub max_tool_repeats: u32,
}

/// One unit of work inside a workflow.
/// Stored at `wishes/W-NNNN/workflows/WF-NNNN/tasks/T-NNN.yaml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Task {
    pub id: TaskId,
    pub title: String,
    pub status: TaskStatus,
    pub agent: TaskAgent,
    #[serde(default)]
    pub dependencies: Vec<TaskId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<TaskWorkspace>,
    #[serde(default)]
    pub inputs: Vec<ArtifactId>,
    #[serde(default)]
    pub outputs: Vec<TaskOutput>,
    pub limits: TaskLimits,
}

// ── Agent run ─────────────────────────────────────────────────────────────────

/// Outcome of a single agent run.
///
/// On-disk values: `success`, `failed`, `killed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunOutcome {
    /// The run produced a result and exited cleanly.
    Success,
    /// The run failed; the glue reads partial work from git.
    Failed,
    /// The watchdog killed the run; partial work may exist in git.
    Killed,
}

/// tmux session/window/pane coordinates of a run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TmuxCoords {
    pub session: String,
    pub window: String,
    pub pane: u32,
}

/// One actual process execution of a task.
/// Stored at `runs/RUN-NNNNNN/run.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub schema_version: u32,
    pub id: RunId,
    pub task: TaskId,
    pub workflow: WorkflowId,
    pub wish: WishId,
    pub agent_profile: String,
    pub runtime: String,
    pub provider: String,
    pub model: String,
    pub started_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<RunOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tmux: Option<TmuxCoords>,
    #[serde(default)]
    pub inputs: Vec<ArtifactId>,
    #[serde(default)]
    pub outputs: Vec<ArtifactId>,
    pub config_snapshot: String,
}

// ── Artifact ──────────────────────────────────────────────────────────────────

/// Approval state of an artifact.
///
/// On-disk values: `none`, `proposed`, `approved`, `rejected`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactApproval {
    None,
    Proposed,
    Approved,
    Rejected,
}

/// A registered artifact produced by an agent run.
/// Metadata stored at `wishes/W-NNNN/workflows/WF-NNNN/artifacts/A-NNN.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    pub id: ArtifactId,
    #[serde(rename = "type")]
    pub kind: String,
    pub wish: WishId,
    pub workflow: WorkflowId,
    pub task: TaskId,
    pub run: RunId,
    pub version: u32,
    #[serde(default)]
    pub inputs: Vec<ArtifactId>,
    pub approval: ArtifactApproval,
    /// Relative path to the artifact content file.
    pub path: String,
}

// ── Memory ────────────────────────────────────────────────────────────────────

/// Which agents share a memory entry.
///
/// On-disk values: `global`, `project`, `agent`, `workflow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    Global,
    Project,
    Agent,
    Workflow,
}

/// Review status of a memory proposal.
///
/// On-disk values: `proposed`, `accepted`, `rejected`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryStatus {
    Proposed,
    Accepted,
    Rejected,
}

/// Source traceability for a memory proposal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemorySource {
    pub workflow: WorkflowId,
    pub artifact: ArtifactId,
}

/// An agent-proposed, user-approved memory entry.
/// Stored under `wishes/W-NNNN/memory-proposals/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryProposal {
    pub id: MemoryProposalId,
    pub scope: MemoryScope,
    /// Set when `scope` is `project`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Set when `scope` is `agent`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(rename = "type")]
    pub kind: String,
    pub content: String,
    pub reason: String,
    pub source: MemorySource,
    pub status: MemoryStatus,
}

// ── Repository registry ───────────────────────────────────────────────────────

/// One repository entry in the system-wide registry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryEntry {
    pub name: String,
    pub path: String,
    pub remote: Option<String>,
    pub description: String,
}

/// System-wide repository registry.
/// Stored at `repositories/registry.yaml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepositoryRegistry {
    pub schema_version: u32,
    pub repositories: Vec<RepositoryEntry>,
}

// ── Extra legacy alias kept for backward-compat with existing stubs ───────────

/// Lifecycle stage of a wish, tracking it through the full workflow.
///
/// This is an alias for `WorkflowStage` covering the same pipeline stages.
/// Retained so code that imported `WishStage` from an earlier stub continues
/// to compile.
pub type WishStage = WorkflowStage;

// ── Additional metadata map ───────────────────────────────────────────────────

/// Generic key/value metadata that can attach to any domain object.
pub type Metadata = HashMap<String, String>;
