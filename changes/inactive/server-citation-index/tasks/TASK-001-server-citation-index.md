---
id: TASK-001
kind: implementation
status: proposed
spec: SPEC-server-citation-index
spec_revision: 1
requirements: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-007, REQ-008, REQ-009, REQ-010]
depends_on: []
---

# Deliver the server Citation Index and resume the policy benchmark

Implement the complete outcome in [approved spec revision 1](../spec.md), using
its agreed flow and boundaries. A raw policy file must reach evidence tools and
the required-citation validator through one reusable server index; deleting the
upload option alone or caching only one consumer is incomplete. This task also
owns the client, documentation and benchmark changes needed to consume that
outcome. No predecessor task is needed: upload, storage, workspaces, the nested
tool bridge and benchmark runner already exist. Do not touch
`changes/active/local-agent-harness/` or commit as part of this task.

## Existing owners and implementation direction

- `crates/wyrd/wyrd-server/src/verification/hosted/evidence.rs` owns
  `TenantEvidence`, authorized acquisition and `located`/citation validation
  (the requested citation-validation area around line 1001; use symbols as lines
  move). `workspace.rs::Workspace::units_of` currently also calls the extractor.
  `blocks.rs::HostedBlocks` composes runtime resources/consumers. Extend this
  hosted workflow with a shared process-lifetime index owner; a per-workspace
  cache cannot survive later verifications, and separate validator caching would
  leave two parsers on the delivered path. Keep attempt-local reference IDs in
  the existing ToolSession, outside the shared cache.
- `crates/wyrd/wyrd-storage/src/handle.rs::StorageHandle` owns durable byte IO;
  its bounded reads, path validation and tenant storage controls remain the
  storage boundary. Reuse it for internal canonical index objects. Do not turn
  index persistence into Card publication, generated inventory or a new service.
  Hash bytes at server acquisition before selecting an index, preserving
  inventory-integrity checks rather than trusting upload metadata.
- `HostedLimits` and `crates/shared/wyrd-runtime/src/resources.rs` own extraction
  limits and `ProcessResources::memory()`/`ByteLedger` admission. Share their
  existing accounting and cancellation/deadline paths. Coalesce builds and bound
  retained memory; admission failure is not bad model evidence. Exact cache
  policy, synchronization, private types and internal serialization envelope
  remain implementation choices within the approved key and canonical format.
- `crates/shared/wyrd-loader/src/extract.rs`, its `extract/tests.rs`, and image/
  inspection implementations currently supply Rust parsers to server consumers;
  `upload.rs::ArtifactUpload` also orchestrates client preparation. Keeping that
  whole workflow in the loader cannot satisfy server-only dependencies. Relocate
  the existing parser/inspection implementation into a narrow server-owned crate
  under `crates/wyrd/`, preserving `wyrd-spec`'s IO-free `ExtractOutput` contract;
  retain loader authoring/upload behavior after removing preparation. Rewire
  hosted extraction, inspection and citation consumers to the same implementation.
- Carry removal through `crates/shared/wyrd-client` Cards where applicable,
  `crates/wyrd/wyrd-cli/src/card.rs`, all three `sdks/wyrd-sdk-*` public/native
  wrappers, exports, stubs and generated contracts. Find the current callers;
  these paths are guidance, not an allowlist. Preserve server-side explicit
  extraction and ordinary file-view semantics.
- The benchmark owners are `benchmarks/policy_citations/{corpus.py,grader.py,
  runner.py,arms/common.py,arms/wyrd_cited.py}` beneath the Python SDK, and the
  provider implementations in `arms/control_raw/` and `arms/control_tools/`.
  Their current arm-specific prose and fs.extract instructions must converge on
  identical task prompts while retaining their distinct protocol/tool wiring.

Inputs are original bytes from existing Artifact inventory and direct File
acquisition, accepted caller authority, hosted limits/resources and existing
canonical parser output. Outputs are the internal persistent index and charged
memory entry, original-source tool references and validated canonical citations,
thin upload surfaces, reconciled authority and reproducible benchmark results.
The downstream validator must consume the very output used by evidence tools;
disconnected cache fixtures do not establish that connection.

## Acceptance scenarios and evidence

Add evidence in these entries: actual assertion locations, exact focused
selectors/commands, result, tested revision, available pre-fix observations and
material limitations. Results below refer to the working tree over `2c78f0604`.
Recorded commands run at the repository root unless otherwise stated.

1. **Raw document to required-citation verdict (REQ-001, REQ-002).** Begin with
   an ordinary SDK-uploaded PDF carrying a fresh marker absent from prompts and
   responder text. Run a Service-bound direct verification with exactly
   `['fs.search', 'fs.read']`. A mock model upstream must request evidence-view
   search on the raw `/inputs/policy.pdf` on its first tool turn, read the returned
   passage and select its issued reference with the actual quote. Assert a
   successful required-citation result naming the original Page locator and
   marker, no extraction tool declaration/call or prepared sidecar, and only one
   server extraction including final validation. Repeat using an already-uploaded
   Artifact and direct File input without re-upload preparation. Exercise an
   Agent with code.run enabled whose nested authorized evidence calls address the
   same raw mounted path, proving it needs no extraction turn either. Keep the
   source/tool/storage/validator real: only the model is mocked. Owner: hosted
   verification plus SDK journeys; use `WyrdTestServer` with repository Postgres
   in Python's `tests/integration/test_verifier_building_blocks.py` and the
   existing Rust/TypeScript building-block journey harnesses. Test denied/missing
   source/tool paths through those journeys, asserting no protected marker leaks.
   **Evidence.** Server assertions in `pg_citation_index.rs:577–662` tie the first
   search and read to the returned Page quote. The server harness observes
   the extraction counter because SDK WyrdTestServer does not expose it.
   SDK checks live in `test_verifier_building_blocks.py:2087–2198`,
   `verifier_building_blocks.rs:3350–3606` and
   `verifier-building-blocks.test.ts:1603–1725`.
   Offline rerun on the working tree above passed all four Rust, eleven
   Python and three TypeScript selections across entries 1, 4, 5 and 7.
   The default Rust profile initially selected zero tests. The journey
   profile below includes the Postgres cases and ran all four. Each SDK
   used its real test server. Only provider responses were mocked.
   The selector audit found an added ignore on the Rust PDF case. It now
   runs under `pg_tests` without the attribute. The fast SDK lane selects
   the library only. The four-test rerun included that renamed case.

   ```sh
   mise run build:server
   mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all --test-threads=1 --no-fail-fast -E "test(=authoring::declarations_match_files_and_keep_refusals) | test(=verifier_building_blocks::pg_tests::raw_pdf_is_searched_read_and_cited_without_extraction) | test(=verifier_building_blocks::every_format_extracts_its_locked_output) | test(=verifier_building_blocks::uploaded_artifacts_are_reused_by_service_judges)"'
   mise run py:setup
   mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q tests/integration/test_verifier_building_blocks.py::test_every_format_extracts_its_locked_output tests/integration/test_verifier_building_blocks.py::test_artifact_upload_preserves_files_and_versions tests/integration/test_verifier_building_blocks.py::test_artifact_upload_publishes_documents_unparsed tests/integration/test_verifier_building_blocks.py::test_uploaded_artifacts_are_reused_by_service_judges tests/integration/test_verifier_building_blocks.py::test_agent_file_tools_read_without_extraction tests/integration/test_verifier_building_blocks.py::test_agent_extract_tool_writes_explicit_output tests/integration/test_verifier_building_blocks.py::test_a_judge_cites_the_evidence_its_tools_returned tests/integration/test_verifier_building_blocks.py::test_an_extracted_page_is_cited_as_the_original_page tests/integration/test_verifier_building_blocks.py::test_a_raw_pdf_is_searched_read_and_cited_without_extraction tests/integration/test_verifier_building_blocks.py::test_raw_pdf_refusals_never_leak_its_marker tests/integration/test_policy_citations_benchmark.py'
   mise run -j 1 ts:typecheck
   mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/verifier-building-blocks.test.ts -t "raw pdf is searched read and cited without extraction|every format extracts its locked output|uploaded artifacts are reused by service judges"'
   ```

2. **Persistent reuse, identity and restart (REQ-004).** In the hosted server
   harness, upload once and run two real verifications through scenario 1's path.
   Observe extraction counter delta 1, with both consumers actually reached.
   Restart the server/runtime against the same storage and tenant, not merely
   recreate a reader while retaining its cache. The first indexed access has
   storage_hit delta 1 and extracted delta 0 in the new process; a later access
   has memory_hit delta 1. Aggregate extracted across the old/new process to
   assert 1. Separate phases/counter snapshots distinguish subsequent validator
   hits from the first lookup. New server integration/journey coverage belongs
   beside `tests/integration/pg_hosted_artifacts.rs` and `pg_hosted_files.rs`,
   using actual persistent storage and repository Postgres. Do not fake a
   storage hit by seeding a precomputed cache without the initial build.
   **Evidence.** `pg_citation_index.rs:360,577–662` restarts the server against
   the same storage. The turn snapshots isolate the first storage hit.
   Review and classification each validate the answer, adding two memory
   hits after the read.

3. **Build safety and bounded reads (REQ-003; REQ-001 identity variants).**
   Using real acquired bytes and the hosted/storage integration harness, arrange
   simultaneous workspace and validator misses for the same key with deterministic
   synchronization. Assert one build, equal canonical results and released
   reservations after completion/cancellation. Equal bytes in a second tenant
   cannot reuse the first tenant's entry or permissions; changed bytes and
   extractor versions select distinct entries. Supply misleading client hashes
   through GCS/Azure upload verification seams and assert actual server bytes
   determine identity (or existing integrity refusal), never the claimed key.
   Inject transient storage read/write failures and exhaust the real memory
   ledger: assert busy/retryable infrastructure outcomes, no invalid/rejected
   citation classification, no partial/negative index, and later success after
   recovery. Test an index larger than retention capacity but within HostedLimits
   remains usable, while existing file/archive/page/text limits still refuse
   their actual oversized inputs. Owner: hosted cache integration with
   StorageHandle plus runtime accounting unit coverage; add tests to the hosted
   library/integration modules and storage owner as needed. At 1 and 50 canonical
   units/citations in one document, capture statements with `StatementCapture`
   and storage operation observations: zero incremental SQL/Bifrost/HTTP reads
   for indexing (HTTP here means public API calls, not storage transport), no
   lookup per unit/citation, at most one cache GET on a memory
   miss and one successful cold PUT. Source acquisition remains measured
   separately. If source SQL changes, include the required large-seed EXPLAIN
   proof of its intended index without a sort/full scan; unchanged SQL needs no
   invented query or index test. Check source code for newly introduced storage
   waits against the spec's explicit authorization.
   **Evidence.** `hosted/index.rs::output` uses the extractor profile (format and
   limits alongside version) to avoid reuse across different interpretations
   of identical bytes. The only new waits are one internal GET on a miss
   and one create on a successful cold build, authorized by revision 1,
   Boundaries and acceptance. `StorageHandle::get_object_stream` supplies
   the size and body in the same GET. No source SQL, Bifrost, Vault or public
   HTTP read was added or moved. `pg_citation_index.rs:1161,1328,1485,1607,1724`
   covers statement counts, failures, isolation, concurrent builds and cancellation.
   `storage_e2e.rs:1062–1146` checks refusal of substituted bytes before lookup
   and the honest digest on both backends.

   `wyrd-extract/src/extract/tests.rs:440,679` passed under `extract`.
   The existing ByteCharge grows before output reservation and rolls back
   failed builds. The serde visitor admits nested container capacity because
   derived decoding can allocate before the caller regains control.
   `wyrd-spec` enables ordered JSON objects. Their accounting uses the locked
   IndexMap entry and hashbrown bucket layout. Third-party parser scratch
   remains outside the output charge. [R3](../review/offline-ece03d373f/TASK-001-R3-memory.md)
   accounts separately for live XML parts and their trees. The initial
   510 KB test also passed with the old estimator. The revised test uses
   the size of the required array slots. Its attempted baseline encountered
   E0061 when the caller changed during compilation of the two-argument
   decoder. No behavioral RED is claimed.

   **Verified source reuse (REQ-001–003, working tree on 2c78f0604).**
   Before this follow-up, validation after workspace search recorded one
   index memory hit and one redundant source GET. The execution's
   `TenantEvidence` already resolves and authorizes objects. It now shares
   their verified bytes by resolved path, digest and size across mounts and
   citation checks. The process Citation Index retains the canonical
   extraction across runs and cannot supply original bytes for line checks.
   The shared downloader checks the length from the GET, removing the
   separate metadata HEAD. No SQL, Bifrost, Scribe or Vault wait changed.

   `pg_citation_index::index_work_is_per_document_at_one_and_fifty_citations`
   observed one source GET across two concurrent workspace mounts and
   zero GETs during subsequent search and validation after workspace close.
   With output retention disabled, one and 50 aliases each took two GETs
   on first validation (original plus index), then only the index GET.
   `only_verified_tenant_bytes_reach_the_index` now retries the same object
   after restoring the valid bytes. `expanded_json_locations_are_busy_until_process_memory_recovers`
   checks the source charge survives a busy projection and ends with the
   execution. Source retention is bounded by the lower of the combined
   workspace file limit and one eighth of the process ledger. A file that
   cannot be retained still streams to scratch and may be fetched again.

   Focused verification ran with `WYRD_LOG=info,wyrd_server=debug`.
   The hosted unit selection passed 47 tests. The PostgreSQL selection
   passed 41 tests, including the image fixture and its durable callers.

   ```bash
   mise exec -- cargo nextest run --locked -p wyrd-server --lib --features test-support -E 'test(/hosted::(evidence|workspace|index|inspection|blocks)::tests::/)'
   mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration --no-fail-fast --test-threads=2 -E "test(/^pg_(citation_index|hosted_files|hosted_artifacts)::/) | test(/^pg_durable_verifier_work::(retained_publications_keep_their_busy_attempt|agent_publications_reach_a_recovered_consumer|dropped_agent_work_makes_no_later_call)$/)"'
   ```

   The source-sharing follow-up passed `mise run fmt:check`,
   `mise run check:tenant-isolation` and `git diff --check`.
   `mise exec -- cargo clippy --locked -p wyrd-server --tests --features test-support -- -D warnings`
   reported a redundant closure and missing statement terminator in
   `TenantEvidence`. The direct method reference and terminator cleared both
   diagnostics on rerun.

   **Fixture diagnosis.** The traced rerun of
   `pg_hosted_artifacts::artifacts_open_refused_capacity_sends_no_image`
   failed at the roomy open with `SKALD_AGENT_422_CONTEXT_ACCOUNTING_UNSUPPORTED`.
   The independent diagnosis confirmed that `skald-spec/src/context.rs`
   cannot bound image tokens for `gpt-test`. The small-budget refusal passed.
   The shared `reviewer` and `answer` fixtures in `pg_hosted_artifacts.rs`,
   also used in `pg_durable_verifier_work.rs`, need a supported vision model.
   Use the citation tests' offline `gpt-4o` mock identity in both. The real
   accounting path and all image and memory assertions remain in place.

   **Extract action memory (REQ-003, working tree on 2c78f0604).**
   `Loaded::action` gives the output its own sibling charge. The old
   `serde_json::to_value` allocated outside that charge and dropped the
   source charge when the worker returned. `wyrd_extract::action_value`
   now moves strings and JSON, admits new containers and returns typed
   slots as they are consumed. The nine-format round trip checks the
   serialized result against the existing contract. No wire format changed.

   `Retained` keeps the charge with action bindings and the engine report.
   `extraction_charge_follows_the_action_output` covers conversion pressure,
   retry and drop. The engine tests `action_memory_survives_settlement_and_returns_on_cancellation_or_refusal`
   and `fanout_transfers_member_charges_and_admits_array_slots` cover a
   deadline, refused checkpoint without spending an attempt, and fanout peak
   and retained capacity. `queued_outputs_keep_their_charges_through_settlement`
   checks checkpoint, terminal and delivery lifetimes. New work uses fallible
   admission. Copies for mandatory settlement after acceptance use the
   ledger's infallible accounting so pressure cannot interrupt delivery.
   No new IO waits were introduced. This covers newly produced extraction
   outputs, not general accounting for recovered execution state.

   All 117 focused tests passed (22 extractor, 59 engine, 26 hosted and
   state, 10 PostgreSQL). The hosted File test checks the CSV action's
   output and provenance. The durable verifier test checks terminal selection
   after reclaim. The server test harness compiled. Clippy, dependency,
   tenant isolation, formatting and diff checks passed. No live tests ran.

   Focused local commands for this fix, run from the repository root:

   ```sh
   mise exec -- cargo nextest run --locked -p wyrd-extract --lib
   mise exec -- cargo nextest run --locked -p vala-verify --lib -E 'test(/^blocks::engine::tests::/)'
   mise exec -- cargo nextest run --locked -p wyrd-server --lib --features test-support -E 'test(/hosted::evidence::tests::/) | test(/hosted::index::tests::/) | test(/^verification::state::tests::/) | test(/hosted::blocks::tests::/)'
   mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration --no-fail-fast --test-threads=1 -E "test(=pg_hosted_files::extract_action_returns_locked_shape) | test(/^pg_citation_index::/) | test(=pg_durable_verifier_work::terminal_selection_and_inspection_use_run_state)"'
   mise exec -- cargo clippy --locked -p wyrd-extract -p vala-verify -p wyrd-server --tests --features wyrd-server/test-support -- -D warnings
   mise exec -- cargo check --locked -p wyrd-testing --test server
   mise run check:deps
   mise run check:tenant-isolation
   git diff --check
   ```

   **Storage verification.** `storage_e2e::validate_line` now retains the
   input map through validation because TenantEvidence holds a weak reference.
   The previous GCS emulator returned HTTP 405 when Scribe initiated an XML
   multipart upload. With Floci GCP 0.14.0, `mise run test:storage:matrix`
   passed both GCS upload journeys, including inventory publication, and
   the GCS and Azure misleading-client-hash checks. No live cloud tests ran.
   The rerun passed all 26 storage tests. GCS create-only overwrite
   refusal remains a cloud-only check (`handle_crud::gcs_create_only`).
   Floci ignores the generation precondition. Its multipart and byte
   verification results do not establish that precondition.

4. **Canonical round trips and truthful views (REQ-005).** At the relocated
   extractor owner, extend its existing fixture/unit harness to round-trip every
   supported format through index serialization. Distinguish DOCX paragraph/
   table and XLSX sheet/cell pointers, JSON scalar/container pointers, inclusive
   Lines, Page and Slide coordinates; assert exact canonical equality, not only
   concatenated text. Through the real hosted evidence-view → reference →
   citation-validation boundary, use representative PDF, Office, JSON and text
   fixtures to prove the reloaded output validates the same original locations
   and quotes. Missing/out-of-range locations, empty/overlong/repeated or changed
   quotes fail; exact quotes succeed without normalization. Selected JSON mounts
   cannot reveal siblings, and scratch/modified derived paths cannot impersonate
   an original coordinate. Retain default file-view actual-line behavior and
   explicit unsupported/truncated results. Owner: extractor pure tests and
   hosted workspace/evidence tests; real consumer journeys cover format mapping
   rather than duplicating every pure parser case in each SDK.
   **Evidence.** `extract` passed canonical equality, reference coordinates and quotes
   for nine formats in `extract/tests.rs:585`. `pg_citation_index.rs:743,1804`
   checks selection confinement and original locations through both consumers.
   All 31 workspace and inspection tests passed, including original Page
   and Office coordinates, scratch charges and selection lifetimes
   (`hosted/workspace/tests.rs:1672,1786`, `hosted/inspection.rs:985`).

   ```sh
   mise exec -- cargo nextest run --locked -p wyrd-server --lib --features test-support -E 'test(/hosted::inspection::tests::/) | test(/hosted::workspace::tests::/)'
   ```

5. **Thin clients and server-only parsers (REQ-006, REQ-007).** From real files,
   upload through Rust, Python, TypeScript and CLI, then inspect/pull inventory:
   originals and ordinary version semantics remain, with no generated sidecars
   or extraction report. Public signatures/help/types no longer offer extract
   upload flags. Adapt the existing CLI Card lifecycle, Rust SDK story and
   Python/TypeScript verifier-building-block journeys using their actual server
   harnesses; retain negative and tenant checks and required surface coverage.
   Verify offline Card authoring still loads/validates with the loader. Inspect
   manifests and dependency trees to show all ten named parsing dependencies and
   extraction/image inspection implementations have left wyrd-loader and are
   server-owned, with no client-to-server dependency introduced. Reuse relocated
   extractor/inspection tests for supported behavior; exercise existing hosted
   declarative extraction, fs.extract and Artifact inspection harnesses to catch
   broken consumers. This is relocation proof, not authorization to remove those
   server capabilities or all manually uploaded JSON fixtures.
   **Evidence.** Inventory, report and version assertions are in the SDK files from
   entry 1 at Python 1358–1473, Rust 3386–3411 and TypeScript 1603–1616.
   `authoring.test-d.ts` checks the removed option at compile time.
   `card_lifecycle.rs:328,358` checks local authoring and CLI flag refusal.
   The CLI upload uses the
   in-process CLI in the Python journey.
   Rerun passed 18 Python and 10 TypeScript authoring tests and two CLI
   checks. Entry 1 includes the Rust declaration check, all three SDK
   upload journeys, explicit extraction and Artifact reuse.
   The manifests and normal direct dependency trees place calamine, csv,
   gif, hayro, jpeg-decoder, lopdf, png, quick-xml, tiff and zip in
   wyrd-extract. None is a direct dependency of wyrd-loader. The loader
   has no extractor dependency. The repository dependency gate passed.

   ```sh
   mise exec -- cargo tree --locked -p wyrd-loader --depth 1 -e normal
   mise exec -- cargo tree --locked -p wyrd-extract --depth 1 -e normal
   ```

   ```sh
   mise exec -- bash -c 'cd sdks/wyrd-sdk-python && uv run python -m pytest -q tests/unit/cards/test_authoring.py'
   mise exec -- bash -c 'cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/unit/authoring.test.ts'
   mise exec -- cargo nextest run --locked -p wyrd-cli --test cli -E 'test(=card_lifecycle::artifact_upload_offers_no_extraction) | test(=card_lifecycle::declare_check_is_local_and_returns_machine_readable_card_projection)'
   ```

6. **One current authority and no stale workarounds (REQ-008).** Inspect the
   implementation diff and affected docs/examples/tests for obsolete client
   extraction, generated-path fixtures and workspace-unavailable branches.
   Replace required behavior tests rather than simply deleting them. In
   `architecture/wyrd-design.md`, reconcile Artifact upload, citation validation
   and Agents/tools/workspaces (including the former no-new-storage-waits rule).
   In `changes/active/verifier-artifact-workspaces/spec.md`, record this approved
   revision as the source of the superseding extraction/cache direction and
   reconcile conflicting requirements/acceptance, preserving unrelated Artifact
   selection/lifecycle/security promises. Do not leave both client-prepared and
   server-indexed workflows normative. Owner: changed authority and consumer
   documents; source inspection and affected docs checks are sufficient proof.
   **Evidence.** Inspected `architecture/wyrd-design.md` at Artifact upload,
   citation validation and Agents, tools and workspaces, plus
   `verifier-artifact-workspaces/spec.md` revision 4 (AC-008 and supersession).
   The server-only ownership, lazy evidence view, explicit scratch extraction
   and permitted storage waits agree. See `how-verification-works.mdx:89`,
   `agent-tools-and-authorization.mdx:82` and the uploaded-files recipe.

   **Offline gate diagnosis.** The docs build first lacked `tslib` despite
   the frozen lockfile. A clean `mise run docs:install` restored it. The
   next build rejected language tabs in `track-an-experiment.md`. The same
   page now uses MDX and explains eventual visibility without the removed
   recording field. After `mise run docs:generate`, a repeat `mise run docs:check`
   against the generated candidate in a temporary Git index passed,
   including accessibility checks for 51 pages.

   The lint failures in `examples/tests/track_an_experiment.rs` and
   `wyrd-testing/tests/bifrost/oracle/tracking.rs` referenced the retired
   Recording, association and hardware fields. The independent diagnoses
   matched the Experiment contract in wyrd-design.md. The tests now read
   actual visible values after flushing, use linked Cards and named table
   artifacts, and page tied hardware samples by sequence and ordinal.
   Oracle then measured 520 filtered bytes versus 440 broad bytes because
   only the filtered query read run_id. Both now read label and run_id,
   assert exact pairs, and keep the same scan and byte limits. Both
   focused Postgres journeys passed.

   Passed the following repository checks. The scope audit included
   untracked json.rs and the renamed MDX guide, excluded the unrelated
   local harness, and found no migration or new allow or ignore attributes.

   ```sh
   mise run fmt:check
   mise run lints
   mise run check:tenant-isolation
   mise run check:deps
   mise run codegen:check
   mise run py:format:check
   mise run py:lints
   mise run py:typecheck
   mise run ts:format:check
   mise run ts:lints
   mise run ts:napi:check
   ```

   ```sh
   mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-rust-examples --test track_an_experiment -P journey --run-ignored=all -E "test(=track_an_experiment_records_a_run)" && cargo nextest run --locked -p wyrd-testing --test oracle -P journey --test-threads=1 --run-ignored=all -E "test(=tracking::tracking_reads_scan_only_their_experiment_and_runs)"'
   ```

7. **Fair corpus-v2 benchmark and live proof (REQ-009, REQ-010).** From the
   benchmark's generated PDF/CSV bytes, offline tests assert all new trap,
   distractor, partial-override and dense-page cases have valid ground truth and
   locator/quote checks; the page-1 answer roadmap and task hints are absent.
   Capture authored system/question text at all three arms' outbound boundaries
   for each provider implementation: assert exact equality, not only use of a
   shared prefix constant. Wyrd mounts raw PDFs/CSV, declares exactly search,
   read and code.run, and neither setup nor model transcript invokes fs.extract.
   Offline structural checks alone are insufficient: use the SDK/server mock
   journey to tie the benchmark configuration to Turn-1 evidence and validated
   references, then run the existing live three-arm pilot on corpus v2 with the
   same model, reasoning budget and question set. Save runner results/summary
   and actual transcripts/counter evidence showing raw-file evidence access,
   server citation validation and no extraction turn. Report observed metrics,
   failures and costs honestly; do not assert Wyrd wins. Owner: Python benchmark
   and `tests/unit/test_policy_citations_benchmark.py`, plus its WyrdTestServer
   path. Offline command, from the Python SDK directory:
   `mise exec -- uv run python -m pytest -q tests/unit/test_policy_citations_benchmark.py`.
   Live runner:
   `mise run bench:policy-citations -- --models gpt-6-luna --arms control_raw,control_tools,wyrd_cited --trials 1 --max-budget-usd 0.50`.
   Use the existing managed Postgres/setup dependencies. If live credentials are
   unavailable, leave live proof explicitly open with the exact missing access;
   offline success does not close it. No new performance benchmark is requested.
   **Evidence.** **FAIL — live proof open.** OPENAI_API_KEY is unavailable.
   No live metrics, cost or transcripts were produced. The offline command
   above passed 14 tests including corpus ground truth, distractors and
   provider prompts in `tests/unit/test_policy_citations_benchmark.py:98–228,534–620`.
   The mock journey checks registered input slots, exact outbound text,
   tool calls and the cited passage at `tests/integration/test_policy_citations_benchmark.py:161–209`.
   It passed with the eleven Python selections in entry 1. The live pilot
   remains deferred at the maintainer’s request.

## Focused verification and handoff

Read applicable nested AGENTS.md, `changes/implementation-execution.md` and
`TESTING.md` before implementation. Discover exact new test selectors from the
finished source; record them in the acceptance entries. Existing files above
name harness locations, not assertions already proven by existing named tests.
Run Cargo-backed checks sequentially, using repository Postgres/storage setup
from `mise.toml`; do not replace journeys with parser fixtures or mock storage.

Use focused hosted library tests through `mise exec -- cargo nextest run --locked
-p wyrd-server --lib -E '<actual exact selectors>'` and server integration tests
through `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run
--locked -p wyrd-server --test integration -E '<actual exact selectors>'`, with
required migration setup from the owning mise task. Use corresponding exact
selectors in the existing CLI/SDK runners after native builds. These templates
must be replaced by executable commands in evidence; a zero-test selection is
not a pass. Integrated change review owns full shipped-surface journey lanes.

Beyond the focused scenarios, run only applicable boundary/projection checks:
`mise run check:deps`, `mise run check:tenant-isolation`, `mise run codegen:check`,
Python type/stub and TypeScript type/N-API checks for changed projections,
`mise run docs:check` for affected authority/public docs, and repository Rust,
Python and TypeScript format/lint checks for changed languages. Regenerate
generated artifacts through their owners. Finish with `git diff --check` and a
tracked/untracked scope audit. No production implementation or test execution
is part of proposing this packet; no review is automatically initiated.

This handoff proposes the task for maintainer-directed execution; it does not
start implementation or reopen spec approval. Implementation returns
`IMPLEMENTED` only with all required evidence recorded; task completion still
requires the independently requested task review under the repository workflow.
