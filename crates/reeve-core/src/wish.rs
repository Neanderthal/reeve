//! Wish management: creation, ID allocation, and directory scaffolding.
//!
//! The only entry point for external callers is [`create_wish`].
//! Everything in this module is pure logic + typed I/O; no stdout, no argv.
//!
//! # ID allocation
//!
//! WishIds are system-scoped and monotonically increasing (domain-model.md §11).
//! Allocation scans `wishes/` for the highest existing `W-NNNN` directory and
//! returns `max + 1`.  A directory-level `flock` guards the allocation window so
//! two concurrent `wish-new` calls cannot race to the same ID.
//!
//! # Write order
//!
//! 1. Create the directory tree.
//! 2. Write `original.md` verbatim (immutable forever after).
//! 3. Append `WishCreated` to `logs/orchestrator.jsonl` (event first).
//! 4. Write `wish.yaml` via `write_snapshot` (atomic rename).
//!
//! This follows `commit_state_change` semantics: the event is the log of record;
//! the snapshot is a recoverable projection.  A crash between steps 3 and 4
//! leaves the event ahead of the snapshot — the safe direction (ARCHITECTURE.md §12).

use std::{fs, path::Path};

use serde::{Deserialize, Serialize};

use crate::{
    CoreError,
    domain::{
        ApprovalGate, AutonomyMode, RepositoryLink, RepositoryRole, Trigger, TriggerType, Wish,
        WishId, WishKind, WishPreferences, WishPriority, WishStatus,
    },
    layout::Root,
    store::events::{Event, EventKind, append_event, write_snapshot},
};

// ── Public parameters ─────────────────────────────────────────────────────────

/// Parameters for creating a new wish.
///
/// All string fields are taken verbatim from the user; none are transformed or
/// summarised.
#[derive(Debug, Clone)]
pub struct CreateWishParams {
    /// The original idea text, stored verbatim in `original.md`.
    pub idea: String,

    /// Optional short title.  When omitted the first line of `idea` is used.
    pub title: Option<String>,

    /// `one_shot` or `standing`.  Defaults to `one_shot`.
    pub kind: WishKind,

    /// Relative importance.  Defaults to `normal`.
    pub priority: WishPriority,

    /// Optional repository to associate at creation time (confirmed, primary).
    pub repository: Option<String>,
}

// ── Public API ────────────────────────────────────────────────────────────────

/// Create a new wish under `root` and return its allocated [`WishId`].
///
/// # Steps
///
/// 1. Lock the `wishes/` directory and scan for the current highest W-NNNN.
/// 2. Allocate `max + 1` as the new ID (or W-0001 when no wishes exist yet).
/// 3. Create the wish directory tree.
/// 4. Write `original.md` verbatim.
/// 5. Append `WishCreated` to `logs/orchestrator.jsonl`.
/// 6. Write `wish.yaml` atomically.
/// 7. Release the lock.
///
/// # Errors
///
/// Returns [`CoreError::Io`] on filesystem failures and [`CoreError::Yaml`] /
/// [`CoreError::Json`] on serialization failures.
pub fn create_wish(root: &Root, params: CreateWishParams) -> Result<WishId, CoreError> {
    let wishes_dir = root.wishes_dir();
    ensure_dir(&wishes_dir)?;

    // Open the wishes directory for locking.  We hold an exclusive flock on it
    // for the entire allocation + directory-creation window so a concurrent
    // wish-new cannot observe the same max and pick the same ID.
    let lock_file = open_dir_for_lock(&wishes_dir)?;
    lock_exclusive_file(&lock_file, &wishes_dir)?;

    let id = allocate_next_id(&wishes_dir);

    // We release the lock only after we have created the wish directory, so the
    // new W-NNNN is visible to any concurrent scan before we unlock.
    let id = id?;
    let wish_dir = root.wish_dir(&id);
    let create_result = ensure_dir(&wish_dir);

    unlock_file(&lock_file, &wishes_dir)?;
    create_result?;

    // ── Create the full directory tree ────────────────────────────────────────
    ensure_dir(&root.wish_revisions_dir(&id))?;
    ensure_dir(&root.wish_conversations_dir(&id))?;
    ensure_dir(&root.wish_memory_proposals_dir(&id))?;
    ensure_dir(&root.workflows_dir(&id))?;

    // ── Write original.md verbatim ────────────────────────────────────────────
    let original_path = root.wish_original_md(&id);
    write_verbatim(&original_path, &params.idea)?;

    // ── Build the wish snapshot ───────────────────────────────────────────────
    let now = now_date_string();
    let title = derive_title(&params);
    let wish = build_wish(&id, title, &params, &now);

    // ── Ensure the orchestrator log directory exists ───────────────────────────
    ensure_dir(&root.logs_dir())?;

    // ── Append WishCreated event (event first — log of record) ────────────────
    let event = Event::new(EventKind::WishCreated {
        wish_id: id.clone(),
        title: wish.title.clone(),
    });
    let log_path = root.orchestrator_log();
    append_event(&log_path, &event)?;

    // ── Write wish.yaml atomically ────────────────────────────────────────────
    let yaml_path = root.wish_yaml(&id);
    write_snapshot(&yaml_path, &wish)?;

    Ok(id)
}

// ── ID allocation ─────────────────────────────────────────────────────────────

/// Scan `wishes_dir` for the highest `W-NNNN` subdirectory and return
/// `WishId::from_number(max + 1)`.  Returns `W-0001` when the directory is
/// empty or contains no validly-named wish directories.
fn allocate_next_id(wishes_dir: &Path) -> Result<WishId, CoreError> {
    let max = highest_existing_wish_number(wishes_dir)?;
    let next = max.saturating_add(1).max(1);
    Ok(WishId::from_number(next))
}

/// Return the highest wish number found in `wishes_dir`, or `0` when none exist.
fn highest_existing_wish_number(wishes_dir: &Path) -> Result<u32, CoreError> {
    let entries = match fs::read_dir(wishes_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(e) => {
            return Err(CoreError::Io {
                path: wishes_dir.to_owned(),
                source: e,
            });
        }
    };

    let mut max: u32 = 0;
    for entry in entries {
        let entry = entry.map_err(|e| CoreError::Io {
            path: wishes_dir.to_owned(),
            source: e,
        })?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if let Ok(id) = WishId::parse(&name_str)
            && let Ok(n) = id.number()
            && n > max
        {
            max = n;
        }
    }
    Ok(max)
}

// ── flock helpers ─────────────────────────────────────────────────────────────

fn open_dir_for_lock(dir: &Path) -> Result<std::fs::File, CoreError> {
    std::fs::File::open(dir).map_err(|e| CoreError::Io {
        path: dir.to_owned(),
        source: e,
    })
}

fn lock_exclusive_file(file: &std::fs::File, path: &Path) -> Result<(), CoreError> {
    use rustix::fd::AsFd as _;
    rustix::fs::flock(file.as_fd(), rustix::fs::FlockOperation::LockExclusive).map_err(|e| {
        CoreError::Io {
            path: path.to_owned(),
            source: std::io::Error::from_raw_os_error(e.raw_os_error()),
        }
    })
}

fn unlock_file(file: &std::fs::File, path: &Path) -> Result<(), CoreError> {
    use rustix::fd::AsFd as _;
    rustix::fs::flock(file.as_fd(), rustix::fs::FlockOperation::Unlock).map_err(|e| CoreError::Io {
        path: path.to_owned(),
        source: std::io::Error::from_raw_os_error(e.raw_os_error()),
    })
}

// ── Filesystem helpers ────────────────────────────────────────────────────────

fn ensure_dir(path: &Path) -> Result<(), CoreError> {
    fs::create_dir_all(path).map_err(|e| CoreError::Io {
        path: path.to_owned(),
        source: e,
    })
}

/// Write `content` to `path` using an atomic temp-file + rename.
fn write_verbatim(path: &Path, content: &str) -> Result<(), CoreError> {
    // Write verbatim: the content is never trimmed, normalized, or summarized.
    // Use the same atomic-write helper as write_snapshot so we never leave a
    // partial original.md on disk.
    let dir = path.parent().ok_or_else(|| CoreError::Io {
        path: path.to_owned(),
        source: std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path has no parent directory",
        ),
    })?;

    // Find a free temp name.
    for i in 0u32..1024 {
        let tmp_path = dir.join(format!(".original.md.tmp.{i}"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(mut f) => {
                use std::io::Write as _;
                f.write_all(content.as_bytes()).map_err(|e| CoreError::Io {
                    path: tmp_path.clone(),
                    source: e,
                })?;
                f.sync_all().map_err(|e| CoreError::Io {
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

// ── Domain object construction ────────────────────────────────────────────────

fn derive_title(params: &CreateWishParams) -> String {
    if let Some(ref t) = params.title
        && !t.trim().is_empty()
    {
        return t.trim().to_owned();
    }
    // Fall back to the first non-empty line of the idea text, truncated to 80
    // characters so the title stays human-readable.
    params
        .idea
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("untitled")
        .chars()
        .take(80)
        .collect()
}

fn build_wish(id: &WishId, title: String, params: &CreateWishParams, now: &str) -> Wish {
    let repository_links: Vec<RepositoryLink> = params
        .repository
        .as_ref()
        .map(|r| {
            vec![RepositoryLink {
                repository_id: r.clone(),
                role: RepositoryRole::Primary,
                decision: crate::domain::LinkDecision::Confirmed,
            }]
        })
        .unwrap_or_default();

    let trigger = match params.kind {
        WishKind::Standing => Some(Trigger {
            kind: TriggerType::Manual,
            enabled: true,
        }),
        WishKind::OneShot => None,
    };

    Wish {
        schema_version: 1,
        id: id.clone(),
        title,
        description: params.idea.clone(),
        kind: params.kind,
        status: WishStatus::Open,
        priority: params.priority,
        created_at: now.to_owned(),
        updated_at: now.to_owned(),
        constraints: Vec::new(),
        preferences: WishPreferences {
            autonomy: AutonomyMode::Semi,
            require_approval: vec![
                ApprovalGate::RepositoryCreation,
                ApprovalGate::SpecificationApproval,
                ApprovalGate::DestructiveOperations,
                ApprovalGate::ProductionDeployment,
            ],
        },
        repository_links,
        trigger,
    }
}

/// Return today's date as a `YYYY-MM-DD` string (UTC).
fn now_date_string() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};

    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();

    let days = secs / 86400;
    let (y, m, d) = days_to_ymd(days);
    format!("{y:04}-{m:02}-{d:02}")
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

// ── Replay support ────────────────────────────────────────────────────────────

/// A lightweight projection of wishes read from the orchestrator log.
///
/// Used by replay / round-trip tests to confirm that a wish created by
/// [`create_wish`] is recoverable from the event log alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WishProjection {
    /// ID of the wish.
    pub id: WishId,
    /// Title as recorded in the `WishCreated` event.
    pub title: String,
}

/// Fold a slice of events into a list of [`WishProjection`]s.
///
/// Only `WishCreated` events contribute to this projection; other events are
/// ignored.  The order of projections follows the order of events in the log.
pub fn replay_wishes(events: &[Event]) -> Vec<WishProjection> {
    events
        .iter()
        .filter_map(|ev| {
            if let EventKind::WishCreated { wish_id, title } = &ev.kind {
                Some(WishProjection {
                    id: wish_id.clone(),
                    title: title.clone(),
                })
            } else {
                None
            }
        })
        .collect()
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::events::{read_events, read_snapshot};
    use tempfile::TempDir;

    fn default_params(idea: &str) -> CreateWishParams {
        CreateWishParams {
            idea: idea.to_owned(),
            title: None,
            kind: WishKind::OneShot,
            priority: WishPriority::Normal,
            repository: None,
        }
    }

    // ── original.md is written verbatim ──────────────────────────────────────

    #[test]
    fn original_md_is_verbatim() {
        let tmp = TempDir::new().unwrap();
        let root = Root::new(tmp.path());
        let idea = "add OAuth2 login to Supportal\n\nneeds Google and GitHub providers";

        let id = create_wish(&root, default_params(idea)).expect("create_wish");

        let content = fs::read_to_string(root.wish_original_md(&id)).expect("read original.md");
        assert_eq!(
            content, idea,
            "original.md must be byte-for-byte identical to the input"
        );
    }

    // ── wish.yaml is written ──────────────────────────────────────────────────

    #[test]
    fn wish_yaml_is_written() {
        let tmp = TempDir::new().unwrap();
        let root = Root::new(tmp.path());
        let idea = "migrate Supportal to PostgreSQL";

        let id = create_wish(&root, default_params(idea)).expect("create_wish");

        let wish: Wish = read_snapshot(&root.wish_yaml(&id))
            .expect("read yaml")
            .expect("some");
        assert_eq!(wish.id, id);
        assert_eq!(wish.description, idea);
        assert_eq!(wish.status, WishStatus::Open);
        assert_eq!(wish.kind, WishKind::OneShot);
        assert_eq!(wish.schema_version, 1);
    }

    // ── exactly one WishCreated event is appended ─────────────────────────────

    #[test]
    fn exactly_one_wish_created_event() {
        let tmp = TempDir::new().unwrap();
        let root = Root::new(tmp.path());

        let id = create_wish(&root, default_params("do something")).expect("create_wish");

        let events = read_events(&root.orchestrator_log()).expect("read events");
        assert_eq!(events.len(), 1, "expected exactly one event");
        match &events[0].kind {
            EventKind::WishCreated { wish_id, .. } => {
                assert_eq!(wish_id, &id);
            }
            other => panic!("expected WishCreated, got {other:?}"),
        }
    }

    // ── W-0001 then W-0002 ───────────────────────────────────────────────────

    #[test]
    fn sequential_ids_w0001_then_w0002() {
        let tmp = TempDir::new().unwrap();
        let root = Root::new(tmp.path());

        let id1 = create_wish(&root, default_params("first wish")).expect("first");
        let id2 = create_wish(&root, default_params("second wish")).expect("second");

        assert_eq!(id1.as_str(), "W-0001");
        assert_eq!(id2.as_str(), "W-0002");
    }

    // ── gap-tolerant allocator ───────────────────────────────────────────────

    #[test]
    fn allocator_picks_max_plus_one_with_gap() {
        let tmp = TempDir::new().unwrap();
        let root = Root::new(tmp.path());

        // Pre-create W-0001 and W-0003 by hand (no W-0002).
        for n in [1u32, 3] {
            let id = WishId::from_number(n);
            fs::create_dir_all(root.wish_dir(&id)).expect("mkdir");
        }

        // The allocator must return W-0004 (max=3, next=4), not W-0002.
        let id = create_wish(&root, default_params("gap test")).expect("create");
        assert_eq!(id.as_str(), "W-0004");
    }

    // ── round-trip: create → read log → replay → wish present ────────────────

    #[test]
    fn round_trip_create_replay_confirms_wish() {
        let tmp = TempDir::new().unwrap();
        let root = Root::new(tmp.path());

        let idea = "add two-factor authentication";
        let params = CreateWishParams {
            idea: idea.to_owned(),
            title: Some("2FA for Supportal".to_owned()),
            kind: WishKind::OneShot,
            priority: WishPriority::High,
            repository: Some("supportal".to_owned()),
        };

        let id = create_wish(&root, params).expect("create_wish");

        // Replay from the orchestrator log.
        let events = read_events(&root.orchestrator_log()).expect("read events");
        let projections = replay_wishes(&events);

        assert_eq!(projections.len(), 1);
        assert_eq!(projections[0].id, id);
        assert_eq!(projections[0].title, "2FA for Supportal");

        // The wish.yaml must match the replay.
        let wish: Wish = read_snapshot(&root.wish_yaml(&id))
            .expect("read yaml")
            .expect("some");
        assert_eq!(wish.id, id);
        assert_eq!(wish.title, "2FA for Supportal");
        assert_eq!(wish.priority, WishPriority::High);
        assert_eq!(wish.repository_links.len(), 1);
        assert_eq!(wish.repository_links[0].repository_id, "supportal");
    }

    // ── title derived from first line of idea when not provided ──────────────

    #[test]
    fn title_derived_from_first_line() {
        let tmp = TempDir::new().unwrap();
        let root = Root::new(tmp.path());
        let idea = "refactor payment module\n\nmore details here";

        let id = create_wish(&root, default_params(idea)).expect("create_wish");

        let wish: Wish = read_snapshot(&root.wish_yaml(&id))
            .expect("read yaml")
            .expect("some");
        assert_eq!(wish.title, "refactor payment module");
    }

    // ── repository_links recorded when --repo is passed ──────────────────────

    #[test]
    fn repository_link_recorded() {
        let tmp = TempDir::new().unwrap();
        let root = Root::new(tmp.path());

        let params = CreateWishParams {
            idea: "implement search".to_owned(),
            title: None,
            kind: WishKind::OneShot,
            priority: WishPriority::Normal,
            repository: Some("my-repo".to_owned()),
        };

        let id = create_wish(&root, params).expect("create_wish");

        let wish: Wish = read_snapshot(&root.wish_yaml(&id))
            .expect("read yaml")
            .expect("some");
        assert_eq!(wish.repository_links.len(), 1);
        assert_eq!(wish.repository_links[0].repository_id, "my-repo");
        assert_eq!(
            wish.repository_links[0].role,
            crate::domain::RepositoryRole::Primary
        );
    }

    // ── two wishes appended to the same orchestrator log ────────────────────

    #[test]
    fn two_wishes_two_events_in_log() {
        let tmp = TempDir::new().unwrap();
        let root = Root::new(tmp.path());

        let id1 = create_wish(&root, default_params("alpha")).expect("alpha");
        let id2 = create_wish(&root, default_params("beta")).expect("beta");

        let events = read_events(&root.orchestrator_log()).expect("read events");
        assert_eq!(events.len(), 2);

        let ids: Vec<&WishId> = events
            .iter()
            .filter_map(|e| {
                if let EventKind::WishCreated { wish_id, .. } = &e.kind {
                    Some(wish_id)
                } else {
                    None
                }
            })
            .collect();

        assert_eq!(ids, vec![&id1, &id2]);
    }
}
