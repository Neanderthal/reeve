# Rust style

Edition 2024. Format with `rustfmt` (default config). Lint with
`cargo clippy --all-targets --all-features -- -D warnings` — clippy warnings are build failures, not
suggestions. Prefer a per-line `#[allow(...)]` with a reason over loosening workspace lints.

## Errors

- `reeve-core` (library): define error types with `thiserror`. Return `Result<T, CoreError>` from
  fallible functions. Errors carry enough to act on — which wish, which path, which run.
- `reeve-cli` (binary): use `anyhow` for `main`/command handlers; add `.context(...)` at each
  boundary so a failure says what the user was doing when it broke.
- **No `.unwrap()` / `.expect()` on anything derived from the filesystem, git, a process exit, or
  agent output.** Those are runtime inputs and must fail gracefully (fail toward the human, §10).
  `expect("…")` is allowed only for genuinely-impossible invariants, and then with a message that
  explains why it cannot happen.
- `panic!` is never control flow. A halted or uncertain step returns a typed outcome that the gate
  handles; it does not unwind the process.

## Untrusted input is data, never instructions (principle 7)

Repository content and agent output are untrusted. In Rust terms:

- Deserialize agent results into typed structs with `serde` and validate against the declared schema
  *before* acting on them. An unknown or missing field is a handled error, not a trusted default.
- Never interpolate repo content, a wish body, or agent output into a shell string. Pass arguments
  as a `Vec`/array to `Command`; do not spawn a shell to build the command line.
- Never feed untrusted bytes into anything that evaluates them (format strings, templates with code,
  `Command` via `sh -c`).

## Secrets

Secrets never reach a prompt, an artifact, or a log (§11). Do not `Debug`/`Display`-print a type that
holds a credential — wrap it so its `Debug` is redacted, and pass references/handles, not values, to
the launch layer. The worktree gets no push credentials (credential starvation, §11/§12).

## Dependencies

Keep the tree small and auditable (this is a security tool). Reach for: `clap`, `serde`/`serde_json`,
`serde_yaml`, `thiserror`, `anyhow`, `tracing`, a `flock` wrapper (`rustix` or `fs2`), `jsonschema`
for result validation. Justify anything heavier; no async runtime in core (see architecture.md).
Favor the standard library and shelling out to the tools the host already has (`git`, `tmux`,
`bwrap`) over a crate that re-implements them.
