# TASK-001 — SDK remediation review

**Scoped verdict — FIX_REQUIRED, pending independent validation of one newly identified evidence gap.**

All six prior SDK findings are closed. I found no demonstrated production defect in the assigned scope. The remaining concern is whether the offline benchmark would detect additional arm-specific instructions delivered outside the question text it currently compares.

## Review subject

| Item | Reviewed identity |
|---|---|
| Base | `7583880a48539519a6f202cf4afb644251ed9981` |
| Prior candidate | `2c78f0604` |
| Offline candidate | `fb90e870f5c5acffb8007dcb7acf2431b991798a` |
| Authority | `SPEC-server-citation-index`, approved revision 1 |
| Task | `changes/active/server-citation-index/tasks/TASK-001-server-citation-index.md` |
| Prior findings | `scratchpad/reviews/sdk-proof.md` |
| Evidence | `/tmp/wyrd-offline.shumbNvv` |

The evidence directory’s `candidate` file matches the supplied immutable snapshot. I reviewed the remediation and cumulative ranges against that snapshot.

Assigned boundaries were scenario 1 SDK journeys, scenario 5 client and CLI behavior, scenario 6 public documentation and projections, and scenario 7 offline benchmark behavior. Server internals and full-task acceptance remain with the parent review.

## Prior finding disposition

Paths below use the respective SDK’s `tests/integration/` directory unless otherwise qualified.

| Finding | Requirement | Disposition | Candidate evidence |
|---|---|---|---|
| FIND-001-1 | REQ-002, scenario 1 | **CLOSED** | Rust `verifier_building_blocks.rs:3473–3498` and TypeScript `verifier-building-blocks.test.ts:1638–1649` assert the raw path, original policy slot, Page 2 and fresh marker in the search response itself. |
| FIND-001-2 | REQ-002, REQ-003, scenario 1 | **CLOSED** | Rust `verifier_building_blocks.rs:3449–3608` and TypeScript `verifier-building-blocks.test.ts:1625–1722` cover repeated Artifact use, direct File, nested authorized calls, denied tools, missing paths, undeclared extraction and caller/model marker confinement. |
| FIND-001-3 | REQ-006, scenario 5 | **CLOSED** | Rust `verifier_building_blocks.rs:3384–3411`, TypeScript `verifier-building-blocks.test.ts:1603–1616` and Python `test_verifier_building_blocks.py:1455–1473` inspect registered metadata alongside inventory. TypeScript explicitly preserves `2.3.1` on publication and retrieval. |
| FIND-001-4 | REQ-006, scenario 5, `TESTING.md:410–411` | **CLOSED** | TypeScript `tests/types/authoring.test-d.ts:116–117` excludes the removed key at compile time. `crates/wyrd/wyrd-cli/tests/card_lifecycle.rs:358–378` checks the specific option and actual refusal. |
| FIND-001-5 | REQ-009, scenario 7 | **CLOSED** | Python `test_policy_citations_benchmark.py:182–188` checks the exact instruction and complete single user content array captured from the real Wyrd OpenAI request. Appending a hint to that question or adding another user content block now fails. |
| FIND-001-6 | REQ-009, scenario 7 | **CLOSED** | Python `test_policy_citations_benchmark.py:161–180` retrieves the registered Verifier and compares its entire workspace against independently enumerated active PDF, superseded PDF and CSV paths and slots. It also verifies input formats. |

### Journey sensitivity

The repaired Rust responder selects the read unit using the search hit’s source and returns its issued reference and actual text (`verifier_building_blocks.rs:3278–3302`). TypeScript selects the corresponding page from the returned units (`verifier-building-blocks.test.ts:377–394`). Both subsequently assert the expected original citation containing the fresh marker.

Consequently, a correct page number accompanied by empty search text, a missing nested search, a substituted read page, or a successful refusal leaking the marker through the requirement now fails observable assertions.

The Python journey retains equivalent coverage at `test_verifier_building_blocks.py:2105–2198`. Python and TypeScript additionally exercise an invented reference. Scenario 1 does not independently require that additional case on every SDK.

The actual shared fixture declares `citations_required: true` and mounts the policy input directly at `fixtures/cards/artifact_workspaces/raw-pdf-desk-check.yaml:8–19`.

## New proposed finding

### SDK-NEW-1 — Control prompt comparison discards additional authored instructions

**Classification:** `EVIDENCE_GAP`
**Requirement:** REQ-009, `spec.md:95–103`, TASK-001 scenario 7 at lines 367–370.
**Disposition:** Proposed for independent validation by the parent.

**Locations**

- `sdks/wyrd-sdk-python/tests/unit/test_policy_citations_benchmark.py:420–432,534–575`
- `sdks/wyrd-sdk-python/benchmarks/policy_citations/control_raw.py:50–52,73–79,112–118,129–138`

**Expected behavior**

The offline comparison establishes identical authored instructions and questions across all three arms for each provider. The permitted document attachments, provider protocol and response-schema transport do not introduce different task instructions.

**Observed proof gap**

`_control_outbound` takes the last text part of a multipart Control A request. It discards earlier text-bearing parts without establishing that those parts contain only the expected corpus content and file labels.

This matters because Control A already places the CSV in a separate authored text block and Gemini additionally places PDF labels in text blocks. Those are legitimate transport fields in which additional task instructions could appear.

**Concrete falsification path**

Starting from the existing OpenAI Control A request, insert an additional `input_text` block immediately before the existing question containing a retrieval hint such as “Check the amendment on page 23 first.”

The fake provider captures the complete request. `_control_outbound` still returns the unchanged final question and unchanged system instruction. The equality assertion at lines 567–575 continues to pass. The WyrdTestServer integration test exercises the Wyrd arm and therefore cannot detect this Control A change.

Adding the same instruction to the CSV wrapper at `control_raw.py:52` similarly escapes the comparison across all three raw-provider implementations.

**Consequence**

The recorded offline prompt equality proof can remain green while one comparison arm receives an advantage explicitly prohibited by REQ-009.

**Smallest correction**

Extend the existing outbound comparison at its test owner to account for every authored text-bearing part. Permit the expected document transport, CSV contents and file labels, then compare the remaining complete authored instruction and question text. Preserve provider-specific protocol and schema differences.

No production change is justified by this finding. The inspected production requests currently use the shared instructions and question.

**Regression and verification**

Use the existing fake-provider test with an additional text block or a modified CSV wrapper. The comparison must reject the injected hint while accepting the current legitimate multipart requests for every provider.

The narrow verification lane is `mise exec -- uv run python -m pytest -q tests/unit/test_policy_citations_benchmark.py` from `sdks/wyrd-sdk-python`.

## Assigned coverage matrix

| Scenario | Result | Implementation and proof |
|---|---|---|
| 1 — Raw evidence journeys | **PASS** | All three SDK journeys connect ordinary upload, evidence search and read, original Page citation, repeated Artifact, direct File, nested calls and negative paths. See FIND-001-1 and FIND-001-2. Server extraction counts are separately assigned. |
| 5 — Thin upload clients | **PASS** | Shared loader and client preserve ordinary declaration behavior. Registered metadata, inventories, version identity and removed options are covered across the assigned surfaces. |
| 5 — Offline authoring and dependency ownership | **PASS** | Loader remains usable for authoring. Manifest and recorded dependency-tree evidence place the ten named direct parser dependencies under the server extractor. |
| 6 — Public documentation and projections | **PASS** | Public upload signatures, generated TypeScript declarations, Python stubs, finance-release examples and evidence-view documentation agree with the approved replacement. The affected Experiment example has successful recorded execution. |
| 7 — Corpus v2 and grading | **PASS** | Generated-byte tests check PDF pages, CSV rows, locators, distinctive answers, distractors, amendments, negative topics and dense pages. Existing deterministic grading and usage/error tests remain exercised. |
| 7 — Registered mounts and mocked Wyrd journey | **PASS** | The real SDK/server path registers all three mounts, searches the active PDF on Turn 1, returns the issued reference and exact quote, validates the citation and grades it. |
| 7 — Cross-arm authored prompt proof | **UNRESOLVED** | The previous Wyrd request assertion is repaired. SDK-NEW-1 identifies a separate weakness in Control A multipart comparison. |

## Additional source checks

### Upload ownership and preservation

`crates/shared/wyrd-loader/src/upload.rs:28–60,67–103` prepares the supplied file inventory through ordinary manifest collection and retains regular-file and empty-source failures. `crates/shared/wyrd-client/src/cards/handle.rs:384–394` returns the ordinary declaration root.

The CLI retains version parsing and bump selection at `crates/wyrd/wyrd-cli/src/card.rs:346–372`. Python forwards the ordinary arguments at `sdks/wyrd-sdk-python/src/state/mod.rs:2228–2258`, with the authored signature at `python/wyrd/cards/__init__.pyi:534–545`. TypeScript exposes metadata and optional spec at `sdks/wyrd-sdk-ts/wyrd/src/index.ts:2171–2182`. Both generated native declarations at `index.d.ts:870` and `index.d.cts:870` omit extraction.

Python `test_verifier_building_blocks.py:1382–1405,1448–1473` additionally protects pulled bytes, manually authored JSON, pinned identity, drift refusal, patch bump and removed-key refusal without publication. Rust `authoring.rs:1095–1134` protects identity across file publication and authored declaration.

### Public documentation and examples

The following candidate sources agree with the original-file upload and lazy evidence model in `architecture/wyrd-design.md:519–527,3008–3019,3031–3047`.

- `docs/src/content/docs/build-and-verify/verify/verifier-recipes.mdx:383–429` documents ordinary upload and mounted files.
- `docs/src/content/docs/reference/agent-tools-and-authorization.mdx:48` describes direct supported document evidence.
- `docs/src/content/docs/understand/how-verification-works.mdx:89` distinguishes default file access from evidence access.
- `docs/public/llms-full.txt:479–504,634–651,826–847,945–996` projects the raw PDF flow across the example languages and YAML.
- `examples/tests/finance_release.rs:67–70,385–388,422–425` uses the original PDF path and evidence view. The TypeScript shared judge derives the requested path from the prompt and explicitly selects evidence at `tests/support/assistant.ts:51–56`.

The renamed Experiment guide at `docs/src/content/docs/build-and-verify/observe/track-an-experiment.mdx:63` explains eventual visibility. Its example test flushes Bifrost and checks actual parameters and metric history at `examples/tests/track_an_experiment.rs:85–110`.

### Offline benchmark

`benchmarks/policy_citations/wyrd_cited.py:72–80,90–158,299–320` owns the three raw documents, common provider prompts, declared tools, registered workspace and original locator projection.

The integration responder at `tests/integration/test_policy_citations_benchmark.py:57–94` uses the returned match’s reference and text. Assertions at lines 190–211 bind the active PDF path, original page, passage, accepted citation and resulting grade.

The unit tests at `tests/unit/test_policy_citations_benchmark.py:98–227` inspect generated bytes and corpus hardening. The recorded offline execution covers those tests alongside grading and provider usage/error handling.

## Recorded execution evidence

I inspected the supplied logs without executing commands that build or test the candidate.

| Evidence | Recorded result |
|---|---|
| `rustfinal.log` | Four selected Rust journeys passed, including the `pg_tests` raw-PDF journey |
| `py.log` | Eleven selected Python integration tests passed |
| `ts.log` | Three selected TypeScript journeys passed |
| `cli.log` | Both selected CLI checks passed |
| `offline.log` | Fourteen offline benchmark tests passed |
| `pyauthor.log`, `tsunit.log` | Authoring selections succeeded |
| `ownership.log`, `deps.log` | Dependency ownership inspection and dependency gate succeeded |
| `tstype.log`, `pytype.log`, `napi.log`, `codegen.log` | Recorded successful completion |
| `docsgate.log`, `docsfinal.log` | Documentation checks succeeded, including 51 accessibility-checked pages |
| `experimentgate.log` | Experiment example and focused tracking journey passed |
| `lintgate.log`, `fmtgate.log` | Final Rust lint and format checks succeeded |

Earlier unsuccessful Rust selection, documentation, lint and Experiment attempts have corresponding successful later evidence. I did not treat the earlier attempts as outstanding failures.

## Validation limits and handoff

- This is a source-based remediation review of the supplied offline snapshot. I did not execute builds, tests, benchmarks or a live pilot.
- The recorded focused SDK selections do not establish execution of the three finance-release Quickstart journeys. Their changed sources and documentation were inspected under scenario 6’s stated structural proof allowance.
- Server cache lifecycle, extraction counters, storage waits and internal authorization enforcement are outside this assignment.
- The deferred live pilot is excluded from the offline verdict.
- SDK-NEW-1 requires the parent’s independent focused validation before retention and stable finding assignment.

**Recommended handoff:** Close FIND-001-1 through FIND-001-6. Validate SDK-NEW-1 against the existing multipart request assertions. If confirmed, limit remediation to the offline prompt comparison and its regression coverage. No SDK production changes are indicated by this review.