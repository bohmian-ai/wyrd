---
id: TASK-005
kind: implementation
status: complete
spec: SPEC-verification-agent-evidence-context
spec_revision: 10
requirements: [REQ-007, REQ-013, REQ-014, REQ-015, REQ-016]
depends_on: [TASK-002, TASK-003A, TASK-003B, TASK-004A]
---

# Discover, download and open bounded Artifact content

A review Agent finds a prior result independently of a PR, lists its files,
downloads a selected original into /work and consumes actual bounded plot pixels
or table cells. The same readers serve mounted, delayed-CI and external content.

Review: **PASS** on `e4267375016073e74462c74babf1c6be0b6b669a`.
All eight findings are closed; see the
[final task verdict](../review/task-005-r3-e42673750-20261126/verdict.md).

## Flow and owners

Use [Artifact tool design](../design/agent-evidence-tools.md) and
[inspection requirements](../spec.md#inspect-published-material).
TASK-003A provides revised Run search/outputs under approved spec revision 10;
TASK-003B supplies the verified parent integration. Actual table files remain
ordinary Artifacts for these readers; native log_table rows use Oracle and are
not downloadable JSON files.
TASK-002 supplies catalog bindings,
registered external calls and typed model-visible results. Existing Card inventory,
manifest/download/storage planning, HostedTools, Workspace, fs.extract readers and
hosted evidence/custody owners supply the acquisition and invocation boundary.
Extend those owners; do not duplicate an artifact inventory, extraction engine,
workspace allocator or capture system. Existing fs.read is text-only and fs.extract
is structure extraction; neither currently establishes visual image delivery.

Expose entity-owned artifacts.list_files/download/open through shared handlers and
all shipped SDK/MCP/HTTP/CLI projections, contracts/errors/docs. Workspace operations
remain invocation-bound; standalone clients use their admitted context rather than
claiming another execution's /work. Use one bounded reader path for exact Artifact,
workspace and opaque admitted external-file sources. External tools must actually
supply content access, not merely metadata URLs. No arbitrary URL fetch, OCR,
notebook execution, pickle or Agent browser execution.

Outputs are verified local originals and bounded typed content with pinned source,
digest, location, selection, continuation and limitations. TASK-006 uses compatible
reader/preview APIs; TASK-007 uses retained references for rereads; TASK-008 tests
these actual discover → download → workspace-open outputs. Full-original transfer
and bounded inspection are distinct operations and budgets.

Reuse the merged resource authorization and credential owners. Standalone SDK
clients use `WyrdClient`; hosted reads check the identities and fixed permission
ceiling accepted with the run, and a revocation applies from the next run. Catalog
access or a cached reader never substitutes for Card bytes/table/workspace
authorization. External MCP secrets stay in server-owned `OperatorSecrets` over
the shared `WyrdKms`; readers and SDKs add no secret store or decryption path.
Role fixtures put resource/action operations in the role and object scope on
its binding. Tracking's existing tenant-wide editor/admin access is unchanged;
this task does not add per-Experiment authorization.

## Acceptance scenarios, in implementation order

Append actual assertion locations, exact commands, RED/GREEN and limitations.

R1 runner (`PY` below), run after `mise run py:setup`:
`mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_verifier_building_blocks.py -k "<selector>"'`.
R1 checks at `33c1c1e5e`, all passed: `mise run lints`, `py:lints`,
`py:typecheck`, `codegen:check`, `check:tenant-isolation`, `check:deps`
(at `c8472bdcf`), and `docs:check` (at `9df90ac68`). A slice of 21 artifact
journeys passed:
`-k "artifact or open or download or external or judge or cite or reviewer"`.

R2 (TASK-005-R2; uncommitted on `2461eb4c8`): after `mise run py:setup`, `PY`
with `-k "test_artifacts_open or test_saved_citations_resolve_to_their_exact_originals
or test_a_reviewer_consumes_an_external_run_through_its_registered_server or
test_a_judge_cites_a_prior_run_output_it_opened or
test_uploaded_artifacts_are_reused_by_service_judges or
test_a_reviewer_discovers_downloads_and_opens_a_prior_run_output or
test_a_revoked_reviewer_cannot_reread_a_retained_output or
test_artifact_workspace_refusals_preserve_authority"` (9 passed). The details
readers `test_verify_in_real_time.py -k "test_grouped_coding_uses_declared_sources
or test_grouped_conversations_coexist_with_drift or
test_grouped_sampled_frames_use_visible_outcomes or test_grouped_support_resumes
or test_judged_answer_passes_the_agent_check"` (5 passed). Rust (`RS`, inside
the Postgres wrapper): `cargo nextest run --locked -p wyrd-server -p wyrd-loader
-p wyrd-spec --lib --test integration -E "(package(wyrd-server) &
(test(/verification::hosted/) | test(/verification::results/) |
test(/verification::inputs/) | test(/verification::runner/) |
test(/components::verification::service/) | test(/^pg_hosted_artifacts::/) |
test(/^pg_hosted_files::/))) | (package(wyrd-loader) & test(/inspect/)) |
(package(wyrd-spec) & test(/registry::inspection/))"` (103 passed). Checks
passed: `fmt`, `lints`, `py:format`, `py:lints`, `py:typecheck`,
`codegen:check`, `check:tenant-isolation`, `git diff --check`. `docs:check`'s
drift step fails only because the regenerated `docs/public/llms-full.txt` is
uncommitted; a second `docs:generate` is byte-identical, and its remaining
stages (`docs:test`, `docs:check:commands`, `docs:linkcheck`, `docs:build`,
`docs:a11y`) passed. No dependency changed, so `check:deps` was not run.

R3 (TASK-005-R3; committed together with R2 as the child of `2461eb4c8`):
inside the Postgres wrapper, `cargo nextest run --locked
-p wyrd-server --lib -E "test(=verification::hosted::tools::pg_tests::citable_results_charge_their_returned_references)
| test(=verification::hosted::tools::pg_tests::opened_content_stays_charged_until_the_session_drops)
| test(=verification::hosted::inspection::tests::selections_charge_working_memory_and_returned_content)"`
(3 passed) and `cargo nextest run --locked -p wyrd-server --test integration
-E "test(=pg_hosted_artifacts::artifacts_open_refused_capacity_sends_no_image)
| test(=pg_hosted_files::citations_must_locate_pinned_evidence)"` (2 passed).
Because `cite` changed, after `mise run py:setup`, `PY` with
`-k test_saved_citations_resolve_to_their_exact_originals` (1 passed; the
first attempt never started because the test Postgres container accepted no
connection, and the retry ran). `fmt`, `lints` and `git diff --check` passed.
On the committed candidate, the full `docs:check` passed, drift step included.
No Python or contract owner changed in R3, so those checks were not rerun.

1. **Open a mounted image and table** (REQ-013, REQ-015–016). Starting from ordinary
   exact Artifact publication and an existing admitted mount, the hosted Agent lists
   its inventory then opens a selected image/table portion. Actual pixels and ordered
   cells must reach the TASK-002 provider request with original locators/digest;
   listing alone transfers no originals. Tier 1 real storage/hosted/provider journey
   plus reader Tier 2 tests. Current missing open/media behavior should fail first;
   a descriptor/path-only fixture cannot pass.
   - Tier 1: `sdks/wyrd-sdk-python/tests/integration/test_verifier_building_blocks.py::test_artifacts_open_delivers_mounted_plot_pixels_and_table_cells`
     (fixtures `fixtures/cards/artifact_workspaces/{artifact-probe,outputs-desk-check,outputs-desk}.yaml`).
     A real uploaded Artifact is mounted at `/inputs/outputs`. The hosted Agent
     lists it, then opens the whole plot from the Artifact, a crop of the mounted
     `/inputs` copy and two projected CSV rows, and follows `next_cursor`. The
     assertions decode the `image_url` parts of the captured OpenAI request
     bodies. They check that the original PNG bytes arrive exactly, that the
     crop's actual 2×2 pixels arrive, that no image is sent before the first
     open, and that the cells are in the request. They also check the exact
     original Card (with UID), path, digest, source row numbers and the
     cursor's continuation.
     Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_verifier_building_blocks.py -k test_artifacts_open_delivers_mounted_plot_pixels_and_table_cells'`
     after `mise run py:setup`.
     RED: the dispatch arms for the three new built-ins refused the call, and
     the test failed at `:2426` because `listed` was the tool failure, not the
     inventory. GREEN: 1 passed.
   - Tier 2: `crates/shared/wyrd-loader/src/inspect.rs::tests::{crops_are_exact_regions_and_round_trip_as_png,shrinking_averages_boxes,table_slices_project_and_continue}`
     and `crates/wyrd-spec/src/registry/inspection.rs::tests::open_requests_take_exactly_one_source_and_selection`.
     Commands: `mise exec -- cargo nextest run --locked -p wyrd-loader --lib -E 'test(inspect)'`
     (3 passed) and `mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E 'test(inspection)'`
     (1 passed). These were written alongside the readers, not before them.
   - Limitations: an Artifact source is read whole and verified through
     `TenantEvidence::load` (bounded by the input file limit and charged to
     memory). A workspace source is read whole without a memory charge, and
     decoded pixels are uncharged. Both are marked `ponytail:` and are revisited
     in scenario 4. Table reads cover CSV only. `artifacts.download` is still a
     refusing placeholder (scenario 2). Listing and open fall back to the file
     extension when the stored content type names no format. Mounted-input
     staging keeps the content type alone, because applying the fallback there
     changed evidence views and failed
     `test_uploaded_artifacts_are_reused_by_service_judges` and
     `test_a_judge_cites_the_evidence_its_tools_returned`.
   - R1 (TASK-005-R1, FIND-1, FIND-2; commit `1c6ea93bf`). The scenario 1
     memory limitations above are closed.
     - FIND-1: `crates/wyrd/wyrd-server/src/verification/hosted/tools.rs::tests::open_descriptor_accepts_every_typed_selection`
       (`:1887`) validates the exact descriptor sent to the provider with
       `jsonschema`. It accepts `auto`, image `page`/`crop`, table
       `sheet`/`columns`/`limit`/`cursor` and text `page`/`start`/`limit`/`cursor`
       over the artifact, workspace and external sources. The typed request
       parses each one. Mixed, unknown and over-limit selections are refused.
       The scenario 4 journey then sends those shapes through the real server.
     - FIND-2, unit: `hosted/inspection.rs::tests::selections_charge_working_memory_only_while_they_read`
       (`:778`) and `hosted/workspace/tests.rs::opened_files_stay_charged_with_their_bytes`
       (`:1096`). Workspace bytes stay charged while the open holds them.
       Pixel and extraction buffers are charged before they are allocated and
       released when the selection reads or is refused. A cramped ledger
       stops the call busy and reads nothing.
     - FIND-2, hosted: `crates/wyrd/wyrd-server/tests/integration/pg_hosted_artifacts.rs::artifacts_open_refused_capacity_sends_no_image`
       (`:1673`). A cramped ledger stops the step busy, and the provider
       receives no image.
     - Commands:
       - `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(/verification::hosted/)'`
         (inside the Postgres wrapper; 55 passed at `33c1c1e5e`);
       - `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-server --test integration -E 'test(/pg_hosted_artifacts/)'"`
         (22 passed at `c8472bdcf`).
     - No pre-fix failing run was recorded for FIND-1 or FIND-2.
     - Limitation: no RSS measurement was taken, as the remediation allows.
   - R2 (FIND-TASK-005-2): returned content stays charged until its consumer
     releases it.
     - `hosted/inspection.rs::tests::selections_charge_working_memory_and_returned_content`
       (`:879`): `Selected` carries its `ByteCharge`. After a PNG crop, a PNG auto
       read, a CSV table and CSV text, the ledger holds at least the returned
       bytes and equals `charge.bytes()`. The charge stays when it moves to
       `Delivered` and is 0 after the drop. A refused selection returns its
       charge. A PDF whose ledger holds only its source length is refused busy
       before it is parsed: the bytes are not a PDF, so a parse would have been
       an unreadable refusal.
     - `hosted/tools/pg_tests.rs::opened_content_stays_charged_until_the_session_drops`
       (`:727`): the charge outlives the returned `ToolOutput` and returns when
       the `Invocation` drops (success). It also returns when a running attempt
       is aborted (cancellation). Failure shares that drop. The earlier
       zero-usage expectation was replaced.
     - `pg_hosted_artifacts.rs::artifacts_open_refused_capacity_sends_no_image`
       (`:1673`) still passes in `RS`.
     - Implementation:
       - `Selection::image` admits a PDF at twice its length before
         `Image::dimensions`.
       - `kept_charge` sizes each selection's charge to what it returns.
       - `Invocation.delivered` (`Delivered`) merges charges from
         `artifacts.open` and from `remote_output`'s bounded images.
     - No pre-fix failing run was recorded.
   - R3 (FIND-TASK-005-2): the reference IDs a citable result returns are
     charged with its content.
     - `hosted/tools/pg_tests.rs::citable_results_charge_their_returned_references`
       (`:797`) goes through `Invocation::cite` with a workspace charged to the
       same ledger. It covers a PNG crop, a CSV table and CSV text, each opened
       twice and kept in `Delivered`. After each `cite`:
       - the content charge equals the selection's bytes plus the summed lengths
         of the IDs actually returned;
       - ledger usage equals the content charges plus one stored-citation size
         per ID. So the IDs and the stored citations are each charged exactly
         once;
       - IDs are fresh across repeated opens, and usage is 0 after the session
         drops.
       - A ledger with room for one stored citation but not its ID is refused
         busy. No ID is copied into the content, and the citation's charge is
         returned. A retry after the room frees issues `…-1`, so nothing was
         stored, and usage then returns to 0.
     - The busy refusal returns from `Invocation::open` before its `ToolOutput`
       is built. `artifacts_open_refused_capacity_sends_no_image` proves that
       busy stop ends the step without delivering to the model.
     - Implementation:
       - `cite` grows the content charge by each ID inside the `emit` callback,
         before copying it. A refused growth declines the issue, so the
         workspace returns the citation's charge, and `cite` stops busy.
       - `Invocation::open` keeps the charge in `Delivered` only after `cite`.
       - Text now charges its units without `REFERENCE_BYTES`. That reserve
         still bounds the serialized result, and the issued IDs are charged as
         they are for images and tables.
     - No pre-fix failing run was recorded: the test drives the new `cite`
       signature.
2. **Discover and consume a downloaded original** (REQ-007, REQ-014–016).
   Produce two Runs using TASK-003A and existing Artifact declaration, then invoke a
   reviewer without prebound outputs. It searches finished/recording-complete,
   resolves exact outputs, lists files, downloads one original and opens the returned
   /work path. Verify transferred digest, pixel/cell content and original Run/Card/
   file citations; preserve producing provenance independently of review PR.
   Another Run finishing cannot retarget continuation; an explicit new search can
   select it. No-match/ambiguous provenance cannot become candidate-code validation.
   Tier 1 registered verification flow using real query/download/workspace readers.
   - Tier 1: `sdks/wyrd-sdk-python/tests/integration/test_verifier_building_blocks.py::test_a_reviewer_discovers_downloads_and_opens_a_prior_run_output`
     (fixtures `fixtures/cards/artifact_workspaces/{run-reviewer,review-desk-check,review-desk}.yaml`).
     Two Runs publish a plot and a CSV through `start_run` and `log_artifact`.
     The reviewer has no workspace and no prebound output. It calls
     `experiments.search_runs` (finished, recording complete, limit 1) and
     `experiments.list_artifacts`, then lists, downloads and opens the exact
     output Card it found. The assertions check:
     - the latest Run's id, its `recording` and its producing `source`;
     - that a search no Run matches selects nothing;
     - that a third Run finishing later does not enter the first query's
       continuation, which returns the older Run, while a new search returns
       the third Run first;
     - the download receipt `{path, card (with UID), artifact_path,
       size_bytes, sha256}`;
     - that opening the `/work` copy reports the original Card and path, the
       digest and the actual source-row cells, and that the cells reach the
       model request;
     - that a second download to the same destination is refused with
       `output_exists`;
     - that after `fs.write` modifies the copy, `original` is `null` and the
       digest differs.

     Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_verifier_building_blocks.py -k test_a_reviewer_discovers_downloads_and_opens_a_prior_run_output'`
     after `mise run py:setup`. RED: the step failed at `:2509` with
     "experiments.search_runs is not a built-in tool". GREEN: 1 passed. The
     whole file passes: 50 passed.
   - Implementation:
     - `experiments.search_runs` and `experiments.list_artifacts` are hosted
       built-ins over the same `Tracking` handlers and MCP descriptors.
     - `artifacts.download` admits the size to the `/work` budget under the
       writer lock and streams through `TenantEvidence::stage`, which verifies
       length and digest, into a staging path outside the mounts. It is then
       placed by a no-clobber rename.
     - `Workspace` remembers the placed original by path and digest, and
       `artifacts.open` reports it only after a fresh `card:read` and while
       the digest matches.
   - Limitations:
     - Search continuation relies on TASK-003A's keyset cursor; this task adds
       no snapshot.
     - The "no-match/ambiguous provenance" case is shown as an empty search,
       not as a candidate-code validation surface, which this task does not
       own.
     - Metric history and `get_run` are not hosted built-ins; `search_runs`
       already returns `recording` and `source`.
     - Transfer faults are left to scenario 5.
   - R1 (FIND-7; commit `130250d8a`): a citation-requiring check can now cite
     the output it discovered.
     - Journey: `test_verifier_building_blocks.py::test_a_judge_cites_a_prior_run_output_it_opened`
       (`:2192`; fixtures `opened-{judge,desk,desk-check}.yaml`;
       `citations_required: true`; no evidence bound). The judge calls
       `experiments.search_runs` and `experiments.list_artifacts`, then opens
       `tables/predictions.csv` of the exact output Card it found. Each text
       unit carries its own `reference`.
     - The cited reference is accepted (`:2250`) and recorded as
       `{slot: consumed_<n>, locator: lines 2}`.
     - These are refused as `inconclusive` with "did not return" and no
       citation (`:2261`): a reference from an earlier attempt, an invented
       reference, and a direct `consumed_<n>` citation in a run that opened
       nothing (`:2268`).
     - Implementation:
       - `TenantEvidence::consume` admits the exact original under a
         `consumed_<n>` slot, reusing a pinned slot for the same file.
       - `artifacts.open` issues references through `Workspace::issue`, which
         charges their memory.
       - `CheckOutput.consumed` widens citation reachability to the slots the
         resolved references name.
       - `TenantEvidence::validate` reads consumed slots beside the pinned
         ones.
     - Command: the `PY` runner below with `-k prior_run_output_it_opened`,
       after `mise run py:setup`. 1 passed.
     - Also: `mise exec -- cargo nextest run --locked -p vala-verify --lib`
       (101 passed).
     - No pre-fix failing run was recorded.
     - Limitation: the direct-`verify` service stores only declared input
       slots. Like the engine's `attachment_<n>` slots, a `consumed_<n>` slot
       is in the engine outcome's evidence but not in `details().outcome.evidence`.
       The stored citation names the slot. The check's recorded
       `artifacts.open` call names the Card and path.
   - R2 (FIND-TASK-005-7): image and table opens are citable, and saved
     citations resolve from recorded evidence.
     - Journey: `test_saved_citations_resolve_to_their_exact_originals`
       (`:2320`; fixtures `recorded-desk{,-check}.yaml`, `citations_required:
       true`, declared `judge` json input, workspace mount of `recorded-notes`).
       It is a direct `verify` that:
       - discovers a Run output;
       - opens a crop of `plots/roc.png` as pixels and `tables/predictions.csv`
         as projected cells, each carrying references;
       - opens the mounted notes;
       - cites the crop, row 2 and line 1.
     - Accepted citations (`:2396`): `region {page 1, x 1, y 0, w 2, h 2}` and
       `lines 3` under two distinct `consumed_<n>` slots, and `lines 1` under
       `attachment_<n>`.
     - Readback (`:2408`): `details().outcome` repeats the citations.
       `outcome.evidence` resolves both consumed slots to the listed output's
       exact `{kind, name, version, uid}` with their paths. It resolves the
       attachment to `recorded-notes` 1.0.0 with its upload UID and
       `notes.txt` (`:2422`). `judge` is unchanged, and no other slot exists.
     - The R1 journey's expired, invented and unopened refusals still pass.
       Existing open journeys now assert the issued image and row references
       (`referenced`, `:1734`; `:2735`).
     - Owners:
       - `TableRow.reference` and `OpenedImage.reference` (`wyrd-spec`).
       - The loader's CSV rows carry their record's first line, and XLSX rows
         their sheet pointer (`inspect.rs::tests::table_slices_project_and_continue`
         `:805`, which uses a multi-line record; `xlsx_sheets_read_as_tables`
         `:1019`).
       - `Image::pages` (GIF/TIFF tests).
       - `Invocation::cite` issues image, row and unit references together.
       - `TenantEvidence::located` lists every raster page and reads an
         Artifact as its listed format, so an extension-typed Run plot is not
         read as raw text. Diagnosis: the journey first refused
         `consumed_1 has no location {"region":…}`, because `artifact()` returned
         only the content-type format; `read` keeps that stricter format for
         declared media.
       - `pg_hosted_files.rs::citations_must_locate_pinned_evidence` (`:302`)
         caught an undecodable GIF stub losing page 1. Every image keeps page 1.
       - Persistence: the direct service and the queued runner keep declared
         slots in the input record and record the others in
         `execution_outputs.output.evidence`. `InputResolver::result` merges
         the two, and an empty map is not serialized
         (`results.rs::tests::outcome_writes_output_then_summary`, `:823`).
     - Limitations:
       - A PDF crop cites its page, because crops are in rendered pixels.
       - An XLSX row cites its sheet, because no locator names one row.
       - Image and row references add result bytes outside text's
         `REFERENCE_BYTES` result reserve. The capped serialization still
         refuses an oversized result. R3 charges their process memory.
     - No pre-fix failing run was recorded.
3. **Consume the required CI publication** (REQ-015–016; existing deferred-input
   authority). Start a registered review with a declared delayed input and existing
   independent work. Publish matching CI artifacts through the existing public
   deferred-publication path; the waiting consumer resumes and opens that exact
   content using the same reader. Wrong tenant/commit/input cannot satisfy it;
   timeout/conflict remain explicit. Tier 1 queued verification journey, not a
   direct reader call with a hand-built matching source.
   - Tier 1: `sdks/wyrd-sdk-python/tests/integration/test_deferred_evidence.py::test_a_published_ci_plot_reaches_the_waiting_reviewer`
     (fixtures `fixtures/cards/deferred_artifacts/`). A GitHub pull request
     starts a registered review that waits on the declared `ci_plot` input.
     The assertions check:
     - that the execution is `waiting` on `["ci_plot"]`;
     - that publishing to another input is refused with
       `WYRD_VERIFICATION_409_EVIDENCE_UNMATCHED`, and a CSV for the PNG slot
       with `WYRD_VERIFICATION_400_INPUT_INVALID`;
     - that a plot for another commit is accepted but does not resume this
       review;
     - that the matching publication resumes it, and the probe step opens the
       exact content: digest, original Card and path, and 4×2 PNG pixels;
     - that a second publication for the same input is refused with
       `WYRD_VERIFICATION_409_EVIDENCE_CONFLICT`.

     Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_deferred_evidence.py -k ci_plot'`.
     RED: the matching publication failed at `:245` with "input ci_plot: the
     slot does not accept the Artifact file's format", because uploaded
     Artifact files store no format. GREEN: 1 passed; the whole file passes.
   - Implementation: `StoredFile.listed` carries the format that
     `artifacts.list_files` reports, and both the slot check and
     `artifacts.open` use it. That format comes from the stored format or,
     failing that, the file extension.
   - Limitations:
     - Wrong tenant is covered by scenario 5 and the existing deferred-input
       tests.
     - Timeout stays with the existing deferred-input wait-deadline coverage.
4. **Read bounded large and mixed formats** (REQ-014–016). Publish large tables,
   images and multipage PDF/TIFF plus supported text/document/GIF selections. List
   under default 50/max 200; open rows/columns/sheet or page/frame/crop/text range,
   follow continuation and verify stable selection/citations/actual bytes and cells.
   Observe bounded IO/memory, not just response length; no eager collection render.
   Full download can fail while bounded open succeeds. Invalid/stale source-query
   continuation, unsupported readers/vision and oversized structured results are
   explicit; never truncate JSON or pretend metadata is inspection. HTML yields
   text/structure to Agents. Tier 2 parser/render/resource tests plus real Tier 1
   tool/media readback for supported forms.
   - Tier 1: `sdks/wyrd-sdk-python/tests/integration/test_verifier_building_blocks.py::test_artifacts_open_reads_bounded_pages_frames_sheets_and_text_ranges`
     (fixtures `fixtures/cards/artifact_workspaces/inspect-desk{,-check}.yaml`).
     One Artifact holds 205 small files, a two-frame GIF, a three-page PDF,
     an XLSX workbook, an HTML page, a Markdown file, an 80 KB single-line text
     file and a 20,000-row CSV. The assertions check:
     - listings at the default 50 and the maximum 200, in path order, and the
       continuation that returns the last 5;
     - GIF frame 2 decoded and sent to the model as its own blue PNG pixels,
       and `auto` resolving to `image`;
     - PDF page 3 as one text unit located by page, the `Refunds` sheet as
       table cells (an empty header gets its column letter), and HTML as its
       source lines, never rendered;
     - a Markdown line range and a CSV row window, each continued by its
       cursor with no gap or overlap;
     - `image` on a PDF refused with `selection_kind`, and a line too long
       for the result limit refused with `result_limit`, not truncated;
     - a listing cursor on another prefix refused with `cursor`, and a table
       cursor on another file refused.
   - Tier 2: `crates/shared/wyrd-loader/src/inspect.rs` tests
     `gif_pages_are_frames` and `xlsx_sheets_read_as_tables`. Command:
     `mise exec -- cargo nextest run --locked -p wyrd-loader --lib -E 'test(gif_pages_are_frames) | test(xlsx_sheets_read_as_tables)'`.

     Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_verifier_building_blocks.py -k bounded_pages_frames'`.
     RED: `:2689` raised `KeyError: 'content'`, because the GIF frame
     selection was refused instead of opened. GREEN: 1 passed.
   - Implementation:
     - `ArtifactSelection` gains `text` and `auto`; `image.page` selects a GIF
       frame; `table.sheet` selects an XLSX sheet.
     - Text, Markdown, HTML and CSV stream lines; PDF, DOCX, XLSX and PPTX
       reuse `Extraction` units.
     - New refusals: `image_page`, `text_selection`, `text_cursor`, and
       `result_limit` for text.
     - The reference doc lists the selections and rules.
   - Limitations:
     - No TIFF (`MediaFormat` has none) and no PDF rendering: `image` on a
       PDF is a `selection_kind` refusal.
     - GIF frames composite in order and ignore disposal.
     - Memory is bounded by `MAX_DECODED_PIXELS` and the extraction limits,
       but decoded pixels are not charged to a per-attempt budget.
     - IO is bounded by stored size; no RSS measurement was taken.
     - "Full download fails while bounded open succeeds" is not shown as a
       separate case; `artifacts.open` reads without the `/work` budget.
     - Image downscaling for `artifacts.open` is exercised by scenario 6's
       shared path, not here.
   - R1 (FIND-3, FIND-4, FIND-5; commits `1c6ea93bf`, `c8472bdcf`). The GIF
     disposal, TIFF/PDF rendering and memory limitations above are closed.
     - Journey: `test_artifacts_open_reads_bounded_pages_frames_sheets_and_text_ranges`
       (`:2778`).
       - GIF frame 3 of a hand-built partial-frame GIF arrives as
         `[clear, blue, blue, green]`: the red patch is disposed to the
         background (`:2878`).
       - PDF page 2 arrives as 40×20 rendered pixels, red at (5,10) and white
         at (35,10).
       - A TIFF page-2 crop arrives as 2×1 blue (`:2890`). Each carries the
         exact source, digest and selection.
       - PDF page 3 is refused with `image_page`.
       - The edited-cursor refusals are checked in the same file.
     - Reader tests, `crates/shared/wyrd-loader/src/inspect.rs::tests`:
       - `gif_frames_honour_partial_frame_disposal` (`:804`) covers Background
         and Previous disposal;
       - `tiff_pages_are_images` (`:876`) and `pdf_pages_render_to_pixels`
         (`:902`) cover page bounds, an invalid page and the pixel cap.
     - Cursor test: `hosted/inspection.rs::tests::cursors_cannot_widen_past_the_page_ceiling`
       (`:702`). A 201-row table with its cursor limit or position edited is
       refused, and ordinary continuation still returns the exact rows.
     - Commands:
       - `mise exec -- cargo nextest run --locked -p wyrd-loader --lib` (70
         passed);
       - the `PY` runner with `-k reads_bounded_pages` (passed at
         `33c1c1e5e`).
     - No pre-fix failing runs were recorded.
     - New dependencies: `hayro` 0.9 for PDF pages and `tiff` 0.11 for TIFF
       pages. `MediaFormat::Tiff` was added. `check:deps` passed.
5. **Enforce transfer, custody and source authority** (REQ-014–016; security
   authority). Test traversal, overwrite, budget exhaustion, cancellation and
   corrupted/partial transfer through actual storage faults. Failed staging leaves
   no usable partial file; modification invalidates original-source mapping.
   A readable Experiment/catalog cannot grant access to denied Card bytes or foreign
   workspace/tenant handles. Capture retains consumed originals under policy;
   missing retention is explicit. Tier 2 transfer/resource faults and Tier 1 two-
   principal/tool journeys with no unauthorized byte delivery.
   Include a protected reread after access is revoked: authorization is checked
   when a run is accepted, so the revoked reviewer's next run is refused while a
   running execution stays bounded by its deadline. No per-read revalidation.
   - Tier 2: `crates/wyrd/wyrd-server/src/verification/hosted/workspace/tests.rs::downloads_stage_outside_mounts_and_place_only_new_work_files`.
     It checks `output_path` refusals for `/inputs`, traversal, `/work/./x`,
     `/etc/x`, `/work` and a symlinked parent, and a `work_budget` refusal that
     creates no parent. A dropped staging (cancellation) leaves nothing behind,
     a raced placement is refused with `output_exists`, and a digest change
     clears the original mapping. Command: `mise exec -- cargo nextest run
     --locked -p wyrd-server --lib -E
     'test(downloads_stage_outside_mounts_and_place_only_new_work_files)'`.
   - Tier 1 (Rust, real storage): `crates/wyrd/wyrd-server/tests/integration/pg_hosted_artifacts.rs::downloads_place_only_verified_bytes_the_caller_may_read`.
     An honest download places the exact bytes. Each of these is refused with
     `artifact_read` and places nothing:
     - a caller without `card:read`;
     - another tenant;
     - a changed byte, appended bytes and a truncated object in the store.

     Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-server --test integration -E 'test(downloads_place_only_verified_bytes_the_caller_may_read)'"`.
   - Tier 1 (Python): `test_verifier_building_blocks.py::test_a_revoked_reviewer_cannot_reread_a_retained_output`
     (fixtures `kept-desk{,-check}.yaml`). The reviewer downloads and opens an
     output. Its role is then revoked, and a fresh submission with the same key
     is refused with `WYRD_PERMISSION_403_DENIED_RBAC`, with no new model
     request. Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_verifier_building_blocks.py -k revoked_reviewer'`.
   - RED/GREEN: characterization. Every assertion passed on its first run
     against the custody code shipped with scenario 2 (`begin_download`,
     `TenantEvidence::stage`, `place_download`), so no production change was
     needed. GREEN: the Rust lib tests pass 50/50, `pg_hosted_artifacts`
     21/21, and the Python test 1 passed.
   - Limitations:
     - A running execution keeps its accepted authority until it ends; a
       revocation applies from the next run (maintainer decision, matching
       `architecture/wyrd-security-posture.md`).
     - Capture retention of consumed originals, and an explicit
       missing-retention result, are not covered. R1 closes this; see below.
   - R1 (FIND-8; commit `33c1c1e5e`): custody of a consumed original is now
     proved in the same journey as scenario 2's R1 entry (`:2271`–`:2310`).
     - The judge downloads `tables/predictions.csv` to `/work`, opens the copy
       and gets the original with referenced units and no limitations. It then
       overwrites the copy with `fs.write` and reopens it.
     - The reopened copy reports `original: null` and no references. Its one
       limitation says it "matches no exact Artifact original" and "nothing
       retains it" (`:2306`).
     - The reference issued before the overwrite is still accepted, as the
       original's `consumed_<n>` line (`:2308`).
     - An external file carries the limitation "held only while this step
       runs" (`:3057`).
     - Production change: `artifacts.open` adds those two limitations. No
       retention policy was added.
     - Command: the `PY` runner with `-k "prior_run_output_it_opened or registered_server"`.
       Both passed.
     - Limitation: the actual compaction trigger stays with TASK-007.
6. **Consume a registered external experiment** (REQ-013, REQ-015–016 and spec
   external-MCP acceptance). Through TASK-001/002's actual registered controlled MCP,
   search an external Run, list files and consume image/table content through this
   shared path. Preserve external server/tool/Run/file identity and consumed digest,
   without automatic native Run/Card import. Standard protected/unprotected servers
   work; denied credentials, absent artifact access and disallowed destinations
   fail explicitly. Preserve upstream schemas/cursors; no MLflow-specific adapter.
   Tier 1 external fixture → registered tool → reader → model request.

   - Tier 1: `test_verifier_building_blocks.py::test_a_reviewer_consumes_an_external_run_through_its_registered_server`
     (fixtures `external-reviewer.yaml`, `external-desk{,-check}.yaml`; the
     MLflow-shaped mock in `conftest.py`). Through the registered `mlflow`
     Mcp Card, the reviewer calls `search_runs`, `list_artifacts` twice
     (following `next_page_token`) and `get_artifact` for a thumbnail, a
     256×256 plot, a CSV and a missing file. The assertions check:
     - that upstream pages pass unchanged;
     - that the CSV cells and the thumbnail reach the model unchanged;
     - that the plot reaches it downscaled, with "downscaled" in the result;
     - that only the missing file errors;
     - that every record names `{mcp_card_uid, tool}` and the exact Mcp Card,
       with distinct output digests;
     - that the server received all seven `tools/call`s;
     - that no external Run appears in native `search_runs`;
     - that a key granted only `search_runs` is denied `get_artifact`, with
       nothing reaching the server and no image sent.

     Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_verifier_building_blocks.py -k external_run'`.
     RED: `:2821` found one image where two were expected, because the
     oversized plot never reached the model. GREEN: 1 passed.
   - Implementation: `remote_output` bounds each PNG, JPEG or GIF through
     `bound_images`, the same `Selection::image` path `artifacts.open` uses,
     with an equal share of the result budget. It appends the limitations to
     the text. No MLflow-specific adapter.
   - Limitations: disallowed destinations and protected servers rely on
     TASK-001/002 coverage (`test_agent_calls_a_registered_mcp_server_by_its_exact_identity`
     and the gateway tests).
   - R1 (FIND-6; commit `7fa785484`): registered servers' files can now be
     opened.
     - Journey: `test_a_reviewer_consumes_an_external_run_through_its_registered_server`
       (`:2966`). The registered MLflow fixture's `get_artifact` returns
       report.csv as an embedded resource.
       - The tool result lists it under `files` as
         `{handle, mcp, tool, uri, mime_type, sha256, size_bytes}`, and no
         bytes reach the model.
       - `artifacts.open` by handle returns the projected `score` column, with
         `external` provenance, the digest and `original: null`.
       - A later run's open of the same handle is refused with
         `external_source` (`:3073`) and leaks no cells.
     - Unit test: `hosted/tools.rs::tests::remote_resources_are_admitted_under_attempt_scoped_handles`
       (`:2029`). A handle resolves only in its own attempt's files. The value
       holds provenance and digest, never the bytes. The bytes stay charged
       while admitted, and a file that process memory cannot hold stops busy
       and admits nothing.
     - Commands:
       - the `PY` runner with `-k registered_server` (passed at `33c1c1e5e`);
       - `mise run check:tenant-isolation` (passed).
     - No pre-fix failing run was recorded.
     - Limitations:
       - Handles are scoped structurally: each step attempt's `Invocation`
         owns its `ExternalFiles`. Only the foreign-run case is exercised; no
         cross-tenant handle case is.
       - Embedded resources are admitted; `resource_link` URIs are not
         fetched (no arbitrary URL fetch).
   - R2 (FIND-TASK-005-6): the same journey (`:3087`) now has tenant B
     register its own `mlflow` Mcp and `external-desk`. B's real hosted Agent
     then opens tenant A's handle. It is refused with `external_source`
     (`:3231`), and none of B's model requests contain the cells, `churn` or an
     `image_url`. The same-attempt open and the later-run refusal are kept. No
     production change.

## Surfaces

`artifacts.list_files`, `artifacts.download` and `artifacts.open` are Agent-only
hosted tools. By maintainer decision they get no HTTP, MCP, SDK or CLI
projection.

## Verification owners and runners

Extend hosted tools/workspace/custody journeys, shared extractor/provider tests,
Card storage journeys and the existing MCP capability binary. Existing runners:
`mise run test:wyrd`, `mise run test:skald`,
`mise run test:bifrost:journey:server`, `mise run test:bifrost:journey:mcp`,
`mise run test:rust-sdk:journey`, `mise run py:test:integration`,
`mise run ts:test:integration`, `mise run test:cli:journey`.
Record exact new selectors before RED. Run Rust format/lints/check:deps/
check:tenant-isolation/codegen:check and changed SDK export/type checks. No new
large-file search index or separate evidence.open namespace.
