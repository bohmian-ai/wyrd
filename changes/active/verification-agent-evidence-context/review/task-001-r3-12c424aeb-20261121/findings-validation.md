# TASK-001 R3 findings validation

**PASS.** FIND-TASK-001-8 and -9 are closed. No new blocking finding was discovered. The single reconciled acceptance matrix is in [verdict.md](verdict.md); immutable identities and authority hashes are in [subject.md](subject.md).

Reviewed `git diff 71db79ed8 12c424aeb` directly, the prior R2 verdict/validation/focused report, R3 task and execution evidence, original revision-6 task and R1.3 maintainer citation direction. Applied the task-review skill, root rules, relevant architecture citation contract, raw-schema reference, spec-driven/execution/testing guidance and Rust/maintainer/agent-surface rules. CodeGraph preceded source inspection; focused reads covered omitted callers and assertions. No source or evidence file was changed.

## FIND-TASK-001-9 — CLOSED

The correction is at the existing admission owner, `crates/wyrd-spec/src/card/verifier/validate.rs:1246` (`verdict_shapes`), whose only consumer is the raw-schema branch of `validate_agent`. It derives the same plain/expanded semantic targets and removes only `quote` from Citation's required set on those comparison copies. The target still declares the optional property's permitted type, so a supplied incompatible `quote` type remains refused. This does not mutate the authored schema, change the shared structural matcher, alter canonical decoding, or weaken the named model-facing schema.

The test at `validate.rs:2424` keeps the existing no-quote raw fixture, admits string and nullable-string quote declarations and the named schema, and refuses integer quote declarations alongside existing outcome/citation/locator/open-object/extra-field negatives. The source of named strict `PLAIN_VERDICT` is unchanged; the portable-schema test's expected required quote/null member now matches that intentional model-facing contract and adds missing/invalid quote refusals.

Fresh exact admission/portable tests, all 797 library tests and the fixture-Verifier admission gate pass. The real registry/SDK `judge_verdict_fails_the_agent_check` journey also passes using the unchanged handwritten no-quote `policy-judge` fixture. This establishes the restored public declaration and execution path without rewriting the old schemas to conceal the error.

## FIND-TASK-001-8 — CLOSED

The R2 line-unit correction remains unchanged. New `verifier_building_blocks::text_file_quotes_are_stored_with_the_verdict` (`sdks/wyrd-sdk-rust/tests/integration/verifier_building_blocks.rs:3060`) supplies the missing connected ordinary-text proof: public Card declaration and pull, a real `WyrdTestServer` with repository Postgres, SDK File upload or exact declared Artifact/file input, hosted extraction and judging, final citation classification, SDK result, and the same execution's recorded details.

The fixture's actual `notes.txt` contains `Unique sentence.` once and `Repeated line.` twice. Both input forms assert a passed optional-citation judgment, exact accepted whole-source and lines-1–2 quotes, and the whole-source repeated quote retained separately with its repetition reason. The same execution ID is then used to wait for readable details and assert the original pinned File digest/size/format/filename or exact Artifact reference/path. These assertions exercise the ordinary Text producer that the earlier JSON-extraction journey bypassed. The compact result's canonical requirement citations are preserved by the existing `OutcomeDetails::compact` projection; R3 adds no alternate storage or projection mechanism.

Fresh execution of the new journey passes for both File and Artifact forms. The existing stored-Artifact reference journey also passes. The implementation record's mutation check—removing the R2 line guard makes this new journey fail—is useful supplied assertion-strength evidence, not a fresh reproduction or historical RED claimed by this reviewer.

The declared Artifact explicitly supplies `text/plain`, a valid ordinary Card input. The disclosed lack of content-type metadata on `upload_artifact` is unchanged and does not invalidate this supported declared-Artifact proof. R3's required-citation variant is expressly optional; absent additional Markdown/HTML/CSV journey permutations do not reopen the closed Text finding. No new production defect is inferred from those disclosed limits.

## Fresh execution bound to the candidate

Commands ran sequentially with the exclusive Cargo lease and unchanged HEAD `12c424aeb439ed209a5df845d7bf772ad8410486`.

```sh
mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E 'test(=card::verifier::validate::tests::verifier_spec_requires_check_agents_to_produce_a_verdict) | test(=verification::execution::tests::plain_verdict_schema_is_portable)'
mise exec -- cargo nextest run --locked -p wyrd-spec --lib
mise exec -- cargo nextest run --locked -p wyrd-spec --test verifier_fixtures -E 'test(=fixture_verifiers_satisfy_the_staged_contract)'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=verifier_building_blocks::text_file_quotes_are_stored_with_the_verdict) | test(=verifier_building_blocks::judge_verdict_fails_the_agent_check) | test(=verifier_building_blocks::uploaded_artifacts_are_reused_by_service_judges)'"
```

- Exact schema tests: **2/2 PASS**, run `dea6a62a-0ad5-434a-b13b-01043122c3ec`.
- Specification library: **797/797 PASS**, run `add193e6-dd59-4702-9984-a90324a3d801`.
- Fixture gate: **1/1 PASS**, run `5de517be-b2ec-4f31-bbdf-55e1ca414ce1`.
- Repository migration owners: **PASS**, runs `bce85bfc-7c36-46a6-85ab-a52078e09ec0` and `00dd1a1b-7d37-4f6a-9a8c-c8e80b09a6df`.
- Exact SDK journeys: **3/3 PASS**, run `8846f5db-1377-44f8-afda-f49f4a39e7ff`.
- `git diff --check`: **PASS**. Reviewed source has no working-tree differences; checked R3 evidence and architecture hashes remain unchanged.

The full-package 799/799 claim and format/lint/codegen successes are supplied R3 execution evidence, distinct from the fresh runs above. Earlier owner/three-language sharing-policy and external-MCP proof remains prior validated evidence; it was not rerun wholesale because these consumers and fixtures are unchanged.

## Process and limits

TDD remains **VIOLATED**: preserve prior redirect/quote/schema/matching/host/requiredness and pull-request overlap disclosures, plus the new quote-capable schema cases and text journey written against already-correct code. Passing tests and mutation evidence do not reconstruct missing RED history.

Benchmark FIND-5 remains deferred and nonblocking by explicit maintainer direction; no benchmark ran. The existing three verification-capacity and eight saved-login exclusions remain. No whole-change aggregate, live model, cross-platform qualification, new three-language rerun or optional required-citation journey was performed. There is no new finding requiring another source validator or remediation packet.
