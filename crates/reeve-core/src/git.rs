//! A thin, typed wrapper over the `git` binary.
//!
//! Git history is durable state: the commits an agent makes are the record of
//! what it changed (ARCHITECTURE.md §12). This module is how the reconcile
//! engine ([`crate::reconcile`]) reads that record — commit SHAs and subjects,
//! changed files, and the current `HEAD`.
//!
//! # Rules this module holds to (`.claude/rules/io-and-processes.md`)
//!
//! - `git` is spawned with [`std::process::Command`] and **arguments passed as
//!   a list** — never `sh -c "<interpolated>"`. A branch name or ref that
//!   happened to contain shell metacharacters can never be interpreted by a
//!   shell, because there is no shell.
//! - Every invocation **captures and branches on the exit status**. A non-zero
//!   exit from `git` is a typed [`GitError`], never ignored.
//! - Output is parsed from **stable plumbing / `--format`** flags, not from
//!   human-facing porcelain. We ask for exactly the fields we need (a `NUL`- or
//!   newline-delimited machine format) and parse those.
//!
//! The entry points are methods on [`Git`], a handle bound to one worktree
//! directory.

use std::{
    path::{Path, PathBuf},
    process::Command,
};

use serde::{Deserialize, Serialize};

use crate::CoreError;

// ── Errors ─────────────────────────────────────────────────────────────────

/// A failure while invoking or interpreting `git`.
///
/// Converts into [`CoreError`] so callers can use the crate-wide error type;
/// the richer variants are preserved in the message.
#[derive(Debug)]
pub enum GitError {
    /// The `git` process could not be spawned at all (binary missing,
    /// permission denied, …).
    Spawn {
        /// The argument vector we tried to run (for diagnostics).
        args: Vec<String>,
        /// The underlying OS error.
        source: std::io::Error,
    },
    /// `git` ran but exited non-zero. Carries the captured streams so the
    /// caller can see why.
    NonZeroExit {
        /// The argument vector that was run.
        args: Vec<String>,
        /// The exit code, or `None` if the process was terminated by a signal.
        code: Option<i32>,
        /// Captured standard error (trimmed).
        stderr: String,
    },
    /// `git` exited zero but its output could not be parsed into the expected
    /// shape.
    Parse {
        /// What we were trying to parse.
        context: String,
        /// The offending output line / fragment.
        detail: String,
    },
}

impl std::fmt::Display for GitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GitError::Spawn { args, source } => {
                write!(f, "failed to spawn `git {}`: {source}", args.join(" "))
            }
            GitError::NonZeroExit { args, code, stderr } => {
                let code = code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "signal".to_owned());
                write!(
                    f,
                    "`git {}` exited with status {code}: {stderr}",
                    args.join(" ")
                )
            }
            GitError::Parse { context, detail } => {
                write!(f, "could not parse git {context}: {detail}")
            }
        }
    }
}

impl std::error::Error for GitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            GitError::Spawn { source, .. } => Some(source),
            _ => None,
        }
    }
}

impl From<GitError> for CoreError {
    fn from(e: GitError) -> Self {
        CoreError::Git {
            reason: e.to_string(),
        }
    }
}

// ── Typed results ────────────────────────────────────────────────────────────

/// One commit, as read from `git log`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Commit {
    /// The full 40-character commit SHA.
    pub sha: String,
    /// The commit subject (first line of the message).
    pub subject: String,
}

/// How a path changed between two trees, per `git diff --name-status`.
///
/// We only model the statuses that appear with the plain two-point diff we
/// run: added, modified, deleted. Renames and copies are decomposed by asking
/// git not to detect them (`--no-renames`), so a rename surfaces as a delete
/// plus an add — which is exactly what the reconcile engine wants to report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeStatus {
    /// File added (`A`).
    Added,
    /// File modified (`M`).
    Modified,
    /// File deleted (`D`).
    Deleted,
}

impl ChangeStatus {
    /// The single-letter git status code.
    pub fn code(self) -> char {
        match self {
            ChangeStatus::Added => 'A',
            ChangeStatus::Modified => 'M',
            ChangeStatus::Deleted => 'D',
        }
    }
}

/// One changed path and how it changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangedFile {
    /// The repository-relative path.
    pub path: String,
    /// Added / modified / deleted.
    pub status: ChangeStatus,
}

// ── Git handle ─────────────────────────────────────────────────────────────

/// A handle to the `git` binary bound to one worktree directory.
///
/// Every method runs `git -C <worktree> …`, so the handle does not depend on
/// the process's current directory.
#[derive(Debug, Clone)]
pub struct Git {
    worktree: PathBuf,
}

impl Git {
    /// Bind a handle to the given worktree directory.
    ///
    /// No I/O happens here; the directory is only touched when a method runs.
    pub fn new(worktree: impl Into<PathBuf>) -> Self {
        Self {
            worktree: worktree.into(),
        }
    }

    /// The worktree this handle operates in.
    pub fn worktree(&self) -> &Path {
        &self.worktree
    }

    /// Run `git` with the given argument list in this worktree, returning the
    /// captured stdout on success.
    ///
    /// `-C <worktree>` is prepended, so the caller passes only the subcommand
    /// and its flags. A non-zero exit is a [`GitError::NonZeroExit`].
    fn run(&self, args: &[&str]) -> Result<String, GitError> {
        // Build the full argument vector: always pin the working tree with
        // `-C`, never rely on the process cwd, never go through a shell.
        let mut full: Vec<String> = Vec::with_capacity(args.len() + 2);
        full.push("-C".to_owned());
        full.push(self.worktree.to_string_lossy().into_owned());
        for a in args {
            full.push((*a).to_owned());
        }

        let output =
            Command::new("git")
                .args(&full)
                .output()
                .map_err(|source| GitError::Spawn {
                    args: full.clone(),
                    source,
                })?;

        if !output.status.success() {
            return Err(GitError::NonZeroExit {
                args: full,
                code: output.status.code(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }

        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    /// Return the current `HEAD` commit SHA (full 40 characters).
    ///
    /// Uses the plumbing command `git rev-parse HEAD`.
    pub fn head_sha(&self) -> Result<String, GitError> {
        let out = self.run(&["rev-parse", "HEAD"])?;
        let sha = out.trim();
        if sha.is_empty() {
            return Err(GitError::Parse {
                context: "rev-parse HEAD".to_owned(),
                detail: "empty output".to_owned(),
            });
        }
        Ok(sha.to_owned())
    }

    /// List the commits reachable from `HEAD` but not from `base_ref`, newest
    /// first — i.e. the commits a run made on top of where it started.
    ///
    /// Uses `git log <base_ref>..HEAD --format=%H%x1f%s`: the SHA and subject
    /// separated by an ASCII unit separator (`0x1f`), one commit per line, so a
    /// subject containing spaces or other punctuation parses unambiguously.
    ///
    /// An empty range (no new commits) returns an empty vector, not an error.
    pub fn commits_since(&self, base_ref: &str) -> Result<Vec<Commit>, GitError> {
        let range = format!("{base_ref}..HEAD");
        // 0x1f is the ASCII unit separator; it cannot appear in a SHA and is
        // vanishingly unlikely in a subject line, so it is a safe delimiter.
        let out = self.run(&["log", &range, "--format=%H%x1f%s"])?;

        let mut commits = Vec::new();
        for line in out.lines() {
            if line.is_empty() {
                continue;
            }
            let mut parts = line.splitn(2, '\u{1f}');
            let sha = parts.next().unwrap_or_default();
            let subject = parts.next().unwrap_or_default();
            if sha.is_empty() {
                return Err(GitError::Parse {
                    context: "log line".to_owned(),
                    detail: line.to_owned(),
                });
            }
            commits.push(Commit {
                sha: sha.to_owned(),
                subject: subject.to_owned(),
            });
        }
        Ok(commits)
    }

    /// List the files that changed between `base_ref` and `HEAD`, with their
    /// add/modify/delete status.
    ///
    /// Uses `git diff --name-status --no-renames -z <base_ref> HEAD`. The `-z`
    /// flag makes the output `NUL`-delimited, so paths containing spaces or
    /// newlines are handled correctly. `--no-renames` decomposes a rename into
    /// a delete and an add, which is what the reconcile engine surfaces.
    pub fn changed_files(&self, base_ref: &str) -> Result<Vec<ChangedFile>, GitError> {
        let out = self.run(&[
            "diff",
            "--name-status",
            "--no-renames",
            "-z",
            base_ref,
            "HEAD",
        ])?;
        parse_name_status_z(&out)
    }

    /// Report whether the worktree has uncommitted changes (staged or
    /// unstaged, including untracked files).
    ///
    /// Uses `git status --porcelain`: any output means the tree is dirty.
    /// The porcelain format is a stable, machine-readable interface (its v1
    /// layout is explicitly documented as script-safe), so reading it here does
    /// not violate the "no scraping" rule — we only test it for emptiness.
    pub fn is_dirty(&self) -> Result<bool, GitError> {
        let out = self.run(&["status", "--porcelain"])?;
        Ok(!out.trim().is_empty())
    }
}

/// Parse the `NUL`-delimited output of `git diff --name-status -z`.
///
/// The stream alternates status token and path: `A\0path\0M\0path\0…`. With
/// `--no-renames` no status carries a second path, so the parse is a simple
/// pairwise walk.
fn parse_name_status_z(out: &str) -> Result<Vec<ChangedFile>, GitError> {
    let mut fields = out.split('\u{0}').filter(|s| !s.is_empty());
    let mut changed = Vec::new();

    while let Some(status_tok) = fields.next() {
        let path = fields.next().ok_or_else(|| GitError::Parse {
            context: "diff --name-status".to_owned(),
            detail: format!("status {status_tok:?} has no path"),
        })?;

        // The status token's first byte is the code; `--no-renames` means it is
        // exactly one of A/M/D for our two-point diff, but T (type change) and
        // others can appear. We map the three we model and reject the rest
        // explicitly rather than silently dropping them.
        let code = status_tok.chars().next().ok_or_else(|| GitError::Parse {
            context: "diff --name-status".to_owned(),
            detail: "empty status token".to_owned(),
        })?;
        let status = match code {
            'A' => ChangeStatus::Added,
            'M' => ChangeStatus::Modified,
            'D' => ChangeStatus::Deleted,
            // A type-change (e.g. file → symlink) still means the content at
            // that path differs; treat it as a modification rather than failing.
            'T' => ChangeStatus::Modified,
            other => {
                return Err(GitError::Parse {
                    context: "diff --name-status".to_owned(),
                    detail: format!("unexpected status code {other:?} for path {path:?}"),
                });
            }
        };

        changed.push(ChangedFile {
            path: path.to_owned(),
            status,
        });
    }

    Ok(changed)
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;
    use tempfile::TempDir;

    /// Run `git` in `dir` with the given args, failing the test on error.
    /// Used only to *set up* repositories; the code under test uses [`Git`].
    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("spawn git for test setup");
        assert!(
            status.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
    }

    /// Create an initialised repo with a throwaway identity and one commit.
    /// Returns the tempdir and the base commit SHA.
    fn init_repo() -> (TempDir, String) {
        let dir = TempDir::new().expect("tempdir");
        let p = dir.path();
        git(p, &["init", "-q"]);
        git(p, &["config", "user.email", "test@reeve.invalid"]);
        git(p, &["config", "user.name", "Reeve Test"]);
        // A deterministic default branch name, so tests do not depend on the
        // host's init.defaultBranch config.
        git(p, &["checkout", "-q", "-b", "main"]);
        fs::write(p.join("README.md"), "base\n").expect("write README");
        git(p, &["add", "README.md"]);
        git(p, &["commit", "-q", "-m", "base commit"]);

        let base = Git::new(p).head_sha().expect("base sha");
        (dir, base)
    }

    #[test]
    fn head_sha_is_full_length() {
        let (dir, base) = init_repo();
        let g = Git::new(dir.path());
        let sha = g.head_sha().expect("head sha");
        assert_eq!(sha, base);
        assert_eq!(sha.len(), 40, "expected a full 40-char sha: {sha}");
        assert!(sha.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn commits_since_lists_new_commits_newest_first() {
        let (dir, base) = init_repo();
        let p = dir.path();

        fs::write(p.join("a.txt"), "one\n").expect("write");
        git(p, &["add", "a.txt"]);
        git(p, &["commit", "-q", "-m", "add a with spaces in subject"]);

        fs::write(p.join("b.txt"), "two\n").expect("write");
        git(p, &["add", "b.txt"]);
        git(p, &["commit", "-q", "-m", "add b"]);

        let g = Git::new(p);
        let commits = g.commits_since(&base).expect("commits");
        assert_eq!(commits.len(), 2, "two commits since base");
        // Newest first.
        assert_eq!(commits[0].subject, "add b");
        assert_eq!(commits[1].subject, "add a with spaces in subject");
        for c in &commits {
            assert_eq!(c.sha.len(), 40);
        }
    }

    #[test]
    fn commits_since_empty_range_is_empty() {
        let (dir, base) = init_repo();
        let g = Git::new(dir.path());
        let commits = g.commits_since(&base).expect("commits");
        assert!(commits.is_empty(), "no new commits since HEAD itself");
    }

    #[test]
    fn changed_files_reports_a_m_d() {
        let (dir, base) = init_repo();
        let p = dir.path();

        // Added file.
        fs::write(p.join("added.txt"), "new\n").expect("write");
        // Modified the base README.
        fs::write(p.join("README.md"), "base modified\n").expect("write");
        // Delete a file that existed at base — first add one at base? README is
        // the only base file; delete it by replacing content is a modify, so to
        // test delete we add a tracked file, commit it on base... instead stage
        // a delete of README and an add of added.txt in one commit.
        git(p, &["add", "-A"]);
        git(p, &["commit", "-q", "-m", "add and modify"]);

        // Now delete README in a second commit.
        git(p, &["rm", "-q", "README.md"]);
        git(p, &["commit", "-q", "-m", "delete readme"]);

        let g = Git::new(p);
        let mut changed = g.changed_files(&base).expect("changed files");
        changed.sort_by(|a, b| a.path.cmp(&b.path));

        assert_eq!(changed.len(), 2, "added.txt added, README.md deleted");
        assert_eq!(
            changed[0],
            ChangedFile {
                path: "README.md".to_owned(),
                status: ChangeStatus::Deleted,
            }
        );
        assert_eq!(
            changed[1],
            ChangedFile {
                path: "added.txt".to_owned(),
                status: ChangeStatus::Added,
            }
        );
    }

    #[test]
    fn changed_files_detects_modification() {
        let (dir, base) = init_repo();
        let p = dir.path();
        fs::write(p.join("README.md"), "changed\n").expect("write");
        git(p, &["add", "-A"]);
        git(p, &["commit", "-q", "-m", "modify readme"]);

        let g = Git::new(p);
        let changed = g.changed_files(&base).expect("changed");
        assert_eq!(
            changed,
            vec![ChangedFile {
                path: "README.md".to_owned(),
                status: ChangeStatus::Modified,
            }]
        );
    }

    #[test]
    fn is_dirty_true_with_uncommitted_changes() {
        let (dir, _base) = init_repo();
        let p = dir.path();
        let g = Git::new(p);

        assert!(!g.is_dirty().expect("clean after commit"));

        // Uncommitted modification.
        fs::write(p.join("README.md"), "dirty\n").expect("write");
        assert!(g.is_dirty().expect("dirty with modification"));
    }

    #[test]
    fn is_dirty_detects_untracked() {
        let (dir, _base) = init_repo();
        let p = dir.path();
        let g = Git::new(p);
        fs::write(p.join("untracked.txt"), "x\n").expect("write");
        assert!(g.is_dirty().expect("dirty with untracked file"));
    }

    #[test]
    fn non_zero_exit_is_typed_error_not_panic() {
        let (dir, _base) = init_repo();
        let g = Git::new(dir.path());
        // A bogus ref makes `git log <bad>..HEAD` fail with a non-zero exit.
        let err = g
            .commits_since("no-such-ref-exists")
            .expect_err("bad ref must error");
        match err {
            GitError::NonZeroExit { code, .. } => {
                assert_ne!(code, Some(0), "expected a non-zero exit code");
            }
            other => panic!("expected NonZeroExit, got: {other:?}"),
        }
    }

    #[test]
    fn spawn_failure_on_nonexistent_worktree() {
        // Pointing at a path that does not exist: git -C <missing> fails to
        // start in that dir and exits non-zero (handled error, no panic).
        let g = Git::new("/nonexistent/reeve/worktree/path");
        let err = g.head_sha().expect_err("missing worktree must error");
        // Either spawn (if git itself is absent) or a non-zero exit; both are
        // typed, neither panics.
        match err {
            GitError::NonZeroExit { .. } | GitError::Spawn { .. } => {}
            other => panic!("expected a typed git error, got: {other:?}"),
        }
    }
}
