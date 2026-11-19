---
id: TASK-005
kind: implementation
status: proposed
spec: SPEC-verdict-response-mapping
spec_revision: 7
requirements: [REQ-015, REQ-016, REQ-017, REQ-018, REQ-019, REQ-020]
depends_on: [TASK-003]
---

# Optional citations, workspace evidence and the provider example

The maintainer approved the full citation proposal and requested this task on
2026-11-19. It replaces TASK-004's unfinished work. Implement one connected
outcome: a normal verification keeps its otherwise valid judgment when an
optional reference is invalid, exposes that rejection, and runs the readable
five-provider example successfully against mocks and explicitly live providers.
The maintainer additionally approved the concrete workspace-evidence design and
requested this task revision: judges search/read their existing workspace and
select server-issued references that become original-source citations.

## Existing work and carryover

At planning HEAD `ba5614ca6`, the smoke example, shared native mock,
infrastructure-only client fixture and mock runner already exist. Commits
`deb75166d` and `cd52ba588` supply that implementation; `a8213aa58` and
`ba5614ca6` subsequently changed the Decisions questions/mock answer selection.
TASK-004 has no recorded RED/GREEN or completion evidence. The implementor
reported invalid live citations; this planning pass has not rerun those calls.
Existing source is a starting point, not evidence that any unrecorded check
passed or that a source change superseded the approved example contract.

Carry forward TASK-004's mock/live execution and affected Python/shared-mock
checks, and any remaining correction needed to satisfy REQ-015. Do not rebuild
the existing harness. Preserve the visible five Agents, five requirements, one
Verifier, one Service and one observe.verify call, with the real photo visible
in that test. Its retained complete example in
[TASK-004](TASK-004-provider-verification-smoke.md) remains the agreed shape
reference; reconcile source drift against REQ-015 rather than inventing another
example. Do not add citation protocol assertions to the readable smoke story.

## Implement at the existing owners

The full behavior is defined once in [spec revision 7](../spec.md#optional-evidence-references-and-required-citations).
The [finalized citation design](../design/citation-behavior.md#current-proposal)
explains the selected flow and tradeoff. Do not restore the superseded
source/located modes, location menus, prompt injections or extra retry loop.

Use `wyrd-spec`'s Agent-check wrapper, canonical Citation and existing requirement
result for the boolean, optional locator and host-derived rejected references.
Reuse Vala's Agent binding and engine source validation, the host evidence
reader and retained PR source, and existing outcome capture/recording. The
source map supplies reachability; supplied locators use the existing reader;
typed validation outcomes distinguish invalid references from transient reads;
the engine applies requiredness and aggregation; ordinary SDK/HTTP/MCP/UI reads
consume accepted and rejected references. Do not parse error strings or create
another resolver, response envelope, evidence store or SDK-owned validator.

Also implement the [approved workspace design](../design/workspace-evidence-implementation.md)
under REQ-019–020. Extend fs.search/read with file/evidence views (file remains
current behavior), fs.list availability metadata and fs.extract original-unit
provenance. Reuse matching/filtering/output limits and the canonical extractor;
do not add evidence.search/read tools, a separate index or search agent. Keep
views tied to exact derived content and invalidate stale provenance after writes.

Use the existing ToolSession/attempt to hold bounded issued references. For
workspace-enabled direct named-Verdict checks declaring fs.search/read, specialize
the actual model-facing citation items to `{reference: string}`. Resolve IDs to
canonical citations before session teardown and engine requiredness/aggregation.
Unknown/foreign/expired IDs are invalid model output, not REQ-017 rejected
canonical citations. Preserve raw/tool-free/code/native-transform behavior and
final SDK/HTTP/MCP results; do not persist temporary IDs as canonical evidence.
The approved design fixes public behavior; private metadata/index representations
and helper names remain implementation-owned. No duplicate extractor or runtime.

The maintainer approved [the consolidated scenario sequence](../design/task-005-scenario-revision.md)
after stopping during scenario 6. Preserve completed entries 1–5; the four
remaining logical scenarios below carry all existing work and proof forward.

### Schema examples for REQ-016–020

This is the workspace-enabled, model-facing Verdict schema without custom data.
Generated descriptions and equivalent definition/reference layout may differ;
the field shapes and closed-object behavior must agree with this example.

```json
{
  "type": "object",
  "properties": {
    "outcome": {
      "type": "string",
      "enum": ["passed", "failed", "inconclusive"]
    },
    "reason": {"type": "string"},
    "citations": {
      "type": "array",
      "items": {
        "type": "object",
        "properties": {"reference": {"type": "string"}},
        "required": ["reference"],
        "additionalProperties": false
      }
    }
  },
  "required": ["outcome", "reason", "citations"],
  "additionalProperties": false
}
```

The model returns citation items such as `{"reference":"e1"}`; it does not
return slot/locator objects in this workspace form. The executor resolves e1 to
the actual canonical citation, such as
`{"slot":"policy","locator":{"page":3}}`, before result recording/read-back.
These are separate schema boundaries, not alternatives in the same model
schema. Tool-free model responses and SDK/HTTP/MCP results use canonical
citations; a canonical locator may be absent for a whole-source reference.

citations_required is an Agent-check configuration field, default false, not a
model-returned property. False allows an empty array. True requires at least one
accepted/resolved citation; the schema may additionally use minItems 1, but raw
array length never substitutes for engine validation. Declared custom data adds
its required object field and exact existing data schema to either Verdict
form. rejected_citations is host-derived requirement-result metadata, never a
property requested from the model.

Project authoring and read-back through Rust, Python and TypeScript, including
Python exports/authored stubs and generated wire/OpenAPI surfaces as applicable.
Update UI inspection through its existing execution component and local skill.
Correct the misleading Rust schema description at its source and regenerate
affected artifacts. The approved citation authority amendment is already in
`architecture/wyrd-design.md`; do not edit architecture to fit an implementation
that diverges from it.

No new dependencies, migrations, input types, region-geometry rules, archive
member locators or Agent trace/sample support. Reuse current capture/access
controls and asynchronous recording; no new hot-path storage waits are approved. Evidence views reuse admitted
workspace reads/extraction; inventory any changed waits rather than assuming
shared code makes them free.

## Acceptance scenarios and implementation evidence

Use these entries as the evidence record. For each new scenario add its actual
assertion locations and exact focused mise command before RED, then its observed
failure, GREEN result and limitations. Planning names owners/runners below;
do not manufacture historical TDD evidence for the already committed smoke.

1. **The exact optional-citation regression — REQ-017.** Start with the public
   Python SDK, real WyrdTestServer/Postgres/gateway and the existing native mock.
   Declare a normal direct-Verdict check over `answer="ready"`, without a new
   authoring argument. Return passed with line 2 as its only citation. Observe
   passed, no accepted citations and the original bad reference plus reason in
   rejected_citations. The current inconclusive result must supply behavioral
   RED. Own this connected proof in the existing Python verification integration
   tests; focused engine tests can supplement it, not replace it.

   **Evidence.** Python integration runner, referred to below as PY: `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -m integration tests/integration/test_verifier_building_blocks.py -k <selector>"` (after `mise run py:setup`).
   Assertions: `test_invalid_optional_citation_keeps_the_judgment` in
   `sdks/wyrd-sdk-python/tests/integration/test_verifier_building_blocks.py`. The
   `CITING JUDGE` branch of the shared mock (`tests/integration/conftest.py`) answers
   `ready` with `LINE_TWO`. RED (`-k invalid_optional_citation`): `AssertionError: {'id':
   'ready', 'outcome': 'inconclusive', 'reason': 'invalid citation: slot answer has no
   location {"lines":{"start":2,"end":2}}', ...}`. GREEN: `2 passed` with
   `-k "invalid_optional_citation or required_citation_needs"`. Engine
   supplement: scenario 3. Behavioral status: PASS.

2. **The author requires a valid reference — REQ-016–017.** Through public SDK
   constructors, declare citations_required=True and use the same response from
   scenario 1: observe an inconclusive check error with no accepted reference.
   Contrast an empty list, a whole-source reference and a precise valid reference.
   Check failed/inconclusive authored judgments too: true applies to every
   judgment. Native transforms with true must be refused at declaration before
   upstream IO; absent/false retains their existing citation-free behavior.
   Missing authoring/projection support or acceptance of zero valid references
   supplies RED. Use existing SDK authoring/server integration owners.

   **Evidence.** Assertions: `test_required_citation_needs_one_accepted_reference`
   (PY). It covers ready/empty/whole/precise/mixed/failing/unsure under `True`, and
   failed/empty under the default. RED (`-k required_citation_needs`): `TypeError:
   Check() got an unexpected keyword argument 'citations_required'`. GREEN: shared
   with scenario 1. The transform refusal before IO is tested in
   `test_a_transform_refuses_required_citations_before_any_request` in
   `sdks/wyrd-sdk-python/tests/unit/cards/test_verdict_transform_authoring.py`
   (`uv run python -m pytest tests/unit/cards/test_verdict_transform_authoring.py -k
   required_citations`: 1 passed). The absent/false cases are in the same test. The
   rule itself is `validate.rs`'s `citations_required` invalidity. TDD:
   VIOLATED for the transform refusal (rule written before its test) and for the
   wyrd-spec field/schema (written with `whole_source_citation_omits_its_locator`).
   Authoring is projected in `wyrd-client` `fields!(Check)`, Python
   `definitions.rs` and the `.pyi` (`CheckFields`, `Check.citations_required`), TS
   native `Check` and `definitions.ts` `citationsRequired`, plus regenerated
   `card-types.ts`. Behavioral status: PASS.

3. **Classify references without losing a usable judgment — REQ-017.** Return
   mixed valid and invalid precise references and an unreachable source through
   the engine/host-reader seam. Inspect accepted and rejected references under
   both settings: true accepts when at least one reference is valid. Preserve
   optional citation-free passed/failed/inconclusive judgments and code-check
   results. Whole-source validation must not call location extraction. Preserve
   retryable/busy failures as infrastructure behavior, including after a prior
   known-invalid reference; do not convert them into a rejected reference and
   pass. Current first-invalid abort/missing metadata supplies RED. Use existing
   Vala engine/Agent integration and server hosted-evidence tests; reuse their
   format cases for text/JSON, documents, images, attachments and PR sources.

   Cover negative references for every supported input/format, as the maintainer
   explicitly requested. Use real fixtures through the actual evidence reader,
   with adjacent valid references where the locator kind is supported, so
   rejecting everything cannot pass. Reuse existing fixture owners and
   parameterize equivalent format cases without multiplying providers and SDKs.
   Establish format-specific invalidity at the owner seam, then exercise shared
   optional/required classification through the engine and connected cases above.
   Record each applicable format's fixture and focused proof in this entry.

   | Input/format coverage | Negative reference to establish |
   |---|---|
   | Inline JSON: scalar, multiline string, object, array, null, empty values | Missing/incorrectly escaped pointer; zero, reversed or nonexistent line range under the retained representation. |
   | text, markdown, html, csv | Missing, zero or reversed physical line range; unsupported locator kind for the fixture. Cover each named format. |
   | json file | Nonexistent pointer and nonexistent raw-file line; distinguish uploaded formatting from inline pretty-printed JSON. |
   | pdf | Nonexistent page, region on a nonexistent page, and invalid line reference for the actual fixture. Do not assume every PDF line locator is invalid: the reader can append raw UTF-8 lines. |
   | pptx | Nonexistent slide and wrong locator kind for the fixture. |
   | docx, xlsx | Nonexistent canonical-extraction pointer and unsupported locator; cover both formats. |
   | png, jpeg, gif, webp | Page 2 or region on page 2; cover each image format. Do not add rectangle-boundary rejection excluded by REQ-017. |
   | doc, xls, ppt | Precise location absent from a real binary fixture; no claimed structured extractor. Where raw UTF-8 fallback exists, test its actual bounds. |
   | zip, tar_gz | A member-file location is not a location in the original archive; test unsupported precise references without adding a member-path locator. |
   | Artifacts, fixed attachments, deferred inputs, group JSON, retained PR extraction | Wrong/unreachable source and nonexistent location through the existing ownership path. Reuse format fixtures; a PR reference must not resolve against another retained source. |
   | trace, samples | Preserve existing consumer/input-compatibility refusals and unsupported precise-citation behavior; do not invent Agent support to fill a matrix. |

   A nonexistent page/path is a location-validation failure. A real page whose
   text does not support the judgment is a reasoning error, not detectable by
   this validator. Do not assert semantic rejection as location validation or
   add a fact-checking model/quoted-text contract under this task.

   **Evidence.** Engine (`cargo nextest run --locked -p vala-verify --lib -E
   'test(=blocks::engine::tests::citations_are_classified_without_losing_the_judgment)'`).
   It covers mixed/unreachable/whole/code/optional/required (none, mixed, empty),
   failed and inconclusive authored outcomes, and retryable after a known-invalid
   reference plus busy. It also asserts that whole-source references are never
   located. RED: `left: {"mixed": Inconclusive, "optional-agent": Inconclusive,
   "required-mixed": Inconclusive, ...}` vs expected Passed/Passed/Failed
   (first-invalid abort). GREEN: 1 passed. The whole `cargo nextest run --locked
   -p vala-verify` run passed 123/123 after updating the two tests that pinned
   the superseded abort: `hosted_check_verdicts_are_kept_as_authored` and
   `blocks_agent::check_agent_verdicts_are_kept_and_citations_validated`, which
   also proves a `null` locator from the model is accepted whole-source. Format
   matrix at the real reader, with hosted runner HOSTED: `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration -E '<filter>'"`, filter
   `test(=pg_hosted_files::citations_must_locate_pinned_evidence)`, 1 passed:
   - Real fixtures: sample.pdf (pages, regions, and the 32 raw UTF-8 lines, with
     line 33 rejected), pptx, docx and xlsx.
   - Inline multi-line text, markdown, html, csv, and uploaded sample.csv/sample.json
     (raw-line vs pointer).
   - Inline JSON: scalar, multiline, object (`~1` escape vs `~2`/unescaped),
     array, null and empty values.
   - png/jpeg/gif/webp, doc/xls/ppt, a real zip and tar.gz.
   - Unpinned slots.

   Each slot's rejected and accepted cases alternate in one call. PR source:
   `test(=pg_github_delivery::a_resumed_check_cites_the_pull_request_it_pinned)`
   passed (forged pointer and unreachable slot rejected with passed judgment;
   whole-source PR accepted). Artifacts: `test(/pg_hosted_artifacts::(artifact_evidence_and_code_reach_every_consumer|evidence_metadata_is_resolved_once)/)`
   passed, a nonexistent line rejected beside the accepted one. Limitations:
   - Image, legacy-Office and tar.gz bodies are magic-byte bodies, not decoded
     images or real OLE/tar files. The repository has no such fixtures, and the
     reader only sniffs them; precise non-page locations have no units there.
   - Deferred inputs, fixed attachments and group JSON share the engine's
     reachability path, which the engine test proves; they have no per-format
     reader. `fixed_attachments_mount_selected_files_as_pinned_slots` remains
     green.
   - Trace/samples were unchanged (no new support); their existing refusals stay
     green in the vala-verify run.

   Behavioral status: PASS.

4. **The actual response schema and authoring snapshot agree — REQ-016,018.**
   Inspect native mock requests from direct-Verdict checks. For tool-free checks, optional whole-source
   and precise references are admitted, the false uncited-pass description is
   absent, reachable slots remain narrowed and declared data stays intact.
   Requiredness is enforced against accepted references by the engine, even
   when the raw array is nonempty. Concurrent checks with different policies
   and source sets must not share stale schema edits or mutate their Cards.
   Malformed output, provider refusal and invalid declared data retain their
   existing handling. Old schema/mandatory locator behavior supplies RED;
   unchanged safety rules use existing proof rather than new test matrices.

   **Evidence.** Assertions: `test_citing_judge_is_asked_for_optional_whole_or_precise_references`
   (PY, `-k citing_judge_is_asked`: 1 passed). It shows the outgoing request's
   `Citation.required == ["slot","locator"]` and that the locator `anyOf` admits
   null. The slots stay narrowed to `["answer"]`, there is no `minItems`, and no
   "uncited" description appears. Optional and required checks send the same
   schema, so requiredness is engine-only and the narrowing edit key needs no
   policy component. Engine enforcement despite a nonempty raw array is scenario
   3's `required-none`. Concurrent source-set isolation and data/malformed/refusal
   handling are unchanged existing proof: `restrict_slots_admits_only_reachable_slots`
   and `plain_verdict_schema_is_portable` (wyrd-spec, updated for the nullable
   locator), and the vala-verify run. TDD: VIOLATED. The schema change preceded
   this connected test, so no RED was observed here. Behavioral status: PASS.

5. **The recorded result means the same on every shipped surface — REQ-018.**
   Public Rust/Python/TypeScript SDK journeys declare/execute and read permitted
   results after existing asynchronous visibility. HTTP/MCP reads and UI
   inspection distinguish accepted whole-source, accepted precise and rejected
   references, including missing-required-citation errors. Confirm authorized
   capture behavior and existing cross-tenant refusal. Historical results with
   no rejection metadata and old precise citations remain readable; absence
   does not claim old validation. Missing projections/rendering supplies RED.
   Use the existing SDK/server/MCP journey and UI test owners, with WyrdTestServer
   and repository Postgres for connected surfaces, not DTO snapshots alone.

   **Evidence.** The SDKs read results over HTTP:
   - **Python** (PY): `test_invalid_optional_citation_keeps_the_judgment`, `test_required_citation_needs_one_accepted_reference` and `test_invalid_judge_verdicts_are_inconclusive` (`-k "verifier_building_blocks or verify_in_real_time"` over both files: 67 passed).
   - **Rust**: `verifier_building_blocks::invalid_judge_verdicts_are_inconclusive` reads the rejected citation from both the result and `deployment.details`. `code_check_fails_with_citations_and_is_inconclusive_otherwise` covers a code check. Run through the SDK integration runner, `cargo nextest run --locked -p wyrd-sdk-rust --test integration -E 'test(/verify_in_real_time|verifier_building_blocks|authoring/)'`, under `with-test-postgres.sh`: all passed.
   - **TypeScript**: "a citation the answer lacks is rejected without changing the judgment" and the code-check case. `pnpm exec vitest run tests/integration/verifier-building-blocks.test.ts tests/integration/verify-in-real-time.test.ts` under `with-test-postgres.sh` after `ts:build:testing`: 60 passed. Unit: "a transform refuses required citations before any request" (23 passed).

   MCP:
   - `custom_verdict_data_round_trips`'s code check cites the whole answer, its root pointer and `/missing`. The test asserts accepted and rejected citations on `verification.execute` and on the settled `verification.get_execution`. The existing retained-row, scope and cross-tenant refusals stay in the test.
   - Command: `cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all -E 'test(=verification::pg_tests::custom_verdict_data_round_trips)'` under `with-test-postgres.sh`: 1 passed. No RED: the result type already carried the field from scenario 3, so this is projection proof.

   UI: `VerificationExecution.svelte` renders a whole-source citation as "whole source" and lists "Rejected references" with each reason. The `policy-followed` fixture in `ui-fixtures.ts` gains one of each, and `ui-library.test.ts` asserts both lists by accessible name. RED: `svelte-check` refused `locator(cite.locator)` for `Locator | null | undefined`. That was a type error, not a runtime failure, so TDD is VIOLATED for this entry. GREEN: `mise run ui:check`, 81 passed, svelte-check clean.

   Historical results: `wyrd-spec` `verification::execution::tests::a_historical_result_reads_without_rejections` decodes an old precise-citation result with no rejection field and re-encodes it unchanged (1 passed). Missing-required-citation errors read back through Python's required case (`invalid citation:` reason).

   Behavioral status: PASS.

6. **A judge finds evidence and cites its original source — REQ-019–020.**
   Through the public SDK, real server/gateway and existing scripted provider,
   mount original text/Markdown/JSON in a judge workspace. List files, search
   unsuccessfully, refine the query, read matching evidence and select a returned
   reference. The SDK result contains the corresponding canonical original
   slot/lines or JSON pointer; the model-facing citation schema accepts reference
   objects rather than model-authored coordinates. Group retrieval variants
   here: bounded results with explicit cuts and read continuation, JSON-pointer
   provenance, and unsupported/skipped views distinguished from no matches and
   transient host failures. Default file reads remain byte/line faithful.
   Own connected proof in the existing Python verification integration journey,
   supplemented by hosted workspace/Agent and pure matcher tests. Missing views
   or reference resolution supplies behavioral RED. Finish affected handbook and
   code-mode reducer consumers in Rust/Python/TypeScript here: they must consume
   actual returned references while retaining their final canonical-citation
   assertions. Reuse the existing fixtures/shared mock and focused regressions.

   **Evidence.**
   - **Connected journey (Python).** `test_a_judge_cites_the_evidence_its_tools_returned` mounts the `evidence-docs` Artifact (Markdown and JSON) through `fixtures/cards/artifact_workspaces/evidence-desk*.yaml` and `evidence-judge.yaml`. The scripted judge (`judge_turn` in the shared `conftest.py` mock) lists the files and searches without a match (`unavailable: 0`, distinct from a skipped view). It then refines to a regex and reads the evidence view, and cites a returned reference. The SDK result carries the canonical `{slot, lines 2}`. The outgoing `$defs/Citation` is the closed `{reference}` object, every returned passage has a unique reference, and the default file read carries none.
     - RED: `KeyError: 'evidence'` on the listing, with the views and reference resolution missing.
     - GREEN: `pyint.sh -m integration tests/integration/test_verifier_building_blocks.py -k a_judge_cites_the_evidence`: 1 passed in 3.9 s.
     - Command (`pyint.sh`): `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -x <args>"`, run after `mise run py:setup`.
   - **Retrieval variants (hosted workspace).** `verification::hosted::workspace::tests::evidence_views_cite_original_units_within_the_result_limit` covers:
     - JSON leaves cited by pointer (`/notes/0`, `/notes/1`, `/window_days`), each reference resolving to that canonical citation.
     - A 40-line read past a 1024-byte limit, continued through `next` with every line exactly once, in order.
     - A search cut with `truncated: true`. Neither a cut search nor the read issues a reference for an unshown passage: the next sequential ID does not resolve.
     - An unextracted PDF counted `unavailable: 1` by search and refused `evidence_view` by read, against a no-match search's `unavailable: 0`.
     - It passed on its first run. The code preceded it, so there is no historical RED.
   - **Host failures (hosted workspace).** `evidence_search_keeps_host_failures`:
     - RED: with process memory unable to hold the file, the search returned `Ok({"matches": [], "truncated": false, "unavailable": 1})`, turning a busy stop into a skipped file.
     - Fix: `Workspace::units_of` returns "no view" as a value, so search counts only that and propagates busy and IO failures; `fs.list`'s flag uses the same split.
     - GREEN: both tests pass, along with the other 15 workspace tests: `cargo nextest run --locked -p wyrd-server --lib -E 'test(/verification::hosted::workspace::tests/)'`, 17 passed in 0.08 s.
   - **Units agree with citation validation.** The first handbook run issued `json_pointer /text` for an Artifact file with no content type, and `TenantEvidence::located` rejected it ("slot attachment_0 has no location"). Cause: the view guessed a format from the file extension where the owner reads undeclared files as UTF-8 lines. The view now takes only the declared format. A file with no declared format gives lines, or a whole-source unit when the bytes are not UTF-8. The journey's `terms.json` expectation became its one line for the same reason.
   - **Selected values.** A workspace file bound from `inputs.notes.n07` cited `/` within slot `notes`. `BoundJson::origin()` now gives the selection's slot and pointer, and the view prefixes leaf pointers with it (`/n07`). Owned, wildcard, step-output, publication and archive-member files are `Derived` and give only a whole-source unit. Scenario 7 owns the dedicated proof.
   - **Consumers keep their canonical assertions.** The handbook and code-mode reducer judges are workspace-reading named-Verdict checks, so REQ-020 switches them to references. Their scripted models now read or search the evidence view and cite the reference they were returned. `reduce-notes.py` searches the evidence view and prints the match references. Rust DIRECT mode adds the same evidence search, so its 20 file-view reads keep identical digests. The final assertions are unchanged: `notes` `/n07` for the reducer, an `attachment_*` line citation for the handbook.
     - Python: the whole `test_verifier_building_blocks.py`, 43 passed in 121 s.
     - Rust: `cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=verifier_building_blocks::code_mode_reduces_evidence_and_preserves_citations) | test(=verifier_building_blocks::uploaded_artifacts_are_reused_by_service_judges)'` under `with-test-postgres.sh`: 2 passed (6.1 s, 3.1 s).
     - TypeScript: `pnpm exec vitest run tests/integration/verifier-building-blocks.test.ts -t "code_mode_reduces_evidence_and_preserves_citations|uploaded artifacts are reused"` after `ts:build`, `ts:build:testing` and `build:server`: 2 passed (8.6 s, 2.9 s).
     - MCP: `cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all -E 'test(/code_mode_preserves_authority_and_records/)'`: 1 passed in 6.8 s.
   - **Schema and resolution (unit).** `wyrd-spec` `a_reference_schema_cites_only_issued_references` passed, and vala-verify `--lib` passed 98 of 98. The memory test `extraction_charges_process_memory_and_scratch` now pins the 576 bytes a registered view holds and their release with the workspace. The extract result gains `evidence`, which the existing extract test asserts.
   - **Python typing gap.** `py:typecheck` found that Python's `Citation` stub still required `locator` and `RequirementResult` lacked `rejected_citations`, a Python typing gap left by scenario 5. The `.pyi` now declares an optional, nullable locator, `RejectedCitation` and `rejected_citations`. Three line-citation assertions and the TS `authoring.test.ts` helper now read the locator explicitly.
   - **Checks:** `cargo clippy` over the touched crates is clean. `py:format`, `py:lints`, `py:typecheck`, `ts:format:check`, `ts:lints`, `ts:typecheck` and `git diff --check` are clean.
   - **TDD.** The production views, reference resolution and `Origin` mapping preceded their tests, so TDD is VIOLATED for those parts. The host-failure fix followed an observed RED (PASS).
   - Behavioral status: PASS.

7. **Derived files retain provenance only while their content is valid — REQ-019.**
   Mount a real PDF, extract it to /work, search/read a page-3 passage and select
   its reference. The final SDK citation names the original PDF page 3, never an
   extraction-file line; the extraction JSON retains its locked output shape.
   Exercise the same provenance rule after fs.write and code.run: changed
   content cannot issue references through the stale mapping, ordinary file
   reads remain usable, and already-issued references still identify the pinned
   original. Re-extract to an allowed new output path to restore usable
   provenance. Group equivalent original-coordinate cases for JSON, PPTX and
   DOCX/XLSX at their existing reader owners. Selected/projected JSON must retain
   correct original pointers without revealing unmounted siblings; known lineage
   without exact mapping permits only whole-source references, and ordinary
   scratch cannot acquire original-evidence authority. Use real fixtures through
   existing hosted extraction/workspace tests plus the connected SDK journey.
   Incorrect original coordinates or stale provenance supplies RED.

   **Evidence.**
   - **Connected journey (Python).** `test_an_extracted_page_is_cited_as_the_original_page` declares `page-desk` (`fixtures/cards/artifact_workspaces/page-desk*.yaml`). The PDF is a declared `media` input (`format="pdf"`), the new three-page fixture `fixtures/cards/verifier_building_blocks/samples/three-pages.pdf`, mounted at `/inputs/policy.pdf`. The scripted judge does the following:
     - It extracts the PDF to `/work/policy.json` and reads it in file view: the locked `pages` shape is unchanged.
     - It searches the evidence view for the page-3 passage, whose source is `{slot, page 3}`.
     - `code.run` rewrites the output. An evidence read is then refused `evidence_view`, while the file read returns `{}`.
     - It re-extracts to `/work/again.json` and writes the same words to scratch `/work/notes.txt`. A `/work` evidence search then finds page 3 only in `again.json`, with `unavailable: 2`: the rewritten output and the scratch note.
     - The judge cites the reference issued before the rewrite. The SDK result's citation is `{slot, page 3}`, with no rejections.
     - Assertions use the tool results the mock received.
     - Command: `pyint.sh -m integration tests/integration/test_verifier_building_blocks.py -k an_extracted_page_is_cited`, after `py:setup`: 1 passed in 3.0 s. The whole file: 44 passed in 110 s.
     - It passed on its first run. The scenario 6 production code preceded it, so there is no historical RED.
   - **Hosted workspace (reader owners).** The workspace tests cover each owner:
     - `extracted_documents_cite_their_original_pages_while_unchanged`: the real PDF gives pages 1–3. The output is changed both through the host filesystem (as `code.run` changes it) and through `fs.write`, which may overwrite. Each change refuses the evidence view, keeps file reads, and keeps the issued reference on page 3. Re-extraction restores the view, and the scratch file and both changed outputs list `evidence: false`.
     - `extracted_office_documents_cite_their_original_coordinates`: PPTX slides, DOCX and XLSX units equal `wyrd_loader::units` over the same bytes, the units citation validation accepts. JSON pointers are proven in scenario 6's variant test.
     - `selected_and_derived_json_keep_honest_coordinates`: a value selected at `/notes/n07` shows only its leaves, `/notes/n07/amount` and `/notes/n07/memo`. A derived file cites only the whole source.
     - vala-verify `blocks::tests::a_selection_knows_where_it_sits_in_its_slot`: RFC 6901 escaping, root and owned values.
     - These passed on their first run; their code preceded them.
   - **Undeclared documents (RED → GREEN).** `an_undeclared_document_offers_only_its_whole_source`:
     - RED: an extracted PDF with no declared format (an uploaded Artifact file with no content type) cited `page 1..3`. Citation validation reads such a file as UTF-8 lines, so those citations would have been rejected or wrong.
     - Fix: an extraction or `/inputs` unit is precise only for a declared format and the source's own bytes. Otherwise each unit stays searchable but cites the whole source, which is what "known lineage without exact mapping permits only whole-source references" requires.
     - GREEN: `cargo nextest run --locked -p wyrd-server --lib -E 'test(/verification::hosted::workspace::tests/)'`, 21 passed in 0.09 s. `cargo nextest run --locked -p vala-verify --lib -E 'test(/a_selection_knows_where_it_sits_in_its_slot/)'`: 1 passed.
   - **Checks:** `cargo fmt --all --check`, clippy over `wyrd-server` and `vala-verify` (all targets), `py:lints`, `py:typecheck` and `git diff --check` are clean.
   - **TDD:** VIOLATED for the extraction view, invalidation and `Origin` code, which preceded these tests. PASS for the undeclared-document fix.
   - Behavioral status: PASS.

8. **Only this attempt's issued references become recorded evidence — REQ-020.**
   A judge selects a reference returned by its own tools; resolve it before
   session teardown and read the canonical citation back afterward. Contrast
   invented, foreign and expired IDs: each produces the existing invalid-model-
   output check error even with optional citations, without recording foreign
   evidence. Group attempt-boundary cases here: concurrent checks/tenants cannot
   share references or schema state, interrupted/retried work gets fresh scope,
   and retained evidence/reference state respects current resource admission and
   cleanup. An operation unable to reserve resources retains existing busy/limit
   behavior, and ending/interruption releases associated resources. Preserve
   custom data, requiredness, existing output/infrastructure errors, and the
   tool-free/code/native-transform and general Agent-output contracts through
   affected regressions. Use the existing connected server/provider seam and
   hosted Agent/session, ledger and lifetime tests, not a new harness or quota.
   Cross-attempt resolution, state leakage or retained resources supplies RED.

9. **The readable five-provider example works with mocks and live providers — REQ-015.**
   Run the same existing Python example through the credential-free mock task
   and the explicit local live wrapper below. Each execution produces five
   passing named requirements and a passing final all verdict; Decisions
   consumes the real local photo. Keep the visible five Agents, one Verifier,
   one Service and one observe.verify call, with ordinary assertions and the
   existing infrastructure fixture/shared mock. Explicit selection alone enables
   live; missing credential families fail setup, with no skips, mock fallback or
   retry-until-pass. Record actual source/provider/model identities and results
   without secrets. Existing green behavior is verification-only, not a reason
   to manufacture RED or another credential-test matrix. Missing live access
   leaves that execution's proof incomplete; mock success cannot replace it.
   - **Evidence-reading judge.** At the maintainer's direction, `openai-judge` in `tests/smoke/test_verification_providers.py` now does more than read a report:
     - it is declared with `Prompt.openai_responses` and the tools `fs.search` and `fs.read`, with a 3-line return policy mounted at `/inputs/policy.md` from the `policy` slot;
     - line 2 is a look-alike (refunds within 30 days of approval) and line 3 settles the claim (returns within 30 days of delivery);
     - the test asserts the requirement's only citation is `{"slot": "policy", "locator": {"lines": {"start": 3, "end": 3}}}`.
   - **Shared mock.** `tests/upstream.py` gives a Verdict request that offers `fs_search`, over Chat Completions or Responses, one evidence search and then a citation of the returned reference with the most words in common with the prompt. Other Verdict requests still get `VERDICT`.
   - **Diagnosis: tools over Chat Completions.**
     - *Symptom:* live, the judge was `inconclusive` with only `SKALD_PROVIDERS_400_BAD_REQUEST: Wyrd gateway answered HTTP 400`; the other four providers passed.
     - *Evidence:* a temporary, uncommitted log of the gateway's `ProviderError` showed OpenAI's body: "Function tools with reasoning_effort are not supported for gpt-6-luna in /v1/chat/completions. To use function tools, use /v1/responses or set reasoning_effort to 'none'."
     - *Cause:* `gpt-6-luna` refuses function tools on Chat Completions while reasoning is on, and no Wyrd tool schema or response schema was involved. The judge now uses the Responses API, which the `openai` deployment already declares.
     - *Second cause:* the provider's message was lost because `provider_refusal` in `components/gateway/caller.rs` kept none of the relayed body.
     - *Fix site:* `provider_refusal` now appends at most 512 bytes of the body's `error.message`, the envelope OpenAI, Anthropic and Google share, cut at a character boundary. The gateway has already removed the credential from that body (`adapter::refusal`). It is the only caller.
   - **Unit tests (RED → GREEN).** `components::gateway::caller::tests`: `a_provider_refusal_carries_the_provider_message` and `a_long_provider_message_is_cut_at_a_character_boundary` failed on the bare status message, and `a_provider_refusal_without_a_message_names_only_its_status` covers a missing body, non-JSON and a non-string `error`. GREEN: `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(/components::gateway::caller::tests::/)'`, 3 passed.
   - **Journeys.** The Google safety refusal now requires `SKALD_PROVIDERS_400_BAD_REQUEST: Wyrd gateway answered HTTP 400: blocked for key` in the reason, still without the key, on three surfaces. These passed on their first run with the fix built; their failure without it was not captured.
     - Python: `test_gateway_decisions.py::test_google_refusals_and_malformed_answers_are_check_errors`, 3 passed.
     - Rust: `cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=gateway_decisions::decisions_refusals_and_malformed_answers_are_not_judgments)'`, 1 passed.
     - TypeScript: `pnpm exec vitest run tests/integration/gateway-decisions.test.ts -t "google refusals"`, 1 passed.
   - **Mock:** `mise run test:verification:smoke`, 1 passed.
   - **Live:** `mise run test:gateway:smoke:live:pass -- -k test_five_providers_verify_one_service`, 1 passed in 8.5 s. Models: OpenAI `gpt-6-luna` (Responses, cites line 3), Anthropic `claude-haiku-5-5`, Gemini `gemini-3.8-flash`, Gemini Decisions `gemini-decision-1`, and Jev `jev-latest`.
   - **Shared-mock consumers.** `test_verifier_building_blocks`, `test_hosted_agent_tools`, `test_verify_in_real_time`, `test_verifier_orchestration`, `test_support_desk`, `test_gateway_inference`, `test_gateway_decisions`, `test_gateway_jev` and `test_configured_context` gave 140 passed and 2 skipped.
     - `test_local_development` gave 2 passed. Its two `test_installed_cli_bootstrap` cases need the production UI build that the `test:local-dev:journey` lane does first, and were not run.
   - **Checks:** `mise run fmt`, `mise run lints`, `py:lints`, `py:typecheck`, `ts:lints` and `git diff --check` are clean.
   - **TDD:** PASS for the refusal message. The test and mock changes are verification-only.
   - Behavioral status: PASS.

Scenarios 1–5 and their evidence remain unchanged. Resume scenario 6 from the
existing unfinished implementation; do not restart the task. Record actual
test timing for code already present, including any production-before-test
violation. Later tests establish correctness, not historical RED. Proceed one
scenario at a time and keep evidence in these entries; no forced code changes
are needed for behavior already green.

## Runners and completion checks

**Retrieval and judgment quality — REQ-020 completion verification.** Use a
held-out labeled set of requirements and workspace files with paraphrases,
misleading overlap, negation/qualifications, irrelevant real passages and
evidence split across files. Compare the existing file workflow with evidence
view under the same recorded compatible model/settings and predetermined
repeated trials. Report evidence-found/relevance, claim support/contradiction,
final judgment, calls/tokens/latency and failures separately. This experiment
is verification-only, outside the test-first scenario sequence; it is not a
semantic guarantee. Reuse existing fixtures and model runners; do not add a
benchmark framework or retry-until-pass. Record the labeled fixtures, focused
command, model/settings and fixed trial scope before paid calls. Report negative
or inconclusive findings as observed. Missing access leaves this required proof
explicitly incomplete; deterministic mocks do not establish usefulness.

**Evidence.** At the maintainer's direction on 2026-11-19, the separate experiment and its labeled set were dropped. The live evidence-reading `openai-judge` in scenario 9 takes their place: a real model searches the evidence view, passes over a look-alike line, and cites the reference that settles the claim. This covers one case and one model. It shows the tools work live, not retrieval quality in general.

The existing smoke file contains one test. Focused mock command:
`mise run test:verification:smoke`.

The local task catalog confirms extra arguments are forwarded to pytest. Focused
live command, run only as this task's explicit live verification:
`mise run test:gateway:smoke:live:pass -- -k test_five_providers_verify_one_service`.
The wrapper owns credentials; do not print them or edit local credential config.

For new connected tests, use the existing Python integration/Postgres setup,
Rust SDK integration, TypeScript integration, server hosted-evidence and MCP
runners in `mise.toml`/`TESTING.md`; record actual focused selectors after adding
tests and before RED. Keep Cargo-backed invocations sequential. Full SDK journey
aggregates and cross-task review remain integrated change-review work; task
implementation runs the affected owner slices and their required checks.

Run affected Rust/Python/TypeScript format, lint and type checks; source-driven
codegen regeneration/check and napi declarations when changed; existing focused
consumers of the shared Python mock if it changes. No whole-repository gate or
unfocused paid provider sweep. Update only in-scope maintained docs and examples.

The citation implementation touches the verification hot path. Inventory every
added/moved PostgreSQL, Scribe, object-storage and Vault wait against sanctioned
waits (none new approved), and run `mise run bench:l1:verification` on a clean
candidate. Record VALID and compare with the newest history entry for the same
experiment and host. Smoke, subset and allow-dirty runs are not acceptance.
Restore ordinary SDK testing builds if the benchmark replaces them. Preserve
the existing SDK/server allocation practices; do not infer performance from mocks.

**Evidence.**
- **Wait inventory.** The search was `git diff 89d9638d4 HEAD -U0` over non-test `crates/**/*.rs` for added or removed `.await` lines.
  - It found no new PostgreSQL, Scribe, object-storage or Vault wait.
  - The engine's single batched `reader.validate(..).await`, the read of pinned evidence, moved from `validate` into `classify` and is still called once per check.
  - The `bind(..).await` in `blocks/agent.rs` is only reformatted. The `sandbox.rs` change only adds `mut`.
  - Evidence views, reference issuance and resolution are synchronous.
- **`bench:l1:verification`: dropped by the maintainer on 2026-11-19.** The run started on a clean candidate at `8a33d9c9b` and was stopped before measurement at the maintainer's instruction. No record was produced. The maintainer then removed the benchmark from this task's completion checks; the wait inventory above remains the hot-path evidence.

Implementation is not task-review PASS. Return the completed evidence and any
real blocker to the maintainer; do not launch review, commit or push unasked.
