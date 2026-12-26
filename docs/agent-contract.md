# Agent contract

This defines how an agent and the orchestrator communicate, regardless of which CLI or API runs the agent. The contract is what keeps the orchestrator from coupling to any single tool. See `docs/runtime-adapters.md` for how each runtime implements it, and `docs/domain-model.md` for the objects referenced here.

## 1. Why a contract

Claude Code, Codex, OpenCode, and a custom API load skills, handle permissions, and report results differently. The orchestrator should not know any of that. It hands the agent a context package and a required output format, and it receives back a structured result and a stream of events. The runtime adapter translates between this contract and the tool's native behavior.

Two framing rules carry through everything below:

- Agents are disposable, state is durable. An agent run is one attempt. It must not be the only record of anything that matters.
- Handoffs are stateless. An agent does not pass execution history or instructions to the next agent. The next agent reads the current state of the repository and the artifacts, and works from those. This keeps runs independent and recoverable.

## 2. Input: the context package

Before a run, the context system assembles a package for the agent. The agent does not receive the whole repository, every past conversation, and all prior artifacts. It receives a bounded set, with references to source files and their versions:

- The original wish and the confirmed revision.
- Relevant repository information and project documentation.
- Prior workflow decisions that bear on this task.
- Relevant global, project, and agent memory.
- Task-specific instructions and input artifacts.
- Results from predecessor tasks, as artifacts rather than as a transcript.

Bounding the package controls token cost and keeps the agent focused. How much repository context a discovery agent gets is an open question (`ARCHITECTURE.md` §14).

Assembly follows three rules (`guide-мозг-агента.md` §4-5, `guide-анатомия-агента.md` §6-7):

- Relevance over completeness. A prefetch step selects a small set of memories and documents; when in doubt it leaves them out, because an empty slot is cheaper than a polluted context.
- The package is serializable and snapshotted, so a crash or timeout mid-run is recoverable rather than a guess. The snapshot is the `prompt.md` and input references in the run record (`docs/storage-format.md` §6).
- Cache-safe construction. No volatile value such as a timestamp at the start, a stable key order, and append-only growth while a run is in flight. The reasons are in `docs/observability-and-cost.md` §7.

## 3. Output: the result contract

Every run must end with a structured result that validates against a JSON schema. A minimal shape, following the pattern proven in practice:

```json
{
  "status": "completed",
  "summary": "Implemented the OAuth callback endpoint and added tests.",
  "artifacts": ["A-007", "A-008"],
  "link": "https://github.com/acme/supportal/pull/42"
}
```

`status` is one of `completed`, `failed`, or `needs_input`. The orchestrator does not read the agent's reasoning to decide what happened; it reads the result. A run that does not produce a valid result is treated as failed and is subject to the task's retry policy.

When the orchestrator halts a run for hitting a limit, it does not pass emptiness forward and it does not hand the next run a bare error. It writes a specific message (which limit, what the agent should do instead) into the next run's context, and chooses a partial result, an escalation, or a retry with changed conditions. The limits and this halt policy are in `docs/runtime-safety.md` §2-4.

## 4. Events

During a run the agent emits events that the adapter forwards to the orchestrator. They drive the workflow and the event log.

| Event | Meaning |
|---|---|
| `task_started` | The run began |
| `artifact_created` | A new artifact is available, with its ID and type |
| `question_required` | The agent needs an answer from you before it can continue |
| `approval_required` | The agent reached a gate that only you can pass |
| `task_completed` | The run finished successfully, with its result |
| `task_failed` | The run failed, with a reason |
| `agent_recommendation` | The agent suggests a change, for example a different runtime or an added task |

Events are advisory to the workflow, not commands. The orchestrator decides what to do with them according to policy. An `agent_recommendation` to split a task, for instance, is recorded and offered to you or the scheduler; the agent does not create the tasks itself.

## 5. The question-and-answer protocol

An agent never blocks on interactive keyboard input. Blocking would tie the workflow to a live process and a live tmux session, and both can die.

Instead:

1. The agent emits `question_required` with a structured question, then finishes its run.
2. The orchestrator stores the question and marks the wish `waiting_for_user`.
3. It notifies you and shows the question in the wish's refinement window.
4. You answer.
5. The orchestrator starts the next run for that task, with your answer in the context package.

A question declares its kind so the orchestrator can handle it correctly:

- `blocking`: work cannot responsibly continue without an answer.
- `assumption`: the agent proposes a default and lists it for your confirmation; work may proceed on the assumption if policy allows.
- `out_of_scope`: a suggestion that must not silently widen the wish.

Because the question and the answer are persisted, the exchange survives a crash and replays into the next run.

## 6. Approvals

Approval belongs to the workflow, not to the agent. An agent can recommend approval through `agent_recommendation`, but it cannot approve its own work or move past a gate. The orchestrator records your approval as an explicit workflow event with its own entry in the event log. The two standing gates are specification approval and final acceptance; destructive operations add ad-hoc gates (see §8).

## 7. Memory proposals

An agent proposes memory through the artifact and event channel, not by writing to the memory store. It emits a memory proposal (`MP-` object, see `docs/domain-model.md` §10) with content, reason, and provenance. The proposal waits for your review in the TUI. This keeps shared memory from drifting as agents draw conclusions.

## 8. Permissions and autonomy

Autonomy is a set of explicit capability grants, not a vague instruction to the agent. The initial semi-autonomous policy:

| Action | Permission |
|---|---|
| Inspect a repository and its Git history | Automatic |
| Identify relevant repositories | Automatic, with recorded reasoning |
| Draft architecture and specification | Automatic |
| Run independent reviews | Automatic |
| Revise specifications | Automatic |
| Run tests and linters | Automatic |
| Modify source code | Allowed after specification approval |
| Create a new repository | Ask the user |
| Delete files or rewrite Git history | Ask the user |
| Push changes, merge to protected branches, deploy | Ask the user |

Grants are scoped (filesystem, Git, shell, network, secrets, infrastructure) rather than a single blanket allow. Three rules are absolute regardless of mode:

- Secrets never enter a prompt, an artifact, or a log. Agents receive references, not values.
- An agent does not inherit another agent's credentials.
- A destructive action creates an approval gate even in a more autonomous mode.

When an agent needs an action it lacks permission for, it emits `approval_required` and finishes, following the same pattern as a blocking question.

## 9. Run recording

Every run is recorded well enough to reproduce and debug it (`docs/storage-format.md` §6):

- Agent profile and the executable that ran it.
- Provider and model.
- The prompt and references to the input artifacts.
- Start and end time, and exit code.
- tmux session, window, and pane identifiers.
- stdout, stderr, and the produced artifacts.
- The effective configuration snapshot, so a later change to a template or model does not obscure what produced this result.
