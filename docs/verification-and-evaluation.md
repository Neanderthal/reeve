# Verification and evaluation

This defines how the system checks that an agent did its work correctly, and how we measure whether a runtime or model can be trusted before we rely on it. Verification acts on a single run or artifact. Evaluation measures an agent or a change across many runs. Both exist because a coding agent is non-deterministic and confident even when wrong. See `ARCHITECTURE.md` §6 for the workflow, `docs/domain-model.md` for artifacts and tasks, and `docs/agent-contract.md` for the result contract.

The approach follows the testing and code-delivery guides in `data/video-transcripts/`.

## 1. Why a single run proves nothing

A coding agent is non-deterministic even at temperature 0: requests are batched, GPU kernels behave differently by batch size, and float addition order changes the result. Answers diverge between runs for most inputs, and the longer the generation, the more likely the divergence (`guide-тестирование-агентов.md` §1). So one green run tells us nothing about whether an agent reliably solves a task. Verification has to assume variance, and evaluation has to measure it.

## 2. The verification ladder

Verification is not a single workflow stage. It is three levels, applied wherever a run produces something that matters (`guide-harness-инжиниринг.md` §4):

1. Code invariants. Instant, free, and unable to be wrong. They catch about half of all bugs.
2. Reference evaluations. Expensive, run on an event such as a model or template change.
3. Human review. Reserved for what the lower levels cannot judge.

A check belongs in code as an invariant only if it passes three tests: it is closed over the answer itself (a refund is not larger than the order), it gives the same verdict today and in a year (if the check calls a model, it is another probabilistic layer, not an invariant), and it has no legitimate exceptions (one lawful violation makes it a heuristic). Examples: a cohort cannot be larger than its base, a date stays inside the requested range, a segment ID is in the registry or the answer is invalid.

Two invariants deserve to be standard:

- Validate the arguments of a destructive tool call before the call, not after. A blocked wrong deletion is recoverable; an executed one is not. The validator sits in front of the tool, which the orchestrator can enforce at the destructive-operation boundary (`docs/runtime-safety.md` §6-7).
- The state-hole invariant: if an agent reports that it did something, the record or artifact must exist. A silent success is a lie, because the model sounds confident on top of a broken history. If the agent said it remembered a fact, the write must be present on the next turn.

One caution: a blocked correct answer is worse than a missed error, because you see and discuss the missed one while nobody notices the block. Keep invariants tight and few, and prefer the eval level for anything that needs judgment.

## 3. The rule of motion

Each incident pushes a check one level down the ladder. A human caught something by eye, so it becomes a reference evaluation. An evaluation catches it regularly and the violation is always a real error, so it becomes a code invariant. Over time the cheap, certain checks absorb more of the load, and human attention concentrates where it is actually needed. The headline for a repository or an agent is the count of answers you have accepted: that is how many layers of harness you really have (`guide-harness-инжиниринг.md` §10).

## 4. Evaluation treats the agent as four objects

An agent is four things that fail differently and are tested separately: harness, model, memory, and tools (`guide-тестирование-агентов.md`). Order the testing from the outside in, so we do not debug the model before confirming the code around it works: result, then harness, then model, then memory and tools.

- Harness. The deterministic code is tested like any code. Record and replay recorded model responses to run the harness on fixed answers cheaply on every commit; rewrite the fixtures when the prompt, model, or call order changes. The harness drives the result more than the model does, so this is where most variance lives.
- Model. A model changes even when we do not change it. Flip rate, the share of answers that become wrong after a provider update, runs from a quarter to a half depending on the task, and which case breaks is unknowable without testing. Pinning fixes the weights but not the router, safety classifier, or sampler around them. Pin the vendor too, since one model name can front many hosts with different quantization.
- Memory. Test not whether a fact was stored but whether the agent leans on a stale one. Change a policy in the source and confirm the agent returns the new value; fill the context to compaction and confirm a standing constraint survived.
- Tools. Do not compare answer text. Check that the right tool was called with the right arguments, that forbidden tools were not, and that invariants held. Argument errors compound along a chain, costing an agent most of its capability by the sixth step. Check the trajectory, not only the result: a refund processed correctly while the agent read someone else's order on the way is a silent failure, and a judge looking only at the result misses more than half of these.

## 5. Metrics: pass and pass^k

Run a task k times, unchanged between runs, and measure two things (`guide-тестирование-агентов.md` §2):

| Metric | Question | Meaning |
|---|---|---|
| pass | Did it succeed at least once in k runs? | Whether it can solve the task at all |
| pass^k | Did all k runs succeed? | How stable and trustworthy it is |

Production cares about pass^k, because the same request arrives from many clients and retries. A high pass with a low pass^k points at an unstable harness rather than the model, which means adding deterministic parts and relying less on the model's decision. Average success and average stability rank models differently, and stability has barely improved across two years of frontier models.

This is what makes our hybrid runtime and model swapping safe (`docs/runtime-adapters.md` §5). A user can swap Claude for Kimi on a task; without pass^k and a regression suite, the swap silently degrades quality. The orchestrator should refuse to treat a runtime or model as trusted for a profile until it has pass^k data.

## 6. Where test cases come from

Only from real production failures, never from imagination (`guide-тестирование-агентов.md` §10). Our event log and run records are the source. The method: open 100 agent traces, tag each failure with a short label ("wrong tool," "hallucinated a policy," "lost context on turn 5"), group the tags into categories, take three or four concrete cases from each, and stop when new traces stop producing new tags. The result is around 20 real inputs, each a request plus the expected tools and result. Full tracing is a precondition (`docs/observability-and-cost.md`), because without the complete log there is nothing to build cases from.

Add metamorphic variations on top: rephrase the request, reorder the documents, ask in another language, and require the same tools with the same arguments. You do not need to know the right answer, only how two runs should relate.

## 7. The judge

For what code cannot check (quality, completeness, tone), use an LLM judge, with eyes open about its limits (`guide-тестирование-агентов.md` §8). "80% agreement with humans" is misleading: after correcting for chance with Cohen's kappa it lands near 0.45, against a human-human kappa around 0.8. Require the judge to be not much worse than people, and counter its three biases: position (shuffle answers in a pairwise comparison), length (it favors long answers), and family (it inflates scores for its own models, so draw it from a different family). Keep the scale short, 1 to 4.

Calibrate the judge against human labels: take 20 to 30 random production sessions, label them against a written rubric with part double-labeled to measure human agreement, run the judge on the same sessions, and adjust the prompt and rubric until they converge. Human labels are noisy too; there is no final authority.

Two stronger patterns when they pay for themselves: an agent-judge with its own tools and loop that can run code or query a database to confirm a result, and a critic that writes what is wrong before the judge scores with that critique in hand. Neither removes the human above the judge.

A judge should run on a different model family than the agent that produced the artifact, which also sets the default for reviewer assignment in `docs/runtime-adapters.md` §5.

## 8. Regression, not noise

Distinguish a real regression from variance only with a pair of versions: the same inputs on a baseline (the current main) and on the candidate at once (`guide-тестирование-агентов.md` §9). If the baseline also fails intermittently, it is noise; move that test to a separate list. If the baseline passes all and the candidate does not, it is a regression. Compare each task separately, never the average, where one broken task disappears.

Practical cadence: run the suite a change touched 20 times, and a smoke set of up to 10 critical tasks 5 times per pull request. A pull request is red when a task gives 0 of 5 while main gave 5 of 5. Run the baseline on main once a day and store it as an artifact, so a pull request compares against it without paying twice.

## 9. Chaos

Break the infrastructure around the agent on purpose (`guide-тестирование-агентов.md` §13): provider timeouts, rate limits, partial responses, a shifted schema. Rate limiting hits hardest. These tests expose a missing retry path on the first run, which is why they belong alongside the fault-tolerance measures in `docs/runtime-safety.md` §10.

## 10. Quality gates between workflow stages

The workflow pipeline (`ARCHITECTURE.md` §6) names stages but the gate between them is a first-class object. Each transition carries a gate with up to three checks (`guide-доставка-кода-с-агентами.md` §2):

| Check | Does | When |
|---|---|---|
| Deterministic | Validates the artifact's format and required fields, that a PR exists, that linters and tests ran | Always, on every transition |
| Agent judge | Assesses quality the way a person would | Where error is likely |
| Human | Reads and decides | Only at key points |

The deterministic check removes agent shortcuts, since agents regularly skip tests or linters they were told to run. An early error cascades through every later stage, so the gate before specification approval is the most important one to hold. When a gate fails and the cause traces back to an earlier stage, such as an architecture error introduced during design, a human decides whether to fix forward or reopen the earlier stage. An agent at that point tends to pile on fixes that create new problems (`guide-доставка-кода-с-агентами.md` §5).

## 11. Hard CI in the verification stage

The verification stage runs checks that burn no tokens, only server resources (`guide-доставка-кода-с-агентами.md` §4): unit tests, mutation testing (change the code and confirm a test fails, or the test is worthless), linters, complexity metrics, the CRAP score from cyclomatic complexity and coverage, and SAST with DAST. Test quality is checked separately, because agents game tests by fitting code to them or deleting cases. Architecture conformance is a separate agent that checks the code against the project's architecture principles, held as project memory (`docs/domain-model.md` §10); a violation stops the PR from opening.

## 12. Tiered review by domain

Review strictness follows the domain-driven split of what the code is (`guide-доставка-кода-с-агентами.md` §7):

| Domain | What it is | Review |
|---|---|---|
| Core | The product's key value | 100% human, thorough |
| Supporting | Supports core | Author plus one person, no line-by-line |
| Generic | Standard functionality everyone has | A quick visual pass |

Strictness is tied to production outcome metrics (`guide-доставка-кода-с-агентами.md` §8). When change failure rate and MTTR are healthy, review can relax on specific domains. When they slip, nothing relaxes: tighten CI and review first, loosen only afterward. This connects review policy to the cost-per-outcome and outcome tracking in `docs/observability-and-cost.md`.
