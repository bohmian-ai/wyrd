---
id: TASK-002
kind: implementation
status: complete
spec: SPEC-bifrost-vortex-search-engine
spec_revision: 3
requirements: [REQ-016, REQ-018]
depends_on: []
---

# A1 — Reconstruct captured histories from local references

Given the canonical projected or bulk span batch, retain exactly what
each model call saw and expose each occurrence to A2. The [local history
design](../research/agent-trace-content.md#sharing-history-without-losing-evidence)
and [REQ-018](../spec.md#req-018--lossless-local-history-sharing) select
prefix sharing. Flat lists are a later measurement control.

## Current status

Commit `3a0bf969a` added history encoding, reconstruction and occurrence
iteration in `vortex/variant/history`. Fixes continued through `14178306f`.
The initial acceptance file matched [the reviewed source](acceptance/a1.rs)
byte for byte. Commit `8dc967c9b` changed the expected label slice to an
inclusive range.

The maintainer confirmed that this implementation passed review. The
commits above identify the available code. The original candidate report
and its exact tested revision are absent from this copy.

## Ownership and implementation

- In `crates/vala/vala-bifrost-redux/src/vortex/variant/history/mod.rs`,
  beside `VariantReader` and `WyrdVariantStrategy`, add the reversible
  in-memory history owner. Declare it from `vortex/variant/mod.rs`. Consume
  the canonical `RecordBatch` already produced by `tables/traces/projection.rs`
  or the same canonical schema from bulk. Do not edit ingestion, schema,
  persisted Variant layout, writers, reader registration or query paths.
- `HistoryRegion::encode(&RecordBatch, &mut HistoryWork)` returns owned
  region data, occurrence coordinates and canonical fallback for unsupported
  or refused values. `decode(&mut HistoryWork)` returns the original logical
  batch. Scope each call to a single tenant and file. A2 consumes the
  occurrence iterator including row, field, optional role, kind, zero-based
  message and part ordinals and decoded eligible text. Preserve source
  coordinates, envelopes and recorded JSON strings, including original
  escape spelling. Keep native arrays typed. Do not infer missing content
  or fetch references. Classify nested tool responses separately.
- Intern exact parts using equality after hashing. Key prefixes by parent
  and exact ordered message, including its envelope. Never infer history
  from unrelated span identity. Keep references and their targets together.
  Avoid a second complete residual and recursive unbounded reconstruction.
  Do not add scoring or tokenization. Output goes to A2 and later A3.
- Use the existing reservation model with the caller's byte grant. Charge
  before any allocation including finalization. Commit only complete
  histories. On a full region finish it, retry that history once in an
  empty region, then retain the canonical input on optional refusal. Discard
  unpublished references before fallback. Propagate required resource,
  corruption and cancellation errors without partial decoded output.
- Test probes must observe actual interning comparisons, parent edges,
  retained bytes, reservation transitions, growth, finalization and retries.
  Force collisions at hashing, refusal at the final reservation and corruption
  in stored references. Tests may observe and perturb these seams only.
  Never replace real evidence with reconstructed expected metadata.

## Handoff to A2

In `variant/history/encode.rs`, staging overflow on a nonempty builder
seals earlier complete rows and retries the current row once. Overflow
on an empty builder, a failed retry or refusal of the final reservation
leaves that row canonical. Final refusal never triggers another attempt.
If the sealed region or its directory cannot be retained, keep the
affected rows canonical. Neither path publishes dangling references.

`HistoryWork::new` separates temporary working bytes from retained
output. A `HistoryRegion` owns sealed regions and their directory, shares
the unchanged Arrow columns and retains the original attribute buffers
when canonical rows need them. Releasing scratch does not release live
output. Required read failures return `HistoryError` to the consumer.

`HistoryRegion::occurrences(&mut HistoryWork)` can fail both at setup and
while iterating. Each `Occurrence` identifies the original row, field,
role, kind, message and part. Escaped canonical text borrows the work
buffer until its next exclusive use or drop. Finish using those borrows
before reusing that work. Dropping the iterator alone does not release
lent text. The owning implementation is in `history/occurrences.rs` and
`history/work.rs`. Use the row to read the retained trace and span IDs.

## Acceptance in order

The [reviewed test source](acceptance/a1.rs) was installed at
`crates/vala/vala-bifrost-redux/src/vortex/variant/history/acceptance.rs`
under `#[cfg(test)] mod acceptance;` in the history module. These three
in-process checks call the actual projection and consume the resulting
canonical batch. Shared comparison at lines 58–77 verifies typed values and
other columns. A3 retains responsibility for real bulk, storage and SDK proof.

1. **Share branches (016/018).** `share_exact_prefixes` (136–169)
   forces hash collisions over A, AB, ABC, ABD, BD, a retry and ABB.
   Inspect actual parents, four distinct parts, every occurrence including
   repeated B, reconstruction and release. Hash-only merging must fail.
2. **Recover original evidence (016/018).** `preserve_typed_and_opaque_parts`
   (172–246) projects native arrays and escaped strings, multiple messages
   and parts, differing and absent roles, both fields on one row and scalar
   and nested tool responses. Compare typed values and spelling. The shared
   comparator (100–132) consumes each expected coordinate exactly once.
   A constant field, role or part, ordinary tool duplicate, missing or
   fabricated occurrence fails even with perfect reconstruction.
3. **Respect the grant (016/018).** `region_admission_and_recovery`
   (373–475, helpers 249–370) measures individual fit, then forces AB/CD
   overflow. Attribute one fresh-region retry to CD and walk both committed
   chains through their local part targets. Repeat with an oversized second
   history and finalization refusal after staging. Check retained AB,
   absence of partial references, optional release while fallback lives,
   and exact occurrence and decode parity on every fallback including
   one-byte-short and zero. Leave one byte short on a required read, then
   corrupt a parent and recover on the same released reader. Compare a
   complete projected 8,192-part history with cancellation after its first
   processed part. Require typed failure, positive incomplete processing
   through exit and full release. No polling interval is prescribed.

**Probe contract for the corrected source.** The fallible occurrence iterator
takes caller read work for canonical fallback. Compare original attribute
key and recorded part kind, including tool response classification, without
requiring a traversal order. Use actual stored edges and published references
independently of decode. Record row, region and occupancy at real overflows
and retries. Refuse the chosen row's final reservation after staging. Keep
the committed region separate from optional charges for the retry.
Apply the [capacity probe rules](TASK-001-e1.md#acceptance-in-order)
to encode, occurrence scratch and required decode including competing
reservations. In `recovered` (280–289), check the entire occurrence traversal
before resetting observations for decode. Allow zero-growth streaming.
When executable, introduce an isolated uncharged temporary allocation
during the 2,048-part canonical fallback traversal and release it before
return. Require the occurrence accounting assertion to fail even with
correct tuples and zero final balance. Keep decode checks separate. Check a
real isolated uncharged growth and measure processing at injection and
through exit. When executable, demonstrate that discarding CD, omitting
fallback occurrences, leaking scratch or postponing cancellation until
completion fails the corresponding check.

```sh
mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=vortex::variant::history::acceptance::share_exact_prefixes) | test(=vortex::variant::history::acceptance::preserve_typed_and_opaque_parts) | test(=vortex::variant::history::acceptance::region_admission_and_recovery)'
```

**Regression check at `14178306f`** — The exact selection above passed
all 3 cases in nextest run `2d37344d-5038-4130-9656-f48663e91185`.
All 28 tests in this component also passed in the
[combined run](../plan.md#component-verification).

**Baseline for 1–3.** The initial snapshot lacked a history component. RED deferred, TDD
`NOT_APPLICABLE`. First review SHA-256
`f449a3d8cf206f2779dcc61582909e92104effdd9f6dd870f56fc57e117e5731`.
Second review SHA-256
`2df516ec973ca8f53d5ae0e5ff2e4748055d65a602d769a0053aa7421d60ed41`.
After the [FIND-002-2 follow-up](../review/phase-1-acceptance-02/fallback-validation.md),
the source SHA-256 is `ed6aed9d7b062111c78ecfb588bdd752ee4b53395663e603f7d8e2d7dd512be7`.

## Remediation evidence (F4, F5)

- **F4 (`history/region.rs`, `history/occurrences.rs`, `history/mod.rs`):**
  - Updated `Store::endpoints_of` to reject empty endpoint ranges (`endpoints.is_empty()`) with `HistoryError::Corrupt`, `Store::node` to reject `node.depth == 0` with `HistoryError::Corrupt`, `Store::parent` to validate parent depth with `parent.depth.checked_add(1) == Some(node.depth)`, and `Committed::occurrence` to compute message ordinals via `self.node.depth.checked_sub(1)` returning `HistoryError::Corrupt`.
  - **RED (`e10b34dc-b47b-4a92-96bf-eb927fb5bed9`):** `vortex::variant::history::tests::in_bounds_empty_endpoints_and_zero_depth_are_corrupt` failed at `tests.rs:827:9` (`damaged.decode(&mut read)` returned `Ok` on in-bounds empty endpoints).
  - **GREEN (`f9b943db-13e6-48c3-a3ce-776ead5f1dd6`, `1313d696-959d-448b-94b8-5370d36792d4`):** `in_bounds_empty_endpoints_and_zero_depth_are_corrupt` passed (`0.029s` / `0.026s`), verifying `decode`, `occurrences`, and `HistoryRegion::search` fail atomically after valid row 0 with `HistoryError::Corrupt` and 0 held bytes.
- **F5 (`history/json.rs`, `history/native.rs`):**
  - Permitted valid message objects missing `parts` with zero parts while preserving `role`, exact raw bytes for `decode`, and message ordinals across sibling messages; rejected duplicate `role`/`parts` keys and non-array/non-list `parts` values as `Stop::Unsupported`. Checked `history/tests.rs` and `history/acceptance.rs` (no conflicting missing-`parts` fixtures); updated `json::tests::messages_and_parts_are_exact_ranges` to accept `[{"role":"a"}]` and reject `parts: null` / duplicate `role`.
  - **RED (`e10b34dc-b47b-4a92-96bf-eb927fb5bed9`):** `vortex::variant::history::tests::missing_parts_preserves_siblings_and_ordinals` failed at `tests.rs:910:13` (`region.endpoint(row).is_some()` was `false` for messages missing `parts`).
  - **GREEN (`f9b943db-13e6-48c3-a3ce-776ead5f1dd6`, `1313d696-959d-448b-94b8-5370d36792d4`):** `missing_parts_preserves_siblings_and_ordinals` (`0.029s` / `0.024s`) and `json::tests::messages_and_parts_are_exact_ranges` (`0.027s` / `0.023s`) passed across `Committed` and `Fallback` forms for JSON and native Variant, confirming lossless `decode`, preserved ordinals (`message == 1`), `occurrences()`, `HistoryRegion::search`, and opaque handling of malformed/non-array/non-object/duplicate inputs.
