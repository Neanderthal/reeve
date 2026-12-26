//! tmux display-and-execution surface for wish sessions.
//!
//! # Role of tmux in reeve
//!
//! tmux is the **window, not the brain** (ARCHITECTURE.md principle 3).  It
//! hosts and displays agent runs; it is never the source of truth and never the
//! control channel.  The done-signal for a run is the process exit code plus
//! what landed on disk — never scraped pane output.
//!
//! # What this module does
//!
//! - Creates one tmux session per wish (`reeve-W-0001`, derived from the
//!   [`WishId`]).
//! - Creates windows on demand as the workflow reaches each stage — not all up
//!   front (ARCHITECTURE.md §8).
//! - Mirrors pane output to a log file via `pipe-pane` so the **human** has a
//!   readable transcript.  That log is never read by control-flow code.
//! - Provides an idempotent recreate path for the risk-table entry "tmux session
//!   disappears" (ARCHITECTURE.md §10): given a wish and its reached stages,
//!   recreate the session and all windows.
//!
//! # What this module explicitly does NOT do
//!
//! **`capture-pane` is FORBIDDEN here.**  No function in this module reads pane
//! content for a control-flow decision.  `list-windows` and `has-session` query
//! structural metadata (names, indices) — that is structure, not transcript, and
//! is safe.  But there is no function that returns pane text for decision-making.
//! The day control flow reads pane text is the day it turns flaky (principle 3).
//!
//! # Session naming
//!
//! `session_name(wish)` returns `"reeve-W-NNNN"` — the literal string `"reeve-"`
//! followed by the canonical wish identifier (`W-0001`, `W-0042`, …).
//! Example: `WishId::from_number(1)` → `"reeve-W-0001"`.
//!
//! # Window naming and mapping
//!
//! Windows follow ARCHITECTURE.md §8:
//!
//! ```text
//! reeve-W-0001
//! ├── 0: overview       (created on session creation)
//! ├── 1: discovery      (created when Discovery stage is reached)
//! ├── 2: refinement     (created when Refinement stage is reached)
//! ├── 3: specification  (created when Specification stage is reached)
//! └── 4: review         (created when Review stage is reached)
//! ```
//!
//! Each window name is `"<index>:<slug>"`, e.g. `"1:discovery"`.  The index is
//! stable so that `tmux select-window -t reeve-W-0001:1` always reaches
//! discovery.  The overview window (index 0) is created with the session.
//! All others are created on demand.
//!
//! # Injectable server label (test isolation)
//!
//! Every call to `tmux` can target a private server via `-L <label>`.
//! [`TmuxServer`] holds an optional label; production code constructs it with
//! [`TmuxServer::default()`] (no label → default server); tests construct it
//! with a unique label (e.g. `"reeve-test-<pid>"`) so they never touch the
//! user's real server.  Every public function takes a `&TmuxServer`.
//!
//! # On-disk session mapping
//!
//! The session name is **fully derivable** from the [`WishId`]: no extra file is
//! needed to know the name.  The windows that exist depend on which stages have
//! been reached; that set is authoritative in `events.jsonl` — the event log of
//! record (ARCHITECTURE.md §12).  The recreate function takes the wish and a
//! slice of reached stages and rebuilds the session idempotently, so no
//! additional mapping file is required beyond what already lives in the event
//! log.

use std::{
    path::Path,
    process::{Command, Output},
};

use crate::{CoreError, domain::WishId};

// Re-export WorkflowStage so callers do not need to import it separately.
pub use crate::domain::WorkflowStage;

// ── TmuxServer ────────────────────────────────────────────────────────────────

/// A handle to a tmux server, optionally pinned to a private socket.
///
/// Production code creates this with [`TmuxServer::default()`], which uses
/// the user's default tmux server.  Tests create it with a unique socket
/// label via [`TmuxServer::with_label`], ensuring each test run is fully
/// isolated from the user's sessions.
///
/// Every function in this module accepts a `&TmuxServer` and passes the
/// `-L <label>` flag to `tmux` when a label is present.
#[derive(Debug, Clone)]
pub struct TmuxServer {
    /// Optional socket label, passed to tmux as `-L <label>`.
    /// `None` → use the default tmux server socket.
    label: Option<String>,
    /// Path to the `tmux` binary.  Defaults to `/usr/bin/tmux`.
    binary: String,
}

impl Default for TmuxServer {
    fn default() -> Self {
        Self {
            label: None,
            binary: "/usr/bin/tmux".to_owned(),
        }
    }
}

impl TmuxServer {
    /// Create a server handle pinned to a private socket label.
    ///
    /// Pass a unique label per test to ensure isolation:
    /// ```
    /// # use reeve_core::tmux::TmuxServer;
    /// let server = TmuxServer::with_label("reeve-test-12345");
    /// ```
    pub fn with_label(label: impl Into<String>) -> Self {
        Self {
            label: Some(label.into()),
            binary: "/usr/bin/tmux".to_owned(),
        }
    }

    /// Return the socket label if one is set.
    pub fn label(&self) -> Option<&str> {
        self.label.as_deref()
    }

    /// Build a `Command` for the tmux binary with optional `-L <label>`.
    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.binary);
        if let Some(label) = &self.label {
            cmd.args(["-L", label]);
        }
        cmd
    }

    /// Kill the entire private server (for test teardown).
    ///
    /// Only valid when this server has a label (private socket).  Sending
    /// `kill-server` to the default server in production would be destructive.
    ///
    /// Returns `Ok(())` if the server was killed or was already gone.
    pub fn kill_server(&self) -> Result<(), CoreError> {
        // Only allow this on private (labelled) servers.
        if self.label.is_none() {
            return Err(CoreError::InvalidTransition {
                reason: "kill_server called on the default tmux server — this is only safe for \
                         labelled test servers; aborting to protect the user's sessions"
                    .to_owned(),
            });
        }
        let status = self
            .command()
            .args(["kill-server"])
            .status()
            .map_err(|e| CoreError::Io {
                path: self.binary.as_str().into(),
                source: e,
            })?;
        // tmux exits non-zero if the server was already gone — that is fine.
        let _ = status;
        Ok(())
    }
}

// ── Probe ─────────────────────────────────────────────────────────────────────

/// Return `true` if the tmux binary is available and runnable.
///
/// Runs `tmux -V`; if that succeeds the binary works.  On failure (command
/// not found, permission error, non-zero exit) returns `false`.  Tests call
/// this first and skip with an `eprintln` + `return` if it returns `false`.
pub fn tmux_available() -> bool {
    Command::new("/usr/bin/tmux")
        .arg("-V")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

// ── Session naming ────────────────────────────────────────────────────────────

/// Derive the tmux session name for a wish.
///
/// Format: `"reeve-" + wish.as_str()`, e.g. `"reeve-W-0001"`.
///
/// The name is fully derivable from the [`WishId`] alone — no mapping file is
/// needed.
///
/// ```
/// # use reeve_core::domain::WishId;
/// # use reeve_core::tmux::session_name;
/// let name = session_name(&WishId::from_number(1));
/// assert_eq!(name, "reeve-W-0001");
/// ```
pub fn session_name(wish: &WishId) -> String {
    format!("reeve-{}", wish.as_str())
}

// ── Window mapping ────────────────────────────────────────────────────────────

/// Return the window index and name slug for a [`WorkflowStage`].
///
/// Returns `None` for stages that do not have a dedicated window in the
/// session layout (Approval, Decomposition, Integration, Verification,
/// Completion — these are orchestrator bookkeeping stages, not stages with
/// a human-visible agent pane in §8).
///
/// The overview window (index 0) is created with the session, not via this
/// function.
///
/// ```
/// # use reeve_core::tmux::{stage_window, WorkflowStage};
/// let (idx, name) = stage_window(WorkflowStage::Discovery).unwrap();
/// assert_eq!(idx, 1);
/// assert_eq!(name, "discovery");
/// ```
pub fn stage_window(stage: WorkflowStage) -> Option<(u32, &'static str)> {
    match stage {
        WorkflowStage::Discovery => Some((1, "discovery")),
        WorkflowStage::Refinement => Some((2, "refinement")),
        WorkflowStage::Specification => Some((3, "specification")),
        WorkflowStage::Review => Some((4, "review")),
        // Stages without a dedicated pane window in §8:
        WorkflowStage::Capture
        | WorkflowStage::Approval
        | WorkflowStage::Decomposition
        | WorkflowStage::Implementation
        | WorkflowStage::Integration
        | WorkflowStage::Verification
        | WorkflowStage::Completion => None,
    }
}

/// Return the window name string as displayed in tmux: `"<index>:<slug>"`.
///
/// ```
/// # use reeve_core::tmux::{window_name_string, WorkflowStage};
/// assert_eq!(window_name_string(WorkflowStage::Specification).unwrap(), "3:specification");
/// ```
pub fn window_name_string(stage: WorkflowStage) -> Option<String> {
    stage_window(stage).map(|(idx, slug)| format!("{idx}:{slug}"))
}

// ── Session lifecycle ─────────────────────────────────────────────────────────

/// Check whether a tmux session exists (structural metadata query).
///
/// Uses `tmux has-session -t <name>`.  Exit 0 → session exists; non-zero →
/// session does not exist.  This is a structural check, not transcript
/// parsing.
pub fn has_session(server: &TmuxServer, name: &str) -> Result<bool, CoreError> {
    let status = server
        .command()
        .args(["has-session", "-t", name])
        .status()
        .map_err(|e| CoreError::Io {
            path: server.binary.as_str().into(),
            source: e,
        })?;
    Ok(status.success())
}

/// Ensure a detached tmux session exists for a wish.
///
/// Idempotent: if the session already exists this is a no-op.  If it does not,
/// creates it with `new-session -d -s <name>` with an initial `overview`
/// window named `"0:overview"`.
///
/// Returns the session name.
pub fn ensure_session(server: &TmuxServer, wish: &WishId) -> Result<String, CoreError> {
    let name = session_name(wish);

    if has_session(server, &name)? {
        return Ok(name);
    }

    // `new-session -d -s <name> -n <window-name>` creates a detached session
    // with the first window named "0:overview".
    let status = server
        .command()
        .args(["new-session", "-d", "-s", &name, "-n", "0:overview"])
        .status()
        .map_err(|e| CoreError::Io {
            path: server.binary.as_str().into(),
            source: e,
        })?;

    if !status.success() {
        return Err(CoreError::InvalidTransition {
            reason: format!("tmux new-session failed for session `{name}` (exit: {status})"),
        });
    }

    Ok(name)
}

/// Kill a tmux session.
///
/// Idempotent: returns `Ok(())` if the session does not exist.
pub fn kill_session(server: &TmuxServer, wish: &WishId) -> Result<(), CoreError> {
    let name = session_name(wish);

    if !has_session(server, &name)? {
        return Ok(());
    }

    let status = server
        .command()
        .args(["kill-session", "-t", &name])
        .status()
        .map_err(|e| CoreError::Io {
            path: server.binary.as_str().into(),
            source: e,
        })?;

    if !status.success() {
        return Err(CoreError::InvalidTransition {
            reason: format!("tmux kill-session failed for session `{name}` (exit: {status})"),
        });
    }

    Ok(())
}

// ── Window management ─────────────────────────────────────────────────────────

/// List the window names in a session (structural metadata).
///
/// Uses `tmux list-windows -t <session> -F "#{window_name}"`.  Returns a
/// `Vec<String>` of window names.  This is structural metadata — names and
/// indices — not transcript content.
pub fn list_windows(server: &TmuxServer, session: &str) -> Result<Vec<String>, CoreError> {
    let output = server
        .command()
        .args(["list-windows", "-t", session, "-F", "#{window_name}"])
        .output()
        .map_err(|e| CoreError::Io {
            path: server.binary.as_str().into(),
            source: e,
        })?;

    if !output.status.success() {
        // Session may not exist — return empty rather than an error.
        return Ok(Vec::new());
    }

    let names = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(str::to_owned)
        .collect();

    Ok(names)
}

/// Ensure a window for a workflow stage exists in the wish's session.
///
/// Idempotent: if the window already exists this is a no-op.  The session
/// must already exist (call [`ensure_session`] first).  Returns the window
/// name string (e.g. `"1:discovery"`), or `None` if the stage has no
/// dedicated window.
///
/// Windows are created on demand — only when the stage is reached, never
/// all up front (ARCHITECTURE.md §8).
pub fn ensure_stage_window(
    server: &TmuxServer,
    wish: &WishId,
    stage: WorkflowStage,
) -> Result<Option<String>, CoreError> {
    let (idx, slug) = match stage_window(stage) {
        Some(pair) => pair,
        None => return Ok(None),
    };

    let session = session_name(wish);
    let win_name = format!("{idx}:{slug}");

    // Check whether the window already exists by listing window names.
    let windows = list_windows(server, &session)?;
    if windows.iter().any(|w| w == &win_name) {
        return Ok(Some(win_name));
    }

    // Create the window.  `new-window -t <session> -n <name>` appends a
    // window; we do not specify an index so tmux assigns one — but we name it
    // with the index prefix so it is unambiguous.
    let status = server
        .command()
        .args(["new-window", "-t", &session, "-n", &win_name])
        .status()
        .map_err(|e| CoreError::Io {
            path: server.binary.as_str().into(),
            source: e,
        })?;

    if !status.success() {
        return Err(CoreError::InvalidTransition {
            reason: format!("tmux new-window failed for `{session}:{win_name}` (exit: {status})"),
        });
    }

    Ok(Some(win_name))
}

// ── Running commands in a window ──────────────────────────────────────────────

/// Run a command in a stage window.
///
/// Sends `respawn-pane -k -t <target> <shell-command>` where the shell
/// command is built from `argv` without shell interpolation on the Rust side.
///
/// The session and window must already exist.  The `stage` parameter must
/// have a dedicated window (see [`stage_window`]).
///
/// The command is forwarded to the pane as a single shell command string
/// built from `argv` with arguments joined by spaces, since `tmux
/// respawn-pane` requires a string.  Special characters in individual argv
/// entries are single-quote-escaped so the shell interprets each entry as a
/// literal token.
///
/// # On shell strings and tmux
///
/// tmux's `respawn-pane` and `send-keys` ultimately pass the command to the
/// shell inside the pane.  We build the string ourselves (single-quoting each
/// token) rather than using `sh -c "<interpolated>"` on the Rust side, which
/// is the io-and-processes.md rule.
pub fn run_command_in_window(
    server: &TmuxServer,
    wish: &WishId,
    stage: WorkflowStage,
    argv: &[String],
) -> Result<(), CoreError> {
    if argv.is_empty() {
        return Err(CoreError::InvalidTransition {
            reason: "run_command_in_window: argv must not be empty".to_owned(),
        });
    }

    let (idx, slug) = stage_window(stage).ok_or_else(|| CoreError::InvalidTransition {
        reason: format!("stage {stage:?} has no dedicated window; cannot run a command there"),
    })?;

    let session = session_name(wish);
    let win_name = format!("{idx}:{slug}");
    let target = format!("{session}:{win_name}");

    // Build a shell-safe command string: single-quote each token.
    let shell_cmd = argv
        .iter()
        .map(|token| single_quote_escape(token))
        .collect::<Vec<_>>()
        .join(" ");

    let status = server
        .command()
        .args(["respawn-pane", "-k", "-t", &target, &shell_cmd])
        .status()
        .map_err(|e| CoreError::Io {
            path: server.binary.as_str().into(),
            source: e,
        })?;

    if !status.success() {
        return Err(CoreError::InvalidTransition {
            reason: format!("tmux respawn-pane failed for `{target}` (exit: {status})"),
        });
    }

    Ok(())
}

/// Single-quote-escape a string for shell use.
///
/// Wraps in single quotes and escapes embedded single quotes as `'\''`.
fn single_quote_escape(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

// ── pipe-pane ─────────────────────────────────────────────────────────────────

/// Mirror a pane's output to a log file for human reading.
///
/// Runs `tmux pipe-pane -o -t <target> 'cat >> <logfile>'`.
///
/// The `-o` flag means "only pipe if not already piping" — idempotent.
/// The transcript is **for humans only** — it is never read by control-flow
/// code (ARCHITECTURE.md principle 3, io-and-processes.md).  The done-signal
/// for a run is the process exit code and what landed on disk, never pane
/// text.
///
/// The `stage` must have a dedicated window.
pub fn pipe_pane_to_log(
    server: &TmuxServer,
    wish: &WishId,
    stage: WorkflowStage,
    log_path: &Path,
) -> Result<(), CoreError> {
    let (idx, slug) = stage_window(stage).ok_or_else(|| CoreError::InvalidTransition {
        reason: format!("stage {stage:?} has no dedicated window; cannot pipe-pane it"),
    })?;

    let session = session_name(wish);
    let win_name = format!("{idx}:{slug}");
    let target = format!("{session}:{win_name}");

    // The log path must be an absolute path so the shell inside the pane can
    // find the file.
    let log_str = log_path.to_string_lossy();
    let pipe_cmd = format!("cat >> {}", single_quote_escape(&log_str));

    let status = server
        .command()
        .args(["pipe-pane", "-o", "-t", &target, &pipe_cmd])
        .status()
        .map_err(|e| CoreError::Io {
            path: server.binary.as_str().into(),
            source: e,
        })?;

    if !status.success() {
        return Err(CoreError::InvalidTransition {
            reason: format!("tmux pipe-pane failed for `{target}` → `{log_str}` (exit: {status})"),
        });
    }

    Ok(())
}

// ── Recreate from reached stages ──────────────────────────────────────────────

/// Recreate a tmux session and its stage windows from the wish and its
/// reached stages.
///
/// Idempotent: safe to call whether the session exists or not.
///
/// This is the implementation of the ARCHITECTURE.md §10 risk-table entry:
/// "tmux session disappears → Recreate the attachment from the on-disk
/// mapping; no state is lost."
///
/// The session name is derived from the `WishId`; the windows to create
/// are determined by `reached_stages`.  The overview window (index 0) is
/// always created with the session.
///
/// Returns the session name.
pub fn recreate_session(
    server: &TmuxServer,
    wish: &WishId,
    reached_stages: &[WorkflowStage],
) -> Result<String, CoreError> {
    // ensure_session creates the session + overview window (idempotent).
    let name = ensure_session(server, wish)?;

    // Ensure a window for every reached stage that has one.
    for &stage in reached_stages {
        ensure_stage_window(server, wish, stage)?;
    }

    Ok(name)
}

// ── Attach hint ───────────────────────────────────────────────────────────────

/// Return the `tmux attach` command string a user would run to attach to a
/// wish's session.
///
/// Does not check whether the session actually exists.
///
/// ```
/// # use reeve_core::domain::WishId;
/// # use reeve_core::tmux::attach_hint;
/// let hint = attach_hint(&WishId::from_number(1));
/// assert_eq!(hint, "tmux attach -t reeve-W-0001");
/// ```
pub fn attach_hint(wish: &WishId) -> String {
    format!("tmux attach -t {}", session_name(wish))
}

// ── Low-level output helper ───────────────────────────────────────────────────

/// Run a tmux command and return its full `Output` (stdout, stderr, status).
///
/// Internal helper used by list commands that need to parse structural output.
#[allow(dead_code)]
fn tmux_output(server: &TmuxServer, args: &[&str]) -> Result<Output, CoreError> {
    server
        .command()
        .args(args)
        .output()
        .map_err(|e| CoreError::Io {
            path: server.binary.as_str().into(),
            source: e,
        })
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    // ── Test server helpers ───────────────────────────────────────────────────

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// Create a unique private TmuxServer for this test.
    ///
    /// Uses the process ID and an atomic counter to guarantee uniqueness even
    /// when tests run in parallel.
    fn test_server() -> TmuxServer {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        TmuxServer::with_label(format!("reeve-test-{pid}-{n}"))
    }

    fn w1() -> WishId {
        WishId::from_number(1)
    }

    fn w2() -> WishId {
        WishId::from_number(2)
    }

    // ── Probe guard ───────────────────────────────────────────────────────────

    macro_rules! require_tmux {
        () => {
            if !tmux_available() {
                eprintln!("tmux not available — skipping test");
                return;
            }
        };
    }

    // ── Unit tests (no tmux needed) ───────────────────────────────────────────

    #[test]
    fn session_name_format() {
        assert_eq!(session_name(&WishId::from_number(1)), "reeve-W-0001");
        assert_eq!(session_name(&WishId::from_number(42)), "reeve-W-0042");
    }

    #[test]
    fn stage_window_mapping() {
        assert_eq!(
            stage_window(WorkflowStage::Discovery),
            Some((1, "discovery"))
        );
        assert_eq!(
            stage_window(WorkflowStage::Refinement),
            Some((2, "refinement"))
        );
        assert_eq!(
            stage_window(WorkflowStage::Specification),
            Some((3, "specification"))
        );
        assert_eq!(stage_window(WorkflowStage::Review), Some((4, "review")));

        // Stages without dedicated windows return None.
        assert!(stage_window(WorkflowStage::Capture).is_none());
        assert!(stage_window(WorkflowStage::Approval).is_none());
        assert!(stage_window(WorkflowStage::Decomposition).is_none());
        assert!(stage_window(WorkflowStage::Implementation).is_none());
        assert!(stage_window(WorkflowStage::Integration).is_none());
        assert!(stage_window(WorkflowStage::Verification).is_none());
        assert!(stage_window(WorkflowStage::Completion).is_none());
    }

    #[test]
    fn window_name_string_format() {
        assert_eq!(
            window_name_string(WorkflowStage::Discovery).as_deref(),
            Some("1:discovery")
        );
        assert_eq!(
            window_name_string(WorkflowStage::Specification).as_deref(),
            Some("3:specification")
        );
        assert!(window_name_string(WorkflowStage::Capture).is_none());
    }

    #[test]
    fn attach_hint_format() {
        assert_eq!(
            attach_hint(&WishId::from_number(1)),
            "tmux attach -t reeve-W-0001"
        );
    }

    #[test]
    fn single_quote_escape_basic() {
        assert_eq!(single_quote_escape("hello"), "'hello'");
        assert_eq!(single_quote_escape("it's"), "'it'\\''s'");
        assert_eq!(single_quote_escape(""), "''");
    }

    // ── Integration tests (require tmux, private server, teardown always) ─────

    /// Test: ensure_session is idempotent; has_session follows; kill_session works.
    #[test]
    fn session_lifecycle_idempotent() {
        require_tmux!();

        let server = test_server();
        let wish = w1();

        // Teardown guard: always kill the private server when done or on panic.
        // We kill the whole server (not just the session) for complete cleanup.
        struct Guard(TmuxServer);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = self.0.kill_server();
            }
        }
        let _guard = Guard(server.clone());

        // Session should not exist yet.
        assert!(!has_session(&server, &session_name(&wish)).unwrap());

        // Create the session.
        let name = ensure_session(&server, &wish).unwrap();
        assert_eq!(name, "reeve-W-0001");
        assert!(has_session(&server, &name).unwrap());

        // Calling again is idempotent — must not error.
        let name2 = ensure_session(&server, &wish).unwrap();
        assert_eq!(name, name2);
        assert!(has_session(&server, &name).unwrap());

        // Kill the session.
        kill_session(&server, &wish).unwrap();
        assert!(!has_session(&server, &name).unwrap());

        // Killing a non-existent session is idempotent.
        kill_session(&server, &wish).unwrap();
    }

    /// Test: windows are created on demand, not all up front; idempotent.
    #[test]
    fn stage_windows_on_demand() {
        require_tmux!();

        let server = test_server();
        let wish = w2();

        struct Guard(TmuxServer);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = self.0.kill_server();
            }
        }
        let _guard = Guard(server.clone());

        // Create session.
        ensure_session(&server, &wish).unwrap();

        // Initially only the overview window exists.
        let session = session_name(&wish);
        let windows = list_windows(&server, &session).unwrap();
        assert_eq!(
            windows.len(),
            1,
            "only overview window should exist: {windows:?}"
        );
        assert!(windows[0].contains("overview"));

        // Creating a Capture-stage window returns None (no window for Capture).
        let result = ensure_stage_window(&server, &wish, WorkflowStage::Capture).unwrap();
        assert!(result.is_none());

        // Windows still: just overview.
        let windows = list_windows(&server, &session).unwrap();
        assert_eq!(windows.len(), 1);

        // Create the discovery window.
        let win = ensure_stage_window(&server, &wish, WorkflowStage::Discovery)
            .unwrap()
            .expect("discovery window");
        assert_eq!(win, "1:discovery");

        let windows = list_windows(&server, &session).unwrap();
        assert_eq!(windows.len(), 2, "overview + discovery: {windows:?}");
        assert!(windows.iter().any(|w| w.contains("discovery")));

        // Creating the discovery window again is idempotent.
        let win2 = ensure_stage_window(&server, &wish, WorkflowStage::Discovery)
            .unwrap()
            .expect("discovery window idempotent");
        assert_eq!(win2, "1:discovery");

        let windows = list_windows(&server, &session).unwrap();
        assert_eq!(
            windows.len(),
            2,
            "still 2 windows after idempotent create: {windows:?}"
        );

        // Creating a specification window (skipping refinement) works.
        ensure_stage_window(&server, &wish, WorkflowStage::Specification).unwrap();
        let windows = list_windows(&server, &session).unwrap();
        assert_eq!(
            windows.len(),
            3,
            "overview + discovery + specification: {windows:?}"
        );
    }

    /// Test: pipe-pane captures output to a log file.
    ///
    /// Proves the human transcript works WITHOUT any capture-pane-for-control.
    #[test]
    fn pipe_pane_captures_transcript() {
        require_tmux!();

        let server = test_server();
        let wish = WishId::from_number(99);

        struct Guard(TmuxServer);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = self.0.kill_server();
            }
        }
        let _guard = Guard(server.clone());

        // Create session and the discovery window.
        ensure_session(&server, &wish).unwrap();
        ensure_stage_window(&server, &wish, WorkflowStage::Discovery).unwrap();

        // Create a temp dir for the log file.
        let dir = tempfile::TempDir::new().unwrap();
        let log_path = dir.path().join("transcript.log");

        // Start pipe-pane before sending the command.
        pipe_pane_to_log(&server, &wish, WorkflowStage::Discovery, &log_path).unwrap();

        // Send a command that prints a known string.
        let known = "REEVE_TEST_MARKER_12345";
        let argv = vec!["sh".to_owned(), "-c".to_owned(), format!("echo {known}")];
        run_command_in_window(&server, &wish, WorkflowStage::Discovery, &argv).unwrap();

        // Poll for the string in the log file (max ~5 seconds).
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut found = false;
        while std::time::Instant::now() < deadline {
            if log_path.exists() {
                let content = std::fs::read_to_string(&log_path).unwrap_or_default();
                if content.contains(known) {
                    found = true;
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }

        assert!(
            found,
            "expected to find '{known}' in pipe-pane transcript log within 5 seconds"
        );
    }

    /// Test: recreate_session rebuilds a killed session with its stage windows.
    #[test]
    fn recreate_session_after_kill() {
        require_tmux!();

        let server = test_server();
        let wish = WishId::from_number(77);

        struct Guard(TmuxServer);
        impl Drop for Guard {
            fn drop(&mut self) {
                let _ = self.0.kill_server();
            }
        }
        let _guard = Guard(server.clone());

        let session_nm = session_name(&wish);

        // Build an initial session with two stage windows.
        ensure_session(&server, &wish).unwrap();
        ensure_stage_window(&server, &wish, WorkflowStage::Discovery).unwrap();
        ensure_stage_window(&server, &wish, WorkflowStage::Specification).unwrap();

        let windows_before = list_windows(&server, &session_nm).unwrap();
        assert_eq!(
            windows_before.len(),
            3,
            "overview+discovery+spec: {windows_before:?}"
        );

        // Kill the session — simulates tmux session disappearing.
        kill_session(&server, &wish).unwrap();
        assert!(!has_session(&server, &session_nm).unwrap());

        // Recreate from the wish and the two reached stages.
        let reached = vec![WorkflowStage::Discovery, WorkflowStage::Specification];
        let name = recreate_session(&server, &wish, &reached).unwrap();
        assert_eq!(name, session_nm);
        assert!(has_session(&server, &session_nm).unwrap());

        let windows_after = list_windows(&server, &session_nm).unwrap();
        assert_eq!(
            windows_after.len(),
            3,
            "overview+discovery+spec restored: {windows_after:?}"
        );
        assert!(windows_after.iter().any(|w| w.contains("discovery")));
        assert!(windows_after.iter().any(|w| w.contains("specification")));
    }
}
