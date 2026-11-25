---
id: TASK-005
kind: implementation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 8
requirements: [REQ-007, REQ-013, REQ-014, REQ-015, REQ-016]
depends_on: [TASK-002, TASK-003A, TASK-003B]
---

# Discover, download and open bounded Artifact content

A review Agent finds a prior result independently of a PR, lists its files,
downloads a selected original into /work and consumes actual bounded plot pixels
or table cells. The same readers serve mounted, delayed-CI and external content.

## Flow and owners

Use [Artifact tool design](../design/agent-evidence-tools.md) and
[inspection requirements](../spec.md#inspect-published-material).
TASK-003A provides revised Run search/outputs; explicit approval of draft spec
revision 8 remains prerequisite to this changed handoff. Actual table files remain ordinary Artifacts for these
readers; native log_table rows use Oracle and are not downloadable JSON files.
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

## Acceptance scenarios, in implementation order

Append actual assertion locations, exact commands, RED/GREEN and limitations.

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
3. **Consume the required CI publication** (REQ-015–016; existing deferred-input
   authority). Start a registered review with a declared delayed input and existing
   independent work. Publish matching CI artifacts through the existing public
   deferred-publication path; the waiting consumer resumes and opens that exact
   content using the same reader. Wrong tenant/commit/input cannot satisfy it;
   timeout/conflict remain explicit. Tier 1 queued verification journey, not a
   direct reader call with a hand-built matching source.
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
5. **Enforce transfer, custody and source authority** (REQ-014–016; security
   authority). Test traversal, overwrite, budget exhaustion, cancellation and
   corrupted/partial transfer through actual storage faults. Failed staging leaves
   no usable partial file; modification invalidates original-source mapping.
   A readable Experiment/catalog cannot grant access to denied Card bytes or foreign
   workspace/tenant handles. Capture retains consumed originals under policy;
   missing retention is explicit. Tier 2 transfer/resource faults and Tier 1 two-
   principal/tool journeys with no unauthorized byte delivery.
6. **Consume a registered external experiment** (REQ-013, REQ-015–016 and spec
   external-MCP acceptance). Through TASK-001/002's actual registered controlled MCP,
   search an external Run, list files and consume image/table content through this
   shared path. Preserve external server/tool/Run/file identity and consumed digest,
   without automatic native Run/Card import. Standard protected/unprotected servers
   work; denied credentials, absent artifact access and disallowed destinations
   fail explicitly. Preserve upstream schemas/cursors; no MLflow-specific adapter.
   Tier 1 external fixture → registered tool → reader → model request.

## Verification owners and runners

Extend hosted tools/workspace/custody journeys, shared extractor/provider tests,
Card storage journeys and the existing MCP capability binary. Existing runners:
`mise run test:wyrd`, `mise run test:skald`,
`mise run test:bifrost:journey:server`, `mise run test:bifrost:journey:mcp`,
`mise run test:rust-sdk:journey`, `mise run py:test:integration`,
`mise run ts:test:integration`, `mise run test:cli:journey` as surfaces ship.
Record exact new selectors before RED. Run Rust format/lints/check:deps/
check:tenant-isolation/codegen:check and changed SDK export/type checks. No new
large-file search index or separate evidence.open namespace.
