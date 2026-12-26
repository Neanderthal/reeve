# Testing

Run: `cargo test --workspace`. Lint gates the build: `cargo clippy --all-targets -- -D warnings` and
`cargo fmt --check`.

The control plane's invariants are the point of testing — not coverage for its own sake. Prioritize:

- **The reconcile engine.** It is the hardest correctness problem and everything depends on it (§15
  M1). Test it against fixtures that mimic a glue-launched run, a hand-run agent (no structured
  output), and a crashed run (partial commits, no result). Same input shapes, same read path.
- **Crash recovery as replay.** Delete the YAML snapshot, replay `events.jsonl`, assert the rebuilt
  state matches. A corrupt snapshot must rebuild, not lose data (§12).
- **The state-hole invariant.** A claimed action with no event is a failing test, not a warning
  (`docs/verification-and-evaluation.md` §2).
- **Gate logic.** Deterministic checks resolve without a model; anything uncertain returns
  `ask_user`. Assert `decide` fails toward the human on error, timeout, or low confidence (§7).
- **Schema validation.** Malformed agent output is rejected at the boundary; feed known-bad JSON and
  assert a handled error, never a panic or a trusted default.

Use `tempfile` for filesystem fixtures; do not touch real wishes/memory dirs in tests. Chaos tests
that kill the glue mid-run and check reconciliation are a milestone of their own (M8) — keep the
reconcile code structured so they are cheap to write.

Evaluation (pass^k, the judge, regression suites) is a separate regime scaled to a single user and
deferred to M6 (`docs/verification-and-evaluation.md`). Do not build it before run records justify
it; it is not part of the unit-test suite.
