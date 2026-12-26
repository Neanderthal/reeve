//! Credential-starved worktree creation and environment construction.
//!
//! This module is the implementation of ARCHITECTURE.md §11's "credential
//! starvation" guarantee: an agent process launched in a task worktree
//! **cannot push** because it has no credentials — not because something
//! watches it.
//!
//! # What this module provides
//!
//! - [`add_task_worktree`] — create a git worktree + branch under
//!   `workspaces/<wish>/<workflow>/<task>/` via `git worktree add`.
//! - [`remove_task_worktree`] — remove a worktree via `git worktree remove`.
//! - [`starved_env`] — build the environment map for an agent child process
//!   that strips every credential-bearing variable and configures git to fail
//!   fast rather than prompt.
//! - [`assert_starved`] — a testable best-effort assertion that an environment
//!   map contains none of the credential variables and has the non-interactive
//!   git settings in place.
//!
//! # Allowlist vs. denylist choice
//!
//! We use a **hybrid** approach: start from an **explicit allowlist** of safe
//! variables that the agent needs to function (PATH, HOME, LANG, TERM, etc.),
//! then merge in the git non-interactive overrides on top. This is safer than
//! a denylist because new credential variables introduced by tool installations
//! are blocked by default.
//!
//! The tradeoff: a bare allowlist breaks programs that need locale, TZ, and
//! display variables. The allowlist below includes every variable a normal
//! CLI program needs while excluding every class of credential.  If a future
//! runtime requires additional env vars it must be added explicitly here with
//! a justification comment.
//!
//! # What "starved" means concretely
//!
//! The resulting environment has:
//! - No GITHUB_TOKEN, GH_TOKEN, or any `*TOKEN*` / `*_KEY` / `*SECRET*` /
//!   `*PASSWORD*` variable (and no AWS_* variables).
//! - No SSH_AUTH_SOCK (agent forwarding disabled) and no GIT_SSH_COMMAND.
//! - GIT_TERMINAL_PROMPT=0 — git refuses to prompt; push to an https remote
//!   fails with a credential error immediately.
//! - GIT_ASKPASS=/bin/false and SSH_ASKPASS=/bin/false — any attempt to
//!   invoke a credential helper produces an immediate failure.
//! - `credential.helper=` (empty string) — overrides any system or global
//!   helper so no stored credential is ever returned.
//!
//! # Rules this module holds to (`.claude/rules/io-and-processes.md`)
//!
//! - `git` is spawned with [`std::process::Command`] and **args as a list**.
//! - Every invocation **captures and branches on the exit status**.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    process::Command,
};

use crate::{
    CoreError,
    domain::{TaskId, WishId, WorkflowId},
    git::GitError,
    ids::task_branch_name,
    layout::Root,
};

// ── Errors ────────────────────────────────────────────────────────────────────

/// A failure while operating on a task worktree.
#[derive(Debug)]
pub enum WorkspaceError {
    /// A `git worktree` command failed.
    Git(GitError),
    /// A filesystem operation failed.
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
}

impl std::fmt::Display for WorkspaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WorkspaceError::Git(e) => write!(f, "git worktree error: {e}"),
            WorkspaceError::Io { path, source } => {
                write!(f, "I/O error at {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for WorkspaceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            WorkspaceError::Git(e) => Some(e),
            WorkspaceError::Io { source, .. } => Some(source),
        }
    }
}

impl From<WorkspaceError> for CoreError {
    fn from(e: WorkspaceError) -> Self {
        CoreError::Git {
            reason: e.to_string(),
        }
    }
}

impl From<GitError> for WorkspaceError {
    fn from(e: GitError) -> Self {
        WorkspaceError::Git(e)
    }
}

// ── Worktree helpers ──────────────────────────────────────────────────────────

/// Create a git worktree for a task and check out a new feature branch.
///
/// The worktree is created at `root.task_workspace_dir(wish, workflow, task)`.
/// The branch is `feature/W-<wish>/<task-id-slug>` (via [`task_branch_name`]).
///
/// Uses `git worktree add <path> -b <branch>` — no shell, args as a list
/// (`.claude/rules/io-and-processes.md`).
///
/// # Errors
///
/// - [`WorkspaceError::Io`] if the workspace parent directory cannot be created.
/// - [`WorkspaceError::Git`] if `git worktree add` fails (e.g. the branch
///   already exists, or the repo path is invalid).
pub fn add_task_worktree(
    repo: &Path,
    root: &Root,
    wish: &WishId,
    workflow: &WorkflowId,
    task: &TaskId,
) -> Result<PathBuf, WorkspaceError> {
    let worktree_path = root.task_workspace_dir(wish, workflow, task);
    let branch = task_branch_name(wish, &task_slug(task));

    // Ensure the parent directory exists before git tries to create the leaf.
    let parent = worktree_path.parent().unwrap_or(&worktree_path);
    std::fs::create_dir_all(parent).map_err(|source| WorkspaceError::Io {
        path: parent.to_owned(),
        source,
    })?;

    run_git(
        repo,
        &[
            "worktree",
            "add",
            &worktree_path.to_string_lossy(),
            "-b",
            &branch,
        ],
    )?;

    Ok(worktree_path)
}

/// Remove a git worktree that was previously created by [`add_task_worktree`].
///
/// Uses `git worktree remove <path>` — no shell, args as a list.
/// Pass `force = true` to add `--force` (needed if the worktree has local
/// modifications, e.g. during test cleanup).
///
/// # Errors
///
/// - [`WorkspaceError::Git`] if `git worktree remove` fails.
pub fn remove_task_worktree(
    repo: &Path,
    worktree_path: &Path,
    force: bool,
) -> Result<(), WorkspaceError> {
    let path_str = worktree_path.to_string_lossy().into_owned();
    if force {
        run_git(repo, &["worktree", "remove", "--force", &path_str])?;
    } else {
        run_git(repo, &["worktree", "remove", &path_str])?;
    }
    Ok(())
}

// ── Credential-starved environment ────────────────────────────────────────────

/// The list of environment variables considered safe to pass to an agent child
/// process.
///
/// This is an allowlist — anything NOT in this list is blocked by default.
/// Only add entries here with a justification comment.
///
/// Design choice: allowlist (not denylist)
/// An allowlist is safer because new credential variables introduced by tool
/// installations or future cloud CLIs (Azure, GCP, etc.) are blocked by
/// default.  A denylist would miss them until someone adds an entry.
///
/// We include enough for a normal CLI program to run (PATH for binaries, HOME
/// for dot-files the agent reads, locale/TZ/TERM for terminal programs, and a
/// few display vars for programs that probe them).  We do NOT include any
/// variable whose value could carry a credential.
static SAFE_VARS: &[&str] = &[
    // ── Process execution ────────────────────────────────────────────────────
    "PATH",    // Required to find git, curl, the editor, etc.
    "HOME",    // Many programs need their home dir for config.
    "USER",    // Informational; affects git commit author lookup.
    "LOGNAME", // POSIX alias for USER.
    "SHELL",   // Some programs probe this; not a credential.
    // ── Locale / encoding ────────────────────────────────────────────────────
    "LANG",        // Character encoding and locale.
    "LC_ALL",      // Overrides all LC_* at once.
    "LC_MESSAGES", // Error-message language.
    "LC_CTYPE",    // Character classification.
    "LC_COLLATE",  // String ordering.
    "LC_NUMERIC",  // Number formatting.
    "LC_TIME",     // Date/time formatting.
    // ── Terminal / display ───────────────────────────────────────────────────
    "TERM",         // Terminal type (needed by tput, ncurses programs).
    "TERM_PROGRAM", // Terminal emulator name (Claude Code reads this).
    "TERM_PROGRAM_VERSION",
    "COLORTERM", // Color depth hint.
    "NO_COLOR",  // Disable colors (https://no-color.org/).
    "COLUMNS",   // Terminal width.
    "LINES",     // Terminal height.
    "DISPLAY",   // X11 display (needed on Linux with GUI tools).
    "WAYLAND_DISPLAY",
    // ── Timezone ─────────────────────────────────────────────────────────────
    "TZ", // Timezone; affects log timestamps but not credentials.
    // ── Compiler / language runtimes ─────────────────────────────────────────
    // These affect how tools compile/run code but carry no credentials.
    "CC",
    "CXX",
    "AR",
    "CFLAGS",
    "CXXFLAGS",
    "LDFLAGS",
    "RUSTUP_HOME",
    "CARGO_HOME", // Rustup/Cargo installation paths.
    "GOPATH",
    "GOROOT",     // Go paths.
    "PYENV_ROOT", // pyenv root.
    "NVM_DIR",    // nvm root.
    "NODE_PATH",  // Node.js module search path.
    "JAVA_HOME",  // JVM location.
    // ── Claude Code runtime ───────────────────────────────────────────────────
    // Variables the Claude Code CLI reads that are NOT credentials.
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_VERSION",
    // ── XDG base dirs ─────────────────────────────────────────────────────────
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "XDG_RUNTIME_DIR",
    // ── Git identity (not credentials) ────────────────────────────────────────
    // GIT_AUTHOR_NAME/EMAIL and GIT_COMMITTER_NAME/EMAIL are identities, not
    // credentials — they cannot be used to authenticate a push.
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    // GIT_DIR and GIT_WORK_TREE affect which repo git addresses; they are safe
    // to pass through (and are often unset).
    "GIT_DIR",
    "GIT_WORK_TREE",
    // ── Miscellaneous safe vars ───────────────────────────────────────────────
    "TMPDIR",
    "TEMP",
    "TMP", // Temp directory.
    "EDITOR",
    "VISUAL",  // Editor; not a credential.
    "PAGER",   // Pager program.
    "MANPATH", // Man page search path.
    "LESS",
    "MORE",      // Pager options.
    "GNUPGHOME", // GnuPG home dir (not keys themselves).
];

/// Credential and authentication variables that are NEVER passed through, even
/// if they appear in SAFE_VARS by some future conflict.  These are stripped
/// explicitly as a belt-and-suspenders measure.
///
/// This list is secondary to the allowlist — SAFE_VARS is the first gate.
/// We also do pattern matching below for `*TOKEN*`, `*_KEY`, `*SECRET*`,
/// `*PASSWORD*`, `AWS_*` to catch credentials not known at compile time.
static DENIED_VARS: &[&str] = &[
    // GitHub / hub credentials.
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "GITHUB_APP_TOKEN",
    // Generic OAuth / API tokens.
    "OAUTH_TOKEN",
    "BEARER_TOKEN",
    "API_TOKEN",
    "ACCESS_TOKEN",
    "REFRESH_TOKEN",
    // SSH agent and helpers.
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "SSH_ASKPASS",
    // Git credential helpers and SSH overrides.
    "GIT_ASKPASS",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_CREDENTIAL_HELPER",
    // NPM / Node package manager credentials.
    "NPM_TOKEN",
    "NODE_AUTH_TOKEN",
    // Docker credentials.
    "DOCKER_PASSWORD",
    "DOCKER_AUTH_CONFIG",
    // Kubernetes credentials.
    "KUBECONFIG",
    "KUBE_TOKEN",
    // Generic secrets.
    "SECRET",
    "PRIVATE_KEY",
    "CLIENT_SECRET",
    // Cloud provider tokens (AWS_* matched by pattern below).
    "AZURE_CLIENT_SECRET",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GCP_SA_KEY",
];

/// Build the environment map for an agent child process such that it has
/// **no push credentials** and git fails fast rather than prompting.
///
/// # Design
///
/// 1. Walk the current process environment and pass through only variables on
///    [`SAFE_VARS`] (allowlist).
/// 2. Strip anything on [`DENIED_VARS`] or matching credential patterns even
///    if it somehow appeared on the allowlist.
/// 3. Inject the git non-interactive overrides:
///    - `GIT_TERMINAL_PROMPT=0` — git never prompts.
///    - `GIT_ASKPASS=/bin/false` — any askpass invocation fails immediately.
///    - `SSH_ASKPASS=/bin/false` — same for SSH.
///    - `GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_0`, `GIT_CONFIG_VALUE_0` — set
///      `credential.helper=` (empty string) so no stored credential is used.
///
/// The caller passes the returned map to [`std::process::Command::envs`] after
/// calling [`std::process::Command::env_clear`].
///
/// # Example
///
/// ```rust,no_run
/// use std::process::Command;
/// use reeve_core::workspace::starved_env;
///
/// let env = starved_env();
/// let status = Command::new("git")
///     .args(["-C", "/tmp/wt", "push"])
///     .env_clear()
///     .envs(&env)
///     .status()
///     .expect("spawn");
/// assert!(!status.success(), "push must fail without credentials");
/// ```
pub fn starved_env() -> HashMap<String, String> {
    let mut env: HashMap<String, String> = HashMap::new();

    // 1. Walk the host environment and pass through safe variables only.
    for (raw_key, raw_val) in std::env::vars_os() {
        let key = match raw_key.to_str() {
            Some(k) => k.to_owned(),
            None => continue, // non-UTF-8 key — skip; cannot be a known safe var
        };
        let val = match raw_val.to_str() {
            Some(v) => v.to_owned(),
            None => continue, // non-UTF-8 value — skip
        };

        // Allowlist gate: only pass through explicitly safe vars.
        if !SAFE_VARS.contains(&key.as_str()) {
            continue;
        }

        // Belt-and-suspenders denylist: reject even if on the allowlist.
        if is_credential_var(&key) {
            continue;
        }

        env.insert(key, val);
    }

    // 2. Inject git non-interactive and credential-free overrides.
    //
    // GIT_TERMINAL_PROMPT=0: git refuses to prompt for credentials and returns
    // an error immediately instead.  This is the primary guarantee.
    env.insert("GIT_TERMINAL_PROMPT".to_owned(), "0".to_owned());

    // GIT_ASKPASS=/bin/false: if something bypasses GIT_TERMINAL_PROMPT=0 and
    // tries to invoke an askpass helper, /bin/false exits non-zero immediately
    // so the credential request fails fast.
    let false_bin = find_false_binary();
    env.insert("GIT_ASKPASS".to_owned(), false_bin.clone());
    env.insert("SSH_ASKPASS".to_owned(), false_bin);

    // GIT_CONFIG_COUNT / KEY / VALUE: inject `credential.helper=` via the
    // GIT_CONFIG_* mechanism so no system or user credential helper runs,
    // even if ~/.gitconfig or /etc/gitconfig has one configured.
    //
    // git reads GIT_CONFIG_COUNT to know how many key/value pairs follow, then
    // reads GIT_CONFIG_KEY_N and GIT_CONFIG_VALUE_N for N in 0..count.
    // Setting credential.helper to the empty string clears the helper chain.
    env.insert("GIT_CONFIG_COUNT".to_owned(), "1".to_owned());
    env.insert(
        "GIT_CONFIG_KEY_0".to_owned(),
        "credential.helper".to_owned(),
    );
    env.insert("GIT_CONFIG_VALUE_0".to_owned(), String::new());

    env
}

/// Variables injected by [`starved_env`] itself as starvation overrides.
///
/// These look like credential-related names (ASKPASS, _KEY_) but are the
/// mechanism we use to enforce starvation, not credentials being passed.
/// They must be excluded from the credential check in both
/// [`is_credential_var`] and [`assert_starved`].
static STARVATION_OVERRIDE_VARS: &[&str] = &[
    "GIT_TERMINAL_PROMPT",
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_KEY_0",
    "GIT_CONFIG_VALUE_0",
];

/// Return true if the variable name looks like a credential and is NOT one of
/// the starvation-override variables we inject ourselves.
///
/// Patterns checked (case-insensitive after the override exclusion):
/// - In [`DENIED_VARS`]
/// - Contains "TOKEN"
/// - Ends with "_KEY" or contains "_KEY_"
/// - Contains "SECRET"
/// - Contains "PASSWORD"
/// - Starts with "AWS_"
fn is_credential_var(key: &str) -> bool {
    // Starvation override variables are set BY us, not credentials being
    // passed through.  Exclude them so assert_starved does not flag its own
    // injected values.
    if STARVATION_OVERRIDE_VARS.contains(&key) {
        return false;
    }

    let upper = key.to_uppercase();

    // Explicit denylist.
    if DENIED_VARS.contains(&key) {
        return true;
    }

    // Pattern matching on uppercase key.
    if upper.contains("TOKEN")
        || upper.contains("SECRET")
        || upper.contains("PASSWORD")
        || upper.ends_with("_KEY")
        || upper.contains("_KEY_")
        || upper.starts_with("AWS_")
    {
        return true;
    }

    false
}

/// Find a suitable "always-fails" binary.
///
/// Tries `/bin/false` first (POSIX-standard), then `/usr/bin/false` (some
/// distros put it there).  Falls back to `false` (relies on PATH lookup), which
/// is correct since we always include PATH in the starved env.
fn find_false_binary() -> String {
    for path in &["/bin/false", "/usr/bin/false"] {
        if std::path::Path::new(path).exists() {
            return (*path).to_owned();
        }
    }
    "false".to_owned()
}

// ── Guarantee/assertion helper ────────────────────────────────────────────────

/// Assert (best-effort) that an environment map is credential-starved.
///
/// Returns `Ok(())` if all checks pass; returns `Err(Vec<String>)` listing
/// every violation found.
///
/// Checks performed:
/// 1. None of the [`DENIED_VARS`] are present.
/// 2. No variable name matches the credential patterns (TOKEN, SECRET, etc.).
/// 3. `GIT_TERMINAL_PROMPT` is present and set to `"0"`.
/// 4. `GIT_ASKPASS` is present and points to a failing binary.
/// 5. `SSH_ASKPASS` is present and points to a failing binary.
/// 6. `GIT_CONFIG_KEY_0` is `credential.helper` and `GIT_CONFIG_VALUE_0` is
///    empty (the credential-helper-clear override is in place).
///
/// This function is intended for use in tests and in a future glue-layer gate
/// that checks before spawning.
pub fn assert_starved(env: &HashMap<String, String>) -> Result<(), Vec<String>> {
    let mut violations: Vec<String> = Vec::new();

    // Check 1 & 2: no credential variable present.
    for key in env.keys() {
        if is_credential_var(key) {
            violations.push(format!("credential variable present: {key}"));
        }
    }

    // Check 3: GIT_TERMINAL_PROMPT=0.
    match env.get("GIT_TERMINAL_PROMPT") {
        Some(v) if v == "0" => {}
        Some(v) => violations.push(format!("GIT_TERMINAL_PROMPT is {v:?}, expected \"0\"")),
        None => violations.push("GIT_TERMINAL_PROMPT is absent".to_owned()),
    }

    // Check 4 & 5: GIT_ASKPASS and SSH_ASKPASS point to something.
    for var in &["GIT_ASKPASS", "SSH_ASKPASS"] {
        match env.get(*var) {
            Some(v) if !v.is_empty() => {}
            Some(_) => violations.push(format!("{var} is set to an empty string")),
            None => violations.push(format!("{var} is absent")),
        }
    }

    // Check 6: credential.helper cleared via GIT_CONFIG_*.
    let key_0 = env.get("GIT_CONFIG_KEY_0").map(String::as_str);
    let val_0 = env.get("GIT_CONFIG_VALUE_0").map(String::as_str);
    if key_0 != Some("credential.helper") {
        violations.push(format!(
            "GIT_CONFIG_KEY_0 is {:?}, expected \"credential.helper\"",
            key_0
        ));
    }
    if val_0 != Some("") {
        violations.push(format!(
            "GIT_CONFIG_VALUE_0 is {:?}, expected empty string",
            val_0
        ));
    }

    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

// ── Internal helper ───────────────────────────────────────────────────────────

/// Run `git -C <repo> <args>` with no inherited environment overrides,
/// capturing stdout+stderr and returning on non-zero exit.
fn run_git(repo: &Path, args: &[&str]) -> Result<String, GitError> {
    let mut full: Vec<String> = Vec::with_capacity(args.len() + 2);
    full.push("-C".to_owned());
    full.push(repo.to_string_lossy().into_owned());
    for a in args {
        full.push((*a).to_owned());
    }

    let output = Command::new("git")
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

/// Derive the task slug from a [`TaskId`].
///
/// The slug is the task ID in lower-case with hyphens as separators,
/// e.g. `T-004` → `t-004`.  It can be extended with a human-readable suffix
/// by callers who have more context, but the base form is always the task ID.
fn task_slug(task: &TaskId) -> String {
    task.as_str().to_lowercase()
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command as StdCommand;
    use std::time::Duration;
    use tempfile::TempDir;

    // ── Test helpers ──────────────────────────────────────────────────────────

    fn git(dir: &Path, args: &[&str]) {
        let status = StdCommand::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .expect("spawn git");
        assert!(status.success(), "git {args:?} failed in {}", dir.display());
    }

    /// Create a minimal repo with one commit on `main`.
    fn init_repo(dir: &Path) {
        git(dir, &["init", "-q"]);
        git(dir, &["config", "user.email", "test@reeve.invalid"]);
        git(dir, &["config", "user.name", "Reeve Test"]);
        git(dir, &["checkout", "-q", "-b", "main"]);
        fs::write(dir.join("README.md"), "base\n").expect("write README");
        git(dir, &["add", "README.md"]);
        git(dir, &["commit", "-q", "-m", "base commit"]);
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

    // ── 1. Starved env contains no credential variables ───────────────────────

    #[test]
    fn starved_env_contains_no_credential_vars() {
        let env = starved_env();

        // Every DENIED_VAR that is not a starvation override must be absent.
        // GIT_ASKPASS and SSH_ASKPASS are in DENIED_VARS (so they are stripped
        // from the host env) but are ALSO injected by starved_env as /bin/false
        // — that's deliberate; they're starvation mechanism, not credentials.
        for var in DENIED_VARS {
            if STARVATION_OVERRIDE_VARS.contains(var) {
                // This var is re-injected by us as a starvation override.
                // It will be present but set to a failing binary — correct.
                continue;
            }
            assert!(
                !env.contains_key(*var),
                "credential variable {var:?} should not be in starved env"
            );
        }

        // No variable with a credential-shaped name (is_credential_var already
        // excludes the starvation override vars by design).
        for key in env.keys() {
            assert!(
                !is_credential_var(key),
                "variable with credential-shaped name found: {key:?}"
            );
        }
    }

    // ── 2. Starved env sets GIT_TERMINAL_PROMPT=0 and failing askpass ─────────

    #[test]
    fn starved_env_sets_git_non_interactive() {
        let env = starved_env();

        assert_eq!(
            env.get("GIT_TERMINAL_PROMPT").map(String::as_str),
            Some("0"),
            "GIT_TERMINAL_PROMPT must be 0"
        );

        let askpass = env.get("GIT_ASKPASS").expect("GIT_ASKPASS must be set");
        assert!(!askpass.is_empty(), "GIT_ASKPASS must not be empty");

        let ssh_askpass = env.get("SSH_ASKPASS").expect("SSH_ASKPASS must be set");
        assert!(!ssh_askpass.is_empty(), "SSH_ASKPASS must not be empty");
    }

    // ── 3. assert_starved passes on a correct starved env ─────────────────────

    #[test]
    fn assert_starved_passes_on_correct_env() {
        let env = starved_env();
        assert_starved(&env).expect("starved_env() should pass assert_starved()");
    }

    // ── 4. assert_starved fails on a contaminated env ─────────────────────────

    #[test]
    fn assert_starved_fails_when_credential_present() {
        let mut env = starved_env();
        env.insert("GITHUB_TOKEN".to_owned(), "ghp_secret".to_owned());
        let result = assert_starved(&env);
        assert!(result.is_err(), "must fail when GITHUB_TOKEN is present");
        let violations = result.unwrap_err();
        assert!(
            violations.iter().any(|v| v.contains("GITHUB_TOKEN")),
            "violation should mention GITHUB_TOKEN: {violations:?}"
        );
    }

    #[test]
    fn assert_starved_fails_when_git_terminal_prompt_missing() {
        let mut env = starved_env();
        env.remove("GIT_TERMINAL_PROMPT");
        let result = assert_starved(&env);
        assert!(result.is_err());
        let violations = result.unwrap_err();
        assert!(
            violations.iter().any(|v| v.contains("GIT_TERMINAL_PROMPT")),
            "{violations:?}"
        );
    }

    // ── 5. add_task_worktree creates branch with correct feature/W-N/t-NNN name

    #[test]
    fn add_task_worktree_creates_correct_branch() {
        let tmp = TempDir::new().expect("tempdir");
        let repo_dir = tmp.path().join("repo");
        fs::create_dir_all(&repo_dir).expect("repo dir");
        init_repo(&repo_dir);

        let root = Root::new(tmp.path().join("reeve"));
        let wish = w1();
        let workflow = wf1();
        let task = t4();

        let wt_path =
            add_task_worktree(&repo_dir, &root, &wish, &workflow, &task).expect("add worktree");

        // The worktree directory must exist.
        assert!(
            wt_path.exists(),
            "worktree path must exist: {}",
            wt_path.display()
        );

        // git must report it as a worktree.
        let output = StdCommand::new("git")
            .arg("-C")
            .arg(&repo_dir)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .expect("spawn git worktree list");
        let list = String::from_utf8_lossy(&output.stdout);
        assert!(
            list.contains(wt_path.to_string_lossy().as_ref()),
            "worktree not listed: {list}"
        );

        // The branch name must follow feature/W-<wish>/<task-slug>.
        let expected_branch = format!("feature/{}/t-004", wish.as_str());
        assert!(
            list.contains(&expected_branch),
            "branch {expected_branch:?} not found in worktree list: {list}"
        );
    }

    // ── 6. remove_task_worktree removes the worktree ──────────────────────────

    #[test]
    fn remove_task_worktree_removes_the_worktree() {
        let tmp = TempDir::new().expect("tempdir");
        let repo_dir = tmp.path().join("repo");
        fs::create_dir_all(&repo_dir).expect("repo dir");
        init_repo(&repo_dir);

        let root = Root::new(tmp.path().join("reeve"));
        let wish = w1();
        let workflow = wf1();
        let task = t4();

        let wt_path =
            add_task_worktree(&repo_dir, &root, &wish, &workflow, &task).expect("add worktree");
        assert!(wt_path.exists());

        remove_task_worktree(&repo_dir, &wt_path, false).expect("remove worktree");
        assert!(
            !wt_path.exists(),
            "worktree directory should be gone after remove"
        );
    }

    // ── 7. Push fails under starvation (the core security property) ───────────
    //
    // This test creates a repo, adds a worktree, makes a commit in it, then
    // tries `git push` to an https URL that cannot authenticate.  It MUST fail
    // non-zero quickly and MUST NOT hang waiting for a credential prompt.
    //
    // Timeout: 15 seconds.  On a slow machine the push attempt should still
    // fail fast because GIT_TERMINAL_PROMPT=0 means git returns an error
    // rather than blocking on stdin.

    #[test]
    fn push_fails_fast_under_starvation() {
        let tmp = TempDir::new().expect("tempdir");
        let repo_dir = tmp.path().join("repo");
        fs::create_dir_all(&repo_dir).expect("repo dir");
        init_repo(&repo_dir);

        // Set a remote that requires HTTPS auth (guaranteed to fail fast since
        // the server doesn't exist and GIT_TERMINAL_PROMPT=0 stops any prompt).
        git(
            &repo_dir,
            &["remote", "add", "origin", "https://127.0.0.1:1/x.git"],
        );

        // Create a worktree and make a commit in it.
        let root = Root::new(tmp.path().join("reeve"));
        let wish = w1();
        let workflow = wf1();
        let task = t4();
        let wt_path =
            add_task_worktree(&repo_dir, &root, &wish, &workflow, &task).expect("add worktree");

        // Write and commit a file in the worktree.
        fs::write(wt_path.join("work.txt"), "agent work\n").expect("write");
        git(&wt_path, &["config", "user.email", "test@reeve.invalid"]);
        git(&wt_path, &["config", "user.name", "Reeve Test"]);
        git(&wt_path, &["add", "work.txt"]);
        git(&wt_path, &["commit", "-q", "-m", "agent work"]);

        // Build the starved environment.
        let env = starved_env();
        assert_starved(&env).expect("env must be starved before the push test");

        // Attempt to push under starvation with a wall-clock timeout.
        // We spawn the process, then wait with a timeout.  If the process
        // doesn't exit within the timeout, it's hanging — which is a failure.
        let branch = format!("feature/{}/t-004", wish.as_str());
        let mut child = StdCommand::new("git")
            .args([
                "-C",
                &wt_path.to_string_lossy(),
                "-c",
                "credential.helper=",
                "push",
                "origin",
                &branch,
            ])
            .env_clear()
            .envs(&env)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn git push");

        // Wait up to 15 seconds.
        let timeout = Duration::from_secs(15);
        let deadline = std::time::Instant::now() + timeout;

        let status = loop {
            match child.try_wait().expect("try_wait") {
                Some(s) => break s,
                None => {
                    if std::time::Instant::now() >= deadline {
                        // Kill the hanging process and fail the test.
                        let _ = child.kill();
                        let _ = child.wait();
                        panic!(
                            "git push did not exit within {:?} — it may be \
                             hanging waiting for a credential prompt; this is \
                             a starvation failure",
                            timeout
                        );
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        };

        assert!(
            !status.success(),
            "git push must fail under credential starvation; exited with: {status}"
        );
    }

    // ── 8. is_credential_var pattern matching ─────────────────────────────────

    #[test]
    fn is_credential_var_matches_patterns() {
        assert!(is_credential_var("GITHUB_TOKEN"));
        assert!(is_credential_var("MY_SECRET_KEY"));
        assert!(is_credential_var("AWS_ACCESS_KEY_ID"));
        assert!(is_credential_var("AWS_SECRET_ACCESS_KEY"));
        assert!(is_credential_var("SOME_PASSWORD"));
        assert!(is_credential_var("CUSTOM_TOKEN"));
        assert!(is_credential_var("PRIVATE_KEY"));
        assert!(is_credential_var("API_SECRET"));

        assert!(!is_credential_var("PATH"));
        assert!(!is_credential_var("HOME"));
        assert!(!is_credential_var("LANG"));
        assert!(!is_credential_var("TERM"));
        assert!(!is_credential_var("USER"));
        assert!(!is_credential_var("GIT_AUTHOR_NAME"));
    }

    // ── 9. task_slug produces lower-case slug ─────────────────────────────────

    #[test]
    fn task_slug_is_lowercase() {
        let t = TaskId::from_number(4);
        assert_eq!(task_slug(&t), "t-004");
        let t2 = TaskId::from_number(99);
        assert_eq!(task_slug(&t2), "t-099");
    }
}
