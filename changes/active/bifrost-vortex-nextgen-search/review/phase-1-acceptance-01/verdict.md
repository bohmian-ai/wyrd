# ACCEPTANCE_FIX_REQUIRED

**Phase 1 acceptance review, attempt 1** · 2026-12-14 · [SPEC-bifrost-vortex-search-engine revision 3](../../spec.md)

No reviewed scope is released for production edits. Return the three
test sources and affected task entries to the acceptance author under
`$wyrd-plan`. Preserve revision 3. The findings identify gaps in what the
tests can detect. No production implementation was evaluated.

## Scope and decision matrix

The [validated findings](findings-validation.md) give the source locations,
counterexamples and required corrections. The two focused reports below
validate additional findings independently. Each row concerns acceptance
proof only.

| Task and cases | REQ | Result | Required proof on resubmission |
|---|---|---|---|
| [E1](../../tasks/TASK-001-e1.md) 1–2 | 002, 003, 016 | FAIL | Reuse one field index across different predicates. Complete a constrained expansion including the last eligible term. Detect truncation and exact-scan substitution. |
| E1 3 | 005, 016 | FAIL | Run exact and indexed scoring against the same independent expectations. Vary frequencies and length, challenge ties and overlapping contributions and prove both filters skip scoring. |
| E1 4–5 | 012, 016 | FAIL | Exercise deadlines, construction cancellation, polling at fixed work and disabled diagnostics. Verify admission before later growth, release and recovery. Check [every decoded coordinate](coordinates-validation.md) inside the allocation probe. |
| [A1](../../tasks/TASK-002-a1.md) 1–2 | 016, 018 | FAIL | Verify the complete typed occurrence sequence across input and output, multiple parts and roles. Nested tool text must never leak into normal message results. |
| A1 3 | 016, 018 | FAIL | Prove committed region rollover and exactly one retry for a fitting next history, searchable canonical fallback, required read refusal, release and reuse. Prove [interruption before completion](cancellation-validation.md) on a large input. |
| [L1](../../tasks/TASK-004-l1.md) 1 | 003, 016, 020 | FAIL | Reject non-integer JSON values for integer fields before equality. Include float-rounded Q73 nanosecond bounds and a Boolean Q13 gap in negative controls. |

[A2](../../tasks/TASK-003-a2.md) and L1 case 2 were excluded. Prepare A2
proof with real E1 and A1 results. Prepare L1 lexical proof with E1 and the
completed map. Neither is released by a future pass on its predecessors.

## Evidence and history

First acceptance review. E1 and A1 have no callable entry points. TDD
`NOT_APPLICABLE` applies to deferred RED for five [E1 cases](../../tasks/acceptance/e1.rs)
and three [A1 cases](../../tasks/acceptance/a1.rs). The deferral is valid.
It grants no coverage exception. Review corrected source before production
work. Verify byte identity on installation, run the pinned selectors and
demonstrate each control as soon as executable.

[L1 case 1](../../../../../benchmarks/searchbench/test_query_map.py) has
genuine pre-implementation RED. The focused pytest selection in TASK-004
ran two tests. The missing queries.json assertion failed and the empty
selection control passed. The failing test stops before comparing rows.
The comparator admitted invalid numeric types in independent probes.
The complete-map mutations remain due. No benchmark or runtime performance
evidence was requested or produced.

## Subject and assignments

The single Wyrd worktree was reviewed at `b6ed5d2af6a4bffbeb230ac196076a2b34bc7547`.
The [planning snapshot](../../tasks/TASK-001-e1.md#phase-1-source-and-handoff-procedure)
predates a concurrent OLAP commit. Discovery compared the saved dirty
baseline to the cumulative tree and checked the affected owners. No
production edits accompanied this test delta. The task-recorded SHA-256
values pin each test source. The approved spec SHA-256 is
`1cccd42576bf301795ee24b326a960f0a035bc0497b4d8d24d1c688e3d680c64`.

Working tree SHA-256 values excluding packet review outputs only:

- Binary diff against HEAD — `c13413cf16b9939784fe20515c4749ee225371cd2e4858ebaed62d28709ee3e0`
- Sorted NUL-delimited untracked paths passed to sha256sum, then hashed as a manifest — `f1a45aba97976e62d51c27195566918d767d6a0ad740eb1401d4748074959ff2`

[Behavior discovery](task-review-behavior.md) covered the three task
boundaries, consumer paths, repository rules and executable controls.
[Invariant discovery](task-review-invariant.md) covered admission, accounting,
cancellation, fallback and recovery. No additional system, domain, repository
or maintainer specialist was needed for this in-memory and offline test
delta. It changes no production owner, persistent layout, tenant boundary,
service or cross-tier surface. A fresh validator checked discovery findings.
The two discovery reviewers independently checked the validator's new
coordinate and interruption findings in their respective areas.

Re-pin changed tests and task entries. Submit the corrected proof for
independent acceptance review. No implementation or further review was launched.
