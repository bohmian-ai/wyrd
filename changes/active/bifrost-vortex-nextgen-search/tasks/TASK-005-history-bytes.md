---
id: TASK-005
kind: implementation
status: proposed
spec: SPEC-bifrost-vortex-search-engine
spec_revision: 4
requirements: [REQ-012, REQ-016, REQ-018, REQ-022]
depends_on: [TASK-002]
---

# Reopen lossless agent histories from independent bytes

[Source and acceptance rules](../plan.md#source-and-acceptance) · [Approved contract](../spec.md) · [Design](../design/notes.md#agent-history-storage-first-a3-storage-req-018)

New component under REQ-016. TDD `NOT_APPLICABLE`. Use supplied inputs only. No production registration, integration, catalog reads or benchmark runs.

## From a captured span to a recovered call

Start at `crates/vala/vala-bifrost-redux/src`. Feed the same canonical
RecordBatch shape from `tables/traces/projection.rs::project_resource_spans`
and bulk using `tables/traces/spans.rs`. Reuse TASK-002's
`vortex/variant/history/{encode,region,decode,occurrences}.rs`.
`HistoryRegion::encode` currently produces a process-local store.
Make its sealed content readable after that store and input are gone.
Do not depend on A1's retained Arrow column handles or dictionary
pointers. Keep unrelated columns with their existing owner and supply those
same logical columns on reopen. Retain only the selected representation
and required metadata in the encoded ranges. Keep the representation suitable for embedding beside Variant in the
existing object. Do not serialize the input batch as a recovery shortcut.

Move selection of input and output keys out of the storage operation
in `history/plan.rs` to the trace owner's mapping. Pass resolved selections
from supplied definitions, retaining containing field identity, source path,
shape and original envelope. Preserve current default extraction and A1
callers. No change to OTLP acceptance, managed schema or WAL.
Use region-relative, validated references for parts, ordered parent nodes
and per-row endpoints. Keep payload locations separately addressable
for later gathers. Retain native dictionary meaning and JSON spelling.
Reuse `HistoryWork` for precharge, rollback, cancellation and release.
Keep working allocations and retained output charged to their respective
finite grants. Transfer ownership only at complete region boundaries.
Use `HistoryError` for required resource, cancellation and corrupt-data
failures. Preserve the contract of the existing default A1 entry points.
Keep current production trace projection untouched during this slice.
See [Variant recovery](../../../../architecture/bifrost-design.md#variant-shredding).

## Acceptance in order

1. **Recover the recorded evidence (016, 018, 022).** Extend A1
   `history/acceptance.rs` with both input shapes. Seal, discard the
   builder, input and live region, then reopen the history from its bytes
   and retained source binding. Supply unrelated columns separately.
   Compare decoded columns against independent originals, including
   missing versus null, redactions, typed numbers and byte-exact JSON
   with escapes and ordering. Unknown and malformed content must
   round-trip without inferred text. Preserve tool restrictions.

   In one admitted region encode A, AB, ABC, ABD, BD, a retry of AB
   and ABB with identical copies of each repeated part. Force hash
   collisions and observe actual byte comparisons. Inspect the sealed
   payload ranges and follow their references after reopen. Require
   exactly four stored parts, one each for A, B, C and D despite the
   collisions. Every B position, including both in ABB, must resolve
   to the same stored B while retaining its own occurrence. ABC, ABD
   and ABB must extend the AB node used by AB itself. BD starts
   separately. Keep the retry distinguishable by row even if it shares
   the endpoint. Reject flat lists and a second full residual history.

   For each logical input and output field, put distinguishable text
   at two candidate source paths in the same attributes. Supply two
   trace-owner bindings that select different paths in turn. Include a
   row missing the selected key while the other is present. Confirm
   sharing on eligible rows. After switching bindings, reopen the earlier
   bytes using their original binding. For each binding compare the
   complete occurrence multiset against independent labels as in A1,
   including row, logical field, role, part kind, message and part
   ordinals, decoded text and multiplicity. No unselected path may
   supply an occurrence, even when the selected key is missing.
   Reconstruct both original spellings and values without changing
   tool classification or restrictions.

2. **Read independently under pressure (012, 016, 018, 022).** Use A1's
   collision and refused-finalization controls, exact fit, one byte short,
   zero optional grant and one oversized history. Inspect actual peak
   charged bytes including finalization, seal before retry and count a
   single retry in an empty region. Reopen each region without neighbors.
   Force canonical fallback on the same two bindings from case 1. Verify
   no partial references and repeat the original-value, restriction and
   occurrence checks with the same labels. Recognizable text must remain
   exactly searchable. Cancel during work and separately exhaust required
   write output. Observe errors and released optional grants.

   Keep a valid nonempty sealed region live with sufficient retained
   output capacity. Measure positive required read work on a successful
   reopen and decode. Leave the read grant one byte short of that peak
   with the output grant unchanged. Observe actual refusal before growth,
   `HistoryError::Resource`, no partial result and temporary read charges
   back at their pre-call level. Restore the grant and recover the same
   bytes successfully. Track the positive charge for the retained bytes
   across failure and retry. It must remain while the owner is live and
   return to baseline on drop. Separately damage a required parent or
   part range and require a corrupt read, never an empty history. Prove
   the same undamaged input succeeds.

## Verification

Use inline Rust owner tests in `vala-bifrost-redux` with the actual Arrow inputs and caller-owned grants. Follow the [component lane](../plan.md#component-lane). Record selectors and results on the numbered cases when implemented.

### Implementation evidence (`a90a6e71888a05543da10dd83d91fe22a952835d`)

- **Base revision:** `d1799b41a48a895090f9a4d02b1d1b2d3a762a75`
- **Candidate revision:** `a90a6e71888a05543da10dd83d91fe22a952835d`
- **Prior acceptance:** [task-005-acceptance-02/verdict.md](../review/task-005-acceptance-02/verdict.md) (`ACCEPTANCE_READY`, TDD `NOT_APPLICABLE`)
- **Case 1 selectors (`crates/vala/vala-bifrost-redux/src/vortex/variant/history/acceptance.rs`):**
  - `vortex::variant::history::acceptance::detached_evidence_recovery_across_otlp_and_bulk_shapes` — PASS
  - `vortex::variant::history::acceptance::sealed_prefix_topology_and_physical_part_uniqueness_under_collisions` — PASS
  - `vortex::variant::history::acceptance::dual_trace_owner_bindings_switch_and_independent_reopen` — PASS
- **Case 2 selectors (`crates/vala/vala-bifrost-redux/src/vortex/variant/history/acceptance.rs`):**
  - `vortex::variant::history::acceptance::writer_admission_rollover_retry_and_standalone_region_reopen` — PASS
  - `vortex::variant::history::acceptance::forced_canonical_fallback_on_dual_bindings_and_exact_text_search` — PASS
  - `vortex::variant::history::acceptance::cancellation_and_separate_required_write_output_exhaustion` — PASS
  - `vortex::variant::history::acceptance::live_sealed_region_required_read_admission_and_retained_charge_lifetime` — PASS
  - `vortex::variant::history::acceptance::separate_parent_link_and_part_range_corruption_rejected` — PASS
- **Commands executed on `a90a6e71888a05543da10dd83d91fe22a952835d`:**
  1. `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=vortex::variant::history::acceptance::detached_evidence_recovery_across_otlp_and_bulk_shapes) | test(=vortex::variant::history::acceptance::sealed_prefix_topology_and_physical_part_uniqueness_under_collisions) | test(=vortex::variant::history::acceptance::dual_trace_owner_bindings_switch_and_independent_reopen) | test(=vortex::variant::history::acceptance::writer_admission_rollover_retry_and_standalone_region_reopen) | test(=vortex::variant::history::acceptance::forced_canonical_fallback_on_dual_bindings_and_exact_text_search) | test(=vortex::variant::history::acceptance::cancellation_and_separate_required_write_output_exhaustion) | test(=vortex::variant::history::acceptance::live_sealed_region_required_read_admission_and_retained_charge_lifetime) | test(=vortex::variant::history::acceptance::separate_parent_link_and_part_range_corruption_rejected)' --no-capture` — `8 tests run: 8 passed, 2001 skipped` (run ID `e8f7d0a4-cfa9-4b41-a3ce-b4b8288a062c`)
  2. `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(/^vortex::(text|variant::history)::|tables::traces::/)' --no-capture` — `121 tests run: 121 passed, 1888 skipped`
  3. `mise run fmt:check` — exit 0
  4. `mise run lints` — exit 0 (`--workspace --all-features --all-targets` and `-p wyrd-server --bin wyrd-server`)
  5. `mise run lint:bifrost:file-lines` — exit 0 (`oracle=269 storage=19 vortex=41 files; max=2490/2500 lines`)
  6. `mise exec -- git diff --check d1799b41a48a895090f9a4d02b1d1b2d3a762a75..HEAD` — exit 0
- **Non-goals preserved:** No changes to OTLP trace projection, managed schema, WAL, catalog reads, writer registration, wire contracts, or benchmarks.
