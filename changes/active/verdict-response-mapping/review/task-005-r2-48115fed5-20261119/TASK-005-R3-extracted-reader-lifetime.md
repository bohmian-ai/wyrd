---
id: TASK-005-R3
kind: remediation
status: superseded
spec: SPEC-verdict-response-mapping
spec_revision: 7
requirements: [REQ-019, REQ-020]
depends_on: []
parent_task: TASK-005
remediates: [FIND-TASK-005-6]
---

# Keep extracted units charged through their last reader

Superseded by [TASK-005-R3-evidence-ownership.md](TASK-005-R3-evidence-ownership.md), which fixes the shared ownership root cause for evidence units; issued references are deferred there.

An Agent may read or search an extracted view while another tool writes its output path. Invalidation must stop new readers from using stale provenance while the existing reader's units remain charged until released. Complete the existing retained-memory correction; do not revisit the five closed R1 findings or undo R2's correct sizing and admission.

Authority: approved [spec revision 7](../../spec.md), REQ-019–020 and hosted shared-resource ownership in `architecture/wyrd-design.md:2451–2455,2523–2527`. Original task: [TASK-005](../../tasks/TASK-005-optional-citations-and-provider-smoke.md). Reviewed candidate: `48115fed52fe1dbb4982e65c3eb1952a7d766a0d`; prior candidate: `3c0d28fc362605c0db5f7a4d05e4904b9bfc902a`; cumulative base: `89d9638d4986d8ed833bfc99cd4ce28007afdb8b`. Retained finding: [FIND-TASK-005-6](findings-validation.md), independently confirmed in [lifetime-validation.md](lifetime-validation.md).

## Gap and owner boundary

R2 correctly charges the registered view's materialized units using `Workspace::held`. However, `Workspace::units_of` clones the extracted units' `Arc` into a reader whose memory guard is empty. `Workspace::write` and digest-mismatch invalidation remove the registered view and its sole memory guard. A supported concurrent `fs.read` or `fs.search` still owns the units while the ledger makes their capacity available again. The normal model tool loop permits concurrent calls; the writer lock serializes writers, not readers.

Correct the existing private extracted-view and reader ownership in `crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs`. Keep the one existing representation charge alive wherever those same units remain reachable. Share custody rather than charging each reader separately. Preserve prompt invalidation for future readers, exact original-source coordinates, previously issued canonical references, read/search concurrency, locked extraction JSON, temporary admission, scratch accounting, busy refusal and cleanup. No new resource pool, configuration, dependency, read serialization, locator, schema or durable behavior is required.

Affected consumers are `units_of`, `read_evidence`, `search_evidence`, registered-view invalidation and workspace release. Existing input-unit lifetime accounting is already correct and should retain its behavior. No change to SDK/provider/result contracts is requested.

## Observable closure

Use the existing pure hosted Workspace unit-test owner; no Postgres or server harness is needed for deterministic ownership assertions.

1. **FIND-TASK-005-6 / REQ-019–020:** extract supported JSON containing null/empty leaves with a charged ledger, retain a reader, then invalidate the output through the normal write path. New evidence reads must not receive the stale view; the earlier reader must retain its original units and the representation's charge. Capacity occupied by those units must remain unavailable until the last owner drops, then become available again.
2. **Same finding and requirements:** multiple readers must share one representation charge. Releasing the registered view or workspace must not release that charge while a reader remains; dropping the last reader must release it once. Establish that digest-mismatch invalidation uses the corrected ownership boundary as well, using a focused assertion if it has a distinct lifetime path.
3. Preserve R2's null/empty-unit sizing, canonical pointers, temporary-versus-retained admission refusal and no-partial-output assertions, plus existing extraction freshness and input-unit lifetime regressions.

Inspect the owning mise tasks and confirm actual test names/selectors before RED. Record expected behavioral RED before production edits, focused GREEN, and affected owner regressions with exact mise/nextest selectors under `TESTING.md`. Run Cargo-backed checks sequentially. Any Postgres-backed test must use `scripts/postgres/with-test-postgres.sh` or the owning environment-provisioning mise task. Complete the task's format/lint and diff checks; generated-output checks are needed only if their inputs change. Preserve original historical TDD violations and existing task-specific L1/retrieval-experiment waivers; inventory any added or moved waits.

Record candidate-bound commands/results and explain custody of units and charge through invalidation and last-reader release. Return the immutable candidate for maintainer-initiated review. This review authorizes no implementation, commit, push, or automatic subsequent review.
