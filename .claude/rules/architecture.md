# Architecture (Rust implementation)

Authoritative design is `ARCHITECTURE.md` (§-numbered) and `docs/*.md`. This file records how that
design maps onto Rust. When the two disagree, the spec wins — update the spec in the same change.

## Workspace layout

A Cargo workspace, Rust edition 2024.

```
reeve/
├── Cargo.toml            # [workspace]
├── crates/
│   ├── reeve-core/       # library: the control plane. No CLI, no process launching of verbs.
│   └── reeve-cli/        # binary `reeve`: verbs as subcommands, thin over reeve-core
```

- **`reeve-core`** owns the invariants worth testing: the domain model (wish, workflow, task, run,
  artifact, memory — `docs/domain-model.md`), the `events.jsonl` store and its YAML projection
  (`docs/storage-format.md`), the reconcile-from-git/files engine, `decide`, and the budget watchdog.
  It is pure logic plus typed I/O; it does not print to stdout or parse argv.
- **`reeve-cli`** is the thin layer: parse args (`clap`), call into `reeve-core`, render for the
  terminal, shell out to `git` / `tmux` / `bwrap` / the coding-agent CLIs. Keep it dumb — if a
  command grows real logic, that logic belongs in `reeve-core` behind a tested function.

## Verbs are subcommands, composable from outside

The design promises "a thin set of composable commands" (`README.md`). Realize that as subcommands of
one binary: `reeve wish-new`, `reeve discover`, `reeve spec`, `reeve review`, `reeve implement`,
`reeve gate`, `reeve decide`, `reeve status`. One static binary, one shared core, still scriptable
with `fzf` / `jq` / `watch` as §8 describes. Each verb reads state, does one thing, writes state +
appends events, and exits — no verb holds a long-running loop (the human paces it, §12).

## What the compiler should enforce (not tests alone)

The reason this is Rust and not a script: push invariants into types.

- Model the workflow stages and run outcomes as enums, not strings. An unhandled transition is a
  compile error, not a runtime surprise.
- The event and result schemas are typed (`serde`); a malformed agent result is a parse failure
  handled at the boundary, never silent (`docs/verification-and-evaluation.md` §2, state-hole).
- `events.jsonl` is the log of record; the YAML snapshot is a projection rebuildable by replay
  (§12). Keep the projection derivable in code — never let it accumulate state the event log lacks.

## Keep it synchronous

The loop is human-paced; there is no high-throughput scheduler (§12). Default to blocking `std` and
`std::process::Command`. Do **not** pull in `tokio` for the core. Async is permitted only in the
optional detached notification daemon / webhook receiver (§14), and stays isolated there.
