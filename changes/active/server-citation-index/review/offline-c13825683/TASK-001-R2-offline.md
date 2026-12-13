# TASK-001-R2 — Correct reload and workspace reuse

Apply [TASK-001](../../tasks/TASK-001-server-citation-index.md) under [spec revision 1](../../spec.md) to candidate `c13825683ecca7b86ea45b365fe8aecce3a161de`, base `7583880a48539519a6f202cf4afb644251ed9981`. Use the [validated evidence and source locations](independent-validation.md). Keep the live pilot deferred.

Tested on the candidate above with the uncommitted Rust diff. The SHA-256 of `git diff HEAD -- crates` at test time was `ece03d373fb93ea7d5027079d19403c171c8fa86a2dce3cf215761c3d65745ba`. The extractor sources remained unchanged from the 24-test run. All affected server, SDK and emulator cases ran again after cleanup. Commands below cover the four findings. Unaffected TASK-001 evidence stands.

## FIND-001-10 · PONY-1 · REQ-001, 003, 004

A 32,768-row CSV with 96 empty fields per row fits cold extraction and publication on the 128 MiB ledger. Reloading via a complete generic JSON tree exceeds that same budget. Reduce peak memory in the canonical decoder while preserving admission, typed output and malformed-object handling. Extend the hosted sparse CSV restart case with retention disabled. Assert equal output, one extraction and PUT, one storage hit, release on last use and Busy under actual pressure. Keep limits unchanged.

**Verified.** Before the fix, `sparse_csv_reloads_after_restart_without_another_write` returned `Busy` on restart with the full budget. The same case now checks equal typed rows, one extraction and PUT, zero retention, refusal with 64 MiB left, release on refusal, a successful retry with one storage hit and zero ledger use after drop. The existing decoder in `wyrd-extract/src/json.rs` admits each borrowed row's string slots and text directly into typed rows. This trades an extra scan of each row for avoiding a second table in memory. `csv_reload_rejects_malformed_tables` covers malformed stored objects. No limits changed.

## FIND-001-13 · PONY-2 · REQ-001–003 and read budget

Search one directory with the same authorized file mounted at two destinations and retention disabled. A query visiting both fetches the same index twice. Share work inside the existing evidence search for each distinct verified digest and profile. Preserve each path's references, selection, format, ordering, result limits and working-memory accounting. Extend the PostgreSQL cost measurement at one and many mounts. Require one index GET per distinct key per search, one cold PUT, no warm PUT and zero incremental SQL, Bifrost or public HTTP reads. Include a distinct profile or restricted source.

**Verified.** Before the fix, one search over 50 aliases performed 50 GETs including 49 storage hits. In `pg_citation_index::index_work_is_per_document_at_one_and_fifty_citations`, `search_mount_costs` now observes one cold GET and PUT and one warm GET without a PUT at both 1 and 50 mounts with process retention disabled. The same bytes under a second format require two GETs and only one new PUT. Each ordered result resolves to its own slot and locator. Incremental SQL, Bifrost and public HTTP reads stay at zero. The selected JSON and validation alias cases also passed.

`hosted/index.rs` owns one key for operation reuse and process lookup. Process retention alone could evict an entry between paths. `TenantIndex::project` shares successful results across aliases for the operation while preserving path-specific authorization and references. Search releases unique outputs as it goes. `inspection_indexes_only_the_original_document` observes one build and one memory hit for the original, with no index access for an identical scratch copy.

**Storage waits during hosted inspection.** [Approved revision 1, REQ-001](../../spec.md#obligations) applies to the first verification access that needs extraction of a supported document. That can be `artifacts.open` before any search. The [approved read budget](../../spec.md#boundaries-and-acceptance) explicitly permits the persistent lookup and write. The [Artifact contract](../../../../../architecture/wyrd-design.md#artifact) routes verification reads of uploaded originals through the Citation Index.

`Invocation::open` runs `Selection::extracted` on a blocking worker. The caller still waits. After authorization and acquisition, `CitationIndex::lookup` returns a memory hit without storage, otherwise it performs one index GET and, only on a successful cold build, one conditional create. These are the only added waits. No PostgreSQL, Scribe, Bifrost, Vault or public HTTP wait was added. External handles, unverified scratch copies and standalone previews receive no index.

During compilation, `Option::filter` required a borrowed format where `is_extractable` takes a value (E0631). The staging predicate now uses a closure. An intermediate build of the shared key used an earlier `ExtractLimits` without `Hash` (E0277). The final build derives it alongside equality for all callers.

**Workspace reads.** `Workspace::read_charged` uses the open file's length to admit and bound inspection, selected JSON, document evidence, registered outputs and explicit extraction. A short read fails instead of returning partial bytes. The single-use `Workspace::indexed` adapter and the refusal test's duplicate blocking lookup were removed. `refused_documents_are_never_recorded` now checks two attempts through the existing lookup helper. The hosted run includes `extraction_settles_before_workspace_release`.

**Cleanup diagnosis.** The grouped run and the traced rerun below both stopped at `workspace/tests.rs:2107` with `Busy` on the first reference. In standalone `Workspace::units_for`, charging the decoded output to the source kept both reservations through the allocation in `Self::held` even after the temporary output dropped. The fix releases the bytes and their charge after projection, before attaching the source slot. Search and read use this boundary. Selected JSON already releases its source before projection. Explicit extraction keeps its output through serialization. The regression passed alone and in the 54 hosted cases with its budget unchanged.

```sh
WYRD_LOG=info,wyrd_server=debug mise exec -- cargo nextest run --locked -p wyrd-server --lib --features test-support -E "test(=verification::hosted::workspace::tests::issued_references_are_charged_until_the_attempt_ends)"
```

## FIND-001-14 · INV-01 · REQ-003

Mount an already cached source with scratch available and memory exhausted. Each Tokio writer can copy up to 2 MiB outside the original charge. At TenantEvidence staging, avoid the copy or admit the working buffer until actual IO completion, including cancellation. Use one shared constrained ledger for concurrent cached mounts. Check refusal when allocation cannot fit, retry, release, correct bytes and no new source download. Preserve streaming and per-use authorization.

**Verified.** The same PostgreSQL cost case uses one constrained ledger for both workspaces and their reader. Exhaustion refuses cold staging without retaining bytes. Retrying concurrent mounts downloads once. With all remaining memory reserved, two warm mounts produce identical files, zero downloads and one shared charge until the last source drops. The streaming and metadata cases passed.

The ledger cannot observe Tokio's internal copy. In `TenantEvidence::stage` the cached branch moves the file and charged `Arc<Loaded>` into the blocking writer. It checks the required format and writes directly from the original slice. Cancelling the waiter cannot release the writer's source. This lifetime check is by source inspection. The external resource test separately checks charge ownership through the last reader.

## FIND-001-15 · PONY-3 · TASK-001 scenarios 1, 3 and 7

The last SDK and storage evidence precedes the new downloader. After corrections, rebuild affected server artifacts and rerun the original task's exact Rust, Python and TypeScript raw-document journeys, Python benchmark server journey, and GCS and Azure misleading-hash selections. Record the tested revision, selectors, executed counts and results alongside the focused Rust cases above. Keep unaffected evidence. Run formatting, affected lints, tenant isolation, diff and scope checks. No new migrations, emulators, client extraction, production benchmark changes or live calls.

**Verified offline.** All 96 focused tests passed. The extractor ran 24, hosted server 54, PostgreSQL integration 11, Rust 1, Python 3, TypeScript 1, GCS 1 and Azure 1. SDKs used rebuilt artifacts and repository PostgreSQL. Python includes the raw PDF success, protected-marker refusal and mock policy server journey. Both emulators exercised misleading client hashes. This supplies no live provider or cloud conditional-create result.

Formatting, tenant isolation, dependency checks, affected Clippy with warnings denied, TypeScript type checking and diff checks passed. Scope was 11 Rust files under wyrd-extract and wyrd-server plus this evidence in the existing untracked review packet. No change to migrations, emulators, clients, benchmark production code, limits or stored keys. The live pilot stays deferred.

### Reproduction

Run from the repository root. The storage block uses the environment and commands of `test:storage:e2e:inner` with the two exact selectors. The example reads the emulator key from the same task instead of repeating its value.

```sh
export WYRD_LOG=info,wyrd_server=debug
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration --no-fail-fast --test-threads=1 -E "test(/^pg_citation_index::/) | test(=pg_hosted_artifacts::workspaces_stream_evidence_to_disk) | test(=pg_hosted_artifacts::evidence_metadata_is_resolved_once)"'
mise exec -- cargo nextest run --locked -p wyrd-extract --lib
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --lib --features test-support --no-fail-fast -E "test(/hosted::(evidence|index|workspace|inspection|tools)::tests::/) | test(/hosted::tools::pg_tests::(extraction_settles_before_workspace_release|inspection_indexes_only_the_original_document|opened_content_stays_charged_until_the_session_drops|citable_results_charge_their_returned_references)$/)"'
mise run fmt:check
mise run check:tenant-isolation
mise run check:deps
mise exec -- cargo clippy --locked -p wyrd-extract -p wyrd-server --tests --features wyrd-server/test-support -- -D warnings
git diff --check
mise run build:server
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all --test-threads=1 --no-fail-fast -E "test(=verifier_building_blocks::pg_tests::raw_pdf_is_searched_read_and_cited_without_extraction)"'
mise run py:setup
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q tests/integration/test_verifier_building_blocks.py::test_a_raw_pdf_is_searched_read_and_cited_without_extraction tests/integration/test_verifier_building_blocks.py::test_raw_pdf_refusals_never_leak_its_marker tests/integration/test_policy_citations_benchmark.py'
mise run -j 1 ts:typecheck
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/verifier-building-blocks.test.ts -t "raw pdf is searched read and cited without extraction"'
mise run storage:up
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -eu <<'STORAGE'
export AZURE_STORAGE_ACCOUNT_KEY="$(awk '/^WYRD_STORAGE_URL=az:.*azure_misleading_client_hash/ {split($3, key, "KEY="); print key[2]}' mise.toml)"
export WYRD_STORAGE_PART_SIZE_BYTES=16777216 WYRD_STORAGE_MULTIPART_THRESHOLD_BYTES=8388608
mise run db:migrate:all:inner
WYRD_STORAGE_URL=gs://wyrd-storage-test WYRD_STORAGE_ENDPOINT_URL=http://localhost:4443 GOOGLE_APPLICATION_CREDENTIALS_JSON="$(scripts/storage/gcs-emulator-key.sh)" cargo nextest run -p wyrd-server --features storage-emulator --test integration --test-threads=1 -E 'test(=storage_e2e::gcs_misleading_client_hash_never_keys_the_citation_index)'
WYRD_STORAGE_URL=az://devstoreaccount1/wyrd-storage-test WYRD_STORAGE_ENDPOINT_URL=http://127.0.0.1:10000/devstoreaccount1 cargo nextest run -p wyrd-server --features storage-emulator --test integration --test-threads=1 -E 'test(=storage_e2e::azure_misleading_client_hash_never_keys_the_citation_index)'
STORAGE
git diff --stat
git status --short --untracked-files=all | grep -v local-agent-harness
git diff HEAD -- crates | sha256sum
```
