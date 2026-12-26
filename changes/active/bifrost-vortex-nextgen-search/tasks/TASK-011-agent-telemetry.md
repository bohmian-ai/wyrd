---
id: TASK-011
kind: implementation
status: proposed
spec: SPEC-bifrost-vortex-search-engine
spec_revision: 4
requirements: [REQ-004, REQ-009, REQ-012, REQ-013, REQ-015, REQ-016, REQ-017, REQ-018, REQ-019, REQ-022]
depends_on: [TASK-005, TASK-006, TASK-008]
---

# A3 storage and T1 — Store agent histories and retrieve traces and conversations

[Source and acceptance rules](../plan.md#source-and-acceptance) · [Approved contract](../spec.md) · [Design](../design/notes.md#agent-retrieval-and-storage-decisions)

**Deferred until [G](../plan.md#phase-2--integration-prerequisite-g).** Use the [integration rules](../plan.md#integration-proof) on the pinned merged base. No production edits before independent acceptance. Benchmark hold applies.

Activate managed history storage in cases 1–2 and exact lookup in
cases 3–4. Both consume 008 file support. Pin the first revision that
uses either layout on real spans for 013 case 4. Neither path calls
ranked discovery. Deliver the mixed history corpus to 012 cases 3–4.

## From OTLP and bulk to SDK detail without ranking

008 provides the current edition and reader rollout. Apply 005 and 006
in the same writer after ordering. Follow `tables/traces/projection.rs`
and `vortex/variant/{writer,reader}.rs` at `WyrdVariantStrategy` and
`VariantReader`. Preserve the enclosing nulls, adaptive typed leaves,
metadata dictionary and untouched residual. References replace only
the selected value in the final file. Retain the supplied source binding.
No references in WAL, learned ingest layout, logical Arrow or another file.
Reuse 008's policy owner for managed nested selections, never a capture
setting. Preserve Scribe's sample and one-object fence. Forge decodes
with the source binding and builds local IDs under the output definition.
No discovery dependency.

## From a known ID to the required projection

Use 006 on 008's shared writer and Forge rewrite. Keep hourly service/time
ordering. Resolve scalar owner and conversation keys and repeated targets
from `tables/traces/spans.rs`. In Oracle use exact binary comparisons,
covered local selections and full visible fallback across live, hot and
old files. Use one cut per request. Feed the existing UI queries in
`crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/observe.ts`,
`wyrd-client/src/bifrost/facade.rs::trace_timeline` under crates/shared
and `crates/wyrd/wyrd-server/src/verification/hosted/traces.rs`.
No new timeline API, implicit time window or global routing catalog.

## Acceptance in order

1. **Open captured evidence (004, 009, 013, 015–018, 022).** Send
   TASK-005's branches, retries, escaped and typed inputs over real OTLP
   and server-described bulk in separate runs. Through the ordinary SDK
   detail projection verify original rows on live and sealed data.
   Inspect actual file structure per 005/006 and coverage. Repeat with
   the two owner-defined source bindings and a missing field. Verify
   nested tool exclusion, unauthorized and stale edits and separate
   opt-in through a versioned layout edit. On a deep chain inspect actual range
   submissions for a selected endpoint with ancestors sharing a range.
   Require a batched gather, and reject one request per ancestor.
   No double residual, no prompt
   decoding for promoted-only projections, no history work delaying ack.
   Fragment one call per file and do not claim cross-file sharing.
2. **Recover surviving evidence (009, 012, 015, 018, 022).** Force grant
   boundaries and failed finalization from 005 at the writer. Verify
   fallback, released reservations, corrupt-reference error and independent
   reads after restart. Rewrite surviving rows together after deleting a
   branch. Inspect replacement IDs, reachable parts and recomputed postings.
   No retained dead part or stale match in new files. Compare original
   values, roles, endpoints and evidence before and after compaction
   through both readers. Hand the mixed corpus to 012 for ranked parity.
3. **Locate a failing call (004, 009, 013, 015, 016, 019, 022).**
   Submit 006's cross-hour corpus with duplicate and late links,
   foreign tenant, direct and indirect traces. Execute real waterfall
   and detail queries. Check metadata order and zero logical prompt
   decodes with positive cold detail control. Open a tiny call next to
   a large result. Record actual fetched and decompressed ranges. Verify
   full ID, role and original contents. Compare conversation equality
   separately including missing IDs and retries across midnight.
4. **Follow the right relationships (004, 012, 013, 015, 017, 019).**
   Through hosted verification keep target only with the 10,001 overflow
   probe. SDK timeline returns target and every span of directly inbound
   traces, first copy per trace/span in start, trace, span order. Apply
   visibility to linking rows before expansion. Require positive binary
   owner and reverse probes, conversation lookup and dictionary equality
   for agent, model and tool names on dictionary-encoded inputs. Verify
   promoted fields and authorized exact attribute extraction when no
   promotion exists. Verify IDs bypass lexical matching. Remove
   matching-file coverage, require exact scan and
   identical results. A lost worker fails with released capture. Repeat
   after Forge. Group promoted failures and tokens through SQL without
   decoding prompts. Aggregate one model call before joining three tool
   children, preserving its token total. Use recorded identifiers only.

## Verification

Use the [integration proof and runner map](../plan.md#integration-proof). Record verified selectors, controls and revisions on the cases. Use OTLP trace export, SDK Variant tables and detail, Scribe and Forge journeys. Reuse 005/006 owner controls. On G establish behavioral RED for existing canonical-only span writes by inspecting real outputs for absent sharing while detail round trips succeed. New policy and byte layouts have TDD `NOT_APPLICABLE`.

Use the SDK trace_timeline journey, OTLP, Oracle and hosted verifier harness. On G pin the four existing projection results and a covered activation assertion that fails on scan-only behavior. Require an uncovered scan control. New index creation TDD `NOT_APPLICABLE`. Repeat with case 1’s deep history on a cold reader for combined qualification.
Compare submitted range count to the known shared ranges. A separate
request per ancestor must fail even if reconstruction is exact.
