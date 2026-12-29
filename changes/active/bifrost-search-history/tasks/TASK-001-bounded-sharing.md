---
id: TASK-001
kind: implementation
status: complete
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

   - **Evidence.** `declared_shapes_share_and_replay`, `two_bindings_share_one_residual`,
     `json_looking_text_stays_ordinary_under_a_native_binding`,
     `invalid_variant_fails_the_build` and
     `values_at_the_size_limit_are_never_rebuilt_larger` pass. A binding also names
     its encoding (`Native` or `JsonText`), which is how scalar gateway input stays
     unparsed. Every input buffer carries an owner that is gone before replay. Copies
     are counted across all frames decoded with plain Zstd, and an independent sum of
     the retained allocations matches the charge. Thirteen raw values, including
     out-of-domain numbers and overlapping fields, are accepted or refused exactly as
     the ingest validator does. The only exports are the ten `History*` types. The only
     manifest change is workspace `zstd`. No production caller exists. Declarations are
     checked by `build`, so a path declared twice fails there and not in the constructor.
2. **Tool evidence and identity · REQ-002–004.** Reuse the request loop
   with parallel calls, a changed envelope, retry and nested large result.
   Check exact IDs, order, redactions and media references. Verify reuse
   of unchanged parts across compatible envelopes, including shifted native
   dictionaries. Force collisions between unequal names or types. Inspect
   references and frames for identical bytes under each scope boundary,
   changed part splits, changed classes and the restricted default. A
   correct round trip alone could hide forbidden sharing.

   - **Evidence.** `tool_result_is_shared_across_envelopes_and_kept_out_of_other_frames`,
     `identical_bytes_stay_apart_across_boundaries`,
     `classes_and_encodings_stay_apart` and
     `sharing_compares_resolved_values_not_hashes` pass, the last three also with every
     hash forced equal. Small texts of two classes never share a frame, and the same
     bytes in a native and a JSON array are stored for each. One builder serves one
     tenant, table, output and access boundary, so segments of different scopes have
     no common storage. No test compares two scopes.
3. **Selected reads · REQ-004, REQ-005.** Use the six-row branch and
   controls in the spec. Verify four distinct parts, six endpoints, 13
   uses and five rows with B. Preserve repeated positions and changed
   separators. Derive expected frames from the fixture independently of
   decoder traces. On a cold read of both AB rows, decode each needed
   frame once, skip C and D and assemble no sibling even when bytes share
   a frame. Read each branch to exercise the skipped frames. Invalid
   selected ranges, lengths and undecodable frames fail without partial rows.

   - **Evidence.** `replay_decodes_only_the_selected_branches`,
     `damaged_branches_fail_without_partial_rows` and `repeats_and_separators_survive`
     pass. Expected frames come from the fixture text, not the decoder trace. Reading A
     decodes the frame it shares with B but follows only A's element and part. A span
     starting past its own frame, or running on from a frame closed early, is refused
     even when the next frame could supply the bytes. A selected frame recorded as one
     byte over the 64 KiB frame limit is corrupt in shared and ordinary regions alike,
     before anything is sized from it.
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

   - **Evidence.** `every_grant_conserves_rows`,
     `the_first_declared_binding_wins_a_tight_grant`, `charges_follow_the_last_owner`,
     `cancellation_interrupts_long_work`, `cancellation_interrupts_many_small_entries`
     and `codec_contexts_stay_within_their_charges` pass. The grant sweep reaches all-ordinary, rollover, refused-close and
     single-region outcomes. Replay keeps its whole grant until scratch is gone and the
     arrays exist, checked by a pool that looks for live scratch whenever bytes come
     back. The same pool cancels at that last step, and both operations then return
     `Cancelled`. Four mid-operation checks call the JSON scanner, region replay, row
     admission and residual writer directly with a cancelled token, because the public
     operations refuse it on entry. Arrow checks all
     offsets of an array in one pass, so replay returns each column as consecutive arrays
     of at most 4,096 rows over shared buffers and checks for cancellation before each.
     A 9,000-row selection replays exactly that way, and a cancelled one stops early and
     releases its charge. A 9,000-part JSON string stops inside its envelope loop.
     `cancellation_interrupts_a_json_scan` covers the JSON scanner, which reports exactly
     the bytes it is about to consume. A string of 10,923 Unicode escapes, just over
     64 KiB, stops inside its first interval. With an escape next to the second check the
     two checks are at most 65,536 bytes apart, located by a test-only check counter. A
     scan resumed after a full interval of other work checks first. Decoding a frame reports
     clearing and decompressing its buffer separately, for shared and ordinary replay.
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

   - **Evidence.** `sixteen_growing_calls_cost_less_shared` and
     `sharing_without_a_saving_is_declined` pass. On the 16-row fixture flat references
     retain 51,278 bytes against 295,756 for the 64 KiB ordinary control, with
     1,552,844 bytes of peak scratch. Reading each row alone decodes 1,014,891 bytes
     and visits 272 references. One batch of all rows decodes 67,296 bytes and visits
     272. The test sums retained bytes and the control itself, and the control's
     frames decode to the original rows. Retained bytes include the
     scope, which the savings decision now counts once per segment. Varying the access
     boundary by one byte shows a tie staying ordinary and one saved byte sharing.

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

### Handoff run

Tested revision `c8edfe22ae11` on macOS arm64. All commands passed.

- `mise run dev:test -- bifrost-storage 'test(/^vortex::variant::/)'`: 37 passed,
  21 of them new
- `mise exec -- cargo clippy --locked -p bifrost-storage --lib --tests -- -D warnings`
- `mise run fmt:check`, `mise run check:deps`, `mise run check:tenant-isolation`,
  `mise run lint:bifrost:file-lines` and `git diff --check`

Temporary faults were tried against the tests in five rounds. Eight on the first
candidate exposed two weak assertions, a missing binding comparison and a skipped
undo on rollover, which were tightened. The second round removed the numeric and
overlap checks, span checks, class frame breaks, encoding separation, scope cost,
strict saving, late cancellation checks, two loop checks and the late release.
The third removed the array split, its cancellation check, the envelope check, the
frame length check, the duplicate path check and the spare scope capacity.
The fourth restored the earlier JSON scanner and removed the second decode report.
The fifth restored both earlier JSON scanners.
Each fault failed the test meant to catch it. Metering of the class lookup, vector
growth, the compressed frame copy, the duplicate path check and the field overlap
check has no test of its own. The Bifrost gate and CI have not run.
