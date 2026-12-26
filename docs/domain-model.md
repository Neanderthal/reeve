# Domain model

This defines the objects the orchestrator manages, their lifecycles, and their identifiers. It is the contract that the storage format and the agent protocol build on. See `ARCHITECTURE.md` for the overall system.

## 1. Four separate objects

The central modeling decision is to keep these apart. They have different lifecycles, and collapsing them loses the ability to retry, compare, and recover.

| Object | Meaning | ID |
|---|---|---|
| Wish | The desired outcome, as the user stated it | `W-0001` |
| Workflow | One attempt to fulfil a wish | `WF-0001` |
| Task | One unit of work inside a workflow | `T-001` |
| Agent run | One actual process execution of a task | `RUN-000001` |

```
Wish W-0001  Add OAuth2 authentication
└── Workflow WF-0001
    ├── Task T-001  Discover repositories
    │   └── Run RUN-000001  (Claude Code / Sonnet)
    ├── Task T-002  Draft specification
    │   ├── Run RUN-000002  (OpenCode / Kimi)   failed
    │   └── Run RUN-000003  (Claude Code / Sonnet)
    └── Task T-003  Review specification
        └── Run RUN-000004  (Codex / GPT)
```

This separation is what lets you retry a failed run without restarting the workflow, swap the model between runs, have several agents review one artifact, compare two architectural proposals, and resume after a reboot. An agent run is never the source of truth. The wish and its artifacts survive even if every process disappears.

Artifacts (`A-001`) and memory proposals (`MP-001`) are two more first-class objects, covered in §8 and §9.

## 2. The wish

A wish describes what should become true. It does not say which repository to touch, which files to change, or which agents to run. Those come out of discovery and planning.

| Field | Purpose |
|---|---|
| `id` | Stable identifier, `W-0001` |
| `title` | Short human-readable name |
| `description` | The original intention |
| `kind` | `one_shot` or `standing` |
| `status` | Wish-level state (see §3) |
| `priority` | Relative importance |
| `created_at` / `updated_at` | Timestamps |
| `constraints` | Explicit limits and requirements |
| `preferences` | Autonomy mode, default models, execution preferences |
| `repository_links` | Repositories associated after discovery (see §6) |
| `trigger` | How a standing wish starts new workflows (see §5) |

The original description is immutable. If the intention changes materially, record a new revision (see §7) rather than rewriting the original.

## 3. Wish lifecycle

Wish-level status stays small and does not duplicate workflow stages.

| Status | Meaning |
|---|---|
| `open` | The wish exists, no workflow is running |
| `active` | At least one workflow is running |
| `waiting_for_user` | An approval, clarification, or decision is required |
| `completed` | The outcome was reached, or you accepted the result |
| `cancelled` | You abandoned the wish |

A one-shot wish usually ends at `completed` after acceptance. A standing wish returns to `open` after a workflow finishes, ready to be triggered again. Both kinds stay stored after completion; "persistent" (kept on disk) and "recurring" (runs many times) are different properties.

## 4. Workflow lifecycle

A workflow is one attempt to fulfil a wish. Its stages are the pipeline from `ARCHITECTURE.md` §6: capture, discovery, refinement, specification, review, approval, decomposition, implementation, integration, verification, completion.

The workflow also carries an execution status, separate from its stage:

`queued`, `running`, `waiting`, `succeeded`, `failed`, `cancelled`.

The two are independent. A wish can be `active` while its workflow is `waiting` for your approval at the specification gate. A workflow may move backward: implementation can reopen specification.

## 5. Standing wishes and triggers

A standing wish needs a trigger policy, or the orchestrator has no way to know when to start another workflow.

| Trigger | Example |
|---|---|
| `manual` | "Re-evaluate this wish now" |
| `schedule` | Review dependencies every Monday |
| `event` | Start when a GitHub issue opens or a deploy fails |

The first version implements `manual` only. The model stays open to the other two.

```yaml
kind: standing
trigger:
  type: manual
  enabled: true
```

Each trigger creates a new workflow with its own artifacts and history. Example standing wish: "Keep Supportal's dependencies current, find security issues, and propose upgrades."

## 6. Repository associations

A wish does not carry a single `repository` field. It may span several repositories, or the repository may be unknown until discovery runs.

```yaml
repository_links:
  - repository_id: supportal
    role: primary
    decision: confirmed
  - repository_id: supportal-widget
    role: related
    decision: proposed
```

Decision states: `proposed` (suggested by the discovery agent), `confirmed` (accepted by you or by policy), `rejected` (ruled out). The system-wide repository registry is separate (`docs/storage-format.md`). Agents may inspect repositories, but adding one to the registry or creating one requires your approval.

## 7. Refinement and revisions

Refinement is an explicit stage with a Q&A loop and a mandatory confirmation. The agent may propose changes; it cannot silently redefine the intention.

Three things are kept apart:

```
wishes/W-0001/
├── original.md            # your idea, immutable
├── revisions/
│   ├── v1.md              # agent's first proposal
│   ├── v2.md              # after Q&A
│   └── v3.md              # confirmed version
└── conversations/
    └── refinement.jsonl   # questions and answers
```

Every revision records what changed, why, which answer or finding caused it, and whether you approved it. The confirmed revision is the input contract for specification.

The Q&A loop works incrementally rather than firing one large questionnaire: analyze the idea and repository, find the most consequential unknown, ask one or a few related questions, fold in the answers, repeat until the scope is coherent, then present a consolidated proposal. The agent distinguishes blocking questions (cannot proceed responsibly without an answer), non-blocking assumptions (proposed and listed for confirmation), and out-of-scope suggestions (not folded into the wish silently).

## 8. Tasks

A task is one unit of work in a workflow. A task is not an agent: it can have several runs, including retries and independent reviews.

```yaml
id: T-004
title: Implement OAuth callback endpoint
status: ready            # pending | ready | running | waiting | done | failed | cancelled

agent:
  profile: developer
  runtime: opencode
  model: null            # null means use the template default

dependencies:
  - T-002
  - T-003

workspace:
  repository: supportal
  branch: feature/W-0001/oauth-callback

inputs:
  - A-003                 # artifact references

outputs:
  - type: code_changes
  - type: test_report

limits:
  max_attempts: 3
  timeout_minutes: 45
  token_budget: 400000      # summed across runs, hard stop
  cost_budget_usd: 2.00     # hard stop, escalates
  max_tool_repeats: 3
```

The limits are hard stops enforced by the orchestrator, not requests to the model. Time and attempt caps alone do not stop a runaway loop or a runaway bill; the token and cost budgets and the repetition cap do. The full semantics, including bad-loop detection and the halt policy, are in `docs/runtime-safety.md` §2-4.

Tasks form a dependency graph (a DAG). The scheduler runs a task once its dependencies are satisfied. The graph supports dependencies, conditional execution, retry policies, cancellation propagation, and priorities. The first version runs tasks sequentially, so the graph expresses a dependency order rather than a parallel schedule; parallel execution, and the conflict-resolution rule it would need, are a tracked gap in `ARCHITECTURE.md` §15, not part of v1.

### Readiness and the implicit queue

There is no separate queue structure and no broker. The queue is derived, not stored. A task becomes *ready* — it moves from `pending` to `ready` — when every task in its `dependencies` has reached `done` and any conditional guard passes; a `ready` task that is not yet `running`, `waiting`, or terminal is eligible to start. The scheduler computes this ready-set on demand by reading the task files and the workflow's `events.jsonl`, and recomputes it after each event that could change it: a `task_completed`, a `task_failed`, a cancellation, or an approval that clears a gate.

Because the loop is human-paced and sequential (`ARCHITECTURE.md` §2), one task runs at a time and nothing races on a shared counter, so the ready-set never needs to be persisted — it is cheap to recompute and always reflects the files. The authoritative record is `events.jsonl`, the log of record; a task's YAML `status` is a projection that can be deleted and rebuilt by replaying the log (`ARCHITECTURE.md` §12, `docs/storage-format.md` §5). That is why the queue survives a crash without a queue file: recovery replays the events and the ready-set falls out again.

At the system level there is likewise no global cross-wish queue. You are the top scheduler — you pick which wish to work on — and the `status` board (needs-attention / working / done) is the human-readable view of what is waiting, running, and done.

Should parallel execution ever be added — a tracked gap, not v1 (`ARCHITECTURE.md` §15) — a recomputed ready-set over plain files stops being enough, and the queue state moves into a SQLite event store, the point at which coordination stronger than atomic file writes is warranted (`docs/storage-format.md` §7).

## 9. Artifacts

Agents produce far more than text: architecture diagrams, specifications, ADRs, code changes, test reports, research findings, review comments, logs. Each is a registered artifact.

| Field | Purpose |
|---|---|
| `id` | `A-001` |
| `type` | specification, review, adr, patch, test_report, ... |
| `wish` / `workflow` / `task` | Origin |
| `run` | The producing agent run |
| `version` | Revision of this artifact |
| `inputs` | Artifacts it was derived from |
| `approval` | `none`, `proposed`, `approved`, `rejected` |

An artifact is not an approved decision. An agent can produce an architecture proposal, but only the approval process makes it the accepted architecture.

## 10. Memory

Memory is agent-proposed and user-approved, in four scopes.

| Scope | Shared by | Example |
|---|---|---|
| Global | All agents | Engineering preferences, architectural principles |
| Project | Agents on one repository | "Background jobs run through Celery" |
| Agent | All instances of one profile | Review methodology, reusable lessons |
| Workflow | One wish | Decisions and findings for the OAuth2 work |

A proposal:

```yaml
id: MP-001
scope: project
project: supportal
type: architecture_fact
content: >
  All asynchronous background jobs run through Celery.
reason: >
  Found while analyzing the task queue.
source:
  workflow: WF-0001
  artifact: A-002
status: proposed        # proposed | accepted | rejected
```

Agents do not rewrite shared memory directly. The TUI lets you review, edit, accept, or reject a proposal. Accepted memory becomes available to context building. Rejected memory stays in the proposal history so the same wrong conclusion is not suggested again.

The four scopes above say who shares a memory. A second dimension, from the CoALA framework (`guide-мозг-агента.md` §3), says what kind it is:

| Type | Holds | Where it lives here |
|---|---|---|
| Procedural | How to act | Agent templates: prompts, skills |
| Semantic | Facts to know | Project and global memory |
| Episodic | What happened and the lesson from it | A dedicated store, see below |
| Working | The current task | Workflow memory |

Episodic memory is the most useful and the most often skipped. It records, per episode, the action, its context, the result, and the lesson. Before a task, a discovery or implementation agent asks whether a similar action caused trouble before and receives any negative episode as a warning; after the task, the outcome is written back. This is the mechanism that keeps the system from repeating a failure it has already seen. Episodes are proposed and approved like other memory, carry a decay or eviction weight so stale lessons fade, and draw their raw material from the event log and run records (`docs/observability-and-cost.md`). Memory assembly into a context package is aggressive about relevance: better to leave a memory out than to pollute the context with it (`docs/agent-contract.md` §2).

## 11. Identifier conventions

| Prefix | Object | Scope of uniqueness |
|---|---|---|
| `W-` | Wish | System |
| `WF-` | Workflow | Within a wish |
| `T-` | Task | Within a workflow |
| `RUN-` | Agent run | System |
| `A-` | Artifact | Within a workflow |
| `MP-` | Memory proposal | System |

Numbers are zero-padded and monotonic within their scope. Runs use a system-wide counter so a run ID alone identifies one execution.
