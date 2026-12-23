# CLOSE-002 r2 persistent-data boundary review

## Subject and scope

Reviewed immutable candidate `ceb4e81c1b9ad2c0a7813bbe2cd133aaf441307c`
against prior candidate `5b08e84fad77b85e1f6bfbb6f7706fdcbedd5691`;
cumulative base is `40fbc7387d50c9bb1c5e9a9369b3079623f65acc`.
Approved contract: `SPEC-wyrd-ui-refresh` revision 7. Original task:
`tasks/CLOSE-002-observe-verify-reconciliation.md`. Read the prior finding and
remediation evidence in `review/CLOSE-002-r1/`.

Assigned boundary: updated managed-envelope/schema assertions, the Bifrost
managed-column documentation correction, and removal of the historical tagged
WAL fixture and its replay test. UI findings are outside this specialist scope.
No implementation source was changed. HEAD remained the candidate above.

Authority consulted: root `AGENTS.md` (no nested rules in these changed
directories), `changes/spec-driven-development.md` authority/scope rules,
`agent_docs/maintainer-style.md`, `TESTING.md`, and
`architecture/bifrost-design.md` table/row identity, creation-only built-in
schemas, and restart/replay sections. The row-identity proposal's sections 4,
6 and 8 supply the task-linked explanation and verification mapping; the
architecture remains the governing authority.

## Source and coverage

Inspected the actual remediation diff, using CodeGraph before source tracing.
Navigation: table-owned physical schemas and `MANAGED_COLUMNS` → Scribe
`managed_arrays` / `stamp_row_ids` → current-schema WAL written by real embedded
Scribe admission → `replay_wal_directory` → recovered canonical schema,
fence/request identity and idempotent replay assertions.

| Boundary / prior finding | Assessment and evidence |
|---|---|
| `FIND-CLOSE-002-2`, managed envelope | Closed within this scope. `tables/mod.rs:2038` now expects eight fields, including required `wyrd_row_id: FixedSizeBinary(16)`, consistent with architecture lines 63–71. The resource-promotion widths at `:2462` increase by one for each table, preserving the same typed-value and width assertions. Production schema/stamping code is unchanged by this remediation. Both updated tests passed independently below. |
| `FIND-CLOSE-002-3`, authority count | Closed within this scope. `architecture/bifrost-design.md:2362` now says eight, matching its table/row-identity section. This is a content correction with no new persisted behavior. The implementation record reports successful `docs:check`; this reviewer did not rerun that lane. |
| Removed historical tagged WAL test and fixture | No supported-use regression or gate-circumvention finding. The removed test explicitly loaded a pre-change `traces.spans` WAL and required its old field list to equal the current physical schema. Its fixture predates the required row identity column. Architecture lines 149–154 require rebuilding a warehouse whose built-in schema predates the current definition, with no migration/backfill/alias. Acknowledged WAL from that former warehouse is therefore outside the current-schema recovery contract. The obsolete cross-schema assertion cannot become a new compatibility obligation through the test itself. Deleting this test retires that unsupported fixture scenario; it does not remove the supported current-schema recovery proof described below. |
| Current-schema recovery and identity | Preserved. `scribe/replay.rs:2301` (`nested_accepted_subset_replays_one_fence_and_digest`) projects valid and rejected OTLP spans, admits the accepted subset through production `Scribe::ingest_frame`, shuts Scribe down, and replays its actual WAL. It asserts the original batch ID, producing request ID, accepted row count and one fence/slice. `assert_recovered_slices_are_canonical` at `:2410` recomputes logical identity from recovered slices and checks complete current physical fields and canonical fingerprint, including the row identity field. `assert_replay_is_idempotent` at `:2482` repeats replay and checks fence/slice identities and exact recovered record bytes. The test passed independently below. Production `managed_arrays` at `execution_lanes.rs:1701` stamps row IDs before persistence; this remediation changes neither that producer nor the replay consumer. |

The remediation evidence calls the retained helper
`assert_recovered_slices_authenticate`; its current source name is
`assert_recovered_slices_are_canonical`. This reference mismatch does not
invalidate the executable proof: its real caller and assertions were traced
directly above.

The repository forbids deleting or weakening tests to circumvent a gate.
Here the governing contract explicitly excludes the old built-in schema, and
the surviving executed test retains supported recovery coverage. Treating the
old fixture's compatibility assertion as mandatory would override the owning
architecture. This conclusion is bounded to the deleted historical fixture;
it does not authorize deleting current-schema recovery tests or accepting
data loss during a supported same-schema restart.

## Independent execution

At the candidate HEAD, ran:

```bash
mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=scribe::replay::tests::nested_accepted_subset_replays_one_fence_and_digest) | test(=tables::tests::verification_tables_match_their_approved_schemas) | test(=tables::tests::resource_promotions_preserve_final_typed_values)'
```

Result: **3 passed, 1050 skipped**, nextest run
`43e19415-9d27-441f-a798-9de8e042f66a`. Build completed successfully; no
Postgres was needed for these selected in-process tests. The remediation's
reported full Postgres-backed library run (1053 passed) is recorded evidence,
not an independently repeated full-lane result here.

## Findings

No new blocking finding proposed within this boundary. Prior findings 2 and 3
are closed on source and focused execution/content evidence. The independent
validator must reconcile this report with the remaining finding closures and
overall task coverage before the orchestrator records the task verdict.
