# Verification engine closeout review

## TASK-001 readiness · 2026-12-30

**READY.** Independent review of [TASK-001](tasks/TASK-001-verification-closeout.md)
against [approved revision 1](spec.md) found no task blocker or missing
contract decision. The working tree was based on
`8a2f3264cdcd8fd0b34ae8045e32b7b4ad6f62aa`, including the uncommitted
packet and optional journey filter. The reviewed task had SHA-256
`ef1a1ae98fb4b890bd06f41f516a99307f07b6424108d3c30f541d3fae40fe77`.

The review confirmed the Python status and admission guidance gaps,
the settlement journey's revision assumption and the affected runner
selections. Internal publication reads alone cannot establish public
SQL access after retirement. Entry 4 covers that distinction. After review,
entry 1 added the existing [type-check fixture](../../../sdks/wyrd-sdk-python/tests/typecheck/verify_contracts.py#L74-L114)
for both optional keys. Entry 7 now calls out the [previous Board failures](../../completed/2026/verification-retirement.md#L192-L194)
in the selected Verify and Reviews journeys. Both checks await delivery.

**Governance failure corrected locally.** The [CI selector](../../../.github/scripts/select-ci.py#L618-L620)
treats [`mise.toml` as a global input](../../../.github/scripts/select-ci.py#L49-L52).
Including the filter change selects the full hosted gate. On the reviewed
base, `mise run lint:workspace:governance` exited 1 with one existing
violation. The [Rust quickstart manifest](../../../examples/quickstarts/rust/Cargo.toml)
now inherits the standalone starter's workspace lints so the download
works without the repository root. The same governance command passed
on the working diff (74 manifests). Offline Cargo metadata confirmed
all four binaries in the checkout and an isolated copy, and all four
example targets in the parent workspace. Hosted CI remains pending.

This was a plan review. No implementation, build, type check, product
journey or hosted CI run was assessed. Entries 4–7 still need to establish
coverage of the recovery and retirement boundaries.

## TASK-001 candidate review · 2026-12-30

**PASS** (round 3; local review). Independent read-only review (Codex
Astra 6.3 medium) of [TASK-001](tasks/TASK-001-verification-closeout.md)
Entries 1–4 against [approved revision 1](spec.md) on base
`8a2f3264cdcd8fd0b34ae8045e32b7b4ad6f62aa` (candidate diff SHA-256
`fc1111489883ae773f8cefda685be7092050c8758d5c50ac9571c15d4da1424c`,
TASK-001 SHA-256
`751d71874b210f3812b504e0dceff61f0f597e3dc282b9cf525e07db4252feea`).

All blocking findings from rounds 1 and 2 are closed:
- **REQ-006 (round 1):** `visibility.rs::read_alike` now inspects public
  progress to verify the selected terminal result ID and empty waiting
  set, excluding the stored losing `Waiting("answer")` branch.
- **REQ-002 (rounds 1 & 2):** Direct recording guidance and diagram
  distinguish pre-reply outbox staging from asynchronous delivery; an
  independent fresh-reader pass over the two built HTML pages completed
  all four caller questions with zero blockers.
- **REQ-005 (round 1):** Entry 4 records `PublishedReader` published-end-first
  lookup with queue fallback.

REQ-001, REQ-003, REQ-004, REQ-005, REQ-006 pre-handoff coverage and
tooling (`mise.toml`, `TESTING.md`, `examples/quickstarts/rust/Cargo.toml`)
all satisfy review with no production behavior, read-budget or wait
regressions.

Advisory note: `docs/src/content/docs/understand/technical-questions.md:54`
(outside the named REQ-002 pages) still mentions background writing after
answering and can be updated in a separate docs follow-up.

Entries 5–7 remain open for post-merge integrated acceptance on `main`.
Hosted CI, human approval, build and performance evidence remain separate.
