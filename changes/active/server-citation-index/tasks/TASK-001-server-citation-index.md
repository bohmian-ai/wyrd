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
material limitations. No proof has been executed for this proposed task. New
test names/selectors are chosen and recorded during implementation; the harness
and required distinguishing assertions are fixed below.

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
