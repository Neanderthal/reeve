# Agent templates and launch scripts

This defines how agents are described, how each CLI is driven by a small launch script, how a runtime and model are chosen for a task, and how the `decide` verb's backend plugs in. It builds on `docs/agent-contract.md` (the protocol every launch script honors) and `docs/domain-model.md`, and realizes the execution plane of `ARCHITECTURE.md` §9.

We compose the CLIs rather than wrap them (`ARCHITECTURE.md` principle 4). There is no in-process adapter layer that re-implements a tool's mechanics. A launch script translates an agent template into one CLI's native invocation, runs it in a tmux pane, and reads back a structured result file and an exit code.

## 1. Three independent concepts

Keeping these apart is what lets you replace Claude Code with OpenCode without touching an agent's role or a wish's history.

| Concept | Defines |
|---|---|
| Agent template | A role: prompts, skills, memory, expected output |
| Runtime | Which CLI executes the agent: Claude Code, Codex, OpenCode, Kimi; driven by one launch script |
| Model | The actual model the runtime uses |

Layered onto the lifecycle (`docs/domain-model.md` §1):

| Term | Meaning |
|---|---|
| Agent profile | A reusable role definition (one template) |
| Agent instance | A profile assigned to a particular task |
| Agent run | One actual process execution |

```
Architect profile
├── Instance for W-0001
│   ├── Run 1: OpenCode / Kimi
│   └── Run 2: Claude Code / Sonnet
└── Instance for W-0002
    └── Run 1: Codex / GPT
```

## 2. The agent catalog

Agents are organized by purpose, not by provider. The starting set:

| Profile | Role |
|---|---|
| Researcher | Explore repositories, docs, existing solutions, dependencies |
| Architect | Analyze architecture, design components, interfaces, data flows |
| Specification writer | Turn requirements into implementation-ready specifications |
| Reviewer | Critically review architecture, specifications, code, tests |
| Developer | Implement approved tasks, write tests, fix defects |
| Debugger | Investigate failures, reproduce bugs, propose fixes |
| Tech lead | Decompose work, coordinate agents, resolve technical conflicts |

These are templates, not fixed agents. You can keep three Architect profiles with different instructions, skills, and defaults. Routing between them is not itself an agent; bounded control choices go through the `decide` verb (§7), not a "decision maker" profile.

## 3. Template structure

```
agents/architect/
├── agent.yaml
├── prompts/
│   ├── system.md
│   └── architecture-review.md
├── skills/
│   ├── repository-analysis/
│   ├── architecture-diagrams/
│   └── api-design/
├── memory/
│   ├── principles.md
│   └── decisions.md
└── output-schemas/
    └── architecture.yaml
```

```yaml
# agent.yaml
id: architect
name: Software Architect
version: 1
description: >
  Analyzes existing systems and designs maintainable architectures.
capabilities:
  - repository_read
  - architecture_design
  - documentation
skills:
  - repository-analysis
  - architecture-diagrams
  - api-design
memory:
  - principles.md
  - decisions.md
prompts:
  system: prompts/system.md
runtime:
  default: opencode
model:
  provider: openrouter
  name: anthropic/claude-sonnet
output:
  schema: output-schemas/architecture.yaml
```

Credentials stay out of these files. Provider configuration lives in a separate layer (`docs/storage-format.md`).

## 4. The launch script

One small launch script per CLI, not an in-process class the glue implements. The script is the only thing that knows a particular tool's flags, permission model, and output quirks; the glue knows only the contract (`docs/agent-contract.md`).

A launch script does four things:

1. Translates the agent template into that tool's native invocation — system prompt, skills, permissions, added directories, and the required output schema.
2. Starts the tool as a process in a tmux pane (`ARCHITECTURE.md` §9).
3. Mirrors the pane to a log with `pipe-pane`, for you to read — never for the glue to parse.
4. On exit, leaves a structured result file and an exit code. That pair, or a `pane-died` hook, is the done-signal. The glue never scrapes the pane to learn what happened (`ARCHITECTURE.md` principle 3).

### Capabilities are declared, not assumed

CLIs differ. Not every tool can resume a session, accept a programmatic message mid-run, or return a structured result. A launch script declares what its tool supports rather than pretending every tool is equivalent:

```yaml
capabilities:
  resume: true
  programmatic_messaging: false
  structured_output: true
  streaming_events: true
```

The glue reads capabilities before it relies on a feature. A tool that cannot resume is retried from the start instead of resumed. A tool with no machine-readable result is second-class by design (`ARCHITECTURE.md` principle 4): we drive it, we read its exit code and any result file it leaves, and we do not scrape a pane to compensate for weak structured output.

### Reference invocation

The Claude Code launch script models this invocation: run the tool in the pane, hand it the assembled prompt and the required output schema, and read back the result file and exit code.

```bash
claude -p \
  --output-format stream-json --verbose \
  --json-schema /path/to/answer.json \
  --add-dir /path/to/wishes \
  --add-dir /path/to/memory \
  > result.json
```

Permission flags follow the autonomy policy in `docs/agent-contract.md` §8. A blanket skip-permissions flag is a deliberate deployment choice, not a default, because agents run as host processes without an isolation boundary (`ARCHITECTURE.md` §11). The streamed usage in `stream-json` is also what the budget watchdog reads to enforce caps (`docs/runtime-safety.md` §2).

## 5. Assignment: hybrid

Assignment is hybrid. Explicit configuration sets defaults; the glue may recommend a substitution; it never silently overrides an explicit choice.

Priority order:

1. Task-specific override.
2. Workflow-specific configuration.
3. Agent template default.
4. Glue recommendation, subject to the autonomy policy.

```yaml
assignment:
  mode: hybrid
  defaults:
    architect: architect-opencode
    reviewer: reviewer-codex
    developer: developer-opencode
  substitution:
    enabled: true
    require_approval: true
    allowed_runtimes: [claude-code, codex, opencode, kimi]
  constraints:
    preserve_model_diversity: true
    reviewer_different_family: true
    max_cost_per_task: null
```

`reviewer_different_family` enforces that a reviewer or judge runs on a different model family than the agent that produced the artifact. A judge inflates scores for its own family, and a reviewer on a different class of model finds more defects (`guide-тестирование-агентов.md` §8, `guide-доставка-кода-с-агентами.md` §2). It is a hard constraint on review tasks where a second family is configured; with only one provider available it falls back to a different model or a recorded same-family acknowledgment rather than blocking the review (`ARCHITECTURE.md` §9).

In semi-autonomous mode, changing an explicit assignment needs your approval. Automatic selection happens only within granted permissions. You can change an agent while a workflow runs: the existing run stays recorded, and the next run uses the new configuration. The effective configuration is snapshotted into each run, so months later you still know which prompts, skills, and model version produced a result.

A worked example: a review task is configured as Reviewer on Codex with a GPT model. The glue recommends Reviewer on OpenCode with Kimi, to get an independent second model. In semi-autonomous mode the configured assignment holds until you approve the alternative, and whichever runs is recorded in the agent run.

This section is also where the fail-over policy of `docs/runtime-safety.md` §9 lands: degradation falls back to a cheaper runtime or a cached result along the same priority order.

## 6. tmux integration

tmux is the window, not the brain (`ARCHITECTURE.md` principle 3). It hosts and displays execution; it is never the state store and never the control channel. The glue maintains the mapping from workflow objects to terminal locations:

```
wish_id → workflow_id → task_id → agent_run_id → tmux_session → window → pane
```

One session per wish. Windows separate workflow stages (`ARCHITECTURE.md` §8); panes hold genuinely parallel agents. Too many split panes become unmanageable, so parallelism beyond a small number uses windows. If a session dies, the glue recreates the attachment from the on-disk mapping; no durable state is lost, because the mapping and every artifact are files. Only a live, in-flight run is lost with its pane.

## 7. The decide backend

Routine control decisions run through the `decide` verb, specified in `ARCHITECTURE.md` §7. This section covers only how a decision backend plugs in behind that verb — the part that touches runtimes.

`decide` takes structured state and an enum of allowed answers and returns a choice, a confidence, and a one-line reason. The backend is swappable behind the verb, so no vendor shapes the architecture:

```yaml
state:
  task: Review proposed architecture
  findings:
    - No database migration strategy
    - API contract is documented
question:
  next_action:
    type: choice
    options: [approve, request_revision, ask_user]
```

The decision ladder routes to the cheapest competent layer (`ARCHITECTURE.md` §7):

1. **Rules** answer what an `if` can close over — tests failed, a protected path is touched, gate conditions met. No backend call.
2. **A small model** for the genuinely fuzzy, bounded calls: the severity of a review finding, whether a situation is ambiguous enough to ask you, which predefined transition fits. Output is constrained to the enum.
3. **You** for authority: specification approval, destructive operations, final acceptance. `decide` never holds these (`docs/agent-contract.md` §6, §8).

Backends, in order of default preference:

| Backend | When |
|---|---|
| Local small model (ollama or llama.cpp) | Default: free, offline, private, cheap enough to run on every transition |
| A cheap hosted model with structured output | A specific call needs more reliability than the local model gives |
| Cloudflare's Clef | Optional, if its API proves worth verifying; drops in as one more backend with no structural change |

A backend is not a full agent runtime: it takes state and an enum and returns a constrained answer, so it does not need a launch script, a tmux pane, or the capability declaration of §4. It does need the same two guarantees `ARCHITECTURE.md` §7 requires — fail toward the human on error, timeout, or low confidence, and log every decision with state, choice, confidence, and reason — plus the scope cap: if you cannot name the enum of allowed answers up front, it is a task, not a `decide` call.

The Clef references were unverified at the time of writing; confirm the current API before building that backend. It stays optional, and nothing above depends on it.
