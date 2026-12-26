//! Global daily spend kill-switch (ARCHITECTURE.md §13, issue #9).
//!
//! This module provides the **global daily ceiling** — the backstop against
//! runaway-loop and Jevons-effect bills that the per-run / per-task / per-wish
//! caps in `budget.rs` cannot see.
//!
//! # Design
//!
//! The ledger is a small YAML file at `logs/daily-spend.yaml` (see
//! [`crate::layout::Root::daily_spend_yaml`]).  It records accumulated spend
//! per UTC calendar day:
//!
//! ```yaml
//! schema_version: 1
//! days:
//!   "2026-12-26":
//!     total_usd: 1.42
//!     input_tokens: 120000
//!     output_tokens: 30000
//!     reasoning_tokens: 5000
//! ```
//!
//! Writes are **atomic** (temp file + rename) and **serialized** with `flock`,
//! reusing the same primitives as `store/events.rs` — no new I/O discipline is
//! introduced.
//!
//! # Clock injection
//!
//! "Today" is obtained via the [`DayClock`] trait.  The real implementation is
//! [`SystemDayClock`], which reads UTC from `std::time::SystemTime`.  Tests
//! pass a [`FixedDayClock`] to simulate day rollover without sleeping.
//!
//! # Fail closed
//!
//! When the ceiling is configured and today's accumulated spend is **at or
//! above** the ceiling, [`check_daily_ceiling`] returns
//! [`DailyLimitOutcome::KillSwitchEngaged`].  Callers (specifically
//! [`crate::launch::launch_run`]) **must not spawn any process** when this
//! variant is returned.  Crossing the ceiling requires the human to raise the
//! limit in the config — there is no auto-override (ARCHITECTURE.md principle
//! 10, `docs/runtime-safety.md` §9).
//!
//! When `ceiling_usd` is `None` (unset), the kill-switch is disabled and
//! [`check_daily_ceiling`] always returns [`DailyLimitOutcome::Allowed`].

use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::Write as _,
    path::Path,
};

use serde::{Deserialize, Serialize};

use crate::CoreError;

// ── Clock trait ────────────────────────────────────────────────────────────────

/// Injectable "what day is it?" abstraction so tests can simulate rollover.
///
/// Returns a UTC calendar date string in `YYYY-MM-DD` format.
pub trait DayClock {
    fn today_utc(&self) -> String;
}

/// Production implementation: reads UTC from `std::time::SystemTime`.
///
/// Uses the same no-external-crate approach as the rest of the codebase
/// (`store/events.rs`).
#[derive(Debug, Clone, Copy)]
pub struct SystemDayClock;

impl DayClock for SystemDayClock {
    fn today_utc(&self) -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let days = secs / 86400;
        let (y, m, d) = days_to_ymd(days);
        format!("{y:04}-{m:02}-{d:02}")
    }
}

/// A clock that always returns a fixed date — for tests only.
#[derive(Debug, Clone)]
pub struct FixedDayClock {
    pub date: String,
}

impl FixedDayClock {
    pub fn new(date: impl Into<String>) -> Self {
        Self { date: date.into() }
    }
}

impl DayClock for FixedDayClock {
    fn today_utc(&self) -> String {
        self.date.clone()
    }
}

// ── Ledger schema ──────────────────────────────────────────────────────────────

/// Per-day spend totals stored in the ledger.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DaySpend {
    /// Total cost in USD accumulated on this day.
    pub total_usd: f64,
    /// Cumulative input tokens.
    #[serde(default)]
    pub input_tokens: u64,
    /// Cumulative output tokens (excluding reasoning).
    #[serde(default)]
    pub output_tokens: u64,
    /// Cumulative reasoning tokens.
    #[serde(default)]
    pub reasoning_tokens: u64,
}

/// The on-disk ledger: a map from `YYYY-MM-DD` to that day's totals.
///
/// Old days accumulate indefinitely (the file is small).  The launcher only
/// reads/updates `today`; old entries are retained for auditability.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DailySpendLedger {
    pub schema_version: u32,
    /// Map from `YYYY-MM-DD` to that day's spend.
    #[serde(default)]
    pub days: HashMap<String, DaySpend>,
}

impl DailySpendLedger {
    fn new_empty() -> Self {
        Self {
            schema_version: 1,
            days: HashMap::new(),
        }
    }
}

// ── Kill-switch outcome ────────────────────────────────────────────────────────

/// Outcome of [`check_daily_ceiling`].
#[derive(Debug, Clone, PartialEq)]
pub enum DailyLimitOutcome {
    /// The ceiling has room (or is unset).  The caller may launch.
    Allowed,
    /// Today's accumulated spend is at or above the ceiling.
    ///
    /// **Fail closed**: the launcher MUST NOT spawn any process.  To proceed,
    /// the human must raise the ceiling.
    KillSwitchEngaged {
        /// Today's accumulated spend (USD).
        spent: f64,
        /// The configured ceiling (USD).
        ceiling: f64,
    },
}

impl std::fmt::Display for DailyLimitOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Allowed => write!(f, "daily budget: allowed"),
            Self::KillSwitchEngaged { spent, ceiling } => write!(
                f,
                "global daily kill-switch engaged: today's spend ${spent:.4} \
                 >= daily ceiling ${ceiling:.4}. \
                 Raise the ceiling to allow more runs today."
            ),
        }
    }
}

// ── Core functions ─────────────────────────────────────────────────────────────

/// Read today's accumulated spend from the ledger file.
///
/// If the file is missing, returns `0.0` (a missing ledger is an empty ledger,
/// not an error).  If the ledger exists but has no entry for today, returns
/// `0.0`.
///
/// # Errors
///
/// Returns [`CoreError::Io`] if the file exists but cannot be read, or
/// [`CoreError::Yaml`] if deserialization fails.
pub fn read_today_spend(ledger_path: &Path, clock: &dyn DayClock) -> Result<f64, CoreError> {
    let ledger = load_ledger(ledger_path)?;
    let today = clock.today_utc();
    Ok(ledger.days.get(&today).map(|d| d.total_usd).unwrap_or(0.0))
}

/// Record a completed run's cost into today's total in the ledger.
///
/// Adds `cost_usd`, `input_tokens`, `output_tokens`, and `reasoning_tokens`
/// to the existing totals for today.  Writes are atomic (temp + rename) and
/// serialized with `flock`.
///
/// If the ledger file or the `logs/` directory does not exist, they are
/// created.
///
/// # Errors
///
/// Returns [`CoreError::Io`] on filesystem errors or [`CoreError::Yaml`] on
/// serialization failures.
pub fn record_run_cost(
    ledger_path: &Path,
    clock: &dyn DayClock,
    cost_usd: f64,
    input_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,
) -> Result<(), CoreError> {
    // Ensure the parent directory exists.
    if let Some(parent) = ledger_path.parent() {
        fs::create_dir_all(parent).map_err(|e| CoreError::Io {
            path: parent.to_owned(),
            source: e,
        })?;
    }

    // Open (or create) the ledger file and hold an exclusive flock for the
    // entire read-modify-write cycle so concurrent callers don't clobber each
    // other.
    let lock_file = open_or_create_lock_file(ledger_path)?;
    lock_exclusive(&lock_file, ledger_path)?;

    let result = record_run_cost_locked(
        ledger_path,
        clock,
        cost_usd,
        input_tokens,
        output_tokens,
        reasoning_tokens,
    );

    unlock(&lock_file, ledger_path)?;
    result
}

fn record_run_cost_locked(
    ledger_path: &Path,
    clock: &dyn DayClock,
    cost_usd: f64,
    input_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,
) -> Result<(), CoreError> {
    let mut ledger = load_ledger(ledger_path)?;
    let today = clock.today_utc();

    let entry = ledger.days.entry(today).or_default();
    entry.total_usd += cost_usd;
    entry.input_tokens = entry.input_tokens.saturating_add(input_tokens);
    entry.output_tokens = entry.output_tokens.saturating_add(output_tokens);
    entry.reasoning_tokens = entry.reasoning_tokens.saturating_add(reasoning_tokens);

    write_ledger_atomic(ledger_path, &ledger)
}

/// Check whether a new run may start given the daily ceiling and today's spend.
///
/// - `ceiling_usd = None` → kill-switch disabled; always returns `Allowed`.
/// - `ceiling_usd = Some(c)` and today's spend >= `c` → `KillSwitchEngaged`.
///
/// This function **never panics**.  Any I/O error reading the ledger is
/// returned as a `CoreError`.
///
/// # Fail closed
///
/// The caller (the launcher) must refuse to spawn any child process when
/// `KillSwitchEngaged` is returned.  There is no auto-override.
pub fn check_daily_ceiling(
    ledger_path: &Path,
    clock: &dyn DayClock,
    ceiling_usd: Option<f64>,
) -> Result<DailyLimitOutcome, CoreError> {
    let Some(ceiling) = ceiling_usd else {
        return Ok(DailyLimitOutcome::Allowed);
    };

    let spent = read_today_spend(ledger_path, clock)?;
    if spent >= ceiling {
        Ok(DailyLimitOutcome::KillSwitchEngaged { spent, ceiling })
    } else {
        Ok(DailyLimitOutcome::Allowed)
    }
}

// ── Internal I/O helpers ───────────────────────────────────────────────────────

/// Load the ledger from disk, returning an empty ledger if the file is absent.
fn load_ledger(path: &Path) -> Result<DailySpendLedger, CoreError> {
    if !path.exists() {
        return Ok(DailySpendLedger::new_empty());
    }
    let content = fs::read_to_string(path).map_err(|e| CoreError::Io {
        path: path.to_owned(),
        source: e,
    })?;
    // A completely empty file is treated as an empty ledger, not an error.
    if content.trim().is_empty() {
        return Ok(DailySpendLedger::new_empty());
    }
    let ledger: DailySpendLedger = serde_yaml::from_str(&content).map_err(CoreError::from)?;
    Ok(ledger)
}

/// Write `ledger` to `path` atomically: temp file in the same directory, then
/// rename.  The write is not locked here — the caller must hold the flock.
fn write_ledger_atomic(path: &Path, ledger: &DailySpendLedger) -> Result<(), CoreError> {
    let dir = path.parent().ok_or_else(|| CoreError::Io {
        path: path.to_owned(),
        source: std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "ledger path has no parent directory",
        ),
    })?;

    let stem = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("daily-spend.yaml");

    let yaml = serde_yaml::to_string(ledger).map_err(CoreError::from)?;

    // Find a free temp-file name (same approach as store/events.rs).
    for i in 0u32..1024 {
        let tmp_path = dir.join(format!(".{stem}.tmp.{i}"));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(mut f) => {
                f.write_all(yaml.as_bytes()).map_err(|e| CoreError::Io {
                    path: tmp_path.clone(),
                    source: e,
                })?;
                f.flush().map_err(|e| CoreError::Io {
                    path: tmp_path.clone(),
                    source: e,
                })?;
                drop(f);
                return fs::rename(&tmp_path, path).map_err(|e| CoreError::Io {
                    path: path.to_owned(),
                    source: e,
                });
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

/// Open (or create) the ledger file for use as a lock target.
///
/// We lock the ledger file itself — not a sidecar — which is simpler and
/// consistent with how `store/events.rs` locks the event log.
fn open_or_create_lock_file(path: &Path) -> Result<File, CoreError> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|e| CoreError::Io {
            path: path.to_owned(),
            source: e,
        })
}

fn lock_exclusive(file: &File, path: &Path) -> Result<(), CoreError> {
    use rustix::fd::AsFd as _;
    rustix::fs::flock(file.as_fd(), rustix::fs::FlockOperation::LockExclusive).map_err(|e| {
        CoreError::Io {
            path: path.to_owned(),
            source: std::io::Error::from_raw_os_error(e.raw_os_error()),
        }
    })
}

fn unlock(file: &File, path: &Path) -> Result<(), CoreError> {
    use rustix::fd::AsFd as _;
    rustix::fs::flock(file.as_fd(), rustix::fs::FlockOperation::Unlock).map_err(|e| CoreError::Io {
        path: path.to_owned(),
        source: std::io::Error::from_raw_os_error(e.raw_os_error()),
    })
}

// ── Calendar helpers (no external crate) ──────────────────────────────────────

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

// ── Tests ──────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    // Helper: a fixed-date clock.
    fn clock(date: &str) -> FixedDayClock {
        FixedDayClock::new(date)
    }

    // Helper: ledger path inside a TempDir.
    fn ledger_path(tmp: &TempDir) -> std::path::PathBuf {
        tmp.path().join("logs").join("daily-spend.yaml")
    }

    // ── 1. Missing ledger returns zero spend ─────────────────────────────────

    #[test]
    fn read_today_spend_missing_ledger_is_zero() {
        let tmp = TempDir::new().expect("tempdir");
        let path = ledger_path(&tmp);
        let spend = read_today_spend(&path, &clock("2026-12-26")).expect("read");
        assert_eq!(spend, 0.0);
    }

    // ── 2. Recording accumulates within a day ────────────────────────────────

    #[test]
    fn recording_accumulates_within_a_day() {
        let tmp = TempDir::new().expect("tempdir");
        let path = ledger_path(&tmp);
        let c = clock("2026-12-26");

        record_run_cost(&path, &c, 0.50, 1000, 200, 50).expect("record 1");
        record_run_cost(&path, &c, 0.25, 500, 100, 20).expect("record 2");

        let spend = read_today_spend(&path, &c).expect("read");
        assert!((spend - 0.75).abs() < 1e-9, "expected 0.75, got {spend}");
    }

    // ── 3. Reading back total after multiple records ──────────────────────────

    #[test]
    fn read_back_matches_accumulated_total() {
        let tmp = TempDir::new().expect("tempdir");
        let path = ledger_path(&tmp);
        let c = clock("2026-12-25");

        record_run_cost(&path, &c, 1.00, 10000, 2000, 500).expect("record");
        record_run_cost(&path, &c, 2.00, 20000, 4000, 1000).expect("record");

        let ledger = load_ledger(&path).expect("load");
        let day = ledger.days.get("2026-12-25").expect("day entry exists");
        assert!(
            (day.total_usd - 3.00).abs() < 1e-9,
            "total_usd: {}",
            day.total_usd
        );
        assert_eq!(day.input_tokens, 30000);
        assert_eq!(day.output_tokens, 6000);
        assert_eq!(day.reasoning_tokens, 1500);
    }

    // ── 4. Day rollover: spend on day A does not count against day B ─────────

    #[test]
    fn day_rollover_does_not_bleed_across_days() {
        let tmp = TempDir::new().expect("tempdir");
        let path = ledger_path(&tmp);

        // Spend on day A.
        record_run_cost(&path, &clock("2026-12-25"), 5.00, 0, 0, 0).expect("day A");

        // Day B should still read zero.
        let spend_b = read_today_spend(&path, &clock("2026-12-26")).expect("read day B");
        assert_eq!(spend_b, 0.0, "day A spend must not bleed into day B");
    }

    // ── 5. check_daily_ceiling: None ceiling → always Allowed ───────────────

    #[test]
    fn check_ceiling_none_always_allowed() {
        let tmp = TempDir::new().expect("tempdir");
        let path = ledger_path(&tmp);

        // Record enormous spend.
        record_run_cost(&path, &clock("2026-12-26"), 9999.0, 0, 0, 0).expect("record");

        let outcome = check_daily_ceiling(&path, &clock("2026-12-26"), None).expect("check");
        assert_eq!(outcome, DailyLimitOutcome::Allowed);
    }

    // ── 6. check_daily_ceiling: under ceiling → Allowed ─────────────────────

    #[test]
    fn check_ceiling_under_ceiling_allowed() {
        let tmp = TempDir::new().expect("tempdir");
        let path = ledger_path(&tmp);

        record_run_cost(&path, &clock("2026-12-26"), 0.50, 0, 0, 0).expect("record");

        let outcome = check_daily_ceiling(&path, &clock("2026-12-26"), Some(1.00)).expect("check");
        assert_eq!(outcome, DailyLimitOutcome::Allowed);
    }

    // ── 7. check_daily_ceiling: at ceiling → KillSwitchEngaged ──────────────

    #[test]
    fn check_ceiling_at_ceiling_kill_switch_engaged() {
        let tmp = TempDir::new().expect("tempdir");
        let path = ledger_path(&tmp);

        record_run_cost(&path, &clock("2026-12-26"), 1.00, 0, 0, 0).expect("record");

        match check_daily_ceiling(&path, &clock("2026-12-26"), Some(1.00)).expect("check") {
            DailyLimitOutcome::KillSwitchEngaged { spent, ceiling } => {
                assert!((spent - 1.00).abs() < 1e-9, "spent: {spent}");
                assert!((ceiling - 1.00).abs() < 1e-9, "ceiling: {ceiling}");
            }
            other => panic!("expected KillSwitchEngaged, got {other:?}"),
        }
    }

    // ── 8. check_daily_ceiling: over ceiling → KillSwitchEngaged ────────────

    #[test]
    fn check_ceiling_over_ceiling_kill_switch_engaged() {
        let tmp = TempDir::new().expect("tempdir");
        let path = ledger_path(&tmp);

        record_run_cost(&path, &clock("2026-12-26"), 2.00, 0, 0, 0).expect("record");

        match check_daily_ceiling(&path, &clock("2026-12-26"), Some(1.00)).expect("check") {
            DailyLimitOutcome::KillSwitchEngaged { spent, ceiling } => {
                assert!(
                    spent > ceiling,
                    "spent ({spent}) should exceed ceiling ({ceiling})"
                );
            }
            other => panic!("expected KillSwitchEngaged, got {other:?}"),
        }
    }

    // ── 9. check_daily_ceiling: missing ledger + ceiling → Allowed ───────────

    #[test]
    fn check_ceiling_missing_ledger_with_ceiling_is_allowed() {
        let tmp = TempDir::new().expect("tempdir");
        let path = ledger_path(&tmp);

        // No records at all — missing ledger means zero spend.
        let outcome = check_daily_ceiling(&path, &clock("2026-12-26"), Some(1.00)).expect("check");
        assert_eq!(outcome, DailyLimitOutcome::Allowed);
    }

    // ── 10. Display format is human-readable ─────────────────────────────────

    #[test]
    fn kill_switch_display_is_readable() {
        let outcome = DailyLimitOutcome::KillSwitchEngaged {
            spent: 1.5,
            ceiling: 1.0,
        };
        let s = outcome.to_string();
        assert!(s.contains("kill-switch"), "display: {s}");
        assert!(s.contains("1.0000"), "ceiling in display: {s}");
        assert!(s.contains("1.5000"), "spent in display: {s}");
        assert!(s.contains("Raise the ceiling"), "action in display: {s}");
    }

    // ── 11. SystemDayClock returns a plausible date ───────────────────────────

    #[test]
    fn system_day_clock_returns_plausible_date() {
        let date = SystemDayClock.today_utc();
        assert_eq!(date.len(), 10, "date length: {date}");
        assert!(date.starts_with("20"), "must start with 20xx: {date}");
        assert_eq!(&date[4..5], "-", "separator at 4: {date}");
        assert_eq!(&date[7..8], "-", "separator at 7: {date}");
    }

    // ── 12. YAML schema round-trip ────────────────────────────────────────────

    #[test]
    fn ledger_yaml_round_trip() {
        let tmp = TempDir::new().expect("tempdir");
        let path = ledger_path(&tmp);
        let c = clock("2026-12-26");

        record_run_cost(&path, &c, 0.42, 1111, 222, 33).expect("record");

        let ledger = load_ledger(&path).expect("load");
        assert_eq!(ledger.schema_version, 1);
        let day = ledger.days.get("2026-12-26").expect("entry");
        assert!((day.total_usd - 0.42).abs() < 1e-9);
        assert_eq!(day.input_tokens, 1111);
        assert_eq!(day.output_tokens, 222);
        assert_eq!(day.reasoning_tokens, 33);
    }
}
