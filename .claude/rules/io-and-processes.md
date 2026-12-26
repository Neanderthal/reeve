# I/O, processes, and the truth channel

This is where the spec's hardest rules become Rust code. Read `ARCHITECTURE.md` §9/§12/§13 and
`docs/storage-format.md` before changing anything here.

## tmux is the window, not the brain (principle 3)

Control flow **never** parses pane text. Not with a regex, not "just this once." The done-signal for
a run is the process exit code plus what landed on disk (git commits, changed files, `events.jsonl`),
or a `pane-died` hook — never scraped pane output. `pipe-pane` output is a human transcript only; no
code path reads it to make a decision. A function that takes pane text and returns a control decision
should not exist in the codebase.

## The filesystem is the truth channel (principle 4)

Learn what a run did by reconciling: `git` commit SHAs and diffs, changed files, the event log, and
the exit code. This path works for a glue-launched run, a hand-run agent, and a crashed run alike, so
it is the baseline every CLI is read through. A CLI's schema-validated `structured_output` is a fast
path layered on top: check `is_error` and the field's presence, and fall back to filesystem
reconciliation when either is missing. Structured output is an optimization, never a second source of
truth.

## Spawning processes

- Use `std::process::Command` with args as a list. Never `sh -c "<interpolated>"`.
- Always capture and branch on the exit status; a non-zero exit from `git`/`tmux`/`bwrap` is a
  handled error, not an ignored one.
- A code-modifying or infra-touching run is spawned **inside the confinement profile** (bubblewrap /
  CLI sandbox with an egress allow-list to the model API) — confinement is mandatory, not opt-in
  (§11, `docs/runtime-safety.md`). Do not add a launch path that bypasses it.

## Writing state (§12, `docs/storage-format.md` §3)

- State writes are atomic: write to a temp file in the same directory, then `rename`.
- Serialize concurrent writers to one file with `flock`. The human paces the loop, so this plus the
  append-only log is sufficient — do not reach for a database (§12).
- `events.jsonl` is append-only and the log of record. Never rewrite or truncate it. Every state
  transition emits an event; a claimed action without an event is a state-hole bug
  (`docs/verification-and-evaluation.md` §2).
- On startup, reconcile the YAML snapshot against the event log and live processes; a corrupt
  snapshot is rebuilt by replaying events, not treated as a loss.

## Budgets and the watchdog (§13)

The watchdog is a separate concern from the work. It reads streamed usage and signals the process on
a cap: prefer `SIGINT` (lets the CLI end its turn and leave a partial result), fall back to `SIGTERM`
(no result — then read whatever committed from git). The global daily spend ceiling lives in a file
the launcher refuses to cross. Enforcement is a watchdog, not a scalpel — do not pretend it stops the
agent at an exact token count.
