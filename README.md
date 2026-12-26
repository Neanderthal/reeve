# reeve

A design specification for **reeve** — a local-first system that carries a *wish* (a desired outcome) through a software development cycle across your own Git repositories, driving the coding-agent CLIs you already run (Claude Code, Codex, OpenCode, and others) inside tmux.

A reeve is a steward who runs things on your behalf and answers for them. That is the role here: you hold the authority — the gates, the approvals, the destructive operations — and reeve does the legwork of moving a wish across repositories, agents, and reviews.

**Status: draft specification, not an implemented system.** This repository is the design; there is no code yet.

## What it is

- Not an application. A thin set of composable commands — `wish-new`, `discover`, `spec`, `review`, `implement`, `gate`, `decide`, `status` — over tools you already run: coding-agent CLIs, tmux, git, and plain files.
- tmux is the window, not the brain. The filesystem and git are the truth; structured CLI output is an optimization.
- You stay in the loop at defined gates. Agents produce artifacts and propose changes; moving a workflow forward and approving are yours.

## Read

- [`ARCHITECTURE.md`](ARCHITECTURE.md) — the system design: principles, the shape of the system, the workflow, the `decide` verb, security, persistence, budgets, milestones, and open questions.
- [`docs/flow.md`](docs/flow.md) — flow diagrams (workflow, system shape, one run and its reconciliation), rendered inline by GitHub.
- [`docs/`](docs/) — the sub-specifications:
  - [`domain-model.md`](docs/domain-model.md) — wish, workflow, task, run, artifact, memory; lifecycles and IDs
  - [`agent-contract.md`](docs/agent-contract.md) — the agent-to-glue protocol
  - [`runtime-adapters.md`](docs/runtime-adapters.md) — launch scripts, capability declaration, assignment, the `decide` backend
  - [`runtime-safety.md`](docs/runtime-safety.md) — run guardrails, excessive-agency containment, defense in depth
  - [`storage-format.md`](docs/storage-format.md) — on-disk layout, write discipline, schemas
  - [`verification-and-evaluation.md`](docs/verification-and-evaluation.md) — the verification ladder, pass^k, evals, quality gates
  - [`observability-and-cost.md`](docs/observability-and-cost.md) — metrics, tracing, token accounting, budgets

## Provenance

The design is synthesized from a corpus of AI-agent engineering talks and guides kept in a separate repository. It borrows one idea — a *wish* as a persistent objective rather than a one-shot prompt — from Yegor Bugayenko's Jinka; everything else is its own.
