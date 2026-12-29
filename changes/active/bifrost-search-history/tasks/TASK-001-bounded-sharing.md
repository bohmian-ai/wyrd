---
id: TASK-001
kind: implementation
status: in_progress
spec: SPEC-bifrost-search-history
spec_revision: 2
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008]
depends_on: []
---

# Reopen a captured request from a bounded shared region

[Approved contract](../spec.md) · [Design](../design/notes.md) · [Next task](TASK-002-representation.md)

A storage caller has final-order Variant rows from a gateway tool loop.
Build a region from declared arrays and reopen individual requests after
the input is gone. Deliver the flat reference path with exact interning,
selective replay and ordinary fallback together. This gives the next
task a working baseline whose costs and results it can compare directly.
The prefix decision and final savings verdict stay open.

## Owner and limits

[Gateway capture](../../../../crates/wyrd/wyrd-server-gateway/src/capture.rs#L367)
already produces redacted native values. Use the existing
[Variant builders](../../../../crates/shared/wyrd-queue/src/variant.rs#L165)
to supply equivalent rows in storage tests. The current [Variant layout](../../../../crates/vala/bifrost-storage/src/vortex/variant/mod.rs)
separates column children but cannot reuse ordered elements across rows.
Its [JSON comparison](../../../../crates/vala/bifrost-storage/src/vortex/variant/tests.rs#L192)
can miss a native type change. Compare native values directly.

Own the private history code and inline checks under
`crates/vala/bifrost-storage/src/vortex/variant`, with narrow
[crate exports](../../../../crates/vala/bifrost-storage/src/lib.rs).
Reuse the caller's [reservation](../../../../crates/vala/bifrost-storage/src/resources/mod.rs)
and workspace Zstd. Coordinate shared module declarations, storage manifest
and any resulting lockfile update with parallel text work. No dependency
on text or OLAP. Keep production paths, fork pins and the file layout
unchanged. No search adapter, semantic parsing of tools or server wiring.

## Acceptance and execution record

Use one set of small in-process fixtures across these entries. Record the
[actual evidence](../../../implementation-execution.md#execution-record)
beside each entry during delivery and link shared runs once.

1. **Declared inputs and exact replay · REQ-001, REQ-002, REQ-004.** Exercise the
   crate-root build and replay operations on the gateway array paths,
   literal dotted OTel key, unrelated steps and root array in REQ-001.
   Use repeated values large enough to observe sharing on each shape.
   Check an undeclared copy and scalar gateway input that resembles JSON
   stay ordinary. After dropping inputs and builder, compare complete
   rows, including a mixed two-path row, null states, empty and missing
   values, unrelated fields and original JSON bytes. On that two-path row,
   inspect residuals and retained backing allocations after close. Verify
   unbound fields are stored once and no residual or input slice keeps a
   second complete copy of a shared value alive. Malformed JSON stays
   ordinary. Invalid Variant fails. Inspect exports and dependency changes
   for leaked internals or production activation.
2. **Tool evidence and identity · REQ-002–004.** Reuse the request loop
   with parallel calls, a changed envelope, retry and nested large result.
   Check exact IDs, order, redactions and media references. Verify reuse
   of unchanged parts across compatible envelopes, including shifted native
   dictionaries. Force collisions between unequal names or types. Inspect
   references and frames for identical bytes under each scope boundary,
   changed part splits, changed classes and the restricted default. A
   correct round trip alone could hide forbidden sharing.
3. **Selected reads · REQ-004, REQ-005.** Use the six-row branch and
   controls in the spec. Verify four distinct parts, six endpoints, 13
   uses and five rows with B. Preserve repeated positions and changed
   separators. Derive expected frames from the fixture independently of
   decoder traces. On a cold read of both AB rows, decode each needed
   frame once, skip C and D and assemble no sibling even when bytes share
   a frame. Read each branch to exercise the skipped frames. Invalid
   selected ranges, lengths and undecodable frames fail without partial rows.
4. **Bounded operation · REQ-006.** Use the existing [reservation test
   pattern](../../../../crates/vala/bifrost-storage/src/resources/memory_tests.rs#L296)
   to observe charges across exact fit, rollover, oversize, competing
   bindings and refused close. The first fitting binding wins when order
   reverses. Rollover retries the whole row once with only working space
   recovered. Check rows and elements survive exactly once. Mandatory
   refusal or cancellation during long-string parsing or replay returns
   no partial result and releases temporary charges. Retained charges
   last until the final owner drops. Audit growth and interruption points
   against the byte and entry bounds.
5. **Flat costs and fallback · REQ-007, REQ-008.** Freeze the 16-row
   growing input once. Compare the real flat path with the specified
   equal-granularity ordinary frames. Independently sum compressed lengths
   and full retained capacities after close. Report peak scratch separately.
   With capacity and reuse, a tie stays ordinary and one byte saved selects
   sharing. Weak repetition with a net loss and unique data stay ordinary.
   Repeat with the same grant and compare choices and region boundaries.
   Verify actual reuse on admitted inputs. Preserve the measured flat cost
   even if ordinary storage wins. Only TASK-002 requires the final selected
   representation to beat ordinary storage on this fixture.

## Verification scope for both tasks

Use [focused Rust checks](../../../../TESTING.md#focused-rust-checks).
Select confirmed inline cases with `mise run dev:test -- bifrost-storage`
and an exact nextest filter. The [runner](../../../../mise.toml#L90) fails
on empty selection. No services, special features or timing runs. At
handoff cover the changed library and inline tests in one applicable
Clippy invocation plus applicable format, dependency, tenant and Bifrost
file-size checks. Serialize Cargo runs on a shared checkout or target.

Credit selected CI and equivalent integrated results once under
[verification scope](../../../../TESTING.md#which-lane-do-i-run), including
the required Bifrost gate. Document any uncovered risk before widening
local checks. No new journey, benchmark or production acceptance in this
packet.
