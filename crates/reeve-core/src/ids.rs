//! Identifier conventions from docs/domain-model.md §11.
//!
//! Each ID type wraps a `String` whose format is strictly defined:
//!
//! | Type               | Format         | Scope         |
//! |--------------------|----------------|---------------|
//! | [`WishId`]         | `W-NNNN`       | System        |
//! | [`WorkflowId`]     | `WF-NNNN`      | Within wish   |
//! | [`TaskId`]         | `T-NNN`        | Within WF     |
//! | [`RunId`]          | `RUN-NNNNNN`   | System        |
//! | [`ArtifactId`]     | `A-NNN`        | Within WF     |
//! | [`MemoryProposalId`] | `MP-NNN`     | System        |
//!
//! The constructors validate the format on construction; the parse helpers
//! return a `Result` rather than panicking.
//!
//! Branch naming helper: `feature/W-<id>/<task-slug>`.

use crate::{
    CoreError,
    domain::{ArtifactId, MemoryProposalId, RunId, TaskId, WishId, WorkflowId},
};

// ── Parse error ───────────────────────────────────────────────────────────────

fn parse_err(raw: &str, expected: &str) -> CoreError {
    CoreError::InvalidId {
        raw: raw.to_owned(),
        expected: expected.to_owned(),
    }
}

// ── WishId ────────────────────────────────────────────────────────────────────

impl WishId {
    /// Construct from a monotonic sequence number (1-based, padded to 4 digits).
    ///
    /// ```
    /// # use reeve_core::domain::WishId;
    /// let id = WishId::from_number(1);
    /// assert_eq!(id.as_str(), "W-0001");
    /// ```
    pub fn from_number(n: u32) -> Self {
        Self(format!("W-{n:04}"))
    }

    /// Parse from a string, returning an error if the format is wrong.
    ///
    /// ```
    /// # use reeve_core::domain::WishId;
    /// assert!(WishId::parse("W-0042").is_ok());
    /// assert!(WishId::parse("W-42").is_err());    // not zero-padded to 4
    /// assert!(WishId::parse("WF-0001").is_err()); // wrong prefix
    /// ```
    pub fn parse(s: &str) -> Result<Self, CoreError> {
        parse_wish_id(s)
    }

    /// Return the numeric portion of the identifier.
    pub fn number(&self) -> Result<u32, CoreError> {
        self.0
            .strip_prefix("W-")
            .and_then(|n| n.parse().ok())
            .ok_or_else(|| parse_err(&self.0, "W-NNNN"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn parse_wish_id(s: &str) -> Result<WishId, CoreError> {
    let digits = s.strip_prefix("W-").ok_or_else(|| parse_err(s, "W-NNNN"))?;
    if digits.len() != 4 || !digits.chars().all(|c| c.is_ascii_digit()) {
        return Err(parse_err(s, "W-NNNN"));
    }
    Ok(WishId(s.to_owned()))
}

// ── WorkflowId ────────────────────────────────────────────────────────────────

impl WorkflowId {
    /// Construct from a sequence number within a wish (padded to 4 digits).
    ///
    /// ```
    /// # use reeve_core::domain::WorkflowId;
    /// let id = WorkflowId::from_number(1);
    /// assert_eq!(id.as_str(), "WF-0001");
    /// ```
    pub fn from_number(n: u32) -> Self {
        Self(format!("WF-{n:04}"))
    }

    /// Parse from a string, returning an error if the format is wrong.
    pub fn parse(s: &str) -> Result<Self, CoreError> {
        let digits = s
            .strip_prefix("WF-")
            .ok_or_else(|| parse_err(s, "WF-NNNN"))?;
        if digits.len() != 4 || !digits.chars().all(|c| c.is_ascii_digit()) {
            return Err(parse_err(s, "WF-NNNN"));
        }
        Ok(Self(s.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

// ── TaskId ────────────────────────────────────────────────────────────────────

impl TaskId {
    /// Construct from a sequence number within a workflow (padded to 3 digits).
    ///
    /// ```
    /// # use reeve_core::domain::TaskId;
    /// let id = TaskId::from_number(4);
    /// assert_eq!(id.as_str(), "T-004");
    /// ```
    pub fn from_number(n: u32) -> Self {
        Self(format!("T-{n:03}"))
    }

    /// Parse from a string, returning an error if the format is wrong.
    pub fn parse(s: &str) -> Result<Self, CoreError> {
        let digits = s.strip_prefix("T-").ok_or_else(|| parse_err(s, "T-NNN"))?;
        if digits.len() != 3 || !digits.chars().all(|c| c.is_ascii_digit()) {
            return Err(parse_err(s, "T-NNN"));
        }
        Ok(Self(s.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

// ── RunId ─────────────────────────────────────────────────────────────────────

impl RunId {
    /// Construct from a system-wide sequence number (padded to 6 digits).
    ///
    /// ```
    /// # use reeve_core::domain::RunId;
    /// let id = RunId::from_number(1);
    /// assert_eq!(id.as_str(), "RUN-000001");
    /// ```
    pub fn from_number(n: u32) -> Self {
        Self(format!("RUN-{n:06}"))
    }

    /// Parse from a string, returning an error if the format is wrong.
    pub fn parse(s: &str) -> Result<Self, CoreError> {
        let digits = s
            .strip_prefix("RUN-")
            .ok_or_else(|| parse_err(s, "RUN-NNNNNN"))?;
        if digits.len() != 6 || !digits.chars().all(|c| c.is_ascii_digit()) {
            return Err(parse_err(s, "RUN-NNNNNN"));
        }
        Ok(Self(s.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

// ── ArtifactId ────────────────────────────────────────────────────────────────

impl ArtifactId {
    /// Construct from a sequence number within a workflow (padded to 3 digits).
    ///
    /// ```
    /// # use reeve_core::domain::ArtifactId;
    /// let id = ArtifactId::from_number(1);
    /// assert_eq!(id.as_str(), "A-001");
    /// ```
    pub fn from_number(n: u32) -> Self {
        Self(format!("A-{n:03}"))
    }

    /// Parse from a string, returning an error if the format is wrong.
    pub fn parse(s: &str) -> Result<Self, CoreError> {
        let digits = s.strip_prefix("A-").ok_or_else(|| parse_err(s, "A-NNN"))?;
        if digits.len() != 3 || !digits.chars().all(|c| c.is_ascii_digit()) {
            return Err(parse_err(s, "A-NNN"));
        }
        Ok(Self(s.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

// ── MemoryProposalId ──────────────────────────────────────────────────────────

impl MemoryProposalId {
    /// Construct from a system-wide sequence number (padded to 3 digits).
    ///
    /// ```
    /// # use reeve_core::domain::MemoryProposalId;
    /// let id = MemoryProposalId::from_number(1);
    /// assert_eq!(id.as_str(), "MP-001");
    /// ```
    pub fn from_number(n: u32) -> Self {
        Self(format!("MP-{n:03}"))
    }

    /// Parse from a string, returning an error if the format is wrong.
    pub fn parse(s: &str) -> Result<Self, CoreError> {
        let digits = s
            .strip_prefix("MP-")
            .ok_or_else(|| parse_err(s, "MP-NNN"))?;
        if digits.len() != 3 || !digits.chars().all(|c| c.is_ascii_digit()) {
            return Err(parse_err(s, "MP-NNN"));
        }
        Ok(Self(s.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

// ── Branch name helper ────────────────────────────────────────────────────────

/// Return the git branch name for a task implementation branch.
///
/// Format: `feature/W-<wish>/<task-slug>`
///
/// The slug is the task ID in lower-case with hyphens used as separators,
/// optionally extended with a human-readable suffix.  The spec example:
/// `feature/W-0001/oauth-callback`.
///
/// ```
/// # use reeve_core::domain::WishId;
/// # use reeve_core::ids::task_branch_name;
/// let wish = WishId::from_number(1);
/// assert_eq!(task_branch_name(&wish, "oauth-callback"), "feature/W-0001/oauth-callback");
/// ```
pub fn task_branch_name(wish: &WishId, task_slug: &str) -> String {
    format!("feature/{}/{task_slug}", wish.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── Round-trip: from_number → parse ──────────────────────────────────────

    #[test]
    fn wish_id_round_trip() {
        for n in [1u32, 42, 999, 9999] {
            let id = WishId::from_number(n);
            let parsed = WishId::parse(id.as_str()).expect("round-trip should succeed");
            assert_eq!(id, parsed);
            assert_eq!(id.number().unwrap(), n);
        }
    }

    #[test]
    fn workflow_id_round_trip() {
        for n in [1u32, 100, 9999] {
            let id = WorkflowId::from_number(n);
            let parsed = WorkflowId::parse(id.as_str()).expect("round-trip should succeed");
            assert_eq!(id, parsed);
        }
    }

    #[test]
    fn task_id_round_trip() {
        for n in [1u32, 4, 999] {
            let id = TaskId::from_number(n);
            let parsed = TaskId::parse(id.as_str()).expect("round-trip should succeed");
            assert_eq!(id, parsed);
        }
    }

    #[test]
    fn run_id_round_trip() {
        for n in [1u32, 42, 999999] {
            let id = RunId::from_number(n);
            let parsed = RunId::parse(id.as_str()).expect("round-trip should succeed");
            assert_eq!(id, parsed);
        }
    }

    #[test]
    fn artifact_id_round_trip() {
        for n in [1u32, 1, 999] {
            let id = ArtifactId::from_number(n);
            let parsed = ArtifactId::parse(id.as_str()).expect("round-trip should succeed");
            assert_eq!(id, parsed);
        }
    }

    #[test]
    fn memory_proposal_id_round_trip() {
        for n in [1u32, 50, 999] {
            let id = MemoryProposalId::from_number(n);
            let parsed = MemoryProposalId::parse(id.as_str()).expect("round-trip should succeed");
            assert_eq!(id, parsed);
        }
    }

    // ── Canonical formatted strings ───────────────────────────────────────────

    #[test]
    fn wish_id_format() {
        assert_eq!(WishId::from_number(1).as_str(), "W-0001");
        assert_eq!(WishId::from_number(42).as_str(), "W-0042");
    }

    #[test]
    fn workflow_id_format() {
        assert_eq!(WorkflowId::from_number(1).as_str(), "WF-0001");
    }

    #[test]
    fn task_id_format() {
        assert_eq!(TaskId::from_number(4).as_str(), "T-004");
    }

    #[test]
    fn run_id_format() {
        assert_eq!(RunId::from_number(1).as_str(), "RUN-000001");
    }

    #[test]
    fn artifact_id_format() {
        assert_eq!(ArtifactId::from_number(1).as_str(), "A-001");
    }

    #[test]
    fn memory_proposal_id_format() {
        assert_eq!(MemoryProposalId::from_number(1).as_str(), "MP-001");
    }

    // ── Parse failures ────────────────────────────────────────────────────────

    #[test]
    fn wish_id_bad_prefix() {
        assert!(WishId::parse("WF-0001").is_err());
        assert!(WishId::parse("W-001").is_err()); // only 3 digits
        assert!(WishId::parse("W-00001").is_err()); // 5 digits
        assert!(WishId::parse("").is_err());
    }

    #[test]
    fn workflow_id_bad_format() {
        assert!(WorkflowId::parse("W-0001").is_err());
        assert!(WorkflowId::parse("WF-001").is_err()); // only 3 digits
    }

    #[test]
    fn task_id_bad_format() {
        assert!(TaskId::parse("T-04").is_err()); // only 2 digits
        assert!(TaskId::parse("T-0004").is_err()); // 4 digits
        assert!(TaskId::parse("RUN-001").is_err());
    }

    #[test]
    fn run_id_bad_format() {
        assert!(RunId::parse("RUN-00001").is_err()); // 5 digits
        assert!(RunId::parse("RUN-0000001").is_err()); // 7 digits
        assert!(RunId::parse("R-000001").is_err());
    }

    #[test]
    fn artifact_id_bad_format() {
        assert!(ArtifactId::parse("A-01").is_err());
        assert!(ArtifactId::parse("A-0001").is_err());
    }

    #[test]
    fn memory_proposal_id_bad_format() {
        assert!(MemoryProposalId::parse("MP-01").is_err());
        assert!(MemoryProposalId::parse("MP-0001").is_err());
        assert!(MemoryProposalId::parse("M-001").is_err());
    }

    // ── Branch name helper ────────────────────────────────────────────────────

    #[test]
    fn branch_name_format() {
        let wish = WishId::from_number(1);
        assert_eq!(
            task_branch_name(&wish, "oauth-callback"),
            "feature/W-0001/oauth-callback"
        );
        assert_eq!(
            task_branch_name(&WishId::from_number(42), "implement-login"),
            "feature/W-0042/implement-login"
        );
    }
}
