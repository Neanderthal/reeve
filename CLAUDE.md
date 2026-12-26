# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

`reeve` — a planned local-first orchestrator that carries a *wish* (a desired outcome) through a
software development cycle across your own Git repositories, driving coding-agent CLIs (Claude Code,
Codex, OpenCode) inside tmux. The repo is currently a **design specification**; implementation is
starting in **Rust** (`ARCHITECTURE.md` §14). Work here is either editing the spec or building the
Rust workspace against it.

## Commands

No code exists yet. As the Rust workspace lands, the commands are:

- Build: `cargo build --workspace`
- Test: `cargo test --workspace` (single test: `cargo test -p reeve-core <name>`)
- Lint: `cargo clippy --all-targets --all-features -- -D warnings`
- Format: `cargo fmt` (check: `cargo fmt --check`)

Diagrams render on GitHub: each flow is inline Mermaid in `docs/flow.md` **and** an Excalidraw export.
`.excalidraw` files in `docs/diagrams/` are the editable source; `.svg` siblings are exports — if you
change a `.excalidraw`, re-export the matching `.svg`; nothing automates this.

## Rules — read the one that fits the task

- [architecture](.claude/rules/architecture.md) — Rust workspace layout (`reeve-core` + `reeve-cli`),
  verbs as subcommands, what the compiler should enforce, stay synchronous.
- [rust-style](.claude/rules/rust-style.md) — edition, errors (`thiserror`/`anyhow`), no `unwrap` on
  runtime input, untrusted-input handling, secrets, dependency discipline.
- [io-and-processes](.claude/rules/io-and-processes.md) — the truth channel (never scrape a pane),
  process spawning, atomic writes + `flock`, the append-only event log, the budget watchdog.
- [testing](.claude/rules/testing.md) — what to test first (reconcile engine, crash-replay,
  state-hole, gates, schemas).

## The spec is authoritative

`ARCHITECTURE.md` (numbered §1–§17) is the source of truth; `docs/flow.md` says the prose wins where a
diagram disagrees. Specs cross-reference by section number ("§11", "`docs/runtime-safety.md` §6-9") —
when you move or renumber, fix the inbound references. `ARCHITECTURE.md` §16 maps each `docs/*.md`
sub-spec to what it covers. When an implementation decision changes the design, update the spec in the
same change.

## Prose style (per user's global rules)

Apply the `humanizer` skill to prose you generate or edit. Match the specs' register: direct,
concrete, "be honest about X" framing, no marketing tone, no invented facts. Mark claims about
external tools (Jinka, Orca, Clef, T3) as verified or unverified, as the existing text does.
