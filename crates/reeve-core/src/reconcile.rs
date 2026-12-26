// Reconcile engine: reads git commits, changed files, and the event log to
// determine what an agent run produced, regardless of how it was launched.
//
// A hand-run agent, a crashed run, and a glue-launched run are all legible
// the same way: from the commits, the changed files, and the event log
// (principle 4, ARCHITECTURE.md §9).
//
// Implementation is added in later milestones.
