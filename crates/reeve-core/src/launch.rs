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
//!   Code capabilities are in [`CLAUDE_CODE_CAPABILITIES`].
//! - [`ClaudeCodeConfig`] — the knobs needed to build Claude Code's argv.
//! - [`build_argv`] — assemble the `Vec<String>` argv from a [`ClaudeCodeConfig`];
//!   no shell string is ever used (`.claude/rules/io-and-processes.md`).
//! - [`LaunchInput`] — everything the launcher needs for one run: config,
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
    domain::{RunId, TaskId, WishId, WorkflowId},
    layout::Root,
    reconcile::ReconcileInput,
    store::{Event, EventKind, append_event, write_snapshot},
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

// ── Watchdog seam (issue #8) ──────────────────────────────────────────────────

/// Hook called while the child process is running, before `wait()`.
///
/// This is the seam where issue #8 will attach the budget watchdog. The
/// watchdog reads streamed token usage from the process and sends `SIGINT`
/// (or falls back to `SIGTERM`) when a cap is crossed
/// (`docs/runtime-safety.md` §2, `ARCHITECTURE.md` §13).
///
/// The current implementation is [`NoWatchdog`], which does nothing.
/// Issue #8 adds a `LiveWatchdog` that:
/// 1. Reads the streamed usage events from the process's stdout (which must be
///    `--output-format stream-json` for that path).
/// 2. Signals the process via `kill(pid, SIGINT)` when a cap is reached.
/// 3. Falls back to `SIGTERM` after a grace period.
///
/// When the watchdog sends `SIGTERM`, the process may exit without writing a
/// result. The launcher already handles that — a missing `result.json` falls
/// back to filesystem reconciliation (`reconcile.rs`).
pub trait WatchdogHook {
    /// Called with the child's process ID immediately after spawn.
    ///
    /// The implementation may block; it is called on the same thread as the
    /// launcher. It must return before `wait()` is called.
    ///
    /// # Errors
    ///
    /// A watchdog error is a soft failure: the launcher logs it but continues
    /// to wait for the child rather than killing it. Fail toward the human
    /// (`ARCHITECTURE.md` principle 10).
    fn on_spawn(&self, pid: u32) -> Result<(), CoreError>;
}

/// A no-op watchdog for the M1 launcher (issue #8 adds the real one).
pub struct NoWatchdog;

impl WatchdogHook for NoWatchdog {
    fn on_spawn(&self, _pid: u32) -> Result<(), CoreError> {
        // No-op: no watchdog in M1. Issue #8 replaces this.
        Ok(())
    }
}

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
#[derive(Debug, Clone)]
pub struct LaunchInput {
    /// CLI configuration (program, prompt, schema, budget, cwd, add-dirs).
    pub config: ClaudeCodeConfig,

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
/// 1. Allocate a [`RunId`] under a directory lock.
/// 2. Create the run directory and write `prompt.md`.
/// 3. Append `RunStarted` to the event log.
/// 4. Build argv with [`build_argv`] and spawn with `std::process::Command`.
/// 5. Call `watchdog.on_spawn(pid)` (no-op in M1; replaced in issue #8).
/// 6. Wait for the child. Capture stdout → `stdout.log`, stderr → `stderr.log`.
/// 7. Parse the CLI's stdout as `result.json`.
/// 8. Write `run.yaml` atomically.
/// 9. Append `RunSucceeded` or `RunFailed` to the event log.
///
/// # Errors
///
/// Returns [`CoreError::Io`] on filesystem or process failures. The event log
/// is best-effort: a failure to append the final event is returned, but the
/// run record and logs are still written.
pub fn launch_run(
    input: &LaunchInput,
    watchdog: &dyn WatchdogHook,
) -> Result<LaunchOutput, CoreError> {
    // ── 1. Allocate RunId ─────────────────────────────────────────────────────
    let run_id = allocate_run_id(&input.root)?;
    let run_dir = input.root.run_dir(&run_id);
    ensure_dir(&run_dir)?;

    // ── 2. Write prompt.md verbatim ───────────────────────────────────────────
    let prompt_path = input.root.run_prompt_md(&run_id);
    write_file_atomic(&prompt_path, input.config.prompt.as_bytes())?;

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
    let argv = build_argv(&input.config);
    // argv[0] is the program; argv[1..] are its arguments.
    let (program, args) = argv
        .split_first()
        .expect("build_argv always produces at least the program name");

    let mut child = Command::new(program)
        .args(args)
        .current_dir(&input.config.worktree)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| CoreError::Io {
            path: PathBuf::from(program),
            source: e,
        })?;

    // ── 5. Watchdog seam (no-op in M1; issue #8 replaces NoWatchdog) ─────────
    let pid = child.id();
    // Watchdog errors are soft: log the fact (via the error return) but do not
    // abort the wait. Failing forward here would leave the child running with no
    // one waiting for it, which is worse than a missed cap. The watchdog
    // attaches here and the wait below is the natural join point.
    let _watchdog_result = watchdog.on_spawn(pid);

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
        runtime: "claude-code".to_owned(),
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

    Ok(LaunchOutput {
        run_id,
        run_dir,
        exit_code,
    })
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
        domain::{RunOutcome, WishId, WorkflowId},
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

    /// Build a minimal [`LaunchInput`] pointing at a fake binary and a temp root.
    fn make_input(
        program: &str,
        prompt: &str,
        worktree: PathBuf,
        root: Root,
        event_log: PathBuf,
    ) -> LaunchInput {
        LaunchInput {
            config: ClaudeCodeConfig {
                program: program.to_owned(),
                prompt: prompt.to_owned(),
                schema_path: None,
                max_budget_usd: 2.00,
                worktree,
                add_dirs: vec![],
            },
            wish_id: w1(),
            workflow_id: wf1(),
            task_id: None,
            agent_profile: "developer".to_owned(),
            event_log,
            root,
            base_ref: "main".to_owned(),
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

        // No shell string — the whole argv is a Vec, never a single string.
        // (This assertion is structural: build_argv returns a Vec<String>.)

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

        let input = make_input(
            fake.to_str().expect("path"),
            "implement the feature",
            wt_dir.clone(),
            root.clone(),
            event_log.clone(),
        );

        let output = launch_run(&input, &NoWatchdog).expect("launch");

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

        let input = make_input(
            fake.to_str().expect("path"),
            "do something",
            wt_dir.clone(),
            root.clone(),
            event_log.clone(),
        );

        let output =
            launch_run(&input, &NoWatchdog).expect("launch (failure is handled, not an Err)");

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

        let input = LaunchInput {
            config: ClaudeCodeConfig {
                program: fake.to_str().expect("path").to_owned(),
                prompt: "implement it".to_owned(),
                schema_path: None,
                max_budget_usd: 2.00,
                worktree: wt_dir.clone(),
                add_dirs: vec![],
            },
            wish_id: w1(),
            workflow_id: wf1(),
            task_id: None,
            agent_profile: "developer".to_owned(),
            event_log: event_log.clone(),
            root: root.clone(),
            base_ref: "main".to_owned(),
        };

        let output = launch_run(&input, &NoWatchdog).expect("launch");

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

        let input = make_input(
            fake.to_str().expect("path"),
            "do something",
            wt_dir.clone(),
            root.clone(),
            event_log.clone(),
        );

        let output = launch_run(&input, &NoWatchdog).expect("launch");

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

        let o1 = launch_run(&mk(), &NoWatchdog).expect("run 1");
        let o2 = launch_run(&mk(), &NoWatchdog).expect("run 2");
        let o3 = launch_run(&mk(), &NoWatchdog).expect("run 3");

        assert_eq!(o1.run_id, RunId::from_number(1));
        assert_eq!(o2.run_id, RunId::from_number(2));
        assert_eq!(o3.run_id, RunId::from_number(3));
    }
}
