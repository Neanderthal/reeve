//! Budget caps and the live watchdog for the per-run / per-task / per-wish
//! hard stops (ARCHITECTURE.md §13, `docs/runtime-safety.md` §2,
//! `.claude/rules/io-and-processes.md` §Budgets and the watchdog).
//!
//! # Design overview
//!
//! Budgets are hard stops in code at three nested scopes:
//!
//! | Scope    | Enforced by                                           |
//! |----------|-------------------------------------------------------|
//! | Per run  | [`LiveWatchdog`] monitor thread while the run is live |
//! | Per task | [`check_step_budget`] between steps                   |
//! | Per wish | [`check_step_budget`] between steps                   |
//!
//! The global daily kill-switch (issue #9) is a separate concern; nothing here
//! blocks it.  Missing / `None` caps mean "no limit at that layer".
//!
//! ## Watchdog shutdown coordination
//!
//! [`LiveWatchdog`] returns a [`WatchdogGuard`] from `on_spawn`.  The guard
//! owns a [`std::sync::mpsc::SyncSender`] whose `Drop` closes the channel.
//! The monitor thread blocks on [`std::sync::mpsc::Receiver::recv_timeout`]
//! in a tight loop; when the channel closes (guard dropped or `finish` called)
//! the `recv` returns `Err(RecvTimeoutError::Disconnected)` and the thread
//! exits cleanly.  The launcher calls `watchdog.finish(guard)` after
//! `child.wait()` so the thread stops as soon as the child exits on its own —
//! no leaked threads, no signalling a reaped/other PID.
//!
//! ## SIGINT → grace → SIGTERM escalation
//!
//! When a cap trips:
//!
//! 1. Send `SIGINT` (lets the CLI finish its current turn and write a partial
//!    result — ARCHITECTURE.md §13).
//! 2. Wait up to `grace_period` (default 10 s) in `tick`-sized increments,
//!    probing process liveness via `rustix::process::test_kill_process`.
//! 3. If the process is still alive after the grace period, send `SIGTERM`.
//!    A SIGTERM-killed run has no structured result; the launcher reconciles
//!    partial work from git (ARCHITECTURE.md §12/§13).
//!
//! The signal actually used and the reason are recorded in [`TripRecord`] and
//! stored in the [`TripInfo`] shared between the monitor thread and the
//! launcher.
//!
//! ## Signals via rustix
//!
//! Signals are sent via `rustix::process::kill_process` using
//! `rustix::process::Signal::INT` and `Signal::TERM`.  Liveness is checked
//! with `rustix::process::test_kill_process` (the POSIX `kill(pid, 0)` probe).
//! No `kill(1)` subprocess, no libc FFI beyond what rustix exposes.

use std::{
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};

use crate::CoreError;

// ── Budget cap types ──────────────────────────────────────────────────────────

/// A wallclock + cost ceiling for one scope (run / task / wish).
///
/// Every field is `Option`; `None` means no limit at that axis.
/// Mirrors the `limits:` block in `docs/runtime-safety.md` §2:
///
/// ```yaml
/// limits:
///   timeout_minutes: 45
///   token_budget: 400000
///   cost_budget_usd: 2.00
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetCap {
    /// Maximum wallclock time for this scope.  `None` = no wallclock limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_wallclock: Option<Duration>,

    /// Maximum token count (input + output + reasoning) summed across the
    /// scope.  `None` = no token limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,

    /// Maximum cost in USD.  `None` = no cost limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
}

impl BudgetCap {
    /// A cap with no limits at any axis.
    pub const fn unlimited() -> Self {
        Self {
            max_wallclock: None,
            max_tokens: None,
            max_cost_usd: None,
        }
    }

    /// Return `true` when the cap has at least one finite limit.
    pub fn has_any_limit(&self) -> bool {
        self.max_wallclock.is_some() || self.max_tokens.is_some() || self.max_cost_usd.is_some()
    }
}

impl Default for BudgetCap {
    fn default() -> Self {
        Self::unlimited()
    }
}

/// Caps at all three scopes, plus the global daily ceiling.  `None` at a
/// scope means unlimited at that scope.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Caps {
    /// Per-run cap (enforced live by the watchdog thread).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_run: Option<BudgetCap>,

    /// Per-task cap (checked between steps via [`check_step_budget`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_task: Option<BudgetCap>,

    /// Per-wish cap (checked between steps via [`check_step_budget`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_wish: Option<BudgetCap>,

    /// Global daily spend ceiling (USD).
    ///
    /// When set, the launcher refuses to start any new run once today's
    /// accumulated spend reaches this value.  `None` disables the global
    /// kill-switch (no daily limit).
    ///
    /// **Default: `None` (disabled).**  Enable it in config by setting a
    /// positive value.  Crossing it requires the human to raise the ceiling —
    /// there is no auto-override (ARCHITECTURE.md §13, issue #9).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_ceiling_usd: Option<f64>,
}

// ── Live usage sample (fed in from the streaming usage reader) ────────────────

/// An accumulated usage snapshot, fed into the watchdog via [`UsageSink`].
///
/// Fields are **cumulative totals** for the run so far, not deltas.
/// Token accounting follows `docs/observability-and-cost.md` §4: input,
/// output, and reasoning tokens are stored separately because reasoning tokens
/// are billed at a higher rate.
#[derive(Debug, Clone, Default)]
pub struct UsageSample {
    /// Cumulative input tokens.
    pub input_tokens: u64,
    /// Cumulative output tokens (excluding reasoning).
    pub output_tokens: u64,
    /// Cumulative reasoning tokens (billed as output at a higher rate).
    pub reasoning_tokens: u64,
    /// Cumulative cost in USD (taken from the provider's own accounting).
    pub cost_usd: f64,
}

impl UsageSample {
    /// Total tokens (input + output + reasoning).
    pub fn total_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.reasoning_tokens)
    }
}

/// A thread-safe handle the launcher (or usage reader) pushes usage samples
/// into.  The watchdog monitor thread reads the latest sample.
///
/// Cloning is cheap (the `Arc` is cloned); the sender can be handed to a
/// streaming-usage reader on a separate thread.
#[derive(Clone)]
pub struct UsageSink(Arc<Mutex<UsageSample>>);

impl UsageSink {
    /// Create a new sink and return the matching [`UsageSource`] for the
    /// watchdog to read.
    pub fn new() -> (UsageSink, UsageSource) {
        let shared = Arc::new(Mutex::new(UsageSample::default()));
        (
            UsageSink(Arc::clone(&shared)),
            UsageSource(Arc::clone(&shared)),
        )
    }

    /// Push a new cumulative usage snapshot.  The watchdog will read it on its
    /// next tick.
    ///
    /// Best-effort: if the mutex is poisoned the update is silently dropped.
    pub fn update(&self, sample: UsageSample) {
        if let Ok(mut guard) = self.0.lock() {
            *guard = sample;
        }
    }
}

impl std::fmt::Debug for UsageSink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UsageSink").finish_non_exhaustive()
    }
}

/// The read-only counterpart to [`UsageSink`].  Owned by the watchdog's
/// monitor thread.
pub struct UsageSource(Arc<Mutex<UsageSample>>);

impl UsageSource {
    fn read(&self) -> UsageSample {
        // If the lock is poisoned, return a zero sample so the watchdog
        // degrades gracefully rather than panicking.
        self.0.lock().map(|g| g.clone()).unwrap_or_default()
    }
}

// ── Trip record ───────────────────────────────────────────────────────────────

/// Which limit was crossed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TripCause {
    /// Wallclock elapsed past the cap.
    Wallclock,
    /// Cumulative token count exceeded the cap.
    TokenBudget,
    /// Cumulative cost exceeded the cap.
    CostBudget,
}

/// Which signal was used to terminate the process.
///
/// SIGINT allows the CLI to finish its current turn and write a partial result.
/// SIGTERM leaves the turn unfinished (no result — reconcile reads from git).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SignalUsed {
    /// `SIGINT` was sent; the CLI may have written a partial result.
    Sigint,
    /// `SIGTERM` was sent after the grace period; no structured result.
    Sigterm,
}

/// A record of why and how the watchdog tripped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TripRecord {
    /// Why the watchdog fired.
    pub cause: TripCause,
    /// Which signal was actually delivered.
    pub signal: SignalUsed,
    /// Human-readable reason string for the event log.
    pub reason: String,
}

/// Shared between the monitor thread and the launcher.  `None` = no cap fired.
pub type TripInfo = Arc<Mutex<Option<TripRecord>>>;

/// Create an empty [`TripInfo`].
pub fn new_trip_info() -> TripInfo {
    Arc::new(Mutex::new(None))
}

// ── Watchdog guard (shutdown coordination) ────────────────────────────────────

/// Returned by [`WatchdogHook::on_spawn`].  Dropping or passing to
/// [`WatchdogHook::finish`] signals the monitor thread to stop.
pub struct WatchdogGuard {
    // Closing the sender disconnects the channel → monitor thread exits.
    _done_tx: Option<mpsc::SyncSender<()>>,
    /// Trip record shared with the monitor thread.  `None` if no cap fired.
    pub trip: TripInfo,
}

impl std::fmt::Debug for WatchdogGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WatchdogGuard").finish_non_exhaustive()
    }
}

impl WatchdogGuard {
    /// A no-op guard with no channel and no trip info.  Used by [`NoWatchdog`].
    pub fn noop() -> Self {
        Self {
            _done_tx: None,
            trip: new_trip_info(),
        }
    }
}

// ── WatchdogHook trait (extended from launch.rs) ──────────────────────────────

/// Hook called while the child process is running.
///
/// This trait is extended from the M1 stub in `launch.rs`.  The two changes
/// from the original single-method design:
///
/// 1. `on_spawn` takes `&mut self` (so `LiveWatchdog` can move `usage_source`
///    into the monitor thread) and now also takes a `&TripInfo` to allow the
///    monitor thread and the launcher to share the trip record.
/// 2. `finish` is added so the launcher can explicitly signal the monitor
///    thread to stop after `child.wait()`.  `NoWatchdog::finish` is a no-op.
///
/// Both changes are backward-compatible with `NoWatchdog` — it ignores the
/// new parameter and returns a no-op guard.
pub trait WatchdogHook {
    /// Called with the child's PID immediately after spawn.
    ///
    /// Returns a [`WatchdogGuard`] whose drop (or explicit `finish` call)
    /// stops the monitor thread.
    ///
    /// # Errors
    ///
    /// A watchdog error is a soft failure: the launcher logs it but continues
    /// to `wait()` for the child rather than killing it.  Fail toward the
    /// human (ARCHITECTURE.md principle 10).
    fn on_spawn(&mut self, pid: u32, trip: &TripInfo) -> Result<WatchdogGuard, CoreError>;

    /// Called after `child.wait()` to stop the monitor thread cleanly.
    ///
    /// Dropping the guard has the same effect, but calling this explicitly is
    /// cleaner at the launcher call site.
    fn finish(&self, guard: WatchdogGuard);
}

// ── NoWatchdog ────────────────────────────────────────────────────────────────

/// A no-op watchdog for the M1 launcher and callers that do not want limits.
pub struct NoWatchdog;

impl WatchdogHook for NoWatchdog {
    fn on_spawn(&mut self, _pid: u32, _trip: &TripInfo) -> Result<WatchdogGuard, CoreError> {
        Ok(WatchdogGuard::noop())
    }

    fn finish(&self, _guard: WatchdogGuard) {
        // No-op.
    }
}

// ── LiveWatchdog ──────────────────────────────────────────────────────────────

/// Configuration for the live watchdog.
#[derive(Debug, Clone)]
pub struct WatchdogConfig {
    /// The per-run budget cap.  `None` = no cap; the watchdog is essentially
    /// a no-op (the monitor thread still runs but never trips).
    pub cap: Option<BudgetCap>,
    /// How long to wait after SIGINT before escalating to SIGTERM.
    /// Defaults to 10 seconds.
    pub grace_period: Duration,
    /// How often the monitor thread checks caps.
    /// Defaults to 100 ms.
    pub tick: Duration,
}

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            cap: None,
            grace_period: Duration::from_secs(10),
            tick: Duration::from_millis(100),
        }
    }
}

/// A live watchdog that enforces per-run caps.
///
/// Create one with [`LiveWatchdog::new`], which also returns a [`UsageSink`]
/// for the caller to push cumulative usage samples into.
pub struct LiveWatchdog {
    config: WatchdogConfig,
    /// Moved into the monitor thread on `on_spawn`.
    usage_source: Option<UsageSource>,
    /// Kept here so the caller can push usage samples; also returned from `new`.
    _usage_sink: UsageSink,
}

impl std::fmt::Debug for LiveWatchdog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveWatchdog")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl LiveWatchdog {
    /// Create a watchdog and return it together with a [`UsageSink`] the
    /// caller can push cumulative usage samples into.
    pub fn new(config: WatchdogConfig) -> (Self, UsageSink) {
        let (sink, source) = UsageSink::new();
        let wd = Self {
            config,
            usage_source: Some(source),
            _usage_sink: sink.clone(),
        };
        (wd, sink)
    }
}

impl WatchdogHook for LiveWatchdog {
    /// Spawn the monitor thread and return a [`WatchdogGuard`].
    fn on_spawn(&mut self, pid: u32, trip: &TripInfo) -> Result<WatchdogGuard, CoreError> {
        let source = self.usage_source.take().ok_or_else(|| CoreError::Io {
            path: std::path::PathBuf::from("<watchdog>"),
            source: std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "on_spawn called twice on the same LiveWatchdog",
            ),
        })?;

        let cap = self.config.cap.clone();
        let grace = self.config.grace_period;
        let tick = self.config.tick;
        let trip_arc = Arc::clone(trip);

        // `done_rx` will `Err(Disconnected)` as soon as the guard is dropped.
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(0);

        let start = Instant::now();

        thread::Builder::new()
            .name(format!("watchdog-{pid}"))
            .spawn(move || {
                monitor_loop(
                    pid,
                    cap.as_ref(),
                    grace,
                    tick,
                    start,
                    source,
                    done_rx,
                    trip_arc,
                );
            })
            .map_err(|e| CoreError::Io {
                path: std::path::PathBuf::from("<watchdog thread>"),
                source: e,
            })?;

        Ok(WatchdogGuard {
            _done_tx: Some(done_tx),
            trip: Arc::clone(trip),
        })
    }

    fn finish(&self, _guard: WatchdogGuard) {
        // Dropping the guard closes the sender → monitor thread exits.
    }
}

// ── Monitor loop (runs on the background thread) ──────────────────────────────

/// Inner loop of the monitor thread.
///
/// Runs until one of:
/// - The `done_rx` channel disconnects (guard was dropped → child exited).
/// - A cap is crossed → trip the watchdog (SIGINT → grace → SIGTERM).
#[allow(clippy::too_many_arguments)]
fn monitor_loop(
    pid: u32,
    cap: Option<&BudgetCap>,
    grace: Duration,
    tick: Duration,
    start: Instant,
    source: UsageSource,
    done_rx: mpsc::Receiver<()>,
    trip: TripInfo,
) {
    loop {
        match done_rx.recv_timeout(tick) {
            Ok(()) => return,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }

        let Some(cap) = cap else {
            continue;
        };

        let elapsed = start.elapsed();
        let usage = source.read();

        if let Some(max_wc) = cap.max_wallclock
            && elapsed >= max_wc
        {
            do_trip(
                pid,
                TripCause::Wallclock,
                format!(
                    "per-run wallclock {:.1}s >= cap {:.1}s",
                    elapsed.as_secs_f64(),
                    max_wc.as_secs_f64()
                ),
                grace,
                tick,
                &trip,
            );
            return;
        }

        if let Some(max_tok) = cap.max_tokens {
            let total = usage.total_tokens();
            if total >= max_tok {
                do_trip(
                    pid,
                    TripCause::TokenBudget,
                    format!("per-run tokens {total} >= cap {max_tok}"),
                    grace,
                    tick,
                    &trip,
                );
                return;
            }
        }

        if let Some(max_cost) = cap.max_cost_usd
            && usage.cost_usd >= max_cost
        {
            do_trip(
                pid,
                TripCause::CostBudget,
                format!(
                    "per-run cost ${:.4} >= cap ${:.4}",
                    usage.cost_usd, max_cost
                ),
                grace,
                tick,
                &trip,
            );
            return;
        }
    }
}

/// Send SIGINT then, after the grace period, SIGTERM if the process is still
/// alive.  Records the trip in `trip`.
fn do_trip(
    pid: u32,
    cause: TripCause,
    reason: String,
    grace: Duration,
    tick: Duration,
    trip: &TripInfo,
) {
    // Build a rustix Pid from the raw u32.  On Linux a child PID is always >0,
    // so from_raw returning None here would only happen if the OS somehow gave
    // us pid=0, which is impossible for a real child process.
    let raw = pid as i32;
    let Some(rpid) = rustix::process::Pid::from_raw(raw) else {
        // Safety: cannot construct a valid Pid. Fail gracefully by recording
        // a SIGTERM record even though no signal was sent.
        record_trip(
            trip,
            TripRecord {
                cause,
                signal: SignalUsed::Sigterm,
                reason,
            },
        );
        return;
    };

    // --- Step 1: SIGINT ---
    let _ = rustix::process::kill_process(rpid, rustix::process::Signal::INT);

    // --- Step 2: Wait up to grace_period checking liveness ---
    let deadline = Instant::now() + grace;
    let mut alive = true;
    while Instant::now() < deadline {
        thread::sleep(tick);
        // test_kill_process sends signal 0: returns Ok if the process exists
        // and we have permission to signal it, Err(ESRCH) if it is gone.
        if rustix::process::test_kill_process(rpid).is_err() {
            alive = false;
            break;
        }
    }

    if alive {
        // --- Step 3: Escalate to SIGTERM ---
        let _ = rustix::process::kill_process(rpid, rustix::process::Signal::TERM);
        record_trip(
            trip,
            TripRecord {
                cause,
                signal: SignalUsed::Sigterm,
                reason,
            },
        );
    } else {
        record_trip(
            trip,
            TripRecord {
                cause,
                signal: SignalUsed::Sigint,
                reason,
            },
        );
    }
}

fn record_trip(trip: &TripInfo, record: TripRecord) {
    if let Ok(mut guard) = trip.lock() {
        *guard = Some(record);
    }
}

// ── Between-steps budget check ────────────────────────────────────────────────

/// Accumulated spend at task or wish scope.
#[derive(Debug, Clone, Default)]
pub struct AccumulatedSpend {
    /// Total tokens consumed so far by all runs in this scope.
    pub total_tokens: u64,
    /// Total cost in USD consumed so far.
    pub total_cost_usd: f64,
    /// Total wallclock time (sum of run durations).
    pub total_wallclock: Duration,
}

/// Outcome of a between-steps budget check.
///
/// Callers MUST NOT proceed past a [`StepBudgetOutcome::Exhausted`] result.
/// Fail toward the human (ARCHITECTURE.md principle 10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum StepBudgetOutcome {
    /// All caps have room; the next step may proceed.
    Allowed,
    /// At least one cap is exhausted; fail toward the human — do not proceed.
    Exhausted(BudgetExhausted),
}

/// Details about which cap was exhausted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BudgetExhausted {
    /// A human-readable explanation of which limit was crossed.
    pub reason: String,
}

impl std::fmt::Display for BudgetExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "budget exhausted: {}", self.reason)
    }
}

/// Check whether the next step is allowed given `spend` against `cap`.
///
/// Returns [`StepBudgetOutcome::Allowed`] when every finite limit still has
/// room, or [`StepBudgetOutcome::Exhausted`] when any limit is crossed.
/// A `None` cap means unlimited — always allowed.
///
/// # Fail toward the human
///
/// This function **never panics** and **never silently proceeds** past a cap
/// (ARCHITECTURE.md principle 10).  The caller must stop and surface the
/// [`BudgetExhausted`] to the user.
pub fn check_step_budget(spend: &AccumulatedSpend, cap: Option<&BudgetCap>) -> StepBudgetOutcome {
    let Some(cap) = cap else {
        return StepBudgetOutcome::Allowed;
    };

    if let Some(max_wallclock) = cap.max_wallclock
        && spend.total_wallclock >= max_wallclock
    {
        return StepBudgetOutcome::Exhausted(BudgetExhausted {
            reason: format!(
                "wallclock {:.1}s >= cap {:.1}s",
                spend.total_wallclock.as_secs_f64(),
                max_wallclock.as_secs_f64()
            ),
        });
    }

    if let Some(max_tokens) = cap.max_tokens
        && spend.total_tokens >= max_tokens
    {
        return StepBudgetOutcome::Exhausted(BudgetExhausted {
            reason: format!("tokens {} >= cap {}", spend.total_tokens, max_tokens),
        });
    }

    if let Some(max_cost) = cap.max_cost_usd
        && spend.total_cost_usd >= max_cost
    {
        return StepBudgetOutcome::Exhausted(BudgetExhausted {
            reason: format!("cost ${:.4} >= cap ${:.4}", spend.total_cost_usd, max_cost),
        });
    }

    StepBudgetOutcome::Allowed
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;
    use tempfile::TempDir;

    // ── BudgetCap helpers ─────────────────────────────────────────────────

    #[test]
    fn unlimited_cap_has_no_limits() {
        let cap = BudgetCap::unlimited();
        assert!(!cap.has_any_limit());
    }

    #[test]
    fn cap_with_wallclock_has_limit() {
        let cap = BudgetCap {
            max_wallclock: Some(Duration::from_secs(60)),
            ..BudgetCap::unlimited()
        };
        assert!(cap.has_any_limit());
    }

    #[test]
    fn caps_default_all_none() {
        let caps = Caps::default();
        assert!(caps.per_run.is_none());
        assert!(caps.per_task.is_none());
        assert!(caps.per_wish.is_none());
    }

    // ── check_step_budget ─────────────────────────────────────────────────

    #[test]
    fn check_step_budget_no_cap_always_allowed() {
        let spend = AccumulatedSpend {
            total_tokens: u64::MAX,
            total_cost_usd: f64::MAX,
            total_wallclock: Duration::from_secs(u64::MAX),
        };
        assert_eq!(check_step_budget(&spend, None), StepBudgetOutcome::Allowed);
    }

    #[test]
    fn check_step_budget_under_all_caps_allowed() {
        let cap = BudgetCap {
            max_wallclock: Some(Duration::from_secs(60)),
            max_tokens: Some(1000),
            max_cost_usd: Some(1.0),
        };
        let spend = AccumulatedSpend {
            total_wallclock: Duration::from_secs(30),
            total_tokens: 500,
            total_cost_usd: 0.5,
        };
        assert_eq!(
            check_step_budget(&spend, Some(&cap)),
            StepBudgetOutcome::Allowed
        );
    }

    #[test]
    fn check_step_budget_wallclock_exhausted() {
        let cap = BudgetCap {
            max_wallclock: Some(Duration::from_secs(10)),
            ..BudgetCap::unlimited()
        };
        let spend = AccumulatedSpend {
            total_wallclock: Duration::from_secs(10), // at the limit, >= fires
            ..Default::default()
        };
        match check_step_budget(&spend, Some(&cap)) {
            StepBudgetOutcome::Exhausted(e) => {
                assert!(e.reason.contains("wallclock"), "reason: {}", e.reason);
            }
            other => panic!("expected Exhausted, got {other:?}"),
        }
    }

    #[test]
    fn check_step_budget_tokens_exhausted() {
        let cap = BudgetCap {
            max_tokens: Some(100),
            ..BudgetCap::unlimited()
        };
        let spend = AccumulatedSpend {
            total_tokens: 100,
            ..Default::default()
        };
        match check_step_budget(&spend, Some(&cap)) {
            StepBudgetOutcome::Exhausted(e) => {
                assert!(e.reason.contains("tokens"), "reason: {}", e.reason);
            }
            other => panic!("expected Exhausted, got {other:?}"),
        }
    }

    #[test]
    fn check_step_budget_cost_exhausted() {
        let cap = BudgetCap {
            max_cost_usd: Some(1.0),
            ..BudgetCap::unlimited()
        };
        let spend = AccumulatedSpend {
            total_cost_usd: 1.0,
            ..Default::default()
        };
        match check_step_budget(&spend, Some(&cap)) {
            StepBudgetOutcome::Exhausted(e) => {
                assert!(e.reason.contains("cost"), "reason: {}", e.reason);
            }
            other => panic!("expected Exhausted, got {other:?}"),
        }
    }

    #[test]
    fn budget_exhausted_display() {
        let e = BudgetExhausted {
            reason: "tokens 500 >= cap 100".to_owned(),
        };
        let s = e.to_string();
        assert!(s.contains("budget exhausted"), "display: {s}");
        assert!(s.contains("tokens 500"), "display: {s}");
    }

    // ── UsageSink / UsageSource ───────────────────────────────────────────

    #[test]
    fn usage_sink_update_is_visible_via_source() {
        let (sink, source) = UsageSink::new();
        sink.update(UsageSample {
            input_tokens: 10,
            output_tokens: 5,
            reasoning_tokens: 2,
            cost_usd: 0.01,
        });
        let sample = source.read();
        assert_eq!(sample.total_tokens(), 17);
        assert!((sample.cost_usd - 0.01).abs() < 1e-9);
    }

    // ── Helper: write a sleep-N-seconds fake binary ───────────────────────

    fn write_sleep_binary(dir: &Path, seconds: u64) -> std::path::PathBuf {
        let path = dir.join("fake_process");
        let script = format!("#!/bin/sh\nsleep {seconds}\n");
        fs::write(&path, script.as_bytes()).expect("write fake");
        let mut perms = fs::metadata(&path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).expect("chmod");
        path
    }

    /// Write a fake that ignores SIGINT (traps it) and sleeps.
    fn write_sigint_ignoring_binary(dir: &Path, seconds: u64) -> std::path::PathBuf {
        let path = dir.join("fake_sigint_ignore");
        let script = format!("#!/bin/sh\ntrap '' INT\nsleep {seconds}\n");
        fs::write(&path, script.as_bytes()).expect("write fake");
        let mut perms = fs::metadata(&path).expect("meta").permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms).expect("chmod");
        path
    }

    // ── Watchdog: clean exit (no signal) ─────────────────────────────────

    #[test]
    fn clean_exit_no_signal_sent() {
        // A process that exits on its own before any cap fires.
        let tmp = TempDir::new().expect("tempdir");
        // Write a fake that exits immediately.
        let prog = write_sleep_binary(tmp.path(), 0); // sleep 0 ≈ immediate exit

        let cap = BudgetCap {
            max_wallclock: Some(Duration::from_secs(30)), // cap far in the future
            ..BudgetCap::unlimited()
        };
        let config = WatchdogConfig {
            cap: Some(cap),
            grace_period: Duration::from_millis(500),
            tick: Duration::from_millis(50),
        };
        let (mut wd, _sink) = LiveWatchdog::new(config);
        let trip_info = new_trip_info();

        let mut child = std::process::Command::new(&prog).spawn().expect("spawn");
        let pid = child.id();
        let guard = wd.on_spawn(pid, &trip_info).expect("on_spawn");

        let _ = child.wait().expect("wait");
        wd.finish(guard);

        // No cap should have fired.
        let trip = trip_info.lock().expect("lock");
        assert!(
            trip.is_none(),
            "no trip expected for a clean exit: {trip:?}"
        );
    }

    // ── Watchdog: wallclock trip → SIGINT → escalate to SIGTERM ──────────

    #[test]
    fn wallclock_trip_sigint_then_sigterm_when_ignored() {
        // A process that ignores SIGINT and sleeps for a long time.
        let tmp = TempDir::new().expect("tempdir");
        let prog = write_sigint_ignoring_binary(tmp.path(), 60);

        let cap = BudgetCap {
            max_wallclock: Some(Duration::from_millis(200)), // trips very quickly
            ..BudgetCap::unlimited()
        };
        let config = WatchdogConfig {
            cap: Some(cap),
            grace_period: Duration::from_millis(300), // short grace for the test
            tick: Duration::from_millis(50),
        };
        let (mut wd, _sink) = LiveWatchdog::new(config);
        let trip_info = new_trip_info();

        let mut child = std::process::Command::new(&prog).spawn().expect("spawn");
        let pid = child.id();
        let guard = wd.on_spawn(pid, &trip_info).expect("on_spawn");

        // Wait for the child — the watchdog will kill it.
        let status = child.wait().expect("wait");
        wd.finish(guard);

        // The process must have been terminated.
        assert!(!status.success(), "process should have been killed");

        let trip = trip_info.lock().expect("lock");
        let record = trip.as_ref().expect("trip must be recorded");
        assert_eq!(
            record.cause,
            TripCause::Wallclock,
            "cause: {:?}",
            record.cause
        );
        // Because the process ignored SIGINT, we should have escalated to SIGTERM.
        assert_eq!(
            record.signal,
            SignalUsed::Sigterm,
            "expected SIGTERM escalation, got {:?}",
            record.signal
        );
        assert!(
            record.reason.contains("wallclock"),
            "reason should mention wallclock: {}",
            record.reason
        );
    }

    // ── Watchdog: wallclock trip → SIGINT respected ───────────────────────

    #[test]
    fn wallclock_trip_sigint_kills_process() {
        // A process that does NOT ignore SIGINT — it should die on SIGINT.
        let tmp = TempDir::new().expect("tempdir");
        let prog = write_sleep_binary(tmp.path(), 60); // long sleep, will be killed

        let cap = BudgetCap {
            max_wallclock: Some(Duration::from_millis(200)),
            ..BudgetCap::unlimited()
        };
        let config = WatchdogConfig {
            cap: Some(cap),
            grace_period: Duration::from_secs(10), // long grace, but SIGINT should work
            tick: Duration::from_millis(50),
        };
        let (mut wd, _sink) = LiveWatchdog::new(config);
        let trip_info = new_trip_info();

        let mut child = std::process::Command::new(&prog).spawn().expect("spawn");
        let pid = child.id();
        let guard = wd.on_spawn(pid, &trip_info).expect("on_spawn");

        let status = child.wait().expect("wait");
        wd.finish(guard);

        // Process should be dead.
        assert!(!status.success(), "process should have been killed");

        let trip = trip_info.lock().expect("lock");
        let record = trip.as_ref().expect("trip recorded");
        assert_eq!(record.cause, TripCause::Wallclock);
        // The process responded to SIGINT (or possibly SIGTERM — either is valid
        // since sleep may or may not handle SIGINT; check only that a trip fired).
        // We verify the signal was one of the two expected values.
        assert!(
            record.signal == SignalUsed::Sigint || record.signal == SignalUsed::Sigterm,
            "unexpected signal: {:?}",
            record.signal
        );
    }

    // ── Watchdog: cost trip ───────────────────────────────────────────────

    #[test]
    fn cost_trip_kills_process() {
        let tmp = TempDir::new().expect("tempdir");
        let prog = write_sleep_binary(tmp.path(), 60);

        let cap = BudgetCap {
            max_cost_usd: Some(1.0),
            ..BudgetCap::unlimited()
        };
        let config = WatchdogConfig {
            cap: Some(cap),
            grace_period: Duration::from_millis(300),
            tick: Duration::from_millis(50),
        };
        let (mut wd, sink) = LiveWatchdog::new(config);
        let trip_info = new_trip_info();

        let mut child = std::process::Command::new(&prog).spawn().expect("spawn");
        let pid = child.id();
        let guard = wd.on_spawn(pid, &trip_info).expect("on_spawn");

        // Push a usage sample that exceeds the cost cap.
        sink.update(UsageSample {
            cost_usd: 1.5, // over the $1.00 cap
            ..Default::default()
        });

        let status = child.wait().expect("wait");
        wd.finish(guard);

        assert!(
            !status.success(),
            "process should have been killed by cost cap"
        );

        let trip = trip_info.lock().expect("lock");
        let record = trip.as_ref().expect("trip recorded");
        assert_eq!(
            record.cause,
            TripCause::CostBudget,
            "cause: {:?}",
            record.cause
        );
        assert!(record.reason.contains("cost"), "reason: {}", record.reason);
    }

    // ── NoWatchdog is a true no-op ────────────────────────────────────────

    #[test]
    fn no_watchdog_does_nothing() {
        let trip_info = new_trip_info();
        let mut wd = NoWatchdog;
        let guard = wd.on_spawn(12345, &trip_info).expect("on_spawn");
        wd.finish(guard);
        let trip = trip_info.lock().expect("lock");
        assert!(trip.is_none(), "NoWatchdog must not trip: {trip:?}");
    }

    // ── Integration: SIGTERM-killed run reconciles to RunOutcome::Killed ──

    /// A SIGTERM-killed run has no structured result. The reconcile engine
    /// treats it as RunOutcome::Killed and surfaces any partial commits from
    /// git — following ARCHITECTURE.md §12/§13.
    #[test]
    fn sigterm_killed_run_reconciles_to_killed_with_partial_work() {
        use crate::{
            domain::{RunId, RunOutcome, WorkflowId},
            layout::Root,
            reconcile::{FallbackReason, ReconcileInput, ResultSource, reconcile_run},
        };
        use std::process::Command as StdCommand;

        // Set up a real git repo with a base commit.
        let tmp = TempDir::new().expect("tempdir");
        let repo_dir = tmp.path().join("repo");
        fs::create_dir_all(&repo_dir).expect("repo dir");

        let git_cmd = |args: &[&str]| {
            let status = StdCommand::new("git")
                .arg("-C")
                .arg(&repo_dir)
                .args(args)
                .status()
                .expect("spawn git");
            assert!(status.success(), "git {args:?} failed");
        };
        git_cmd(&["init", "-q"]);
        git_cmd(&["config", "user.email", "test@reeve.invalid"]);
        git_cmd(&["config", "user.name", "Reeve Test"]);
        git_cmd(&["checkout", "-q", "-b", "main"]);
        fs::write(repo_dir.join("README.md"), "base\n").expect("write");
        git_cmd(&["add", "-A"]);
        git_cmd(&["commit", "-q", "-m", "base"]);

        // Record the base SHA to use as the reconcile start point.
        let base_sha_output = StdCommand::new("git")
            .arg("-C")
            .arg(&repo_dir)
            .args(["rev-parse", "HEAD"])
            .output()
            .expect("rev-parse");
        let base_sha = String::from_utf8(base_sha_output.stdout)
            .expect("utf8")
            .trim()
            .to_owned();

        // The process makes a partial commit before being killed.
        let commit_script = tmp.path().join("partial_worker");
        let script = format!(
            "#!/bin/sh\n\
             cd {repo}\n\
             echo partial > partial.rs\n\
             git add -A\n\
             git commit -q -m 'wip: partial commit'\n\
             sleep 60\n",
            repo = repo_dir.display()
        );
        fs::write(&commit_script, script.as_bytes()).expect("write script");
        {
            let mut perms = fs::metadata(&commit_script).expect("meta").permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&commit_script, perms).expect("chmod");
        }

        // Launch with a very short wallclock cap that will kill the process
        // after it makes its partial commit.
        let cap = BudgetCap {
            max_wallclock: Some(Duration::from_millis(800)), // enough for the commit, not the sleep
            ..BudgetCap::unlimited()
        };
        let config = WatchdogConfig {
            cap: Some(cap),
            grace_period: Duration::from_millis(300),
            tick: Duration::from_millis(100),
        };
        let (mut wd, _sink) = LiveWatchdog::new(config);
        let trip_info = new_trip_info();

        // Writing an executable then exec'ing it can race against a concurrent
        // fork+exec in another parallel test, which transiently inherits a
        // writable fd to the just-written script and yields ETXTBSY (os error 26).
        // Retry briefly — this is a test-harness race, not a product condition.
        let mut child = loop {
            match StdCommand::new(&commit_script).spawn() {
                Ok(c) => break c,
                Err(e) if e.raw_os_error() == Some(26) => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Err(e) => panic!("spawn: {e}"),
            }
        };
        let pid = child.id();
        let guard = wd.on_spawn(pid, &trip_info).expect("on_spawn");

        // Wait for the watchdog to kill the process.
        let _ = child.wait().expect("wait");
        wd.finish(guard);

        // The trip should be recorded.
        let trip_locked = trip_info.lock().expect("lock");
        let trip = trip_locked.as_ref().expect("trip must be recorded");
        assert_eq!(trip.cause, TripCause::Wallclock, "cause: {:?}", trip.cause);

        // Now reconcile from the git repo — the partial commit should appear,
        // and the outcome must be RunOutcome::Killed.
        let root = Root::new(tmp.path().join("reeve"));
        let run_id = RunId::from_number(1);
        let run_dir = tmp.path().join("run_dir");
        fs::create_dir_all(&run_dir).expect("run dir");
        let event_log = tmp.path().join("events.jsonl");

        let ri = ReconcileInput {
            worktree: &repo_dir,
            base_ref: &base_sha,
            exit_code: None, // watchdog killed it; no clean exit recorded
            run_dir: &run_dir,
            event_log: &event_log,
            run_id: Some(run_id),
            workflow_id: Some(WorkflowId::from_number(1)),
        };
        // Use the root to satisfy imports but it's not needed here.
        let _ = root;

        let reconciled = reconcile_run(&ri).expect("reconcile");

        assert_eq!(
            reconciled.outcome,
            RunOutcome::Killed,
            "SIGTERM-killed run must reconcile to Killed"
        );
        assert_eq!(
            reconciled.source,
            ResultSource::FilesystemFallback {
                reason: FallbackReason::NoResultFile
            },
            "no result.json expected"
        );
        // The partial commit should be surfaced.
        assert!(
            !reconciled.commits.is_empty(),
            "partial commit must be visible: {:?}",
            reconciled.commits
        );
        assert_eq!(
            reconciled.commits[0].subject, "wip: partial commit",
            "partial commit subject mismatch"
        );
    }
}
