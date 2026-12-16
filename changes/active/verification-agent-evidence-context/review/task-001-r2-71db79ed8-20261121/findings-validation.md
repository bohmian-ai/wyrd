# TASK-001 R2 independent validation

Disposition: **FIX_REQUIRED**. FIND-TASK-001-6 and -7 are closed. FIND-TASK-001-8's implementation defect is fixed, but its required text-format stored-result journey remains an **EVIDENCE_GAP**. New FIND-TASK-001-9 is a source-proven handwritten-schema admission regression with a red affected gate, not an unresolved contract choice.

Reviewed prior candidate `5bb5039c6f36a50b5c0a0f1a33d0885094a3e02a` → candidate `71db79ed83c4561e19c585ab85fef3adb1c9583c`, with original base `958d367f31700be3a896d9f12a17770afe77a211` available cumulatively. The prior candidate is an ancestor. Current authority hashes are in [subject.md](subject.md). Read the skill, root rules, required workflow/testing/maintainer references, relevant Rust/agentic guidance, citation authority, original revision-6 task and prior review/remediation. CodeGraph preceded focused source reads. The independent focused checker separately assessed the new schema proposal and evidence sufficiency; see [focused-validation.md](focused-validation.md).

## Closure and carried-forward evidence

- **FIND-TASK-001-1 through -4 — CLOSED, carried forward.** R2 changes no external-MCP authorization, tenant/egress, startup/runtime registration or corresponding helper documentation. Prior source-backed closure and execution evidence remain valid.
- **FIND-TASK-001-5 — DEFERRED, nonblocking.** The maintainer explicitly rejected a benchmark run for now. No benchmark ran or is required by this review/remediation; performance remains unmeasured.
- **FIND-TASK-001-6 — CLOSED.** `citation_review` removes `MAX_LISTED_CITATIONS`, `.take(20)` and the count-only remainder. The existing Agent-loop correction ceiling still applies, as R2 requires. The extended integration fixture supplies one unissued reference and 21 absent page citations plus one valid citation; it asserts every refused position/reason, omission of the valid one, no invented-reference echo, one correction and three model calls. Fresh exact run passes.
- **FIND-TASK-001-7 — CLOSED.** `Citation::occurrences` owns exact counting; it advances by the first matched Unicode scalar after each match, so overlapping starts remain visible without slicing within a character. Loader counting and the pull-request string branch both call it. Loader assertions cover overlapping ASCII/Unicode, a unique quote, case and normalization; the hosted JSON reader rejects `ana` in `banana` and accepts `ban`; the pull-request classifier has its corresponding assertion. All three exact owners pass freshly.
- **FIND-TASK-001-8 — implementation corrected, proof incomplete.** `TenantEvidence::located` now appends raw UTF-8 lines only when extraction did not already return line units. This addresses the diagnosed producer duplication while retaining raw-line access for other extractable formats. Fresh hosted File/Artifact tests accept unique whole/line-range quotes and reject actual repeats. The outstanding proof is recorded below, without alleging the corrected implementation is wrong.

## Retained findings

### FIND-TASK-001-8 — EVIDENCE_GAP: no stored-result journey exercises the repaired text-format path

**Independently confirmed** by the focused checker. Authority: root AGENTS Testing and TESTING.md require real SDK → booted server/Postgres → SDK proof for user-facing behavior; R2 observable closure 1 specifically requires an ordinary text File/Artifact quote to be accepted and stored. This is incomplete proof of the existing remediation, not an additional capability requirement.

**Locations and trigger:** `pg_hosted_files::quotes_must_occur_once_in_pinned_evidence` (`pg_hosted_files.rs:610`) uploads Text bytes but calls `TenantEvidence::validate` directly. `pg_hosted_artifacts::artifact_evidence_and_code_reach_every_consumer` (`pg_hosted_artifacts.rs:356`) does the same for `notes.txt`. Neither executes a verification judgment and reads its stored result. The SDK journey `verifier_building_blocks::uploaded_artifacts_are_reused_by_service_judges` (`verifier_building_blocks.rs:2923`) mounts the JSON extraction of the Artifact, so its stored quote bypasses the repaired Text line-unit branch. R2's evidence record explicitly acknowledges this distinction.

**Expected:** a real supported verification journey cites the ordinary text evidence through the fixed producer, then retrieves the stored canonical accepted quote; an actually repeated quote remains rejected. **Actual proof:** real-dependency validation tests establish the Text classification, and a separate JSON-extraction journey establishes storage for a different path. Their outputs are not connected through the same execution. No journey stores a quoted plain Text File, and the JSON Artifact journey would pass before this fix.

**Consequence:** the user-facing text-quote result is not proven at the required journey tier. This does not establish a production defect or a separate broken required-citation policy. **Smallest correction:** extend existing real hosted SDK journey coverage to feed original ordinary text File/Artifact evidence into verification and assert the returned/stored accepted quote, plus the repeated-quote classification. Reuse existing judges, upload helpers, server and result reader. A required-citation variant can observe the existing classification consequence without adding a second validator or policy test framework. Evidence-only work is sufficient unless that journey exposes a defect.

### FIND-TASK-001-9 — REGRESSION: strict provider quote requirements reject supported handwritten Verdict schemas

**Independently CONFIRMED**, not contract ambiguity. Authority: the retained raw-schema behavior in `docs/src/content/docs/reference/verifier-card.md:180` says a raw JSON Schema keeps the citation shape it declares; the accepted R1 limitation was that a handwritten schema cannot quote unless it declares `quote`. Current architecture describes the closed Verdict schema its Prompt declares (`wyrd-design.md:1735`) and validation against that exact schema (`:1829`), with an optional quote (`:1868`). `Citation.quote` itself defaults to absent. The repository's red-lane completion rule also applies; this newly reported gate is not among the user-excluded capacity/identity tests.

**Location and starting conditions:** `validate_agent` (`card/verifier/validate.rs:899–905`) compares a raw check schema against `verdict_shapes` (`:1242–1251`). Those shapes come from `Verdict::response_format`, whose strict provider schema adds `quote` to Citation's required fields (`verification/execution.rs:1555–1559`). `schema_path::Walk::fits_object` (`schema_path.rs:191–239`) then requires every such field in the handwritten declaration. Declare a valid pre-existing closed `{outcome, reason, citations}` response schema whose citations have `slot` and `locator` but do not offer quote highlights.

**Expected:** the check remains admissible with the shape it authored and no quote capability. Named `verdict` provider schemas can continue requiring a nullable quote. **Actual:** declaration refuses it with `WYRD_SPEC_400_VALIDATION`, rule `check_agent_schema`, before any model judgment. The generated strict output projection has become an accidental new admission contract.

**Execution:** the fresh full `wyrd-spec --lib` run has 788 passing and 9 failing tests: eight validation tests and the portable-schema expectation. The separate exact fixture gate fails on `fixtures/cards/verify_in_real_time/answer-judged.yaml`, bringing the reported total to ten. Exact representative validation/portable tests fail too. The admission trace explains the eight/fixture failures; the portable expectation separately omits the newly supported quote field from its expected named schema. No revert/provenance exercise is required to excuse a red gate.

**Consequence:** existing valid raw-schema checks and the shipped fixture cannot be declared. **Smallest correction:** fix handwritten-schema admission at the existing Verifier validation owner so it tests canonical Verdict compatibility without requiring a provider-only nullable quote field. Preserve raw declared schemas, named strict-provider projection, accepted quotes and refusal of genuinely incompatible schemas. Retain no-quote handwritten regression cases; do not add quote to every fixture to hide the rejection. Update the named portable-schema expectation for the approved quote field and make the existing affected gate pass. No new product decision or architecture rewrite is needed.

## Fresh executable evidence

All Cargo-backed commands ran sequentially against the immutable candidate. No source/generated artifact or task evidence was edited.

```sh
mise exec -- cargo nextest run --locked -p wyrd-loader --lib -E 'test(=extract::tests::quoted_counts_exact_occurrences_at_the_location)'
mise exec -- cargo nextest run --locked -p vala-verify --lib -E 'test(=blocks::agent::tests::pull_request_quotes_count_overlapping_occurrences)'
mise exec -- cargo nextest run --locked -p vala-verify --test integration -E 'test(=blocks_agent::check_agent_corrects_invalid_citations_in_one_message)'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all -E 'test(=pg_hosted_files::quotes_must_occur_once_in_pinned_evidence) | test(=pg_hosted_artifacts::artifact_evidence_and_code_reach_every_consumer)' && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=verifier_building_blocks::uploaded_artifacts_are_reused_by_service_judges)'"
```

Results: loader **1/1 PASS**, run `06268c2b-93bc-4bab-b8e2-17bbbc23d039`; pull-request **1/1 PASS**, `7449bb55-381c-40e5-bd2a-007f5c1ccba4`; correction **1/1 PASS**, `9ad62c86-8858-4d93-a9dd-0cdf2f00333d`; both migration owners PASS; hosted evidence **2/2 PASS**, `fe4f1436-d4c8-49d4-8fdc-b1b4c03d1307`; SDK JSON-extraction Artifact **1/1 PASS**, `2f3d3e17-480d-4943-aaa1-c3e10a601ca6`.

```sh
mise exec -- cargo nextest run --locked -p wyrd-spec --lib
mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E 'test(=card::verifier::validate::tests::verifier_spec_requires_check_agents_to_produce_a_verdict) | test(=verification::execution::tests::plain_verdict_schema_is_portable)'
mise exec -- cargo nextest run --locked -p wyrd-spec --test verifier_fixtures -E 'test(=fixture_verifiers_satisfy_the_staged_contract)'
```

Results: lib **788 PASS / 9 FAIL**, `dbcf675c-f653-46e0-87ff-d2f01297710b`; exact two **0/2 FAIL**, `f47408ac-ee5e-41ec-b63b-eb8d599ae980`; exact fixture **0/1 FAIL**, `49cc2487-a1f6-4de9-b1c1-919a683f2e9a`. These results corroborate the user handoff's ten failures rather than contradicting it.

The supplied owner suites, fmt/lints/codegen and RED/GREEN records are implementation evidence, not fresh whole-suite reruns here. The three-language sharing-policy fixtures and observed behavior are unchanged, so prior proof is carried forward rather than manufacturing another broad rerun. No benchmark, excluded capacity/identity check, live provider or cross-platform qualification was run. TDD remains **VIOLATED** for the pull-request overlap assertion added after its shared production counter, plus the prior redirect/quote/schema/host/requiredness history; no historical RED repair is requested.
