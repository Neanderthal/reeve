//! On-disk root layout from docs/storage-format.md §1.
//!
//! This module knows where every file and directory lives under the root.
//! It provides pure path-computing functions — no I/O, no reads or writes.
//! Actual read/write discipline (atomic writes, flock, append) is issue #3.
//!
//! # Root structure (abbreviated)
//!
//! ```text
//! <root>/
//! ├── config/
//! ├── repositories/
//! │   └── registry.yaml
//! ├── agents/
//! ├── wishes/
//! │   └── W-0001/
//! │       ├── wish.yaml
//! │       ├── original.md
//! │       ├── revisions/
//! │       ├── conversations/
//! │       ├── workflows/
//! │       │   └── WF-0001/
//! │       │       ├── workflow.yaml
//! │       │       ├── tasks/
//! │       │       ├── artifacts/
//! │       │       └── events.jsonl
//! │       └── memory-proposals/
//! ├── workspaces/
//! │   └── W-0001/
//! │       └── WF-0001/
//! │           ├── T-004/
//! │           └── integration/
//! ├── memory/
//! │   ├── global/
//! │   ├── projects/
//! │   └── agents/
//! ├── runs/
//! │   └── RUN-000001/
//! │       ├── run.yaml
//! │       ├── prompt.md
//! │       ├── stdout.log
//! │       ├── stderr.log
//! │       └── result.json
//! └── logs/
//!     └── orchestrator.jsonl
//! ```

use std::path::{Path, PathBuf};

use crate::domain::{ArtifactId, RunId, TaskId, WishId, WorkflowId};

/// A handle to the on-disk root that all path helpers operate from.
///
/// Construct with [`Root::new`] and pass around by reference.  No I/O
/// happens in this module; every method is a pure path computation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Root {
    path: PathBuf,
}

impl Root {
    /// Create a `Root` from any path.  The directory need not exist yet;
    /// this is a pure value with no I/O.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// Return the root path.
    pub fn path(&self) -> &Path {
        &self.path
    }

    // ── Top-level directories ─────────────────────────────────────────────

    pub fn config_dir(&self) -> PathBuf {
        self.path.join("config")
    }

    pub fn repositories_dir(&self) -> PathBuf {
        self.path.join("repositories")
    }

    /// System-wide repository registry file.
    pub fn registry_yaml(&self) -> PathBuf {
        self.repositories_dir().join("registry.yaml")
    }

    pub fn agents_dir(&self) -> PathBuf {
        self.path.join("agents")
    }

    pub fn wishes_dir(&self) -> PathBuf {
        self.path.join("wishes")
    }

    pub fn workspaces_dir(&self) -> PathBuf {
        self.path.join("workspaces")
    }

    pub fn memory_dir(&self) -> PathBuf {
        self.path.join("memory")
    }

    pub fn runs_dir(&self) -> PathBuf {
        self.path.join("runs")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.path.join("logs")
    }

    /// System-wide orchestrator event log.
    pub fn orchestrator_log(&self) -> PathBuf {
        self.logs_dir().join("orchestrator.jsonl")
    }

    /// Global daily spend ledger: `logs/daily-spend.yaml`.
    ///
    /// Holds accumulated spend totals keyed by UTC calendar date (`YYYY-MM-DD`).
    /// Distinct from `events.jsonl` — a small standalone YAML file, written
    /// atomically and serialized with `flock`.  The launcher checks and updates
    /// this file; it is NOT the event log of record.
    pub fn daily_spend_yaml(&self) -> PathBuf {
        self.logs_dir().join("daily-spend.yaml")
    }

    // ── Wish ─────────────────────────────────────────────────────────────

    /// Directory for a specific wish: `wishes/W-NNNN/`
    pub fn wish_dir(&self, id: &WishId) -> PathBuf {
        self.wishes_dir().join(id.as_str())
    }

    /// Current state snapshot: `wishes/W-NNNN/wish.yaml`
    pub fn wish_yaml(&self, id: &WishId) -> PathBuf {
        self.wish_dir(id).join("wish.yaml")
    }

    /// Immutable original description: `wishes/W-NNNN/original.md`
    pub fn wish_original_md(&self, id: &WishId) -> PathBuf {
        self.wish_dir(id).join("original.md")
    }

    /// Revisions directory: `wishes/W-NNNN/revisions/`
    pub fn wish_revisions_dir(&self, id: &WishId) -> PathBuf {
        self.wish_dir(id).join("revisions")
    }

    /// One revision file: `wishes/W-NNNN/revisions/vN.md`
    pub fn wish_revision_md(&self, id: &WishId, version: u32) -> PathBuf {
        self.wish_revisions_dir(id).join(format!("v{version}.md"))
    }

    /// Conversations directory: `wishes/W-NNNN/conversations/`
    pub fn wish_conversations_dir(&self, id: &WishId) -> PathBuf {
        self.wish_dir(id).join("conversations")
    }

    /// Refinement conversation log: `wishes/W-NNNN/conversations/refinement.jsonl`
    pub fn wish_refinement_log(&self, id: &WishId) -> PathBuf {
        self.wish_conversations_dir(id).join("refinement.jsonl")
    }

    /// Memory-proposals directory: `wishes/W-NNNN/memory-proposals/`
    pub fn wish_memory_proposals_dir(&self, id: &WishId) -> PathBuf {
        self.wish_dir(id).join("memory-proposals")
    }

    // ── Workflow ──────────────────────────────────────────────────────────

    /// Workflows directory under a wish: `wishes/W-NNNN/workflows/`
    pub fn workflows_dir(&self, wish: &WishId) -> PathBuf {
        self.wish_dir(wish).join("workflows")
    }

    /// Directory for one workflow: `wishes/W-NNNN/workflows/WF-NNNN/`
    pub fn workflow_dir(&self, wish: &WishId, wf: &WorkflowId) -> PathBuf {
        self.workflows_dir(wish).join(wf.as_str())
    }

    /// Current state snapshot: `wishes/W-NNNN/workflows/WF-NNNN/workflow.yaml`
    pub fn workflow_yaml(&self, wish: &WishId, wf: &WorkflowId) -> PathBuf {
        self.workflow_dir(wish, wf).join("workflow.yaml")
    }

    /// Append-only event log: `wishes/W-NNNN/workflows/WF-NNNN/events.jsonl`
    pub fn workflow_events_jsonl(&self, wish: &WishId, wf: &WorkflowId) -> PathBuf {
        self.workflow_dir(wish, wf).join("events.jsonl")
    }

    // ── Task ──────────────────────────────────────────────────────────────

    /// Tasks directory: `wishes/W-NNNN/workflows/WF-NNNN/tasks/`
    pub fn tasks_dir(&self, wish: &WishId, wf: &WorkflowId) -> PathBuf {
        self.workflow_dir(wish, wf).join("tasks")
    }

    /// Task file: `wishes/W-NNNN/workflows/WF-NNNN/tasks/T-NNN.yaml`
    pub fn task_yaml(&self, wish: &WishId, wf: &WorkflowId, task: &TaskId) -> PathBuf {
        self.tasks_dir(wish, wf)
            .join(format!("{}.yaml", task.as_str()))
    }

    // ── Artifact ──────────────────────────────────────────────────────────

    /// Artifacts directory: `wishes/W-NNNN/workflows/WF-NNNN/artifacts/`
    pub fn artifacts_dir(&self, wish: &WishId, wf: &WorkflowId) -> PathBuf {
        self.workflow_dir(wish, wf).join("artifacts")
    }

    /// Artifact metadata file: `…/artifacts/A-NNN.yaml`
    pub fn artifact_yaml(&self, wish: &WishId, wf: &WorkflowId, artifact: &ArtifactId) -> PathBuf {
        self.artifacts_dir(wish, wf)
            .join(format!("{}.yaml", artifact.as_str()))
    }

    // ── Workspace (Git worktrees) ─────────────────────────────────────────

    /// Root workspace directory for a workflow: `workspaces/W-NNNN/WF-NNNN/`
    pub fn workflow_workspace_dir(&self, wish: &WishId, wf: &WorkflowId) -> PathBuf {
        self.workspaces_dir().join(wish.as_str()).join(wf.as_str())
    }

    /// Per-task worktree: `workspaces/W-NNNN/WF-NNNN/T-NNN/`
    pub fn task_workspace_dir(&self, wish: &WishId, wf: &WorkflowId, task: &TaskId) -> PathBuf {
        self.workflow_workspace_dir(wish, wf).join(task.as_str())
    }

    /// Integration worktree: `workspaces/W-NNNN/WF-NNNN/integration/`
    pub fn integration_workspace_dir(&self, wish: &WishId, wf: &WorkflowId) -> PathBuf {
        self.workflow_workspace_dir(wish, wf).join("integration")
    }

    // ── Run ───────────────────────────────────────────────────────────────

    /// Run directory: `runs/RUN-NNNNNN/`
    pub fn run_dir(&self, run: &RunId) -> PathBuf {
        self.runs_dir().join(run.as_str())
    }

    /// Run state snapshot: `runs/RUN-NNNNNN/run.yaml`
    pub fn run_yaml(&self, run: &RunId) -> PathBuf {
        self.run_dir(run).join("run.yaml")
    }

    /// Agent prompt: `runs/RUN-NNNNNN/prompt.md`
    pub fn run_prompt_md(&self, run: &RunId) -> PathBuf {
        self.run_dir(run).join("prompt.md")
    }

    /// Standard output log: `runs/RUN-NNNNNN/stdout.log`
    pub fn run_stdout_log(&self, run: &RunId) -> PathBuf {
        self.run_dir(run).join("stdout.log")
    }

    /// Standard error log: `runs/RUN-NNNNNN/stderr.log`
    pub fn run_stderr_log(&self, run: &RunId) -> PathBuf {
        self.run_dir(run).join("stderr.log")
    }

    /// Agent result JSON: `runs/RUN-NNNNNN/result.json`
    pub fn run_result_json(&self, run: &RunId) -> PathBuf {
        self.run_dir(run).join("result.json")
    }

    /// Config snapshot frozen at run start: `runs/RUN-NNNNNN/config-snapshot.yaml`
    pub fn run_config_snapshot(&self, run: &RunId) -> PathBuf {
        self.run_dir(run).join("config-snapshot.yaml")
    }

    // ── Memory ────────────────────────────────────────────────────────────

    pub fn global_memory_dir(&self) -> PathBuf {
        self.memory_dir().join("global")
    }

    pub fn projects_memory_dir(&self) -> PathBuf {
        self.memory_dir().join("projects")
    }

    pub fn agents_memory_dir(&self) -> PathBuf {
        self.memory_dir().join("agents")
    }

    // ── Config ────────────────────────────────────────────────────────────

    pub fn system_yaml(&self) -> PathBuf {
        self.config_dir().join("system.yaml")
    }

    pub fn providers_yaml(&self) -> PathBuf {
        self.config_dir().join("providers.yaml")
    }

    pub fn policies_yaml(&self) -> PathBuf {
        self.config_dir().join("policies.yaml")
    }

    pub fn notifications_yaml(&self) -> PathBuf {
        self.config_dir().join("notifications.yaml")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ArtifactId, RunId, TaskId, WishId, WorkflowId};

    fn root() -> Root {
        Root::new("/data/agent-orchestrator")
    }

    fn w1() -> WishId {
        WishId::from_number(1)
    }

    fn wf1() -> WorkflowId {
        WorkflowId::from_number(1)
    }

    fn t4() -> TaskId {
        TaskId::from_number(4)
    }

    fn a1() -> ArtifactId {
        ArtifactId::from_number(1)
    }

    fn run1() -> RunId {
        RunId::from_number(1)
    }

    // ── Top-level directories ─────────────────────────────────────────────

    #[test]
    fn config_dir() {
        assert_eq!(
            root().config_dir(),
            PathBuf::from("/data/agent-orchestrator/config")
        );
    }

    #[test]
    fn registry_yaml() {
        assert_eq!(
            root().registry_yaml(),
            PathBuf::from("/data/agent-orchestrator/repositories/registry.yaml")
        );
    }

    #[test]
    fn orchestrator_log() {
        assert_eq!(
            root().orchestrator_log(),
            PathBuf::from("/data/agent-orchestrator/logs/orchestrator.jsonl")
        );
    }

    // ── Wish paths ────────────────────────────────────────────────────────

    #[test]
    fn wish_dir() {
        assert_eq!(
            root().wish_dir(&w1()),
            PathBuf::from("/data/agent-orchestrator/wishes/W-0001")
        );
    }

    #[test]
    fn wish_yaml() {
        assert_eq!(
            root().wish_yaml(&w1()),
            PathBuf::from("/data/agent-orchestrator/wishes/W-0001/wish.yaml")
        );
    }

    #[test]
    fn wish_original_md() {
        assert_eq!(
            root().wish_original_md(&w1()),
            PathBuf::from("/data/agent-orchestrator/wishes/W-0001/original.md")
        );
    }

    #[test]
    fn wish_revision_md() {
        assert_eq!(
            root().wish_revision_md(&w1(), 2),
            PathBuf::from("/data/agent-orchestrator/wishes/W-0001/revisions/v2.md")
        );
    }

    #[test]
    fn wish_refinement_log() {
        assert_eq!(
            root().wish_refinement_log(&w1()),
            PathBuf::from("/data/agent-orchestrator/wishes/W-0001/conversations/refinement.jsonl")
        );
    }

    #[test]
    fn wish_memory_proposals_dir() {
        assert_eq!(
            root().wish_memory_proposals_dir(&w1()),
            PathBuf::from("/data/agent-orchestrator/wishes/W-0001/memory-proposals")
        );
    }

    // ── Workflow paths ────────────────────────────────────────────────────

    #[test]
    fn workflow_yaml() {
        assert_eq!(
            root().workflow_yaml(&w1(), &wf1()),
            PathBuf::from("/data/agent-orchestrator/wishes/W-0001/workflows/WF-0001/workflow.yaml")
        );
    }

    #[test]
    fn workflow_events_jsonl() {
        assert_eq!(
            root().workflow_events_jsonl(&w1(), &wf1()),
            PathBuf::from("/data/agent-orchestrator/wishes/W-0001/workflows/WF-0001/events.jsonl")
        );
    }

    // ── Task paths ────────────────────────────────────────────────────────

    #[test]
    fn task_yaml() {
        assert_eq!(
            root().task_yaml(&w1(), &wf1(), &t4()),
            PathBuf::from(
                "/data/agent-orchestrator/wishes/W-0001/workflows/WF-0001/tasks/T-004.yaml"
            )
        );
    }

    // ── Artifact paths ────────────────────────────────────────────────────

    #[test]
    fn artifact_yaml() {
        assert_eq!(
            root().artifact_yaml(&w1(), &wf1(), &a1()),
            PathBuf::from(
                "/data/agent-orchestrator/wishes/W-0001/workflows/WF-0001/artifacts/A-001.yaml"
            )
        );
    }

    // ── Workspace paths ───────────────────────────────────────────────────

    #[test]
    fn task_workspace_dir() {
        assert_eq!(
            root().task_workspace_dir(&w1(), &wf1(), &t4()),
            PathBuf::from("/data/agent-orchestrator/workspaces/W-0001/WF-0001/T-004")
        );
    }

    #[test]
    fn integration_workspace_dir() {
        assert_eq!(
            root().integration_workspace_dir(&w1(), &wf1()),
            PathBuf::from("/data/agent-orchestrator/workspaces/W-0001/WF-0001/integration")
        );
    }

    // ── Run paths ─────────────────────────────────────────────────────────

    #[test]
    fn run_yaml() {
        assert_eq!(
            root().run_yaml(&run1()),
            PathBuf::from("/data/agent-orchestrator/runs/RUN-000001/run.yaml")
        );
    }

    #[test]
    fn run_prompt_md() {
        assert_eq!(
            root().run_prompt_md(&run1()),
            PathBuf::from("/data/agent-orchestrator/runs/RUN-000001/prompt.md")
        );
    }

    #[test]
    fn run_stdout_log() {
        assert_eq!(
            root().run_stdout_log(&run1()),
            PathBuf::from("/data/agent-orchestrator/runs/RUN-000001/stdout.log")
        );
    }

    #[test]
    fn run_result_json() {
        assert_eq!(
            root().run_result_json(&run1()),
            PathBuf::from("/data/agent-orchestrator/runs/RUN-000001/result.json")
        );
    }

    #[test]
    fn run_config_snapshot() {
        assert_eq!(
            root().run_config_snapshot(&run1()),
            PathBuf::from("/data/agent-orchestrator/runs/RUN-000001/config-snapshot.yaml")
        );
    }

    // ── Memory dirs ───────────────────────────────────────────────────────

    #[test]
    fn global_memory_dir() {
        assert_eq!(
            root().global_memory_dir(),
            PathBuf::from("/data/agent-orchestrator/memory/global")
        );
    }

    // ── Config files ──────────────────────────────────────────────────────

    #[test]
    fn system_yaml() {
        assert_eq!(
            root().system_yaml(),
            PathBuf::from("/data/agent-orchestrator/config/system.yaml")
        );
    }

    // ── Daily spend ledger ────────────────────────────────────────────────

    #[test]
    fn daily_spend_yaml() {
        assert_eq!(
            root().daily_spend_yaml(),
            PathBuf::from("/data/agent-orchestrator/logs/daily-spend.yaml")
        );
    }
}
