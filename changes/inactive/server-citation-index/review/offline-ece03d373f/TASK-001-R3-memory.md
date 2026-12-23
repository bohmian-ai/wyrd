# TASK-001-R3 — Bound document memory through the last use

Apply [revision 1](../../spec.md) and [TASK-001](../../tasks/TASK-001-server-citation-index.md). Isolated candidate `5ece63df5d2212cc757203b31a9360a8bca09458`, prior `c13825683ecca7b86ea45b365fe8aecce3a161de`, cumulative base `7583880a48539519a6f202cf4afb644251ed9981`. Match the [reviewed working diff](verdict.md) before starting. See the [source traces and calculations](findings-validation.md). Record actual runtime observations during implementation.

**Source.** Before R3, `git diff HEAD -- crates | sha256sum` matched the reviewed `ece03d373fb93ea7d5027079d19403c171c8fa86a2dce3cf215761c3d65745ba`. The tested R3 working diff against `c13825683` is `d0b85e7374d682ecd5108460c2d9acdb837645b66a7b0185de7dd314ca63520e`. The only edit after starting the PostgreSQL integration build was the unit-test pattern below. The extractor and integration sources stayed unchanged.

## FIND-001-10 · REQ-001, 003, 004 · scenarios 2–4

A valid stored Word index can repeatedly return Busy because reload materializes a generic tree beside the encoded body. At the canonical decoder in `wyrd-extract/src/json.rs`, avoid that peak for structured output. Check sibling formats sharing the conversion. Preserve the stored contract, typed coordinates, malformed-object handling and genuine pressure refusal.

Extend the hosted sparse restart harness with a stored DOCX containing 4,096 one-character paragraphs. Publish with sufficient cold resources. Restart with retention off and 1.25 MiB for reload. Prove typed equality, one extraction and PUT overall, one storage hit, Busy with additional pressure, recovery and release on last use. Keep CSV and Office round trips.

**Verified.** The initial DOCX run failed at the unpressured restart lookup with `Busy`. In `hosted/index/tests.rs`, the Word and CSV cases now use the same restart harness. With retention disabled, the 4,096-block DOCX reloads at 1.25 MiB and the 32,768 × 96 CSV at 128 MiB. Both refuse with only 1 KiB for a cold build without publishing. With 256 KiB and 64 MiB respectively available on restart, reload refuses and releases its charge. Restoring capacity yields equal typed output, one extraction and PUT overall, one storage hit and full release.

`wyrd-extract/src/json.rs` borrows record fields and counts array slots before admitting final typed collections. The counting scan replaces the full intermediate tree for Office and PDF and the separate CSV row path. JSON retains its canonical value. The extractor round trips and `reload_rejects_malformed_records` check typed output, coordinates, invalid tags and shapes, and rollback on malformed records. The original stored ZIP helper moved to the shared hosted test owner.

## FIND-001-16 · REQ-003 · scenario 3

The cold workspace downloader can release a chunk charge while a copied write buffer is live. At `TenantEvidence::stage` and its shared download loop, retain admitted bytes through actual write completion or account for all overlapping buffer capacity, including cancellation. Preserve streaming, authorization, integrity, optional retention, warm reuse and retry.

Exercise a deterministically pending cold write on a constrained shared ledger with scratch available. Cancel the waiter. Verify that another allocation cannot claim the live capacity, completion releases it, failed staging exposes no partial workspace and retry yields exact bytes. Use the narrowest writer test that controls completion and the existing PostgreSQL workspace coverage for the real staging path.

**Verified.** The original gap was established by the review's writer trace. No pre-fix runtime failure is claimed. The downloader now hands the original chunk, charge and file to a blocking write and waits before requesting the next chunk. In `hosted/evidence.rs`, `cancelled_staging_keeps_the_chunk_charged_until_write_completion` pauses that writer, cancels its waiter and verifies that a one-byte reservation fails until completion. It then verifies release and an exact retry to a real file. No timing sleeps are involved.

`pg_hosted_artifacts::workspaces_stream_evidence_to_disk` stages a file four times the memory budget, refuses tampering, observes empty scratch and zero charges, restores the original and verifies an exact retry. `pg_citation_index::index_work_is_per_document_at_one_and_fifty_citations` retains the concurrent cold and warm checks. The cancellation test controls the disk write, while the PostgreSQL test exercises failed staging and cleanup through the actual workspace boundary.

**Lint diagnosis.** Both affected Clippy runs reported `ignored_unit_patterns` at `evidence.rs:1440`. The independent diagnostician confirmed that `started.notified()` returns unit. The cancellation test now matches `()` explicitly. No production caller, synchronization or assertion changed.

## FIND-001-17 · REQ-003 · scenarios 3–4

[Focused validation](xml-validation.md) traces Wyrd-owned uncharged ZIP part buffers and XML nodes during DOCX and PPTX extraction. Correct the shared parts and XML owner in `wyrd-extract/src/extract.rs`. Avoid or admit material temporary allocations before growth and cover overlapping parts until release. Keep retained output charges separate.

Use scaled stored DOCX and overlapping PPTX parts in charged extractor tests. With space for output but insufficient working room, prove refusal and rollback to the initial charge, successful retry and temporary release. If intermediates are removed, demonstrate bounded success instead. In the hosted index harness check genuine cold pressure publishes nothing and recovery succeeds.

**Verified.** Before correction, `office_xml_charges_live_parts_and_releases_them_on_retry` accepted 1,024 DOCX paragraphs with only 128 KiB remaining. The same test now observes refusal for that document and for overlapping 1,024-paragraph slide and notes parts with 512 KiB remaining. Both restore the caller's initial charge, retry on the same ledger and release working storage before returning the output. Dropping source and output returns usage to zero. The cold publication and recovery check is shared with FIND-001-10.

In `wyrd-extract/src/extract.rs`, `Parts` acquires sibling charges for the bounded decompressed bytes, parsed nodes and relationships. The existing admission helpers cover vector growth and owned text. Traversal visits descendants without constructing result lists. Library-internal allocator scratch remains outside this accounting.

## Verification and exclusions

Use the [R2 reproduction commands](../offline-c13825683/TASK-001-R2-offline.md#reproduction), adding exact selectors for new cases. Run affected extractor, hosted, PostgreSQL, SDK and emulator paths against rebuilt artifacts and repeat applicable format, lint, dependency, tenant, scope and diff checks. Preserve unchanged proof. Record test counts, source identity and limitations under each entry. Preserve limits, read budgets, shared owners and canonical behavior. No new format, migration, emulator, third-party allocator instrumentation, client extraction, benchmark or live call.

**Offline result.** The linked R2 reproduction commands ran against the R3 sources. All 99 focused cases passed, comprising 25 extractor, 56 hosted, 11 PostgreSQL integration, 1 Rust SDK, 3 Python, 1 TypeScript, 1 GCS and 1 Azure. The three Python cases include the offline mock benchmark. The SDK journeys used rebuilt artifacts. Both emulator selections checked server identity against misleading hashes. Formatting, affected Clippy, dependencies, tenant isolation, TypeScript type checking and whitespace checks passed. The first two Clippy attempts diagnosed the test pattern above. The corrected run passed.

The following additional selections isolate the initial failures and focused checks. They overlap the final suites and are counted only once. The DOCX restart and XML pressure selectors failed before their respective fixes. The three hosted cases passed together before the final combined run.

```sh
export WYRD_LOG=info,wyrd_server=debug
mise exec -- cargo nextest run --locked -p wyrd-server --lib --features test-support -E 'test(/hosted::index::tests::docx_reloads_after_restart_without_another_write$/)'
WYRD_LOG=info,wyrd_extract=debug mise exec -- cargo nextest run --locked -p wyrd-extract --lib -E 'test(=extract::tests::office_xml_charges_live_parts_and_releases_them_on_retry)'
WYRD_LOG=info,wyrd_extract=debug mise exec -- cargo nextest run --locked -p wyrd-extract --lib -E 'test(/extract::tests::(reload_rejects_malformed_records|outputs_round_trip_through_their_persisted_form|ordered_json_objects_keep_their_charge_across_reload)$/)'
mise exec -- cargo nextest run --locked -p wyrd-server --lib --features test-support -E 'test(/hosted::index::tests::.*reloads_after_restart_without_another_write$/) | test(/hosted::evidence::tests::cancelled_staging_keeps_the_chunk_charged_until_write_completion$/)'
mise exec -- cargo clippy --locked -p wyrd-extract --tests -- -D warnings
```

**Scope and waits.** Relative to the R2 snapshot, eight Rust files changed in the server and extractor plus the task evidence. The shared ZIP helper moved from workspace tests. The cold writer awaits the blocking disk write for each existing chunk instead of issuing a buffered write followed by a flush. No new object storage, PostgreSQL, Scribe, Bifrost, Vault or public HTTP wait was added. Limits, stored profiles, authorization, clients, migrations, emulators and production benchmarks are unchanged. No live calls were made.
