# Flow diagrams

Three views of how reeve works, rendered inline by GitHub. They are a visual companion to `ARCHITECTURE.md`; the prose there is authoritative where they differ. Each flow is given twice: a Mermaid source that GitHub renders inline, and a polished Excalidraw version (SVG) whose editable source is in [`docs/diagrams/`](diagrams/).

## 1. The workflow (`ARCHITECTURE.md` §6)

A short template is the default; the full cycle is opt-in for a wish large enough to earn it. Every transition is a `gate`.

```mermaid
flowchart TD
    W([Wish — desired outcome]) --> CAP[Capture: save original idea, create wish]
    CAP --> T{Short or full cycle?}

    T -->|small fix / docs| I2[Implement in worktree]
    I2 --> V2[Verify: tests, lint, types; show diff]
    V2 --> A{You accept?}

    T -->|larger wish| D[Discover: inspect the named repo]
    D --> R[Refine: Q&A loop]
    R --> G1{{Gate: you confirm scope}}
    G1 --> S[Specify: design + acceptance criteria]
    S --> RV[Review: different model family]
    RV --> G2{{Gate: you approve the spec}}
    G2 --> I[Implement in worktree + branch]
    I --> V[Verify: tests, lint, independent review]
    V --> A

    A -->|yes| DONE([Completed])
    A -->|no| B{Fix forward or reopen spec?}
    B -->|fix forward| I
    B -->|reopen| S
```

Each transition runs as `gate`: a deterministic check always, a `decide` call (rules → small model → you) where judgment is needed, and you at the key points. The specification gate is the one to hold hardest, because an early error cascades.

![Workflow — Excalidraw](diagrams/workflow.svg)

> Excalidraw source: [`diagrams/workflow.excalidraw`](diagrams/workflow.excalidraw)

## 2. The shape of the system (`ARCHITECTURE.md` §5)

Three layers, no app in the middle. The glue never asks tmux what happened; it reads the files.

```mermaid
flowchart TB
    subgraph GLUE["Glue — small verbs"]
        V["wish-new · discover · spec · review · implement · gate · decide · status"]
    end
    subgraph EXEC["Execution — ephemeral"]
        TM["tmux sessions / windows / panes"]
        CLI["coding-agent CLIs — one launch script each"]
        PL["pipe-pane logs — for you, not for control"]
    end
    subgraph STATE["Durable state — authoritative"]
        WT["git worktrees"]
        EV["events.jsonl — log of record"]
        ART["plain-file artifacts"]
        RUN["run records"]
    end

    GLUE -- "launch a CLI in a pane" --> EXEC
    EXEC -- "commits, files, exit code" --> STATE
    STATE -- "read truth, never the pane" --> GLUE
    GLUE -- "write state + append events" --> STATE
```

![System shape — Excalidraw](diagrams/system-shape.svg)

> Excalidraw source: [`diagrams/system-shape.excalidraw`](diagrams/system-shape.excalidraw)

## 3. One run, and how it is reconciled (`ARCHITECTURE.md` §9, §12, §13)

The filesystem is the truth channel; structured output is an optimization. A hand-run agent and a crashed run are read the same way as a glue-launched one.

```mermaid
flowchart TD
    START([Task is ready]) --> LAUNCH[Launch script: start CLI as a process in a pane]
    LAUNCH --> WORK[Agent works in the worktree]
    WORK --> WATCH{Watchdog: over a budget cap?}
    WATCH -->|"yes — SIGINT ends the turn, SIGTERM leaves none"| EXIT[Process exits]
    WATCH -->|no| EXIT
    EXIT --> REC[Reconcile: git commits, changed files, event log, exit code]

    HAND[You run an agent by hand, or edit code] -.-> REC

    REC --> FAST{Structured result present and is_error false?}
    FAST -->|yes| READ[Read structured_output — fast path]
    FAST -->|no| FS[Filesystem truth — baseline for every CLI]
    READ --> GATE{{gate: deterministic check + decide + you}}
    FS --> GATE
    GATE -->|pass| NEXT([Recompute ready-set, next task])
    GATE -->|"fail / uncertain"| HUMAN([Fail toward you])
```

Push, merge, and other destructive operations never happen here: the worktree has no credentials, so they pass through the glue after your approval (`ARCHITECTURE.md` §11).

![One run and its reconciliation — Excalidraw](diagrams/run-reconciliation.svg)

> Excalidraw source: [`diagrams/run-reconciliation.excalidraw`](diagrams/run-reconciliation.excalidraw)
