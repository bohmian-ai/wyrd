---
id: TASK-001-R3
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 6
original_task: TASK-001-external-mcp-registration.md
findings: [FIND-TASK-001-8, FIND-TASK-001-9]
---

# Preserve handwritten check schemas and connect text-quote proof

Reviewed candidate `71db79ed83c4561e19c585ab85fef3adb1c9583c`, prior candidate `5bb5039c6f36a50b5c0a0f1a33d0885094a3e02a`, original base `958d367f31700be3a896d9f12a17770afe77a211`. Original revision-6 task: `../../tasks/TASK-001-external-mcp-registration.md`, with its explicit R1.3 citation direction and prior R2 remediation. [Validation](findings-validation.md) gives diagnosed causes/authority; [verdict](verdict.md) records closure and limits.

A user declaring a valid handwritten check schema without highlights must still be able to declare and run it. A user quoting an ordinary text File/Artifact must be able to retrieve the accepted quote from the same verification result. Complete those existing promises without changing the citation contract.

## Correction boundary

- **FIND-TASK-001-9:** fix the existing Verifier handwritten-schema admission owner. `verdict_shapes` currently reuses the strict provider schema, so nullable `quote` becomes mandatory even for an authored schema that deliberately has no quote capability. Keep canonical compatibility separate from provider-only requiredness while preserving the existing structural validator and refusal of malformed/incompatible schemas. Do not mutate the authored schema, add quote to every fixture, remove raw-schema support, or weaken named `verdict` provider output requirements. Preserve the optional quote value and server validation. Update the named portable-schema expectation to include the approved quote field and get the existing lib/fixture gate green. No spec revision is needed to restore the already supported no-quote handwritten form.
- **FIND-TASK-001-8:** finish the missing journey proof; its line-duplication implementation is already corrected. Extend an existing real SDK → `WyrdTestServer`/repository Postgres → SDK verification journey to cite original ordinary Text File/Artifact evidence, not its JSON extraction, and inspect the stored/result quote. Use existing upload, judge and result helpers. No production change is required unless this connected test exposes a defect. Do not add a parallel validator or a separate requiredness framework.

Affected consumers are handwritten-schema check declaration, the existing named provider schema, fixture admission and the hosted text citation producer→classifier→recorded result. Preserve closed response/schema checks, custom data, no-quote raw schemas, quote-capable raw schemas, named strict schemas, exact-once counts, the one correction turn with existing bounds, required/optional citation policy, canonical result custody and unchanged SDK projections.

Benchmark FIND-5 remains explicitly deferred and nonblocking. Do not run it now. External MCP security closure, three-language sharing-policy behavior, pull-request no-loop-repair limitation, excluded capacity/saved-login failures and historical TDD violations are outside this correction scope.

## Observable closure

1. **Handwritten optional highlights remain optional** — FIND-9, existing schema contract. A supported closed raw Verdict schema with citations of slot/locator and no quote is admitted unchanged. A valid quote-capable raw schema and named `verdict` form also work. Invalid citation types, open/incompatible objects, invalid outcomes, bad references and invalid custom-data shapes remain refused by their existing tests. Keep a no-quote fixture as regression evidence instead of rewriting every schema to require quote.
   - **Evidence — PASS.** Diagnosis: `validate_agent` (`crates/wyrd-spec/src/card/verifier/validate.rs`) fits a raw check schema against `verdict_shapes`, which were the strict provider format `Verdict::response_format` generates; its `Citation.required` carries `quote`, and `schema_path::Walk::fits_object` demands every typed required field. Fix site: `verdict_shapes` only, its one caller; the admission shapes drop `quote` from `Citation.required`. `PLAIN_VERDICT`, the named format, the authored schema and the structural validator are untouched.
   - RED (S1, S2, S3, before the fix): 8 `card::verifier::validate::tests::*` and the `answer-judged` fixture refused with rule `check_agent_schema`. GREEN: all pass.
   - Cases in `verifier_spec_requires_check_agents_to_produce_a_verdict` (S1): admitted — the no-quote `verdict_schema()` unchanged, the same schema offering `quote` as `string` and as `["string","null"]`, and the named plain format; refused — `quote` typed `integer`, plus the existing invalid outcome, citation, locator, open-object and extra-field cases. Invalid custom-data and bad-reference refusals stay in their existing tests (S2). The no-quote fixtures `verify_in_real_time/answer-judged.yaml` and `verifier_building_blocks/policy-judge.yaml` are unchanged.
   - The quote-capable and `integer` cases were added after the fix, so they have no observed RED.
2. **The affected gate is green** — FIND-9, mandatory completion rule. The existing `wyrd-spec` lib and fixture-verifier gate pass, including the portable named-schema expectation with the approved quote field. These tests already expose the error; fix its owner rather than relax their assertions. Use existing declaration journey coverage for the supported handwritten form through a real registry/SDK if needed to establish the restored public path.
   - **Evidence — PASS.** S2: `wyrd-spec --lib` 797/797 (was 788/9). S3: fixture gate 1/1 (was 0/1). `cargo nextest run --locked -p wyrd-spec` 799/799.
   - `plain_verdict_schema_is_portable`: the expected named schema now has `"quote": {"type": ["string","null"]}` and requires `slot`, `locator`, `quote`. Its sample citations carry `"quote": null`, because the strict schema it validates against requires the member; a citation omitting `quote` and one with a non-string `quote` are added to the refused values.
   - Public path: J2 declares `policy-desk`, whose `policy-judge` is a handwritten no-quote schema, through the SDK and a real registry, and its judge runs. GREEN only; its RED at the journey tier was not observed.
3. **A stored quote comes from the repaired Text branch** — FIND-8, existing R2 closure 1. Publish/upload ordinary text with one unique passage and one genuinely repeated passage. Through verification, whole-source and valid line-range quotes are accepted and returned/stored for the real text evidence; the repeated quote stays rejected. Cover original File/Artifact source forms at the existing journey owner and preserve their exact pinned identity. A required-citation variant may assert the existing inconclusive consequence of rejection without new policy machinery. Inspect results from that same execution; direct `validate` assertions and an unrelated JSON-extraction storage result are not substitutes.
   - **Evidence — PASS.** J1 `verifier_building_blocks::text_file_quotes_are_stored_with_the_verdict`, with new fixtures `fixtures/cards/text_quotes/`: one `notes.txt` (`Unique sentence.` once, `Repeated line.` twice) is verified by `quote-review` twice, as an uploaded `File` and as `ArtifactRef` to the same file of the registered `quote-notes` Artifact. No production change.
   - Asserted on each execution's own result: `citations` equals whole-source `Unique sentence.` and lines 1–2 `Unique sentence.\nRepeated line.`, both with their stored `quote`; `rejected_citations` is the whole-source `Repeated line.` with reason `occurs more than once`; the details' `evidence.notes` equals the pinned file (kind `file`, SHA-256, size, format `text`) or the pinned Artifact reference and path.
   - The journey reaches the repaired branch: with the R2 guard in `TenantEvidence::located` temporarily removed, J1 fails at the accepted-citations assertion; restored, it passes. This is a mutation check, not a test-first RED.
   - First run of the Artifact form was refused: `input notes: the slot does not accept the Artifact file's format`. Cause: `admit` (`hosted/evidence.rs`) takes an Artifact file's format from its stored content type, and `Cards::upload_artifact` stores none. That is existing admission behaviour, so the fixture Artifact is a declared Card naming `content_type: text/plain`, as `pg_hosted_artifacts` does. An Artifact published with `upload_artifact` therefore cannot feed a media slot; not changed here.
   - Not covered: a required-citation variant (the task marks it optional), and Markdown/HTML/CSV at the journey tier; those formats share the same line-unit branch and remain proven at `validate` in R2.

## Focused runners and checks

Use the existing tasks/setup in `mise.toml` and repository-managed Postgres; Cargo-backed commands run sequentially. Existing schema regressions:

```sh
mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E 'test(=card::verifier::validate::tests::verifier_spec_requires_check_agents_to_produce_a_verdict) | test(=verification::execution::tests::plain_verdict_schema_is_portable)'
mise exec -- cargo nextest run --locked -p wyrd-spec --lib
mise exec -- cargo nextest run --locked -p wyrd-spec --test verifier_fixtures -E 'test(=fixture_verifiers_satisfy_the_staged_contract)'
```

For connected text proof, reuse the scoped SDK journey wrapper and actual existing test owner selected during implementation. Record exact named selectors and execute them, plus the existing hosted File/Artifact assertions and affected schema/owner checks. Keep the already-green occurrence/correction assertions green. No whole-change aggregate or automatic three-language journey rerun is needed when its fixture/surface behavior remains unchanged. Run format/lints and `codegen:check`, plus affected type/docs/dependency/tenant checks only where touched.

### Commands and results

Candidate commits `80bcbd736` and `12c424aeb` on `71db79ed8`. Journey and hosted commands ran as `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && <command>"`.

- S1, S2, S3: the three schema commands above, as written.
- J1: `cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=verifier_building_blocks::text_file_quotes_are_stored_with_the_verdict)'`
- J2: the same with `test(=verifier_building_blocks::judge_verdict_fails_the_agent_check)`; `uploaded_artifacts_are_reused_by_service_judges` also reran, 3/3.
- Hosted: `cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all -E 'test(=pg_hosted_files::quotes_must_occur_once_in_pinned_evidence) | test(=pg_hosted_artifacts::artifact_evidence_and_code_reach_every_consumer)'` 2/2.
- Kept green: `cargo nextest run --locked -p wyrd-loader -p vala-verify` 190/190, which holds the occurrence, pull-request and 21-citation correction tests.
- `mise run fmt`, `mise run lints`, `mise run codegen:check`, `git diff --check`: clean. No benchmark and no three-language journey rerun: no shared fixture or SDK surface changed.

**TDD: VIOLATED**, preserved from R2 (pull-request test after its counter) and extended by the two notes above: the quote-capable schema cases and J1 were written against already-correct code.

Record source diagnosis, actual RED/GREEN and final results in the existing task evidence. Follow the execution workflow's required independent diagnosis before any out-of-write-set correction; the review diagnosis identifies the admission owner but is not permission to weaken gates. Preserve **TDD: VIOLATED**, including the pull-request test written after its counter; no historical RED repair. Return implementation evidence to the maintainer without launching review, committing or publishing.
