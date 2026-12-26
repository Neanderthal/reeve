# Observability and cost

This defines what the system records so we can see why a wish behaved as it did, and how it controls spend. The two belong together because an agent's cost is invisible without tracing, and a runaway loop is both a reliability failure and a cost failure. See `ARCHITECTURE.md` §8 and §10, `docs/storage-format.md` for the event log, and `docs/runtime-safety.md` for the limits these metrics watch.

The metrics here come from the production guide in `data/video-transcripts/`, which argues that green dashboards lie for agents.

## 1. Observability, not logging

Logging answers what happened. Observability answers why this wish cost 12 cents instead of 2 and took 8 seconds instead of 1. An agent is not a normal service with one request, one response, one status. A single wish is a chain of a dozen decisions (discovery, routing, RAG, model call, tools, security, human), and something breaks at one stage while the final status stays green. Without tracing the whole chain, the system is a black box, and you learn about a defect from support, if at all (`guide-продакшн-агента.md` §7).

Build this from day one, not after the first incident. Our event log (`docs/storage-format.md` §4) is the foundation: every significant event is already recorded, keyed to its wish, workflow, task, and run. Observability is the layer that derives metrics and traces from that log, plus the discipline of extending visibility as the system grows rather than freezing a handful of metrics at the start.

## 2. The trace

Every event carries the full key from `docs/runtime-adapters.md` §6:

```
wish → workflow → task → run → tmux session/window/pane
```

That lets the TUI reconstruct one wish end to end: which agent ran each task, on which runtime and model, what it cost, what it produced, and where it waited for you. A run that exited 0 can still have failed silently inside, so the trace, not the exit code, is the source of truth.

## 3. Metrics that normal monitoring does not have

Five metrics specific to agents (`guide-продакшн-агента.md` §8):

- Tool-call success rate, per tool: pass, fail, and empty, with p95 latency. One tool returning empty for weeks hides behind a healthy overall completion rate.
- Bad-loop detection: the embedding distance between successive actions. When it drops below a threshold, the agent is circling on minor variations of the same request. This is the signal that drives the loop limit in `docs/runtime-safety.md` §2.
- Context utilization: how often compaction runs. High utilization risks losing a critical instruction, the Meta deleted-emails failure mode. Low utilization means paying for an unused window, where many providers add a surcharge above 200K tokens, so a cheaper tier is worth switching to.
- Tool-selection quality: not whether a tool call succeeded but whether the right tool was chosen. Asked about a meeting, the agent searched email instead of the calendar. Measure it with a separate model, a dissatisfaction signal, or on synthetic cases.
- Cost per outcome: cost per finished wish, not per request, since one wish is 20 to 30 model calls. This is the most critical and most skipped metric, and it needs the wish and workflow concepts we already have.

Klarna is the cautionary case: it celebrated replacing 700 agents with automation, then walked it back and rehired. It had most likely watched closed tickets and speed rather than CSAT, so volume metrics stayed green while quality fell (`guide-продакшн-агента.md` §8).

## 4. Token accounting is a known trap

Reasoning tokens are billed as output, roughly five times the input rate, and they do not always appear where a naive counter looks. One team switched an agent to a reasoning model and their dashboard undercounted by 40 times, because it summed tokens from the response and the reasoning tokens went elsewhere (`guide-продакшн-агента.md` §7). The run record (`docs/storage-format.md` §6) stores input, output, and reasoning tokens separately, taken from the provider's own accounting rather than inferred, so cost per outcome is real rather than a comforting number the dashboard made up.

## 5. Budgets

Budgets are hard stops in code at three scopes, enforced as run limits (`docs/runtime-safety.md` §2) and tracked here:

- Per run: the ceiling for one agent execution.
- Per task: summed across the task's runs and retries.
- Per wish: the backstop on a whole objective, and the limit that matters most for a standing wish that re-runs over time.

A budget in a wish's preferences (`docs/storage-format.md` §8) sets the wish ceiling. Hitting a budget does not return emptiness; it escalates through the halt policy in `docs/runtime-safety.md` §4.

## 6. Why the budgets are not optional

The Jevons paradox applies directly. Token prices fall 50 to 200 times a year, yet enterprise spend on this has tripled, because an agent burns around 15 times the tokens of a chat and reasoning models burn far more (`guide-продакшн-агента.md` §9). Cheaper tokens produce larger bills. Gartner's prediction that 40% of agent projects close by 2027 names uncontrolled cost first. Observability is how we see where the tokens burn and test a hypothesis, such as an A/B of two models, to make a wish efficient on both the task and the price.

## 7. KV-cache hygiene

The KV-cache hit rate is the single most important cost metric for an agent, because a cached prefix can be up to ten times cheaper (`guide-мозг-агента.md` §4, `guide-анатомия-агента.md` §7). We drive coding-agent CLIs, so most caching happens inside the runtime, but how we assemble the context package and construct the prompt can still destroy or preserve it. Three cache killers to avoid:

- A timestamp at the start of the prompt changes every second and invalidates the whole cache. One team paid ten times over just so the agent could state the current time.
- Mutating the middle of an assembled context invalidates everything after it.
- An inconsistent JSON key order is a different string and a cache miss.

The rule, which also shapes the context-package discipline in `docs/agent-contract.md`: while a run is in flight, append only. Rebuild the whole context when it grows too large, as a one-time cost, rather than mutating the middle repeatedly.

## 8. Tooling

The event log and derived metrics are ours, stored on the filesystem. Where richer tracing helps, the run data can feed an external tool (LangSmith, Langfuse, Helicone, Arize, or Grafana with LLM plugins). None of these is required; they consume the same event stream the TUI reads.
