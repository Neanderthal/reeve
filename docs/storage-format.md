# Storage format

This defines the on-disk layout, the rules for each file type, the write discipline that keeps state consistent without a database, and the schemas for the main files. Storage is filesystem only. See `docs/domain-model.md` for the objects stored here.

## 1. Root

A single configurable root, default `~/.local/share/reeve/` (overridable with `--root` or the
`REEVE_ROOT` environment variable):

```
~/.local/share/reeve/
```

```
reeve/
├── config/
│   ├── system.yaml
│   ├── providers.yaml
│   ├── policies.yaml
│   └── notifications.yaml
├── repositories/
│   └── registry.yaml
├── agents/
│   ├── architect/
│   ├── reviewer/
│   ├── developer/
│   ├── researcher/
│   └── debugger/
├── wishes/
│   └── W-0001/
│       ├── wish.yaml
│       ├── original.md
│       ├── revisions/
│       ├── conversations/
│       ├── workflows/
│       │   └── WF-0001/
│       │       ├── workflow.yaml
│       │       ├── tasks/
│       │       ├── artifacts/
│       │       └── events.jsonl
│       └── memory-proposals/
├── workspaces/
│   └── W-0001/
│       └── WF-0001/
│           ├── T-004/
│           │   └── supportal/      # Git worktree
│           ├── T-005/
│           │   └── supportal/      # Git worktree
│           └── integration/
│               └── supportal/      # integration worktree
├── memory/
│   ├── global/
│   ├── projects/
│   └── agents/
├── runs/
│   └── RUN-000001/
│       ├── run.yaml
│       ├── prompt.md
│       ├── stdout.log
│       ├── stderr.log
│       └── result.json
└── logs/
    └── orchestrator.jsonl
```

Agent templates under `agents/` are detailed in `docs/runtime-adapters.md` §3. Workspaces are Git worktrees, one per implementation task plus one for integration (`ARCHITECTURE.md` §5).

## 2. File-type rules

| Type | Holds |
|---|---|
| YAML | Current structured configuration and object state |
| Markdown | Human-readable content and agent artifacts |
| JSONL | Append-only events and execution history |
| Logs | Diagnostics, not an authoritative source of state |

Every YAML state file carries a `schema_version` so future migrations stay manageable.

## 3. Write discipline

Consistency without a database rests on four rules:

1. Atomic writes. Write state to a temporary file, then rename over the target. A reader never sees a half-written file.
2. Locking. Serialize concurrent writers to the same file with a file lock.
3. Events. Every state transition appends an event before or alongside the state change, so history is reconstructable.
4. Separation. JSONL event logs are append-only history. Current object state is a separate snapshot. They are not the same file.

This is not database-grade transactional consistency. It is enough for a single orchestrator instance, which is the constraint the system accepts (§7).

## 4. Event log

Events are append-only JSONL, one object per line, per workflow in `events.jsonl` and system-wide in `logs/orchestrator.jsonl`:

```json
{"ts":"2026-12-09T10:00:00Z","event":"task_started","task_id":"T-001","run_id":"RUN-000001"}
{"ts":"2026-12-09T10:04:12Z","event":"artifact_created","task_id":"T-001","artifact_id":"A-001"}
{"ts":"2026-12-09T10:04:15Z","event":"task_completed","task_id":"T-001","run_id":"RUN-000001"}
```

The event names match the agent contract (`docs/agent-contract.md` §4), plus orchestrator-level events for workflow transitions and approvals.

## 5. Recovery

On start, the orchestrator reads the current YAML snapshots, then reconciles them against the event log and the live processes. It detects runs that were in flight when it stopped, checks whether their processes are alive via the process registry, and decides to resume, retry, or ask for intervention per the task's policy. tmux state is rebuilt from the on-disk session mapping (`docs/runtime-adapters.md` §6); it is never read as truth.

## 6. Run records

Each run gets a directory under `runs/`, keyed by its system-wide ID:

```yaml
# runs/RUN-000001/run.yaml
id: RUN-000001
task: T-001
workflow: WF-0001
wish: W-0001
agent_profile: researcher
runtime: claude-code
provider: anthropic
model: claude-sonnet
started_at: 2026-12-09T10:00:00Z
ended_at: 2026-12-09T10:04:15Z
exit_code: 0
tmux:
  session: wish-W-0001
  window: discovery
  pane: 1
inputs: [A-000]
outputs: [A-001]
config_snapshot: config-snapshot.yaml
```

`prompt.md`, `stdout.log`, `stderr.log`, and `result.json` sit alongside. The config snapshot freezes the effective template, prompts, skills, and model so a later change does not obscure what produced this result.

## 7. Single instance

One orchestrator instance runs per root, guarded by a lock file (PID plus a liveness check). A stale lock from a crashed process is detectable and recoverable. Multiple concurrent instances on one root are out of scope: they would need stronger coordination than atomic file writes provide.

## 8. Main schemas

### Wish

```yaml
# wishes/W-0001/wish.yaml
schema_version: 1
id: W-0001
title: Add OAuth2 authentication
description: |
  Support Google and GitHub authentication in Supportal.
kind: one_shot            # one_shot | standing
status: active            # open | active | waiting_for_user | completed | cancelled
priority: normal
created_at: 2026-12-09
updated_at: 2026-12-09
constraints: []
preferences:
  autonomy: semi          # supervised | semi | autonomous
  require_approval:
    - repository_creation
    - specification_approval
    - destructive_operations
    - production_deployment
repository_links:
  - repository_id: supportal
    role: primary
    decision: confirmed
trigger:
  type: manual
  enabled: true
```

### Workflow

```yaml
# wishes/W-0001/workflows/WF-0001/workflow.yaml
schema_version: 1
id: WF-0001
wish: W-0001
template: default
stage: specification      # pipeline stage, ARCHITECTURE.md §6
execution: waiting        # queued | running | waiting | succeeded | failed | cancelled
created_at: 2026-12-09
updated_at: 2026-12-09
```

### Task

Stored one file per task under `workflows/WF-0001/tasks/T-004.yaml`, using the shape in `docs/domain-model.md` §8.

### Repository registry

```yaml
# repositories/registry.yaml
schema_version: 1
repositories:
  - name: supportal
    path: ~/projects/supportal
    remote: git@github.com:user/supportal.git
    description: Self-hosted support chat
  - name: cvfill
    path: ~/projects/cvfill
    remote: git@github.com:user/cvfill.git
    description: AI-powered CV form filling
  - name: agent-platform
    path: ~/projects/agent-platform
    remote: null
    description: Agent orchestration experiments
```

The orchestrator maintains this file. Agents may read repositories listed here but cannot add an entry or create a repository without your approval (`docs/domain-model.md` §6).

### Configuration

`config/` holds system settings, provider and credential references, the autonomy and assignment policies, and notification channels. Credentials themselves live outside these files; `providers.yaml` holds references the system resolves at launch, never secret values (`docs/agent-contract.md` §8).
