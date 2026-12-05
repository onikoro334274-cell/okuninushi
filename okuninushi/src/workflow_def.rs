// Shared definition of the standard status-transition set.
//
// This file is the ONE definition of the standard transitions: the
// ten (from, to) status-name pairs every tracker is seeded with.
// It is used by:
//   * okuninushi itself (db::seed_workflow and the fill operation
//     db::fill_standard_transitions), and
//   * mikazuchi-import, which includes this very file with
//     include! (the import tool lives in its own workspace and
//     cannot depend on the okuninushi crate, so the file is shared
//     textually instead of through a crate dependency).
// Keep this file free of crate-specific items: plain data only.

// The standard status-transition set, as (from status name,
// to status name) pairs. Statuses are resolved by name at the
// call site; pairs whose names are absent from the target
// database are skipped there. (Plain comments, not doc comments:
// this file is also include!d by mikazuchi-import.)
pub const STANDARD_TRANSITIONS: [(&str, &str); 10] = [
    ("新規", "進行中"),
    ("新規", "却下"),
    ("進行中", "レビュー中"),
    ("進行中", "完了"),
    ("進行中", "却下"),
    ("レビュー中", "進行中"),
    ("レビュー中", "完了"),
    ("レビュー中", "却下"),
    ("完了", "進行中"),
    ("却下", "進行中"),
];
