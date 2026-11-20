---
id: TASK-005-R3
kind: remediation
status: proposed
spec: SPEC-verdict-response-mapping
spec_revision: 7
requirements: [REQ-019, REQ-020]
depends_on: []
parent_task: TASK-005
remediates: [FIND-TASK-005-6]
---

# Keep admitted evidence and its charge in one owner

An Agent reader can retain extracted evidence after a write invalidates its view. Today that releases memory admission while the units remain allocated. Fix the ownership model for evidence units: retaining admitted data must retain its single charge until the last owner drops.

Authority: approved [spec revision 7](../../spec.md), REQ-019–020, and `architecture/wyrd-design.md:2451–2455,2523–2527`. Original task: [TASK-005](../../tasks/TASK-005-optional-citations-and-provider-smoke.md). Candidate: `48115fed52fe1dbb4982e65c3eb1952a7d766a0d`. Inputs: [retained finding](findings-validation.md), [lifetime validation](lifetime-validation.md), [verdict](verdict.md), and the supplied [root-cause analysis](root-cause.md). Carry forward [R1 closure](../task-005-cb6269a51-20261119/TASK-005-R1-evidence-contract-and-resource-corrections.md) and [R2 sizing/admission](../task-005-r1-3c0d28fc3-20261119/TASK-005-R2-extracted-view-memory.md). This replaces [the instance-level R3](TASK-005-R3-extracted-reader-lifetime.md); findings 1–5 remain closed.

## Root cause and correction boundary

Data and admission have separate owners. `HeldUnits` permits an uncharged reader; `ExtractedView` separately holds a shareable unit array and its charge. Extending a workspace guard cannot protect units retained outside that workspace.

In `crates/wyrd/wyrd-server/src/verification/hosted/workspace.rs` (below, `workspace.rs`), replace `HeldUnits` and `ExtractedView._memory` with one charged evidence-units owner: an `Arc` containing the units and their `ByteCharge`, preserving existing uncharged-workspace support. Both input materialization and `fs.extract` must produce this same owner. Views and readers clone its handle, expose borrowed units, and cannot detach a separately owned backing array from admission. Invalidation drops registration, not a live reader's charge; the final owner releases one charge. Reuse the current representation sizing and ByteLedger, without copying units or charging clones again.

Implementation scope is `workspace.rs` and its `workspace/tests.rs` unit tests. Preserve exact original-source coordinates, selected-value visibility, immediate freshness invalidation for new readers, read/search concurrency, extraction JSON, temporary admission, scratch accounting and cleanup. No schema, SDK, provider, persistence, configuration or dependency change is requested.

## Observable closure

These scenarios map to FIND-TASK-005-6 and REQ-019–020. Use deterministic pure Workspace tests in `workspace/tests.rs`; exercise actual producer/consumer handles, without sleeps or a server/Postgres harness.

1. Materialize mounted input units, including selected JSON, with a charged ledger. Keep the reader alive after materialization returns and after workspace release. Its units and canonical coordinates remain usable and charged; occupied capacity cannot be reused until the reader drops. Preserve R1's input-lifetime assertions.
   - **Evidence:** `workspace/tests.rs::input_readers_outlive_their_workspace_charged` holds an input reader past `drop(workspace)` and asserts the charge stays, the units are usable, and it returns to zero when the reader drops. It passed before the change, because R1's charge already travels with input units, so it is a regression guard and has no RED. R1's `input_units_stay_charged_until_released` (selected JSON pointers) still passes. **PASS**.
2. Extract JSON containing null/empty leaves, obtain multiple readers, then invalidate through `fs.write`. New readers cannot use stale provenance; retained readers keep the original units. Reader clones add no charge. Invalidation and dropping all but the last reader cannot free their occupied capacity; dropping the last releases it exactly once.
   - **Evidence:** `workspace/tests.rs::extracted_readers_keep_their_charge_until_the_last_drops`, `fs.write` case. Two readers share one charge; after the rewrite, `units_of` reports no view; the charge stays and the room can't be re-charged; the last reader keeps pointers `/0`–`/3`; the charge returns to zero once. RED before the change: `fs.write: readers keep the charge` (left ≠ right). **PASS**.
3. Repeat the retained-reader transition through digest-mismatch invalidation: extract to `/work/view.json`, retain readers from `units_of`, then call `std::fs::write(workspace.work_dir().join("view.json"), b"{}")` with bytes different from the extraction output. Bypass `Workspace::write`, which removes registration immediately. Call `units_of("/work/view.json")` again to trigger its digest check; assert that it reports no evidence view and removes registration, while retained readers still expose the original units and keep their charge until final release. Follow the direct-file-rewrite precedent in `extracted_documents_cite_their_original_pages_while_unchanged` (`workspace/tests.rs:1547`). Separately, with an unchanged registered output, drop the workspace before the last extracted reader and assert the same retention/release behavior. Exercise both read/search consumption paths through the shared owner; no tool serialization workaround.
   - **Evidence:** same test, `digest mismatch` case (`std::fs::write` of `{}`, then `units_of` reports no view and `views` is empty) and `workspace release` case (`drop(workspace)` with readers live). Both use the same retention and release assertions. They aren't separately RED: the test stopped at the `fs.write` case, and all three free the charge through the same view drop. `fs.read` and `fs.search` take their units from `Workspace::evidence`, which returns the shared `HeldUnits` and keeps it for the whole render or match. No tool is serialized. **PASS**.
4. Preserve R2's nonzero null/empty-leaf representation sizing and original pointers, temporary-versus-retained admission refusal, scratch limits and cleanup. A Busy extraction leaves no output or registered view and no leaked charge. Re-run existing freshness and input-lifetime regressions; do not weaken their assertions.
   - **Evidence:** `extracted_views_stay_charged_for_their_units`, `extraction_charges_process_memory_and_scratch`, `extracted_documents_cite_their_original_pages_while_unchanged` and `input_units_stay_charged_until_released` are unchanged and pass in the hosted run below. **PASS**.

**Structure:** `workspace.rs` replaces `HeldUnits { Arc<[Unit]>, _memory }` and `ExtractedView._memory` with one `EvidenceUnits { units: Box<[Unit]>, _memory }` behind `type HeldUnits = Arc<EvidenceUnits>`. `ExtractedView` holds that `HeldUnits`; `units_of` clones it, and `held` is the only constructor. `whole` and `cited` now return `Box<[Unit]>`, so no shareable backing array exists apart from its charge, and units are lent only through `Deref`. Sizing (`held`), the ledger and busy admission are unchanged, and no `_memory: None` reader remains.

**Commands:**

- `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=verification::hosted::workspace::tests::extracted_readers_keep_their_charge_until_the_last_drops) | test(=verification::hosted::workspace::tests::input_readers_outlive_their_workspace_charged)'`: RED as above, then 2 passed.
- `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(/verification::hosted::/)'"`: 48 passed.
- `mise run fmt`, `mise run lints`, `git diff --check`: clean.

**Status:** IMPLEMENTED. Behavior PASS. TDD PASS: the failing test came before the production change. Scenario 1 was already correct. Historical original-task TDD records stand. No waits were added or moved. The deferred items below are unchanged.

Find owning tasks with `mise tasks ls --hidden`; confirm actual names/selectors before RED. Record behavioral RED before production edits, focused GREEN and affected server regressions using repository mise runners under `TESTING.md`; no test names are prescribed. Keep Cargo-backed checks sequential. Any selected Postgres test needs the repository provisioning wrapper/lane. Run `mise run fmt`, `mise run lints`, and `git diff --check`. Record assertion locations and commands/results in these entries, plus structural inspection showing no admitted evidence-unit backing data can escape its charge. Preserve historical TDD records and existing task-specific L1/retrieval waivers; inventory added/moved waits. Return evidence for maintainer-initiated review, without automatically launching review, committing or pushing.

## Deferred follow-ups — not implemented here

Locations below are at the reviewed candidate; these remain open limits, not claims of complete workspace memory accounting.

- **Reference-collection ownership:** `workspace.rs:741,1304–1326` keeps admission in `Workspace.issued`, separately from the citations shared by `EvidenceReferences` in `crates/vala/vala-verify/src/blocks/tools.rs:451–457,481–486`. This is a latent detached-lifetime hazard, but the hosted session holds the workspace and collection together (`crates/wyrd/wyrd-server/src/verification/hosted/tools.rs:188–230`), and the Agent resolves IDs before dropping the session (`crates/vala/vala-verify/src/blocks/agent.rs:542–550`), as REQ-020 requires. No current production escape through this path is demonstrated. Moving `ByteCharge` (`crates/shared/wyrd-runtime/src/resources.rs:184`) into the Vala collection raises a dependency decision: `crates/vala/vala-verify/Cargo.toml:16–43` has no `wyrd-runtime` dependency, so this needs either a new dependency or a separately designed keepalive interface. Deferred because neither that cross-crate ownership decision nor a post-session collection lifetime is needed to fix the confirmed evidence-units defect. Leave issuance, session/Agent wiring and their existing tests unchanged.
- **Reserve-before-allocate builders and capacity accounting:** `workspace.rs:1773,1797,1842,1922,1998`. Construction precedes admission and estimates omit spare capacity. Deferred because controlling allocation peaks and buffer growth changes producers/accounting beyond the admitted-data lifetime fix; wrapping data alone does not solve it.
- **File-mode read/search admission:** `workspace.rs:1431,1616,2210`. Full-file text/line allocations need their own admission or streaming work. Deferred because these paths do not consume the charged evidence-unit owner.
- **Uncharged metadata:** input maps at `workspace.rs:908,1029`, view keys/nodes at `workspace.rs:2018`, frozen-tree names/directories at `workspace.rs:1180,1197,1208`. Deferred because sizing/admitting those containers is separate from custody of already admitted units.
- **Frozen publication ownership:** `workspace.rs:1139,2404` and `crates/wyrd/wyrd-server/src/verification/hosted/publications.rs:158`. Contents and charge remain separable; the current publisher retains both and no exercised escape was found. Deferred because changing publication ownership is a separate boundary from evidence readers.
- **Other workspace allocations:** result trees at `workspace.rs:2553`, directory walks at `workspace.rs:2370`, archive copy buffer at `workspace.rs:1037`, cached roots at `workspace.rs:78,531`. Deferred because these have different producers and lifetimes requiring separate sizing/admission analysis; they are not repaired by this owner change.
