---
id: TASK-008
kind: implementation
status: proposed
spec: SPEC-bifrost-vortex-search-engine
spec_revision: 4
requirements: [REQ-002, REQ-004, REQ-008, REQ-009, REQ-012, REQ-013, REQ-015, REQ-016, REQ-022, REQ-023]
depends_on: [TASK-005, TASK-006]
---

# E3 — Integrate schema policy, Vortex readers and the single writer

[Source and acceptance rules](../plan.md#source-and-acceptance) · [Approved contract](../spec.md) · [Design](../design/notes.md#production-work-after-handoff)

**Deferred until [G](../plan.md#phase-2--integration-prerequisite-g).** Use the [integration rules](../plan.md#integration-proof) on the pinned merged base. No production edits before independent acceptance. Benchmark hold applies.

## From a table definition to an independently readable object

Use 005 history, 006 text, identifier and shared occurrence byte
contracts to freeze all three layouts together. One integration owner
coordinates edition declarations and writer changes. Follow
[edition rollout](../../../../architecture/bifrost-design.md#vortex-write-editions).
In `vortex/edition.rs` extend `initialize` and
`wyrd_table_strategy`. Register readers first, including Variant recovery
and index-independent reads. Verify the ID against G. Keep the sole
old write edition through rollout. Only after all readers support the
edition switch the existing `vortex/mod.rs::BifrostVortexWriter` for
every table. No negotiation by table or older writer on refusal.

Resolve `PhysicalLayoutWire` and `PhysicalLayoutEdit` in
`crates/wyrd-spec/src/vala/api.rs`, the client table configuration,
server `bifrost/service.rs` and Redux `catalog/layout.rs`,
`catalog/bifrost_catalog.rs::{BifrostCatalog,TableDefinition}`.
Use the same retained definition for validation, admission, seal and
reader binding. Return coverage via existing authorized description.
Use the shared post-sort path reached by `scribe/parquet_writer.rs`,
`bulk/sealer.rs` and `forge/managed/vortex/writer.rs`. 011
activates specialized span output later. Limit this slice to file support,
text policy and log/custom publication.

## Acceptance in order

1. **Read before enabling writes (009, 012, 016, 022).** At the real
   edition owner reopen both older editions and independently encoded
   ranges for each new layout through both readers. Reject unsupported
   readers. Verify rollout order, preserved old files and no table-version
   edit at cutover. Pin the existing writer baseline at G before changing
   the current edition. Inspect emitted edition on an ordinary table after
   cutover, including on the unindexed path. No new optional sections,
   branches or reservations there. Repeat old-edition compatibility.
2. **Choose what to index (004, 008, 022).** Register two custom strings
   and index one. Exercise omission, replacement, post-rename resolution,
   analyzer revision change, disable and unrelated edit through the
   client's real register/alter/describe operations. Inspect retained IDs,
   exact version movement, separate compatible, incompatible, uncovered
   file/byte totals and live data. Reject duplicates, unknown, protected,
   non-text, ambiguous, unauthorized and stale edits without mutation.
   Before disable, require positive
   posting reads on a known matching file. Disable without rewriting it,
   rerun the same query, require zero posting reads for that field and
   positive exact evaluation with identical answers. Re-enable only under
   a valid version. Neither enable nor disable launches
   a historical job. Include the default OTLP string-body policy.
3. **Publish and query (002, 008, 009, 012, 013, 015, 016, 023).**
   Inspect actual sorted OTLP, bulk and Forge output, nulls, reordering
   and deletes. Force admission failure during build and finalization
   with observed precharge. Verify whole-field fallback, unchanged
   edition, no orphan ranges, one object per direct claim and release.
   Corruption and required read/write failures propagate. Verify original
   values independently of postings. Run 009 case 3 first for predicates
   and positions. Preserve that first equally indexed log checkpoint before
   011 extends physical write and scan selection to spans.
   The three readers are already registered, but no production span
   selection may have been activated. Preserve working custom parity,
   log input checksum, policy, coverage and the first matched revision. Record the shared
   milestone under 013 case 3 without timing during the hold.
   Repeat parity with scores after 009 case 2 on the joint revision.

## Benchmark amendment

Follow the [two-stage ClickBench-style benchmark specification](../design/task-008-benchmarks.md).
The [benchmark hold](../plan.md#benchmark-hold) remains active. Preserve
the controls above without timing. Run no mini benchmarks, full benchmarks
or profiles until release and separate authorization.

1. **Write** generated input or supplied `--file` data with no time limit.
   Use `--keep-state` to preserve verified indexed and unindexed Vortex
   files and detached component fixtures.
2. **Open and search** immutable fixtures with `--reuse-state`. Target
   under 60 seconds for the default unprofiled sweep on the calibrated
   host. Report RSS, governed memory, heap peaks, retained bytes and
   allocation counts and bytes. Keep exact allocation replays, samply,
   mimalloc heap profiles and `work_diagnostics.json` outside clean timing.

TASK-008 measures real OTLP log and custom text files. Report identity and
history separately as detached components. [TASK-011](TASK-011-agent-telemetry.md)
owns managed span publication and lookup. [TASK-013](TASK-013-log-search.md)
retains the joint 008/009 milestone comparison, integrated costs and
ClickBench and SearchBench qualification. These diagnostics replace no
functional acceptance or qualification evidence.

## Verification

Use the [integration proof and runner map](../plan.md#integration-proof). Record verified selectors, controls and revisions on the cases. Use edition/tests.rs under vortex, catalog and Variant tests, Scribe claim, bulk load, Forge and SDK table journeys. New layout/policy TDD `NOT_APPLICABLE`. Current-edition selection changes existing writes. On G pin an actual writer inspection asserting the new edition after cutover, observe the prior edition as RED with successful old reads as control, and submit this case before edits.
