# Agent orchestrator: architecture

Status: draft. This is a design document, not an implemented system. It records the decisions made during the design sessions and defines the structure we build against. Sub-specifications live in `docs/`.

This revision changes direction. An earlier draft described a single large application with its own subsystems, runtime adapters, and a built-in UI. We are not building that. The system is a set of composable commands over tools you already run: coding-agent CLIs, tmux, git, and plain files. The glue does only what no single CLI does — carry a wish across repositories and agents, hold the gates, and watch the budget.

Be precise about "thin," because it is easy to lie to ourselves here. The execution layer is genuinely thin: launch a CLI, watch a pane, open a worktree. The control plane behind the verbs is not — context assembly, event-log reconciliation, the budget watchdog, decision logging, and result validation add up to a real program with invariants worth testing. It is an application by any honest measure, only a headless, single-user one with no GUI and no bundled agent runtime. We dropped the monolith and the UI, not the engineering.

## 1. What this is

A local-first system that takes an idea and carries it through a software development cycle across your own Git repositories, using the coding-agent CLIs you already have (Claude Code, Codex, OpenCode, and others) run as visible processes inside tmux.

You give the system a *wish*: a description of an outcome, such as "add OAuth2 login to Supportal." You point the wish at a repository; the system refines the scope with you, writes a specification, has a second agent review it, asks for your approval, then implements it in an isolated Git worktree. You watch the agent work in a tmux pane and answer when it has a question.

The design borrows one idea from Yegor Bugayenko's Jinka (`yegor256/jinka`): a wish as a persistent objective rather than a one-shot prompt. Everything else here is our own. The Jinka internals cited during the design session are unverified against its source and are not relied on by this specification.

The implementation is a handful of small commands — `wish-new`, `discover`, `spec`, `review`, `implement`, `gate`, `decide` — plus plain files on disk and tmux for execution. There is no application to open. You run a verb, watch a pane, and read the files.

## 2. Goals and non-goals

Goals:

- Turn an informal idea into a reviewed specification and a working implementation, with you in the loop at defined gates.
- Work against your local repositories. In v1 you name the target repository; choosing it automatically across many is a later feature (§17).
- Compose the CLIs rather than wrap them. Let each tool do what it already does well; add only the cross-repo, cross-agent, gate, and budget logic that none of them has.
- Survive a crash of the glue. The wish, its specification, its artifacts, and its history are files on disk, so they outlast any process or tmux session.
- Stay inspectable and editable. State is plain files you read with `cat` and change with an editor.
- Let you take the wheel. You can run an agent by hand in a wish's tmux session, or make a change yourself, and the glue reconciles the result from git and the files rather than requiring that it launched every run.

Non-goals, for now:

- Not an application. No Electron shell, no bundled UI, no long-running monolith that owns everything.
- Not a CLI wrapper that re-implements what a coding agent already does. Headless mode, output schemas, hooks, subagents, and MCP belong to the CLI; we drive them, we do not replace them.
- No database server, message broker, or container runtime as a requirement.
- No parallel-execution-at-scale and no unattended resumability of an in-flight run. The human paces the loop. If a pane dies mid-run, that run's in-progress work is lost; the wish and every committed artifact are not. This is a deliberate trade, suited to a personal tool, not a server — and a tracked gap against Orca/T3 should it ever bind (§15).
- No sandboxed isolation by default. Host processes give convenience, not a security boundary (see §11).
- No web UI. The terminal, tmux, and a few standard tools are the interface. Remote access is a tracked gap, and when it comes it starts with SSH plus `tmux attach`, not a web UI (§15).

## 3. Principles

These hold across the whole system and resolve most design disputes.

1. The glue owns durable state; the CLIs do the work. Agents produce artifacts and propose changes. Moving a workflow forward, passing a gate, and approving are decisions the glue records, never something an agent does to itself.
2. Agents are disposable, state is durable. Wishes, conversations, decisions, artifacts, and workflow state are files. An agent run is one attempt, recorded and discarded.
3. **tmux is the window, not the brain.** tmux hosts and displays execution. It is never the source of truth and never the control channel. The signal that a step finished, and what it produced, comes from the CLI's own machine-readable output and exit code and from files appearing on disk — never from scraping a pane. The day control flow reads pane text is the day it turns flaky.
4. The filesystem is the truth channel; structured output is an optimization. The glue learns what a run did by reading git commits, changed files, and the event log — the one channel that works for every CLI equally, for a run you drove by hand, and for a run whose process died mid-step. When a CLI also returns a schema-validated result the glue reads it to skip straight to the answer, but that is an accelerator over the filesystem, never a separate source of truth. Compose the CLIs; never scrape a pane to make up for one that stays quiet (principle 3).
5. Human approval is an explicit event, recorded as such, not a reply typed into an agent's pane.
6. A wish describes an outcome, not an execution plan. Which repository, which files, and which agent are decided later.
7. Repository content and agent output are untrusted input. Treat both as data, never as instructions to the glue.
8. Guarantees live in code, not in a prompt. A prompt can be compacted away, ignored, or quoted right before it is violated. A limit, an invariant, or a gate that matters is enforced by the glue. See `docs/runtime-safety.md` and `docs/verification-and-evaluation.md`.
9. Decisions go to the cheapest competent layer: rules before a model, a model before a human. Reserve the human for authority, not for classification (see §7).
10. Fail toward the human. When a check, a decision, or a step is uncertain or broken, the safe default stops and asks you. Nothing uncertain proceeds on its own.
11. Controls scale with autonomy. Authority times autonomy is the exposure, so a more autonomous mode raises the required budgets, confinement, and tracing rather than only loosening gates.

## 4. The confirmed baseline

| Area | Decision |
|---|---|
| Wish types | One-shot and standing |
| Autonomy | Semi-autonomous, expressed as explicit permissions |
| Refinement | Agent Q&A loop, user confirms before specification |
| Interaction | tmux for execution and watching; `notify-send`/popups for attention |
| Agents | Purpose-based templates (prompts, skills, memory) |
| Runtime | The CLIs you already run, one launch script each |
| Model | Configured per agent, independently of the CLI |
| Decision engine | A `decide` verb: rules, then a small model, then you (§7) |
| Assignment | Hybrid: explicit defaults, the glue may recommend |
| Execution | Host processes in tmux, Git worktrees |
| Truth channel | Git and the filesystem; structured output as an optimization (§9) |
| Interface | Terminal plus tmux plus standard tools (`fzf`, `jq`, `watch`) |
| Storage | Filesystem only: YAML, Markdown, JSON, JSONL |
| Memory | Plain project-memory files; agent-proposed, user-approved |
| Scope | Full cycle, including implementation and tests |

## 5. The shape of the system

Three layers, no app in the middle. Rendered flow diagrams of this shape, the workflow, and a single run are in `docs/flow.md`.

```
┌────────────────────────────────────────────────────────────┐
│  Glue: small verbs                                           │
│  wish-new · discover · spec · review · implement · gate      │
│  decide · status                                             │
└───────────────┬──────────────────────────┬──────────────────┘
                │                           │
┌───────────────▼──────────┐   ┌────────────▼─────────────────┐
│  Execution (ephemeral)    │   │  Durable state (authoritative)│
│  tmux sessions/windows    │   │  git worktrees                │
│  coding-agent CLIs        │   │  plain-file artifacts         │
│  one launch script each   │   │  append-only events.jsonl     │
│  pipe-pane logs           │   │  run records                  │
└──────────────────────────┘   └──────────────────────────────┘
```

The glue never talks to tmux to learn what happened. It launches a CLI, the CLI writes a structured result and exits, and the glue reads the result file and the exit code. tmux is where you watch; files are what is true.

- Glue: the verbs that create and advance a wish, assemble context, launch agents, hold gates, and enforce budgets. Small scripts, not a daemon, unless detached notifications are wanted (§9).
- Execution: tmux plus the CLIs. One session per wish, a window per stage. A launch script per CLI translates an agent template into that tool's native invocation and captures its structured result. See `docs/runtime-adapters.md`.
- Durable state: git worktrees for isolation, plain-file artifacts, one append-only event log per wish, and a run record per execution. See `docs/storage-format.md`.

Three concerns cut across every layer and are specified separately, because they are where agent systems fail rather than where they are designed:

- Runtime safety: guardrails on the agent run and containment of an agent that exceeds its task. See `docs/runtime-safety.md`.
- Verification and evaluation: the invariant/eval/human ladder, pass^k measurement, and quality gates, scaled to a single user (§15). See `docs/verification-and-evaluation.md`.
- Observability and cost: agent-specific metrics, tracing, and budgets. See `docs/observability-and-cost.md`.

## 6. The default workflow

The workflow is a template, not hard-coded logic. **A short template is the default, and it is the spine we build first** (§15): for a small fix or a documentation change, capture → implement → verify → you accept. Here "verify" is deterministic — run the repo's tests, linters, and type checks and show you the diff — and the only gate is your acceptance; the short loop does not invoke the pass^k or judge machinery, which exists for the full cycle. The full cycle below is opt-in, for a wish large enough to earn the ceremony. Matching the template to the wish is the point; the 80% case should not pay for the 20% case.

The full cycle:

1. Capture. Save the original idea verbatim and create the wish.
2. Discovery. Inspect the named repository's code and dependencies and surface ambiguities. (Finding the repository automatically across many is deferred, §17.)
3. Refinement. Run a Q&A loop and produce a scope you confirm. Gate: your confirmation.
4. Specification. Produce the technical design, interfaces, and acceptance criteria.
5. Review. A different agent challenges the proposal — on a different model family where you have one, otherwise a different model or a recorded same-family acknowledgment. Iterate if needed.
6. Approval. Freeze the accepted specification revision. Gate: your approval.
7. Implementation. Allocate a worktree and branch, and implement the approved specification.
8. Verification. Run tests, linters, and static analysis, check acceptance criteria, and review the implementation independently.
9. Completion. Present the changes, test results, and open issues, and request final acceptance.

Each transition carries a quality gate, run as an explicit `gate` command: a deterministic check always, a `decide` call where judgment is needed, and you at the key points (`docs/verification-and-evaluation.md` §10). An early error cascades through every later stage, so the specification gate is the one to hold hardest.

A workflow can return to an earlier stage. If implementation shows the approved specification is wrong, you decide whether to fix forward or reopen specification. An agent at that point tends to pile on fixes that create new problems, so the choice is yours.

## 7. The `decide` verb

Routine control decisions run through one small verb, so lightweight decision-making lives in the flow without a heavy subsystem. It takes structured state and an enum of allowed answers and returns a choice, a confidence, and a one-line reason, which the glue appends to the event log:

```
decide --state state.json --question next_action \
       --options approve,request_revision,ask_user
→ {"choice":"request_revision","confidence":0.82,
   "reason":"spec has no migration strategy"}
```

Decisions route to the cheapest competent layer (principle 9), the same ladder as verification:

1. **Rules first.** Most "decisions" are deterministic: tests failed → `request_revision`; the diff touches a protected path → `ask_user`; gate conditions met → `proceed`. A check belongs in a rule when it is closed over its inputs, stable over time, and has no legitimate exceptions. Spend no model call on what an `if` answers. This is also what keeps the control flow robust.
2. **A small model** for the genuinely fuzzy, bounded calls: the severity of a review finding, whether a situation is ambiguous enough to ask you, which predefined transition fits. Output is constrained to the enum.
3. **You** for authority: specification approval, destructive operations, final acceptance. `decide` never holds these.

The backend is swappable behind the verb, so no vendor shapes the architecture:

- A local small model (via ollama or llama.cpp) is the default: free, offline, private, and cheap enough to run on every transition.
- A cheap hosted model with structured output where a specific call needs more reliability.
- Cloudflare's Clef, if its API proves worth verifying, drops in as one more backend with no structural change. Its references were unverified at the time of writing; it stays optional.

Three rules keep the decider from rotting the flow:

- Fail toward the human. If `decide` errors, times out, or returns confidence below your threshold, the answer is `ask_user`. A broken or unsure decider never auto-proceeds.
- Log every decision — state, choice, confidence, reason — so it feeds the eval regime and you can later check whether its routing was right.
- Cap its scope. If you cannot name the enum of allowed answers up front, it is not a `decide` call, it is a task. The failure mode is "ask the model what to do" creeping everywhere and re-injecting non-determinism into a control flow that files and exit codes made predictable.

In build order the model tier waits for evaluation. v1 `decide` is rules-only plus fail-toward-human; the small-model tier is added once the logged decisions give the eval regime something to calibrate the confidence threshold against (§15 M6). Until then, anything a rule cannot answer goes to you — which is also the safe default, not a limitation to apologize for.

## 8. How you interact

The terminal is the interface, assembled from standard tools rather than a built UI.

- `fzf` to pick a wish or repository.
- A `status` verb plus `watch` for the overview: active wishes, running agents, what is waiting for you.
- `jq` over the per-wish `events.jsonl` to read history.
- `notify-send` and `tmux display-popup` to pull your attention and to ask a question.

tmux is the execution plane. One session per wish, a window per stage, and a pane you attach to and watch:

```
wish-W-0001
├── 0: overview       status and event log
├── 1: discovery      discovery agent
├── 2: refinement     Q&A with you
├── 3: specification  specification agent
└── 4: review         independent reviewer
```

Windows are created as the workflow reaches each stage, not up front.

Because the human paces the loop, a question can be handled the simple Unix way: the agent blocks in its pane and you type the answer, or the glue shows a `display-popup`. Either way the question and answer are also written to the wish's conversation log, so the exchange survives even if the pane dies. Durable state does not depend on the session being alive; only the live, in-flight run does. The structured question-and-answer protocol, for the cases that need it, is in `docs/agent-contract.md`.

## 9. Execution: tmux and the CLIs

A launch script per CLI starts the tool as a process, hands it the assembled prompt, and lets it work in the repository's worktree. How the glue learns what the run did is the same for every CLI: after the process exits, it reads the git commits, the changed files, and the event log, and checks the exit code. That filesystem reconciliation is the truth channel (principle 4), and it is what makes a hand-run agent, a crashed run, and a glue-launched run all legible the same way.

Structured output is the fast path layered on top. A CLI that can return a schema-validated result lets the glue skip reconstruction and read the answer directly. For Claude Code the verified invocation is:

```bash
claude -p "$PROMPT" --bare \
  --output-format json \
  --json-schema "$SCHEMA" \
  --max-budget-usd 2.00 \
  --add-dir /path/to/wishes \
  --add-dir /path/to/memory
```

The schema-conforming answer comes back in the `structured_output` field of the JSON envelope; the glue checks `is_error` and the field's presence before trusting it, and falls back to filesystem reconciliation when either is missing. `--bare` stops the run from auto-loading a repository's hooks, MCP servers, and `CLAUDE.md` — which an untrusted repo would otherwise run with no trust prompt — so it is the default for any run over code we did not write (principle 7). `--max-budget-usd` is the CLI's own per-run cost cap, the innermost of the budget layers in §13.

`pipe-pane` mirrors a watched pane to a log so you keep a readable transcript without the glue ever parsing the pane for control. The done-signal is the exit code plus what landed on disk, or a `pane-died` hook; it is never "the pane looks finished." A run you do not watch needs no tmux at all — a process and a log file are enough; tmux earns its place only for the runs you watch or drive by hand, which sharpens principle 3 rather than straining it.

Capabilities differ between CLIs — resume, mid-run messaging, structured output. A launch script declares what its tool supports; the glue reads that before it relies on a feature, and retries from the start where resume is unavailable. A CLI with no machine-readable result is not a second-class citizen so much as the baseline case: it is read from the filesystem like everything else, only without the fast path. The permission flags each script passes follow the autonomy policy in `docs/agent-contract.md` §8; a blanket skip-permissions flag is a deliberate choice, not a default, because agents run as host processes without an isolation boundary.

Assignment is hybrid: explicit defaults, the glue may recommend a substitution subject to the autonomy policy, and it never silently overrides an explicit choice. A reviewer runs on a different model family than the agent that produced the artifact where a second family is available; otherwise it runs on a different model or records an explicit same-family acknowledgment. Details in `docs/runtime-adapters.md` §5.

Not every run is launched by the glue. Because the truth lives in files and git rather than in the launch mechanism, you can open a pane in a wish's session and run an agent CLI by hand — or edit the code yourself — and the glue picks the work up exactly as it picks up its own: from the commits, the changed files, and the event log. A hand-run agent is a run like any other, only without the structured fast path, so the glue records what it can see and asks you to confirm the outcome at the next gate. The gates and the git rules bind whoever launched the agent: a hand-run agent still has no push credentials in its worktree (§11, §12), so it cannot cross a destructive-op gate on its own either.

## 10. Engineering risks

| Risk | Handling |
|---|---|
| Glue process crashes | State is on disk; re-read the files and the event log, reconcile against live processes |
| Agent process orphaned | PID tracking, a `pane-died` hook, a liveness check |
| tmux session disappears | Recreate the attachment from the on-disk mapping; no state is lost |
| Control flow reads a pane | Forbidden by principle 3; done-signals come from result files and exit codes only |
| Two agents touch the same files | One worktree per implementation task |
| Agent emits malformed output | Validate against the JSON schema; retry or fail |
| Agent loops forever | Token and cost watchdog, repetition and bad-loop detection, timeouts (`docs/runtime-safety.md` §2) |
| Runaway cost | Watchdog budgets per run, task, and wish, plus a global daily spend kill-switch (§13) |
| Agent exceeds its task (excessive agency) | Scoped credentials, mandatory confinement for code-modifying/infra wishes, destructive-op gate (§11) |
| Indirect prompt injection via repo, issues, RAG | Defense in depth: input, content, output layers (`docs/runtime-safety.md` §8) |
| Silent success (state hole) | State-hole invariant: a claimed action must have a record (`docs/verification-and-evaluation.md` §2) |
| Model or CLI swap degrades quality | pass^k and a regression suite before a runtime is trusted (`docs/verification-and-evaluation.md` §5) |
| Provider unavailable | Fallback policy; fail closed/open/degrade per stage |
| Memory accumulates wrong conclusions | Plain-file project memory, human-approved, with recorded provenance |
| `decide` wrong or unavailable | Fail toward the human; every decision logged for audit (§7) |

## 11. Security

Host processes are a convenience, not an isolation boundary. An agent runs with the permissions of the process that launched it. The permission model (in `docs/agent-contract.md`) grants explicit capabilities per scope rather than a blanket allow. Three rules stand out:

- Secrets never reach a prompt, an artifact, or a log. Agents receive references, not values.
- One agent does not inherit another agent's credentials.
- Destructive operations — deleting files, rewriting Git history, pushing to protected branches, deploying — require your approval regardless of autonomy mode.

Be honest about what the destructive-op gate is. Because we drive coding-agent CLIs and cannot intercept their internal tool calls, the gate is not interception. It is **credential starvation**: the agent's worktree has no push credentials and no long-lived tokens, and the glue performs privileged operations itself after you approve. The agent is unable to complete the action because it cannot reach the means, not because something watches it try.

The hardest case is excessive agency: an agent with no attacker that simply steps outside its task, finds a credential it should not reach, and does damage before anyone notices (the PocketOS case). Our default configuration — a coding agent with a host shell — is exactly that setup. So confinement is **mandatory, not opt-in, for any wish that modifies code or touches infrastructure**: restrict the reachable filesystem paths and the network egress of the agent process, through namespaces or a tool such as bubblewrap, and use the CLI's own sandbox where it has one (Claude Code's Bash sandbox hides credential locations by default).

Be honest about the ceiling, though. The agent has to reach its model provider's API to work at all, so egress is an allow-list of that one endpoint, never a true block; and the filesystem must still expose the worktree and the wishes and memory directories the run is given, so confinement narrows the blast radius rather than sealing it. The stronger guarantee is the credential starvation above; confinement is defense-in-depth on top of it, not a substitute. Scoped, short-lived credentials stay out of the worktree, and backups and secrets live in a separate system with separate rights, so one compromised worktree reaches neither. The full model is in `docs/runtime-safety.md` §6-9.

## 12. Persistence and the git workspace

Storage is filesystem only. YAML holds current structured state, Markdown holds human-readable artifacts, JSONL holds append-only events, and logs are diagnostics rather than a source of truth. Writes to state use a temporary file and an atomic rename; concurrent writers to one file are serialized with a file lock (`flock`); every state transition emits an event. On restart the glue reads the current snapshots and reconciles them against the event log and the live processes.

When these disagree, authority is ordered, so reconciliation is never a guess. The git working tree and `events.jsonl` win over the YAML snapshot: `events.jsonl` is the log of record, and the YAML snapshot is a projection built from it that can be deleted and rebuilt by replaying events. Crash recovery is therefore a replay, and a corrupt snapshot is a rebuild rather than a loss. Reconciliation also has to account for a run the watchdog killed (a `SIGTERM` leaves the CLI's turn unfinished and records no result, so the glue treats that run as resultless and reads its partial work from git, §13).

Plain files are enough here, and a database is not needed, precisely because the human paces the loop. There is no high-throughput parallel scheduler racing on a shared counter, so the consistency that `flock` plus atomic rename plus an append-only log provides is sufficient. Should the system ever grow an unattended parallel scheduler, that assumption is the first thing to revisit, and SQLite would be the answer then. The full layout and schemas are in `docs/storage-format.md`.

Isolation is git worktrees, and git history is itself durable state: the commits an agent makes are the record of what it changed, so the glue learns what happened by reading commit SHAs and diffs, never by scraping a pane (principle 3). The git rules the system holds to:

- One worktree and one branch per implementation task, plus one integration worktree, created and removed with the git CLI. No two agents share a working tree (§10, `docs/runtime-adapters.md` §6).
- Branches follow `feature/W-<id>/<task-slug>`, so a branch names the wish and task it belongs to (`docs/domain-model.md` §8).
- The agent commits freely inside its own worktree. Commits are cheap checkpoints, made as the work progresses — one logical change each — rather than saved up into a single final commit. They are ordinary, visible commits you can read with `git log`, not a hidden shadow history.
- The agent never pushes, never merges to a protected branch, and never rewrites history. Those are destructive operations, gated by the glue through credential starvation (§11): the worktree carries no push credentials, and the glue performs the push or merge itself only after your approval (`docs/agent-contract.md` §8).
- The default branch and any protected branch are never written without your explicit approval, whatever the autonomy mode.
- Integration merges happen in the integration worktree. A merge conflict is surfaced to you and never resolved silently by an agent; you see the resolution before it lands.

That is the whole workspace subsystem. The branch, commit, and worktree details a run records are in `docs/storage-format.md` and `docs/domain-model.md` §8.

## 13. Budgets and cost

Budgets are hard stops at three scopes — per run, per task, per wish — plus a global daily spend ceiling held in a file the launcher refuses to cross.

Be honest that enforcement is weaker than an in-process app would have. Driving a CLI from outside, we cannot stop the agent at exactly N tokens inside its loop. Enforcement is a watchdog, not a scalpel, in three layers: the CLI's own cap (`--max-budget-usd` for Claude Code), a wallclock-and-token watchdog that reads the streamed usage and signals the process when it crosses a cap, and the per-wish ceiling checked between steps. The watchdog prefers `SIGINT`, which lets the CLI end its turn and leave a partial result, and falls back to `SIGTERM`, which leaves the turn unfinished with no result — in which case the glue reads whatever the run committed from git (§12). For a personal tool this is enough, and the global kill-switch is the backstop against the runaway-loop and Jevons-effect bills that the production guide warns about. Accounting and the cost-per-outcome metric are in `docs/observability-and-cost.md`.

## 14. Technology

The implementation language is Rust. The split in the opening — thin execution glue, a control plane that is not thin — holds, but it is one codebase, not two technologies. The execution glue (launch a CLI in a pane, tail a log, open a worktree) is thin; the control plane (context assembly, event-log reconciliation, the budget watchdog, decision logging, result validation) is a real program with invariants worth testing. Rust serves both: the type system makes the state machine and the event/result schemas hard to get wrong, the single static binary has no runtime to install on the host it guards, and shelling out to `git`, `tmux`, `bwrap`, and the coding-agent CLIs is first-class. We bet the control plane's invariants are better enforced by the compiler than by tests alone, which is why it is not a scripting language.

The code is a Cargo workspace: a `reeve-core` library crate holds the control plane (domain model, the `events.jsonl` store and its YAML projection, the reconcile engine, `decide`, the budget watchdog), and a `reeve-cli` binary exposes the verbs as subcommands (`reeve wish-new`, `reeve gate`, `reeve decide`, …). The verbs stay small and composable from the outside — the "thin set of commands" the design promises — while sharing one tested core rather than re-implementing state handling per command.

The default is no long-running process of our own: a small daemon is added only if you want completion notifications while detached, and standing-wish triggers are fired by an external scheduler (cron, a systemd timer, or a small webhook receiver) rather than a daemon we babysit. The `decide` verb's default backend is a local model via ollama, called over its HTTP API. No microservices, broker, or container runtime until a real requirement forces one.

## 15. Milestones

Each milestone should leave a usable system, not bare infrastructure.

| Milestone | Deliverable |
|---|---|
| M1 Spine and safety floor | `wish-new`, filesystem state with `events.jsonl` as the log of record, `status`; the reconcile-from-git/files engine, so a hand-run or crashed run is read the same way; one CLI launch script (Claude Code headless: `--bare`, `--output-format json --json-schema`, `--max-budget-usd`); the budget watchdog and global kill-switch; credential starvation (no push credentials in the worktree) and a confinement spike that proves a bubblewrap or CLI-sandbox profile works with an egress allow-list to the model API |
| M2 The short loop | The default short template end to end — capture → implement → verify → you accept — on a repo you name, running inside the M1 confinement profile; tmux session-per-wish and `pipe-pane`; the needs-attention / working / done `status` board; `gate` as deterministic checks plus fail-toward-human |
| M3 decide, rules first | The `decide` verb as rules-only plus fail-toward-human, every decision logged; the specification and approval gates as explicit `gate` calls — no model in the control flow yet |
| M4 The full cycle | `discover` within the named repo, `spec`, `review`; reviewer on a different model family where one is available, otherwise a recorded same-family acknowledgment |
| M5 More agents, honestly | A second and third CLI launch script, each declaring capabilities; auto-detection of installed CLIs and a named launch-script catalog with an `any command + flags` escape hatch |
| M6 Evaluation and the decide model | Deterministic checks plus your judgment as the standing baseline; the `decide` model tier, calibrated against M3's logged decisions; pass^k, a regression suite, and the judge only once run records show you swap runtimes often enough to need them, seeded from a small hand-built corpus |
| M7 Memory and standing wishes | Plain-file project memory with approval; standing wishes on a manual trigger, then schedule and event triggers fired by an external scheduler (cron, a systemd timer, a webhook receiver), including a wish from a GitHub issue; failing checks and PR-review comments routed back as a new implement run |
| M8 Polish | Cost views, richer notifications, chaos tests that kill the glue mid-run and check reconciliation, a detached notification daemon |

The order follows the stated priorities rather than the drawing order of the diagram. The short loop (M2) is the daily driver, so it ships before the full nine-stage cycle (M4). Because it modifies code, the safety floor it runs inside — credential starvation, the watchdog, the kill-switch, and a proven confinement profile — is in M1, not a later hardening phase; shipping a code-modifying loop before its containment would be the wrong order. The reconcile-from-git/files engine is also in M1, because it is the hardest correctness problem in the system and everything else — hand-run agents, crash recovery, weak-output CLIs — depends on it. `decide` arrives rules-only in M3 and gains its model tier only in M6, once the logged decisions give the evaluation regime something to calibrate against; putting the model first would be trusting a decider we have no way to check.

Evaluation is scaled to a single user. The standing baseline is deterministic checks plus your judgment at the gate; the pass^k and judge regime from `docs/verification-and-evaluation.md` exists to make model and CLI swaps safe at scale, and it is deferred to M6 until real run records show you swap often enough to pay for it. A fresh tool has no production traces to mine, so when that regime does arrive its corpus is bootstrapped by hand first (`docs/verification-and-evaluation.md` §6).

Four of the milestone items are taken from prior art rather than invented here. Running a fleet of agent CLIs over git worktrees is already proven by `stablyai/orca` and the `lhjnano/orcatui` port (both MIT; orcatui dual MIT/Apache-2.0). The ideas worth adopting, each placed where it fits: the needs-attention / working / done status board (M2); auto-detecting installed CLIs behind a named catalog (M5); schedule and event triggers for standing wishes, including starting from a GitHub issue (M7); and routing failing checks and PR-review comments back to an agent as a new run rather than a fresh prompt (M7, serving the verification stage of §6). What we deliberately leave behind: their mobile and web companions (the terminal is the interface, §2), their PTY execution model (we bet on tmux-as-window, principle 3), and their coordinator fan-out of many parallel workers (not parallel-at-scale, §2). This is README-level prior art, not hands-on experience; the build-on-versus-standalone choice stays open in §17.

Four capabilities are deliberately kept outside M1–M8. Each closes a gap against Orca or T3, and each reopens a decision already made, so they are tracked rather than scheduled — with the condition under which they earn a revisit.

| Gap | What it would take | When we revisit | What it reopens |
|---|---|---|---|
| Parallelism and task decomposition | A DAG scheduler (`docs/domain-model.md` §8) and a coordinator/worker model, as in Orca and T3 | When a single sequential loop becomes the bottleneck on real load | The "no parallel-at-scale" non-goal (§2) |
| Strict state: a SQLite event store | `events.jsonl` promoted to SQLite event sourcing, the YAML projection kept; this is T3's path | Only alongside parallelism — for a human-paced loop, files plus `flock` are enough (§12) | The "filesystem only" decision (§12) |
| Automatic rollback via checkpoints | Visible commits plus separate hidden git refs for rollback only, as T3 writes after every turn | When rolling back to a commit by hand proves painful in practice | The "visible commits, no shadow history" choice (§12, §17) |
| Remote and mobile access | SSH to the host and `tmux attach` first (almost free), only then something like Orca's mobile companion | When you need to watch and steer from outside your working terminal | The "terminal only, no web UI" non-goal (§2) |

Their order is not free: a strict event store earns its keep only after parallelism exists, not before. Parallelism and remote access are the two that would most change the system's character, so neither is adopted without a concrete pressure that the current design cannot absorb.

## 16. Sub-specifications

| Document | Covers | Status against this revision |
|---|---|---|
| `docs/domain-model.md` | Wish, workflow, task, run, artifact, memory; lifecycles and IDs | Current; the four-object model is unchanged |
| `docs/agent-contract.md` | Agent-to-glue protocol, Q&A, approvals, permissions | Current; Q&A now also allows the block-in-pane path (§8) |
| `docs/runtime-adapters.md` | Launch scripts, capability declaration, assignment, tmux, the `decide` backend | Current; adapters recast as launch scripts, the Clef section replaced by the `decide` backend |
| `docs/storage-format.md` | Filesystem layout, file-type rules, write discipline, schemas | Current; note why plain files suffice here (§12) |
| `docs/runtime-safety.md` | Run guardrails, halt policy, excessive-agency containment, defense in depth | Current; confinement mandatory for code-modifying wishes, budgets framed as a watchdog with a global kill-switch |
| `docs/verification-and-evaluation.md` | Verification ladder, pass^k, evals, judge, quality gates, tiered review | Current; the architecture scales this to a single user and defers pass^k until swaps justify it (§15 M6) |
| `docs/observability-and-cost.md` | Agent metrics, tracing, token accounting, budgets, KV-cache hygiene | Current; add the global spend kill-switch and the CLI's `--max-budget-usd` cap (§13) |

A short new spec for the `decide` verb (enum contract, backend interface, confidence threshold, logging) should be split out of §7 once it stabilizes.

## 17. Open questions

- The confidence threshold below which `decide` defers to you, which needs tuning against real decisions.
- When exactly a standing wish becomes eligible to re-run, once schedule and event triggers exist.
- How much repository context a discovery agent gets before token cost outweighs the benefit.
- Whether automatic cross-repository discovery is worth building for a personal tool at all, or whether naming the target repository is the right long-term default. Deferred until the single-repo loop is in daily use (§2).
- The threshold and embedding model for bad-loop detection, which needs tuning against real traces.
- When, if ever, accumulated run records justify standing up the pass^k and judge regime instead of eyeballing results (§15 M6).
- Which confinement mechanism to standardize on, given the no-mandatory-Docker constraint and the mandatory-confinement rule for code-modifying wishes.
- Whether to build on an existing composition tool (Orca's PTY/worktree daemon, T3's thread model) instead of standalone. Adopting Orca as a substrate would mean inheriting a PTY execution model that contradicts the tmux-as-window bet (principle 3), so this is a genuine fork, not a dependency choice. To be decided after running both on a real wish; the layer-versus-product choice should rest on data, not assumption.
