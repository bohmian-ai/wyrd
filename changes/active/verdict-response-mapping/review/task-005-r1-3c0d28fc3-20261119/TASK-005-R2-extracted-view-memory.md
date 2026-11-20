---
id: TASK-005-R2
kind: remediation
status: proposed
spec: SPEC-verdict-response-mapping
spec_revision: 7
requirements: [REQ-019, REQ-020]
depends_on: []
parent_task: TASK-005
remediates: [FIND-TASK-005-6]
---

# Keep extracted evidence views charged while retained

An Agent extracting an admitted JSON file must retain its canonical evidence view without promising the same process-memory capacity to other work. Close the extraction producer's retained-unit accounting gap using the existing Workspace resource owner. The five R1 findings are closed; do not redo their corrections.

Original task: `../../tasks/TASK-005-optional-citations-and-provider-smoke.md`. Contract: approved SPEC-verdict-response-mapping revision 7. Reviewed candidate: `3c0d28fc362605c0db5f7a4d05e4904b9bfc902a`; prior reviewed candidate: `cb6269a5143cf95210e88412f71cd8972080ad3d`; cumulative base: `89d9638d4986d8ed833bfc99cd4ce28007afdb8b`. The canonical retained finding is [FIND-TASK-005-6](findings-validation.md); its independent focused source check is [extraction-validation.md](extraction-validation.md).

## Gap and correction boundary

`Workspace::extract` retains canonical units and their owned citation slots/pointers in `ExtractedView`, but its persistent charge counts only text length. Supported JSON arrays containing nulls or empty strings produce nonempty unit arrays with empty text, so the view can remain live with zero persistent process-memory charge after temporary extraction work ends. Existing scratch/file ceilings do not charge these allocations. REQ-019–020 retain the shared resource budgets; `architecture/wyrd-design.md`'s hosted-resource contract requires charging retained memory to the shared process owner.

Correct this at `crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs`, using the materialized-unit accounting already used for input units and the existing ByteLedger/Busy admission and lifetime mechanism. Keep the complete retained representation charged while it remains reachable. Insufficient capacity must stop through existing busy behavior without leaving a partially accepted extraction output or view. Keep the existing temporary-work admission, scratch accounting, exact original-source coordinates, extraction JSON, content freshness and cleanup behavior.

Affected paths are `fs.extract` registration, subsequent `fs.read`/`fs.search` evidence consumers, and view invalidation/workspace release. Input-unit accounting, attempt-local references, named/raw schemas, provider behavior, citation policy and durable recording remain unchanged. No new resource pool, configuration, dependency, supported format, locator, storage wait or benchmark experiment is required.

## Observable closure and verification

At the existing hosted Workspace unit-test owner:

1. Extract supported JSON with null/empty scalar leaves. After temporary extraction work ends, assert a nonzero retained representation charge covering units and owned citation metadata, with canonical coordinates preserved. This closes FIND-TASK-005-6 under REQ-019–020.
   - **Evidence:** `workspace/tests.rs::extracted_views_stay_charged_for_their_units` extracts a ten-leaf array of nulls and empty strings; asserts the retained charge is at least ten `Unit`s and the view's units keep pointers `/0`–`/9`. RED (before the fix): `0 held for ten units`. GREEN after `Workspace::extract` charges its view through `Workspace::held`. **PASS**.
2. Retain that view and show capacity cannot be reused beyond the existing ledger limit. Release the owning view/workspace and show capacity becomes available again. Cover any reader lifetime affected by the correction; avoid duplicate charging the same representation.
   - **Evidence:** same test. A charge of the ledger's remaining room plus one is refused while the view is registered; `units_of` on the view adds no charge (the registered view's reader holds none, unchanged); dropping the workspace returns the ledger to zero. **PASS**.
3. When temporary extraction fits but the retained representation cannot be admitted, assert existing busy behavior and no partially registered view/output. Preserve the current scratch and cleanup assertions.
   - **Evidence:** same test. A ledger of source + encoded output + retained − 1 stops busy on memory, holds nothing afterwards, writes no `/work` output and registers no view. The view is charged before `persist_noclobber`, so a refusal drops the staged file. **PASS**.

**Existing expectation:** `extraction_charges_process_memory_and_scratch` now expects `128 × (size_of::<Unit>() + slot) + text` retained. Its memory-busy, scratch-busy, no-output and release assertions are unchanged.

**Fix:** `workspace.rs` `Workspace::extract` builds `ExtractedView` from `self.held(...)` instead of a text-length charge. It reuses the input-unit accounting; there is no new pool, type or configuration.

**Commands:**

- `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=verification::hosted::workspace::tests::extracted_views_stay_charged_for_their_units) | test(=verification::hosted::workspace::tests::extraction_charges_process_memory_and_scratch)'`: RED as above, then 2 passed.
- `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(/verification::hosted::/)'"`: 46 passed.
- `mise run fmt`, `mise run lints`, `git diff --check`: clean.

**Status:** IMPLEMENTED. Behavior PASS. TDD PASS for R2 (test RED before production change). The original task's historical TDD violation stands. No waits added; the change only resizes the existing synchronous admission.

Update `extraction_charges_process_memory_and_scratch`'s text-only expectation to the corrected representation rather than weakening its admission/cleanup checks. Reuse the current workspace fixtures; no real-server harness or synthetic host load is needed for this in-process accounting boundary. Existing connected evidence journeys remain valid unless the correction changes their behavior.

Find the owning tasks with `mise tasks ls --hidden`. Confirm and record actual test names/selectors before RED, then run their exact server-library nextest selectors through `mise` as specified in `TESTING.md`; no test names are prescribed here. The pure Workspace tests need no Postgres. Any selected hosted test that does need Postgres must use the repository-managed database wrapper or an environment-owning lane. Keep Cargo-backed verification sequential. Run the affected owner tests plus `mise run fmt`, `mise run lints`, and `git diff --check`; run additional projections only if actually changed.

Record RED/GREEN observations, candidate-bound commands/results, retained allocation ownership and any moved waits. Historical original-task TDD violations remain recorded; do not manufacture historical RED or change production merely to repair history. The existing L1 and retrieval-experiment waivers remain in force. Return the immutable corrected candidate for maintainer-initiated review; do not launch implementation, another review, commit or push from this review.
