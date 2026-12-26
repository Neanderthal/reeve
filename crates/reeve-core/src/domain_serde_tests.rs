//! Unit tests: enum serde round-trips match the on-disk string representations
//! specified in docs/storage-format.md §8 and docs/domain-model.md.

#[cfg(test)]
mod tests {
    use crate::domain::{
        ArtifactApproval, AutonomyMode, LinkDecision, MemoryScope, MemoryStatus, OutputType,
        RepositoryRole, RunOutcome, TaskStatus, TriggerType, WishKind, WishPriority, WishStatus,
        WorkflowExecution, WorkflowStage,
    };

    // ── Helper: round-trip through serde_json ─────────────────────────────

    fn json_str<T: serde::Serialize>(v: &T) -> String {
        serde_json::to_string(v).expect("serialize")
    }

    fn from_json<T: serde::de::DeserializeOwned>(s: &str) -> T {
        serde_json::from_str(s).expect("deserialize")
    }

    // ── WishKind ──────────────────────────────────────────────────────────

    #[test]
    fn wish_kind_on_disk_strings() {
        assert_eq!(json_str(&WishKind::OneShot), "\"one_shot\"");
        assert_eq!(json_str(&WishKind::Standing), "\"standing\"");
    }

    #[test]
    fn wish_kind_round_trip() {
        for v in [WishKind::OneShot, WishKind::Standing] {
            let s = json_str(&v);
            let back: WishKind = from_json(&s);
            assert_eq!(v, back);
        }
    }

    // ── WishStatus ────────────────────────────────────────────────────────

    #[test]
    fn wish_status_on_disk_strings() {
        assert_eq!(json_str(&WishStatus::Open), "\"open\"");
        assert_eq!(json_str(&WishStatus::Active), "\"active\"");
        assert_eq!(
            json_str(&WishStatus::WaitingForUser),
            "\"waiting_for_user\""
        );
        assert_eq!(json_str(&WishStatus::Completed), "\"completed\"");
        assert_eq!(json_str(&WishStatus::Cancelled), "\"cancelled\"");
    }

    #[test]
    fn wish_status_round_trip() {
        for v in [
            WishStatus::Open,
            WishStatus::Active,
            WishStatus::WaitingForUser,
            WishStatus::Completed,
            WishStatus::Cancelled,
        ] {
            let back: WishStatus = from_json(&json_str(&v));
            assert_eq!(v, back);
        }
    }

    // ── WishPriority ──────────────────────────────────────────────────────

    #[test]
    fn wish_priority_on_disk_strings() {
        assert_eq!(json_str(&WishPriority::Low), "\"low\"");
        assert_eq!(json_str(&WishPriority::Normal), "\"normal\"");
        assert_eq!(json_str(&WishPriority::High), "\"high\"");
        assert_eq!(json_str(&WishPriority::Critical), "\"critical\"");
    }

    // ── AutonomyMode ──────────────────────────────────────────────────────

    #[test]
    fn autonomy_mode_on_disk_strings() {
        assert_eq!(json_str(&AutonomyMode::Supervised), "\"supervised\"");
        assert_eq!(json_str(&AutonomyMode::Semi), "\"semi\"");
        assert_eq!(json_str(&AutonomyMode::Autonomous), "\"autonomous\"");
    }

    // ── WorkflowStage ─────────────────────────────────────────────────────

    #[test]
    fn workflow_stage_on_disk_strings() {
        assert_eq!(json_str(&WorkflowStage::Capture), "\"capture\"");
        assert_eq!(json_str(&WorkflowStage::Discovery), "\"discovery\"");
        assert_eq!(json_str(&WorkflowStage::Refinement), "\"refinement\"");
        assert_eq!(json_str(&WorkflowStage::Specification), "\"specification\"");
        assert_eq!(json_str(&WorkflowStage::Review), "\"review\"");
        assert_eq!(json_str(&WorkflowStage::Approval), "\"approval\"");
        assert_eq!(json_str(&WorkflowStage::Decomposition), "\"decomposition\"");
        assert_eq!(
            json_str(&WorkflowStage::Implementation),
            "\"implementation\""
        );
        assert_eq!(json_str(&WorkflowStage::Integration), "\"integration\"");
        assert_eq!(json_str(&WorkflowStage::Verification), "\"verification\"");
        assert_eq!(json_str(&WorkflowStage::Completion), "\"completion\"");
    }

    #[test]
    fn workflow_stage_round_trip() {
        for v in [
            WorkflowStage::Capture,
            WorkflowStage::Discovery,
            WorkflowStage::Refinement,
            WorkflowStage::Specification,
            WorkflowStage::Review,
            WorkflowStage::Approval,
            WorkflowStage::Decomposition,
            WorkflowStage::Implementation,
            WorkflowStage::Integration,
            WorkflowStage::Verification,
            WorkflowStage::Completion,
        ] {
            let back: WorkflowStage = from_json(&json_str(&v));
            assert_eq!(v, back);
        }
    }

    // ── WorkflowExecution ─────────────────────────────────────────────────

    #[test]
    fn workflow_execution_on_disk_strings() {
        assert_eq!(json_str(&WorkflowExecution::Queued), "\"queued\"");
        assert_eq!(json_str(&WorkflowExecution::Running), "\"running\"");
        assert_eq!(json_str(&WorkflowExecution::Waiting), "\"waiting\"");
        assert_eq!(json_str(&WorkflowExecution::Succeeded), "\"succeeded\"");
        assert_eq!(json_str(&WorkflowExecution::Failed), "\"failed\"");
        assert_eq!(json_str(&WorkflowExecution::Cancelled), "\"cancelled\"");
    }

    // ── TaskStatus ────────────────────────────────────────────────────────

    #[test]
    fn task_status_on_disk_strings() {
        assert_eq!(json_str(&TaskStatus::Pending), "\"pending\"");
        assert_eq!(json_str(&TaskStatus::Ready), "\"ready\"");
        assert_eq!(json_str(&TaskStatus::Running), "\"running\"");
        assert_eq!(json_str(&TaskStatus::Waiting), "\"waiting\"");
        assert_eq!(json_str(&TaskStatus::Done), "\"done\"");
        assert_eq!(json_str(&TaskStatus::Failed), "\"failed\"");
        assert_eq!(json_str(&TaskStatus::Cancelled), "\"cancelled\"");
    }

    #[test]
    fn task_status_round_trip() {
        for v in [
            TaskStatus::Pending,
            TaskStatus::Ready,
            TaskStatus::Running,
            TaskStatus::Waiting,
            TaskStatus::Done,
            TaskStatus::Failed,
            TaskStatus::Cancelled,
        ] {
            let back: TaskStatus = from_json(&json_str(&v));
            assert_eq!(v, back);
        }
    }

    // ── RunOutcome ────────────────────────────────────────────────────────

    #[test]
    fn run_outcome_on_disk_strings() {
        assert_eq!(json_str(&RunOutcome::Success), "\"success\"");
        assert_eq!(json_str(&RunOutcome::Failed), "\"failed\"");
        assert_eq!(json_str(&RunOutcome::Killed), "\"killed\"");
    }

    #[test]
    fn run_outcome_round_trip() {
        for v in [RunOutcome::Success, RunOutcome::Failed, RunOutcome::Killed] {
            let back: RunOutcome = from_json(&json_str(&v));
            assert_eq!(v, back);
        }
    }

    // ── ArtifactApproval ──────────────────────────────────────────────────

    #[test]
    fn artifact_approval_on_disk_strings() {
        assert_eq!(json_str(&ArtifactApproval::None), "\"none\"");
        assert_eq!(json_str(&ArtifactApproval::Proposed), "\"proposed\"");
        assert_eq!(json_str(&ArtifactApproval::Approved), "\"approved\"");
        assert_eq!(json_str(&ArtifactApproval::Rejected), "\"rejected\"");
    }

    // ── MemoryScope ───────────────────────────────────────────────────────

    #[test]
    fn memory_scope_on_disk_strings() {
        assert_eq!(json_str(&MemoryScope::Global), "\"global\"");
        assert_eq!(json_str(&MemoryScope::Project), "\"project\"");
        assert_eq!(json_str(&MemoryScope::Agent), "\"agent\"");
        assert_eq!(json_str(&MemoryScope::Workflow), "\"workflow\"");
    }

    // ── MemoryStatus ──────────────────────────────────────────────────────

    #[test]
    fn memory_status_on_disk_strings() {
        assert_eq!(json_str(&MemoryStatus::Proposed), "\"proposed\"");
        assert_eq!(json_str(&MemoryStatus::Accepted), "\"accepted\"");
        assert_eq!(json_str(&MemoryStatus::Rejected), "\"rejected\"");
    }

    // ── TriggerType ───────────────────────────────────────────────────────

    #[test]
    fn trigger_type_on_disk_strings() {
        assert_eq!(json_str(&TriggerType::Manual), "\"manual\"");
        assert_eq!(json_str(&TriggerType::Schedule), "\"schedule\"");
        assert_eq!(json_str(&TriggerType::Event), "\"event\"");
    }

    // ── LinkDecision ──────────────────────────────────────────────────────

    #[test]
    fn link_decision_on_disk_strings() {
        assert_eq!(json_str(&LinkDecision::Proposed), "\"proposed\"");
        assert_eq!(json_str(&LinkDecision::Confirmed), "\"confirmed\"");
        assert_eq!(json_str(&LinkDecision::Rejected), "\"rejected\"");
    }

    // ── RepositoryRole ────────────────────────────────────────────────────

    #[test]
    fn repository_role_on_disk_strings() {
        assert_eq!(json_str(&RepositoryRole::Primary), "\"primary\"");
        assert_eq!(json_str(&RepositoryRole::Related), "\"related\"");
    }

    // ── OutputType ────────────────────────────────────────────────────────

    #[test]
    fn output_type_on_disk_strings() {
        assert_eq!(json_str(&OutputType::CodeChanges), "\"code_changes\"");
        assert_eq!(json_str(&OutputType::TestReport), "\"test_report\"");
        assert_eq!(json_str(&OutputType::Specification), "\"specification\"");
        assert_eq!(json_str(&OutputType::ReviewComments), "\"review_comments\"");
        assert_eq!(
            json_str(&OutputType::ResearchFindings),
            "\"research_findings\""
        );
        assert_eq!(json_str(&OutputType::Adr), "\"adr\"");
        assert_eq!(json_str(&OutputType::Patch), "\"patch\"");
    }

    // ── Struct round-trips (YAML) ─────────────────────────────────────────

    #[test]
    fn wish_yaml_round_trip() {
        use crate::domain::{ApprovalGate, RepositoryLink, Trigger, Wish, WishId, WishPreferences};

        let wish = Wish {
            schema_version: 1,
            id: WishId::from_number(1),
            title: "Add OAuth2 authentication".to_owned(),
            description: "Support Google and GitHub auth.".to_owned(),
            kind: WishKind::OneShot,
            status: WishStatus::Active,
            priority: WishPriority::Normal,
            created_at: "2026-12-09".to_owned(),
            updated_at: "2026-12-09".to_owned(),
            constraints: vec![],
            preferences: WishPreferences {
                autonomy: AutonomyMode::Semi,
                require_approval: vec![
                    ApprovalGate::RepositoryCreation,
                    ApprovalGate::SpecificationApproval,
                ],
            },
            repository_links: vec![RepositoryLink {
                repository_id: "supportal".to_owned(),
                role: RepositoryRole::Primary,
                decision: LinkDecision::Confirmed,
            }],
            trigger: Some(Trigger {
                kind: TriggerType::Manual,
                enabled: true,
            }),
        };

        let yaml = serde_yaml::to_string(&wish).expect("serialize wish");
        let back: Wish = serde_yaml::from_str(&yaml).expect("deserialize wish");
        assert_eq!(wish, back);
        // Spot-check the on-disk representation
        assert!(yaml.contains("one_shot"));
        assert!(yaml.contains("active"));
        assert!(yaml.contains("semi"));
        assert!(yaml.contains("manual"));
    }

    #[test]
    fn workflow_yaml_round_trip() {
        use crate::domain::{WishId, Workflow, WorkflowId};

        let wf = Workflow {
            schema_version: 1,
            id: WorkflowId::from_number(1),
            wish: WishId::from_number(1),
            template: "default".to_owned(),
            stage: WorkflowStage::Specification,
            execution: WorkflowExecution::Waiting,
            created_at: "2026-12-09".to_owned(),
            updated_at: "2026-12-09".to_owned(),
        };

        let yaml = serde_yaml::to_string(&wf).expect("serialize workflow");
        let back: Workflow = serde_yaml::from_str(&yaml).expect("deserialize workflow");
        assert_eq!(wf, back);
        assert!(yaml.contains("specification"));
        assert!(yaml.contains("waiting"));
    }
}
