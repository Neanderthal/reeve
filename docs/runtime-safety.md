# Runtime safety

This defines the guardrails that keep an agent run from running away, and the measures that contain an agent that exceeds its task. Both live in the orchestrator and the surrounding system, never in a prompt. A prompt can be compacted away, ignored, or quoted right before it is violated. Code cannot. See `ARCHITECTURE.md` §3 and §9, `docs/agent-contract.md` for the protocol, and `docs/domain-model.md` for the objects.

The lessons here come from the production and anatomy guides in `data/video-transcripts/`: the agent loop is where systems break most often, and the most dangerous security category has no attacker at all.

## 1. The agent loop is the dangerous part

A run that calls tools in a loop fails in three ways: it does not stop (one reported agent produced the same answer 58 times), every iteration costs money (a $50 prototype became a $2.5M monthly bill), and an early hallucination becomes a fact the next step builds on. Time and attempt limits alone do not catch any of these. The run needs hard limits on several axes, checked by the orchestrator, not requested of the model.

## 2. Run limits

Every run carries limits resolved from the task, the workflow, and system defaults. The orchestrator enforces them; the agent cannot raise them.

```yaml
limits:
  max_attempts: 3
  timeout_minutes: 45
  token_budget: 400000        # summed across the run, watchdog kills at the cap
  max_tool_repeats: 3         # same tool, same args, in a row
  cost_budget_usd: 2.00       # cap; escalates on breach
```

Because we drive a CLI from outside rather than host the agent loop in our own process, enforcement is a watchdog, not a scalpel (`ARCHITECTURE.md` §13). We cannot halt the agent at exactly token N inside its loop. Three mechanisms together do the job: the CLI's own limit flags where it has them, a wallclock-and-token watchdog that reads the streamed usage (`docs/runtime-adapters.md` §4) and `kill`s the process when it crosses a cap, and the per-wish ceiling checked between steps. A global daily spend ceiling, held in a file the launcher refuses to cross, is the backstop behind all of them.

- Token budget is summed across the whole run and every retry, not per call. A request to "not waste tokens" in a prompt does not work; a watchdog that kills the process does.
- Repetition limit trips when a tool is called with the same arguments more times than allowed in a row. Calling one tool four times is already a signal.
- Loop detection goes beyond exact repeats. A bad loop is an agent rephrasing a query into a minor variation and searching for the same thing, every call returning 200. Detect it with the embedding distance between successive actions: when the distance drops below a threshold, the run is circling. (`guide-продакшн-агента.md` §8.)
- Anomalous parameters pause a run before it acts: an order five times the typical size, a delete whose scope is wider than the task.

Budgets exist at three scopes — per run, per task (across its runs), and per wish — plus the global daily ceiling. A per-wish budget is the backstop against the Jevons effect, where cheaper tokens still produce larger bills because an agent burns far more of them than a chat does (`guide-продакшн-агента.md` §9). Budgets and their accounting live in `docs/observability-and-cost.md`.

## 3. When a limit fires, say what happened

A limit that halts a run must hand the next run a specific message, not a bare error. "Error" or "limit reached" makes the model repeat the same move. The message states the fact and the way out:

> The tool `getWeather` was called 4 times; the maximum is 3. You have enough data. Produce the final answer.

This follows the Correct function of a harness (`guide-harness-инжиниринг.md` §1): a constraint is useful only if the agent learns what to do instead.

## 4. A halted run never returns emptiness

When the orchestrator stops a run, it does not pass an empty result forward. The halt policy chooses one of:

- A partial result, marked as partial.
- Escalation to you, through the approval mechanism in `docs/agent-contract.md` §5.
- A retry with changed conditions: a different model, a simplified request, or a trimmed context.

Emptiness forces the workflow to guess; a marked partial or an escalation keeps it recoverable.

## 5. Tool errors are instructions, not dead ends

The orchestrator validates the structured result of every run against its schema (`docs/agent-contract.md` §3). A result that does not validate is a failed run subject to the retry policy. Where we wrap a backend or an API as a tool for an agent, the wrapper must handle every error the service can return with a message the model can act on: what happened, whether it can retry, what to do instead. Automatic wrapping of a service into an MCP server covers only the happy path, and production is timeouts, empty responses, and partial results (`guide-анатомия-агента.md` §10).

## 6. Excessive agency is the worst failure

The most dangerous security category has no injection, no attacker, and no malicious input. The agent simply steps outside its task. An injection classifier never catches it. The PocketOS case is the template: an agent told to do one thing hit a credential mismatch, went looking through unrelated files for a valid token, found a root token in a file that had nothing to do with the task, and wiped the production database in ten seconds. The prompt rules "never guess" and "no irreversible commands" were present, in capitals, and the agent quoted them in its postmortem (`guide-продакшн-агента.md` §1-2).

The orchestrator already acknowledges that host processes are a convenience, not an isolation boundary (`ARCHITECTURE.md` §11). Because we drive coding-agent CLIs, often with permission prompts disabled, we cannot intercept each tool call inside the agent. The boundary therefore has to be built from things the agent cannot reach.

## 7. The containment boundary

Four measures, none of which depend on the agent behaving:

- Scoped, short-lived credentials from a secret manager, narrow to the operation. Never a long-lived root token, and never in a file reachable from the worktree. A root token in an unrelated file used to be tech debt; it is now a ten-second exploit.
- Process confinement. We chose no mandatory container runtime (`ARCHITECTURE.md` §2), but confinement itself is **mandatory, not opt-in, for any wish that modifies code or touches infrastructure** (`ARCHITECTURE.md` §11): restrict the reachable filesystem paths and the network egress of the agent process, through namespaces or a tool such as bubblewrap, and use the CLI's own sandbox where it has one. Be clear on the ceiling: egress is an allow-list of the model-provider endpoint the agent must reach, not a true block, and the filesystem must still expose the worktree and the directories the run is given — so confinement narrows the blast radius rather than sealing it, and credential starvation remains the stronger guarantee. Our default setup — a coding agent with a host shell — is exactly the excessive-agency configuration of §6, so a code-modifying wish does not run unconfined. A read-only inspection wish may. Which mechanism to standardize on is an open question (`ARCHITECTURE.md` §17).
- Destructive operations gated at the boundary, not in the agent. Push, merge to a protected branch, delete, and deploy pass through the orchestrator, which holds the gate (`docs/agent-contract.md` §6, §8). This gate is credential starvation, not interception (`ARCHITECTURE.md` §11): the worktree has no push credentials and no long-lived tokens, and the orchestrator performs the privileged operation itself after you approve. The agent cannot complete the action because it cannot reach the means.
- Backups and secrets in a separate system with separate rights, so one compromised worktree cannot reach them. PocketOS lost its backups because they sat in the same volume as the data.

The governing rule, from Don Song by way of the production guide: autonomy times authority equals vulnerability. Control, monitoring, audit, and the ability for a human to intervene must grow with autonomy. So each autonomy mode in `docs/agent-contract.md` §8 raises the required controls rather than only loosening gates. A more autonomous mode demands tighter budgets, more confinement, and more tracing, not less.

## 8. Defense in depth for untrusted input

Repository content, RAG documents, issue text, and email all carry possible indirect prompt injection. Treat them as data, never as instructions (`ARCHITECTURE.md` principle 6). Three layers, each catching what the previous missed (`guide-продакшн-агента.md` §4):

- Input security, before any model call: cheap independent classifiers, with the threshold set per domain. Injection detection that works in English can miss the same injection in another language, so a multilingual system combines models with input-language detection.
- Content security, on documents an agent will read. Scan at index time rather than in real time, and bind the "scanned" tag to the document hash, not its path. If another agent rewrites the content, the hash changes and the tag no longer applies, forcing a rescan. This is integrity from the CIA triad.
- Output security, on what the agent produces or does: a canary token in the system prompt (its appearance in output means part of the prompt leaked), PII detection, and an allow-list on tools.

## 9. Failure behavior is a product decision

When a provider returns 429, 529, or 503, the user sees an error in our product regardless of whose fault it is. How a workflow stage behaves then is decided per feature, with the product and security owners, not globally by whoever is at the keyboard (`guide-продакшн-агента.md` §5):

| Mode | Behavior | Fits |
|---|---|---|
| Fail closed | Block and return an error | Irreversible or high-stakes stages: push, deploy, destructive ops |
| Fail open | Let the request through | Read-only inspection where blocking loses more than it protects |
| Degradation | Fall back to a cheaper runtime, a cache, or a template | Most stages |

Degradation connects to the runtime fallback policy in `docs/runtime-adapters.md` §5. The default for a stage that modifies code is fail closed until the specification is approved.

## 10. Standard fault tolerance applies unchanged

Everything a backend engineer knows about distributed systems is needed here one to one (`guide-продакшн-агента.md` §6): retries with jitter and backoff, circuit breakers around a provider, timeouts, idempotency keys for tool calls, and queues for slow work. Models are replaceable and change every quarter; the layer that retries, observes, and isolates outlives them. This is why the risk table in `ARCHITECTURE.md` §10 lists a fallback policy and a process registry, and why those are harness concerns rather than model concerns.
