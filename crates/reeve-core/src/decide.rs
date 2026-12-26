// The `decide` verb's core logic: rules → small model → human.
//
// Routine control decisions run through one small verb (§7, ARCHITECTURE.md).
// v1 is rules-only plus fail-toward-human; the small-model tier is added in M6
// once logged decisions give the eval regime something to calibrate against.
//
// Implementation is added in later milestones.
