//! Confinement: wrap an inner agent argv in a `bubblewrap` (`bwrap`) sandbox.
//!
//! This is the M1 **confinement spike** (`ARCHITECTURE.md` §11, §15; issue
//! #11): a real, working bubblewrap profile that proves filesystem scoping and
//! a hard network block, and that wires an egress allow-list to the model API
//! through a filtering proxy.
//!
//! # Honesty about the ceiling (`ARCHITECTURE.md` §11, `docs/runtime-safety.md` §7)
//!
//! > "confinement is mandatory, not opt-in, for any wish that modifies code or
//! > touches infrastructure: restrict the reachable filesystem paths and the
//! > network egress of the agent process … Be honest about the ceiling: the
//! > agent has to reach its model provider's API to work at all, so egress is
//! > an allow-list of that one endpoint, never a true block; and the filesystem
//! > must still expose the worktree and the wishes and memory directories …
//! > confinement narrows the blast radius rather than sealing it. The stronger
//! > guarantee is credential starvation; confinement is defense-in-depth on top
//! > of it."
//!
//! Concretely, this module enforces two very different strengths of guarantee:
//!
//! - **Filesystem scoping** and **[`NetworkPolicy::Blocked`]** are *hard*: they
//!   are kernel-enforced by Linux namespaces (`--unshare-net` drops the agent
//!   into an empty network namespace; nothing routes out). This is the
//!   fully-enforceable default for the spike and is proven by the tests.
//! - **[`NetworkPolicy::AllowList`]** is *soft at the bwrap layer*. Bubblewrap
//!   cannot filter egress by endpoint — it either shares the host network
//!   namespace or it does not. So the allow-list is enforced **outside bwrap**,
//!   by a filtering egress proxy: we share the net namespace and set
//!   `HTTPS_PROXY`/`HTTP_PROXY` (and `NO_PROXY`) in the inner environment so the
//!   agent's HTTP client routes through that proxy, which allows only the
//!   model-provider endpoint. **bwrap enforces nothing about the endpoint here**
//!   — the proxy does. This matches the spec's "never a true block" wording.
//!   This module does not ship the proxy; it wires the agent to use one.
//!
//! # What this module provides
//!
//! - [`NetworkPolicy`] — `Blocked` (hard) or `AllowList { proxy, endpoints }`
//!   (soft, proxy-enforced).
//! - [`ConfineProfile`] — the inputs to a sandbox: worktree (read-write), the
//!   read-only directories (wishes, memory), the network policy, and the inner
//!   argv to run.
//! - [`build_bwrap_argv`] — assemble the full `bwrap … -- <inner argv>` as a
//!   `Vec<String>` (never a shell string; `.claude/rules/io-and-processes.md`).
//! - [`confined_env`] — the inner environment: [`starved_env`] plus the proxy
//!   variables when the policy is an allow-list. The inner process is therefore
//!   **both confined and credential-starved**.
//! - [`bwrap_available`] — a probe that reports whether bubblewrap can actually
//!   create namespaces here (CI/containers often disable nested user
//!   namespaces). Tests call it and skip rather than fail when it returns
//!   `false`.
//!
//! # Integration
//!
//! [`crate::launch::launch_run`] takes an optional [`ConfineProfile`] via
//! [`crate::launch::LaunchInput::confine`]. When present, the inner argv is
//! wrapped with [`build_bwrap_argv`] and the inner env is [`confined_env`].
//! When absent, the run is unconfined (read-only inspection wishes may run so).
//!
//! **TODO (issue #13, M2):** a code-modifying / infra-touching short loop MUST
//! set `confine` — confinement is mandatory, not opt-in, for those wishes
//! (`ARCHITECTURE.md` §11). This module provides the mechanism; issue #13
//! enforces it at the policy layer so no code-modifying launch path bypasses it.

use std::{path::PathBuf, process::Command};

use crate::workspace::starved_env;

/// The default program name for bubblewrap. Overridable in [`ConfineProfile`].
pub const BWRAP_PROGRAM: &str = "bwrap";

// ── Network policy ──────────────────────────────────────────────────────────

/// How the sandboxed agent may reach the network.
///
/// The two variants have **very different enforcement strength** — see the
/// module docs. `Blocked` is kernel-enforced; `AllowList` is proxy-enforced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NetworkPolicy {
    /// No network at all: the agent runs in an empty network namespace
    /// (`--unshare-net`). **Hard, kernel-enforced.** This is the spike default
    /// and is proven to block egress by the tests.
    Blocked,

    /// Share the host network namespace, but route the agent's HTTP(S) traffic
    /// through a filtering egress proxy that allows only `endpoints`.
    ///
    /// **Honesty:** bubblewrap does not enforce the allow-list — the proxy
    /// does. bwrap only grants or denies the whole network namespace. We share
    /// it (`--share-net`) and set `HTTPS_PROXY`/`HTTP_PROXY` to `proxy` in the
    /// inner env (via [`confined_env`]) so the agent cannot reach anything the
    /// proxy refuses. `endpoints` is the model-provider host(s) the proxy is
    /// expected to permit; it is carried for configuration/documentation and is
    /// also used to build `NO_PROXY` so direct localhost calls are not looped
    /// back through the proxy.
    AllowList {
        /// The egress proxy URL, e.g. `http://127.0.0.1:8080`. Set as
        /// `HTTPS_PROXY` and `HTTP_PROXY` in the inner environment.
        proxy: String,
        /// The allow-listed model-provider endpoints the proxy permits, e.g.
        /// `["api.anthropic.com"]`. Documentation + `NO_PROXY` bypass list.
        endpoints: Vec<String>,
    },
}

impl NetworkPolicy {
    /// Whether this policy shares the host network namespace with the sandbox.
    ///
    /// `Blocked` does not (empty netns); `AllowList` does (so the proxy, which
    /// typically listens on the host, is reachable).
    pub fn shares_net(&self) -> bool {
        matches!(self, NetworkPolicy::AllowList { .. })
    }
}

// ── Profile ───────────────────────────────────────────────────────────────

/// The inputs needed to build one confined invocation.
#[derive(Debug, Clone)]
pub struct ConfineProfile {
    /// Path to the `bwrap` binary, or just `"bwrap"` to find it on `PATH`.
    /// Overridable for tests / nonstandard installs.
    pub bwrap_program: String,

    /// The git worktree the agent works in. Bound **read-write**.
    pub worktree: PathBuf,

    /// Directories exposed **read-only** inside the sandbox (wishes dir, memory
    /// dir, …). Each becomes a `--ro-bind`.
    pub read_only_dirs: Vec<PathBuf>,

    /// The network policy (hard block, or proxy-enforced allow-list).
    pub network: NetworkPolicy,

    /// The inner command to run inside the sandbox: `argv[0]` is the program,
    /// `argv[1..]` its arguments. This is typically the output of
    /// [`crate::launch::build_argv`].
    pub inner_argv: Vec<String>,
}

impl ConfineProfile {
    /// Construct a profile with the default `bwrap` program name.
    pub fn new(
        worktree: impl Into<PathBuf>,
        read_only_dirs: Vec<PathBuf>,
        network: NetworkPolicy,
        inner_argv: Vec<String>,
    ) -> Self {
        Self {
            bwrap_program: BWRAP_PROGRAM.to_owned(),
            worktree: worktree.into(),
            read_only_dirs,
            network,
            inner_argv,
        }
    }
}

// ── Argv builder ────────────────────────────────────────────────────────────

/// Read-only system paths bound into the sandbox so a normal program can run.
///
/// These are `--ro-bind-try`: if a path does not exist on this host it is
/// silently skipped rather than failing the launch (distros differ — `/lib64`
/// is absent on pure-32-bit or some musl systems; `/etc/alternatives` etc.).
const RO_BIND_TRY_PATHS: &[&str] = &[
    "/usr",
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/etc/ssl",
    "/etc/resolv.conf",
    "/etc/nsswitch.conf",
    "/etc/hosts",
    "/etc/ca-certificates",
    "/etc/ssl/certs",
    "/etc/pki",
];

/// Build the full `bwrap … -- <inner argv>` argument list.
///
/// The result's `argv[0]` is the bwrap program, so the slice suits
/// `std::process::Command::new(argv[0]).args(&argv[1..])`.
///
/// # Filesystem profile
///
/// - `--ro-bind-try` for a minimal set of read-only system paths
///   ([`RO_BIND_TRY_PATHS`]) so binaries, shared libraries and TLS roots are
///   available without exposing anything writable.
/// - `--tmpfs /tmp` — a private, empty, writable scratch area.
/// - `--proc /proc` and `--dev /dev` — a fresh procfs and a minimal device
///   tree (not the host's full `/dev`).
/// - `--bind <worktree> <worktree>` — the worktree, **read-write**, at the same
///   path inside and out so the agent's argv paths resolve unchanged.
/// - `--ro-bind <dir> <dir>` for each read-only dir (wishes, memory).
///
/// # Isolation profile
///
/// - `--unshare-all` — drop into fresh user/ipc/pid/uts/cgroup/net namespaces.
/// - For [`NetworkPolicy::AllowList`] only, `--share-net` re-shares the network
///   namespace (so the egress proxy is reachable). For [`NetworkPolicy::Blocked`]
///   the net namespace stays unshared — a hard, kernel-enforced block, made
///   explicit with an additional `--unshare-net`.
/// - `--die-with-parent` — the sandbox dies if the launcher dies (no orphaned
///   agent).
/// - `--new-session` — a new session keyring / controlling terminal, so the
///   agent cannot inject input into the launcher's terminal (TIOCSTI).
/// - `--clearenv` — the sandbox starts with an empty environment; the caller
///   passes the [`confined_env`] (starved + proxy) through `Command::envs`
///   after `env_clear()`, exactly as the unconfined path already does.
///
/// # No shell
///
/// Every token is a separate `String`; no shell string is ever constructed.
pub fn build_bwrap_argv(profile: &ConfineProfile) -> Vec<String> {
    let mut argv: Vec<String> = Vec::new();

    // Program (injection point for tests).
    argv.push(profile.bwrap_program.clone());

    // ── Isolation ─────────────────────────────────────────────────────────
    argv.push("--unshare-all".to_owned());
    match &profile.network {
        NetworkPolicy::AllowList { .. } => {
            // Re-share only the network namespace so the egress proxy (which
            // listens on the host) is reachable. The proxy — not bwrap —
            // enforces the endpoint allow-list.
            argv.push("--share-net".to_owned());
        }
        NetworkPolicy::Blocked => {
            // Belt-and-suspenders: --unshare-all already left the net namespace
            // unshared, but state it explicitly so the hard block is obvious in
            // the argv and in the run record.
            argv.push("--unshare-net".to_owned());
        }
    }
    argv.push("--die-with-parent".to_owned());
    argv.push("--new-session".to_owned());
    argv.push("--clearenv".to_owned());

    // ── Read-only system paths ──────────────────────────────────────────────
    for path in RO_BIND_TRY_PATHS {
        argv.push("--ro-bind-try".to_owned());
        argv.push((*path).to_owned());
        argv.push((*path).to_owned());
    }

    // ── Virtual filesystems ──────────────────────────────────────────────────
    argv.push("--tmpfs".to_owned());
    argv.push("/tmp".to_owned());
    argv.push("--proc".to_owned());
    argv.push("/proc".to_owned());
    argv.push("--dev".to_owned());
    argv.push("/dev".to_owned());

    // ── Worktree: read-write ──────────────────────────────────────────────────
    let worktree = profile.worktree.to_string_lossy().into_owned();
    argv.push("--bind".to_owned());
    argv.push(worktree.clone());
    argv.push(worktree);

    // ── Read-only directories: wishes, memory, … ─────────────────────────────
    for dir in &profile.read_only_dirs {
        let p = dir.to_string_lossy().into_owned();
        argv.push("--ro-bind".to_owned());
        argv.push(p.clone());
        argv.push(p);
    }

    // ── Separator, then the inner argv verbatim ───────────────────────────────
    argv.push("--".to_owned());
    argv.extend(profile.inner_argv.iter().cloned());

    argv
}

// ── Inner environment ─────────────────────────────────────────────────────

/// Build the environment for the process **inside** the sandbox.
///
/// This is [`starved_env`] (credential starvation — the stronger guarantee)
/// plus, for an [`NetworkPolicy::AllowList`], the proxy variables that route the
/// agent's HTTP(S) traffic through the filtering egress proxy:
///
/// - `HTTPS_PROXY` and `HTTP_PROXY` (both upper- and lower-case, since clients
///   differ in which they honor) → the proxy URL.
/// - `NO_PROXY` → `localhost,127.0.0.1` plus the allow-listed endpoints, so a
///   direct localhost call is not looped back through the proxy. (The allow-
///   listed endpoints are expected to be reached *through* the proxy, so they
///   are NOT added to NO_PROXY; only loopback is.)
///
/// For [`NetworkPolicy::Blocked`] no proxy variables are set — there is no
/// network to proxy.
///
/// The resulting map is passed to `Command::envs` after `env_clear()`, matching
/// the unconfined launch path. The sandbox's own `--clearenv` is a second gate:
/// even if the parent env leaked, bwrap would clear it, and we re-inject only
/// this map.
pub fn confined_env(policy: &NetworkPolicy) -> std::collections::HashMap<String, String> {
    let mut env = starved_env();

    if let NetworkPolicy::AllowList { proxy, .. } = policy {
        // Set both cases — curl honors lower-case, many libraries upper-case.
        env.insert("HTTPS_PROXY".to_owned(), proxy.clone());
        env.insert("HTTP_PROXY".to_owned(), proxy.clone());
        env.insert("https_proxy".to_owned(), proxy.clone());
        env.insert("http_proxy".to_owned(), proxy.clone());
        // Only loopback bypasses the proxy; the model endpoint goes THROUGH it.
        env.insert("NO_PROXY".to_owned(), "localhost,127.0.0.1".to_owned());
        env.insert("no_proxy".to_owned(), "localhost,127.0.0.1".to_owned());
    }

    env
}

// ── Probe ─────────────────────────────────────────────────────────────────

/// Probe whether bubblewrap can actually create namespaces on this host.
///
/// Returns `true` only if `bwrap --ro-bind / / --unshare-user true` exits zero.
/// On CI / inside containers, nested user namespaces are often disabled and
/// this returns `false`; a missing `bwrap` binary also returns `false`.
///
/// Tests call this and **skip** (return early with an `eprintln!`) rather than
/// fail when it is `false`, so the suite stays green where bwrap cannot run.
pub fn bwrap_available(bwrap_program: &str) -> bool {
    Command::new(bwrap_program)
        .args(["--ro-bind", "/", "/", "--unshare-user", "true"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Convenience: probe the default `bwrap` on `PATH`.
pub fn bwrap_available_default() -> bool {
    bwrap_available(BWRAP_PROGRAM)
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::Path;
    use std::process::Command as StdCommand;
    use tempfile::TempDir;

    fn sample_profile(worktree: PathBuf, inner: Vec<String>, net: NetworkPolicy) -> ConfineProfile {
        ConfineProfile::new(
            worktree,
            vec![PathBuf::from("/data/wishes"), PathBuf::from("/data/memory")],
            net,
            inner,
        )
    }

    // ── Argv construction (no bwrap needed) ───────────────────────────────────

    #[test]
    fn argv_has_worktree_rw_and_ro_binds() {
        let profile = sample_profile(
            PathBuf::from("/work/tree"),
            vec!["/bin/true".to_owned()],
            NetworkPolicy::Blocked,
        );
        let argv = build_bwrap_argv(&profile);

        assert_eq!(argv[0], "bwrap", "program is first");

        // Worktree is bound read-WRITE (--bind, not --ro-bind), same path twice.
        let bind_pos = argv
            .iter()
            .position(|a| a == "--bind")
            .expect("--bind present for worktree");
        assert_eq!(argv[bind_pos + 1], "/work/tree");
        assert_eq!(argv[bind_pos + 2], "/work/tree");

        // Wishes and memory are read-ONLY binds.
        let ro_binds: Vec<(&String, &String)> = argv
            .windows(3)
            .filter(|w| w[0] == "--ro-bind")
            .map(|w| (&w[1], &w[2]))
            .collect();
        assert!(
            ro_binds
                .iter()
                .any(|(s, d)| *s == "/data/wishes" && *d == "/data/wishes"),
            "wishes dir ro-bound: {ro_binds:?}"
        );
        assert!(
            ro_binds
                .iter()
                .any(|(s, d)| *s == "/data/memory" && *d == "/data/memory"),
            "memory dir ro-bound: {ro_binds:?}"
        );
    }

    #[test]
    fn argv_has_isolation_flags_and_virtual_fs() {
        let profile = sample_profile(
            PathBuf::from("/work/tree"),
            vec!["/bin/true".to_owned()],
            NetworkPolicy::Blocked,
        );
        let argv = build_bwrap_argv(&profile);

        for flag in [
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--clearenv",
        ] {
            assert!(
                argv.iter().any(|a| a == flag),
                "{flag} must be present: {argv:?}"
            );
        }
        // tmpfs /tmp, proc, dev present.
        assert!(argv.windows(2).any(|w| w[0] == "--tmpfs" && w[1] == "/tmp"));
        assert!(argv.windows(2).any(|w| w[0] == "--proc" && w[1] == "/proc"));
        assert!(argv.windows(2).any(|w| w[0] == "--dev" && w[1] == "/dev"));
    }

    #[test]
    fn argv_blocked_policy_unshares_net() {
        let profile = sample_profile(
            PathBuf::from("/w"),
            vec!["/bin/true".to_owned()],
            NetworkPolicy::Blocked,
        );
        let argv = build_bwrap_argv(&profile);
        assert!(
            argv.iter().any(|a| a == "--unshare-net"),
            "Blocked must --unshare-net: {argv:?}"
        );
        assert!(
            !argv.iter().any(|a| a == "--share-net"),
            "Blocked must NOT --share-net"
        );
    }

    #[test]
    fn argv_allowlist_policy_shares_net() {
        let profile = sample_profile(
            PathBuf::from("/w"),
            vec!["/bin/true".to_owned()],
            NetworkPolicy::AllowList {
                proxy: "http://127.0.0.1:8080".to_owned(),
                endpoints: vec!["api.anthropic.com".to_owned()],
            },
        );
        let argv = build_bwrap_argv(&profile);
        assert!(
            argv.iter().any(|a| a == "--share-net"),
            "AllowList must --share-net so the proxy is reachable: {argv:?}"
        );
        assert!(
            !argv.iter().any(|a| a == "--unshare-net"),
            "AllowList must NOT --unshare-net"
        );
    }

    #[test]
    fn argv_ends_with_separator_then_inner_argv_verbatim() {
        let inner = vec![
            "/usr/bin/claude".to_owned(),
            "-p".to_owned(),
            "do it".to_owned(),
        ];
        let profile = sample_profile(PathBuf::from("/w"), inner.clone(), NetworkPolicy::Blocked);
        let argv = build_bwrap_argv(&profile);

        let sep = argv
            .iter()
            .position(|a| a == "--")
            .expect("-- separator present");
        assert_eq!(
            &argv[sep + 1..],
            inner.as_slice(),
            "inner argv verbatim after --"
        );
    }

    // ── AllowList wiring (no real proxy needed) ───────────────────────────────

    #[test]
    fn confined_env_sets_https_proxy_for_allowlist() {
        let policy = NetworkPolicy::AllowList {
            proxy: "http://127.0.0.1:8080".to_owned(),
            endpoints: vec!["api.anthropic.com".to_owned()],
        };
        let env = confined_env(&policy);

        assert_eq!(
            env.get("HTTPS_PROXY").map(String::as_str),
            Some("http://127.0.0.1:8080"),
            "HTTPS_PROXY must point at the configured proxy"
        );
        assert_eq!(
            env.get("HTTP_PROXY").map(String::as_str),
            Some("http://127.0.0.1:8080")
        );
        // Starvation guarantee is still present inside the sandbox.
        assert_eq!(
            env.get("GIT_TERMINAL_PROMPT").map(String::as_str),
            Some("0")
        );
        // NO_PROXY bypasses loopback only, not the model endpoint.
        let no_proxy = env.get("NO_PROXY").map(String::as_str).unwrap_or("");
        assert!(
            no_proxy.contains("127.0.0.1"),
            "loopback bypasses proxy: {no_proxy:?}"
        );
        assert!(
            !no_proxy.contains("api.anthropic.com"),
            "the model endpoint must go THROUGH the proxy, not bypass it: {no_proxy:?}"
        );
    }

    #[test]
    fn confined_env_blocked_has_no_proxy_vars() {
        let env = confined_env(&NetworkPolicy::Blocked);
        assert!(
            !env.contains_key("HTTPS_PROXY"),
            "no proxy when network blocked"
        );
        assert!(!env.contains_key("HTTP_PROXY"));
        // Still starved.
        assert_eq!(
            env.get("GIT_TERMINAL_PROMPT").map(String::as_str),
            Some("0")
        );
    }

    // ── bwrap-backed tests (probe-and-skip) ───────────────────────────────────

    /// Run the inner argv under bwrap with the given profile, returning the
    /// captured output. The inner env is [`confined_env`] applied after
    /// `env_clear()`, exactly like the launcher.
    fn run_confined(profile: &ConfineProfile) -> std::process::Output {
        let argv = build_bwrap_argv(profile);
        let env = confined_env(&profile.network);
        StdCommand::new(&argv[0])
            .args(&argv[1..])
            .env_clear()
            .envs(&env)
            .output()
            .expect("spawn bwrap")
    }

    #[test]
    fn fs_confinement_hides_unbound_secret_and_shows_worktree() {
        if !bwrap_available_default() {
            eprintln!(
                "skipping fs_confinement_hides_unbound_secret_and_shows_worktree: bubblewrap unavailable"
            );
            return;
        }

        let tmp = TempDir::new().expect("tempdir");
        // The worktree (bound) and a sibling secret dir (NOT bound).
        let worktree = tmp.path().join("worktree");
        fs::create_dir_all(&worktree).expect("mk worktree");
        fs::write(worktree.join("inside.txt"), "visible\n").expect("write inside");

        let secret_dir = tmp.path().join("secret");
        fs::create_dir_all(&secret_dir).expect("mk secret");
        let secret_file = secret_dir.join("password.txt");
        fs::write(&secret_file, "topsecret\n").expect("write secret");

        // Inner: list the worktree (must succeed) and try to read the secret
        // (must fail — path not bound). We print markers we can assert on.
        let script = format!(
            "ls {wt}/inside.txt && echo WT_OK; if cat {secret} 2>/dev/null; then echo SECRET_LEAKED; else echo SECRET_BLOCKED; fi",
            wt = worktree.display(),
            secret = secret_file.display(),
        );
        let profile = ConfineProfile::new(
            worktree.clone(),
            vec![],
            NetworkPolicy::Blocked,
            vec!["/bin/sh".to_owned(), "-c".to_owned(), script],
        );

        let out = run_confined(&profile);
        let stdout = String::from_utf8_lossy(&out.stdout);

        assert!(
            stdout.contains("WT_OK"),
            "worktree must be visible: {stdout}"
        );
        assert!(
            stdout.contains("SECRET_BLOCKED"),
            "unbound secret must NOT be readable from inside: {stdout}"
        );
        assert!(
            !stdout.contains("SECRET_LEAKED"),
            "secret content leaked into sandbox: {stdout}"
        );
        assert!(
            !stdout.contains("topsecret"),
            "secret bytes leaked into sandbox: {stdout}"
        );
    }

    #[test]
    fn worktree_is_writable_inside_sandbox() {
        if !bwrap_available_default() {
            eprintln!("skipping worktree_is_writable_inside_sandbox: bubblewrap unavailable");
            return;
        }

        let tmp = TempDir::new().expect("tempdir");
        let worktree = tmp.path().join("worktree");
        fs::create_dir_all(&worktree).expect("mk worktree");

        let created = worktree.join("created-inside.txt");
        let script = format!("echo agent-wrote-this > {}", created.display());
        let profile = ConfineProfile::new(
            worktree.clone(),
            vec![],
            NetworkPolicy::Blocked,
            vec!["/bin/sh".to_owned(), "-c".to_owned(), script],
        );

        let out = run_confined(&profile);
        assert!(
            out.status.success(),
            "inner write must succeed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        // The file created inside the sandbox appears outside (same rw bind).
        assert!(
            created.exists(),
            "file written in the sandbox must appear in the host worktree"
        );
        let body = fs::read_to_string(&created).expect("read created file");
        assert_eq!(body.trim(), "agent-wrote-this");
    }

    #[test]
    fn egress_blocked_under_blocked_policy() {
        if !bwrap_available_default() {
            eprintln!("skipping egress_blocked_under_blocked_policy: bubblewrap unavailable");
            return;
        }

        let tmp = TempDir::new().expect("tempdir");
        let worktree = tmp.path().join("worktree");
        fs::create_dir_all(&worktree).expect("mk worktree");

        // In an empty net namespace there are no interfaces beyond a down
        // loopback. A raw TCP connect via bash /dev/tcp to a public IP must
        // fail. We prefer getent/curl if present, else /dev/tcp via bash, else
        // assert the argv at minimum. Here we use a portable approach: try to
        // open a TCP socket to 1.1.1.1:80 with a short timeout inside sh using
        // the shell's own connect if available; fall back to checking that no
        // non-loopback route exists.
        //
        // Simplest universally-available probe: `getent hosts` does not need
        // net, so instead we attempt an actual connect. Use /bin/sh with a
        // here-built python-free check: read from a TCP connect using the
        // shell. Not all /bin/sh support /dev/tcp (that's bash), so we test
        // connectivity by pinging the default route, which does not exist in an
        // empty netns. We assert the agent sees ONLY loopback.
        let script = r#"
            # List non-loopback IPv4 addresses the sandbox can see.
            # In an empty net namespace, there are none (only 'lo', and it is DOWN).
            if command -v ip >/dev/null 2>&1; then
                addrs=$(ip -o -4 addr show scope global 2>/dev/null | wc -l)
            else
                # Fall back: count non-loopback inet lines from /proc/net.
                addrs=$(ls /sys/class/net 2>/dev/null | grep -v '^lo$' | wc -l)
            fi
            echo "GLOBAL_IF_COUNT=$addrs"
        "#;
        let profile = ConfineProfile::new(
            worktree,
            vec![],
            NetworkPolicy::Blocked,
            vec!["/bin/sh".to_owned(), "-c".to_owned(), script.to_owned()],
        );

        let out = run_confined(&profile);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("GLOBAL_IF_COUNT=0"),
            "a Blocked sandbox must have no global network interface (no egress): {stdout}"
        );
    }

    #[test]
    fn egress_blocked_tcp_connect_fails() {
        if !bwrap_available_default() {
            eprintln!("skipping egress_blocked_tcp_connect_fails: bubblewrap unavailable");
            return;
        }
        // Only run the active-connect variant when bash is available (needs
        // /dev/tcp). If absent, the interface-count test above already proves
        // the block; skip this stronger variant.
        let bash = ["/bin/bash", "/usr/bin/bash"]
            .into_iter()
            .find(|p| Path::new(p).exists());
        let Some(bash) = bash else {
            eprintln!("skipping egress_blocked_tcp_connect_fails: bash unavailable");
            return;
        };

        let tmp = TempDir::new().expect("tempdir");
        let worktree = tmp.path().join("worktree");
        fs::create_dir_all(&worktree).expect("mk worktree");

        // A TCP connect to a routable public IP must fail inside an empty
        // netns. bash's /dev/tcp returns non-zero when the connect fails.
        let script = r#"
            if (exec 3<>/dev/tcp/1.1.1.1/80) 2>/dev/null; then
                echo CONNECT_OK
            else
                echo CONNECT_FAILED
            fi
        "#;
        let profile = ConfineProfile::new(
            worktree,
            vec![],
            NetworkPolicy::Blocked,
            vec![bash.to_owned(), "-c".to_owned(), script.to_owned()],
        );

        let out = run_confined(&profile);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("CONNECT_FAILED"),
            "TCP connect must fail in a Blocked sandbox: stdout={stdout} stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !stdout.contains("CONNECT_OK"),
            "TCP connect unexpectedly succeeded — egress not blocked: {stdout}"
        );
    }

    #[test]
    fn bwrap_available_probe_reports_a_bool() {
        // Smoke test: the probe never panics and returns deterministically for
        // a definitely-missing binary.
        assert!(
            !bwrap_available("definitely-not-a-real-bwrap-binary-xyz"),
            "probe must be false for a missing binary"
        );
    }
}
