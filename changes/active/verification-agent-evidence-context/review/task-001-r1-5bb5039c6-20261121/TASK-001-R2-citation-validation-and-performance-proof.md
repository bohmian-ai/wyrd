---
id: TASK-001-R2
kind: remediation
status: proposed
spec: SPEC-verification-agent-evidence-context
spec_revision: 6
original_task: TASK-001-external-mcp-registration.md
findings: [FIND-TASK-001-6, FIND-TASK-001-7, FIND-TASK-001-8]
---

# Complete citation validation

Original base `958d367f31700be3a896d9f12a17770afe77a211`; prior candidate `005fe6dde788ddd8364d5f294b5cbba0ee59655a`; reviewed R1 candidate `5bb5039c6f36a50b5c0a0f1a33d0885094a3e02a`. Original task: `../../tasks/TASK-001-external-mcp-registration.md`, revision 6, with its explicit R1.3 maintainer addition. [Validation](findings-validation.md) records each diagnosed path and governing authority; [verdict](verdict.md) records closure of the four original findings.

A judge's valid unique text-file quote must be accepted, an ambiguous overlapping quote must be rejected, and one correction must identify every refused citation. Preserve the existing server-owned citation and Agent-loop mechanisms.

The maintainer explicitly deferred FIND-TASK-001-5: “i reject a benchmark run. we will do that later.” Benchmark qualification is outside this task and its completion gate. Do not run a benchmark for R2; the deferral does not claim measured performance.

## Smallest correction boundaries

- **FIND-TASK-001-8:** fix `TenantEvidence::located`'s producer at the existing hosted evidence owner so a physical text location is emitted once. Text/Markdown/HTML/CSV extraction currently emits line units and appends identical raw lines again. Preserve canonical extraction, raw line locators, source custody, memory charging and blocking-pool handling; do not weaken quote uniqueness or add a parallel validator.
- **FIND-TASK-001-7:** make exact occurrence counting include overlapping starts consistently across loader-backed sources and retained pull-request string values. Preserve Unicode boundaries, case, normalization and the existing quote limit. Reuse a shared existing owner rather than leaving duplicate matching semantics.
- **FIND-TASK-001-6:** correct the existing citation review message construction so every refused position and reason is represented in one safe correction. The fixed twenty-entry cap currently omits supported entries that fit existing byte bounds. Preserve applicable bounds and never echo references, quotes or evidence text. Do not add a public citation-count limit, another repair loop or unapproved semantics.

Affected consumers are real hosted File/Artifact/JSON evidence validation, the shared final and in-loop classifier, the one-message correction, and stored canonical results projected through SDKs. Preserve the now-fixed single-discovery external authorization, safe diagnostics, tenant/egress policy, direct prompt-source citations, attempt-local tool references, required/optional citation policy, and accepted hand-written-schema/pull-request-loop limitations. No new grant, schema field, source type, citation product feature or benchmark framework is authorized. Do not reopen the user-excluded verification-capacity or saved-login tests merely because they are red.

## Observable closure

1. **Real text files quote once** — FIND-TASK-001-8, current citation authority. Through existing real hosted uploaded-File/Artifact journeys, publish ordinary text containing one sentence once. Whole-source and valid line-range quotes are accepted and stored. A genuinely repeated sentence is still rejected; required-citation policy follows the corrected classification. Cover the affected producer seam with focused server/SDK journey proof, not only a synthetic unit list. Existing owners: `pg_hosted_files`, `pg_hosted_artifacts` and their real storage/server setup.
   - **Evidence — PASS, with one stated limit.** Fix: `TenantEvidence::located` appends raw lines only when extraction did not already yield line units; extraction, raw-line locators for other formats, custody, charging and the blocking pool are unchanged.
   - RED (C4): uploaded Text File, whole-source `Unique sentence.` classified `occurs more than once` (`pg_hosted_files.rs`); text Artifact whole-source `alpha` and lines 1–2 `alpha\nbeta` both classified `occurs more than once` (`pg_hosted_artifacts::artifact_evidence_and_code_reach_every_consumer`).
   - GREEN (C4): whole-source, single-line and line-range quotes accepted; the repeated line is rejected whole-source and across lines 2–3, accepted on line 2 alone, and absent on line 1.
   - Stored through the SDK: `verifier_building_blocks::uploaded_artifacts_are_reused_by_service_judges` (C5) now quotes the cited Artifact line and asserts the stored `quote` and no rejected citation, for both judges. **Limit:** that mount is the JSON extraction file, so it passed before the fix too; it proves storage of an accepted Artifact file quote, not the text-format seam. The text-format seam is proven at `validate` (C4), whose result the engine stores. No journey stores a quote from a plain text File; required-citation policy is not separately exercised and follows from the classification.
2. **Overlapping repeats stay ambiguous** — FIND-TASK-001-7, exact-once quote authority. Extend existing loader quote assertions with `banana`/`ana` (two distinct starts), including Unicode/case invariants where affected. Drive a hosted JSON citation through the real final/review consumer and show rejection, plus a genuinely unique quote remains accepted. Keep pull-request counting consistent without adding pull-request correction inside the loop.
   - **Evidence — PASS.** Shared owner: `Citation::occurrences` in `crates/wyrd-spec/src/verification/execution.rs` (beside `quote_rejection`, which judges the count); `wyrd_loader::quoted` and the pull-request branch of `citation_reasons` both call it, replacing two `str::matches(..).count()` copies. No new validator.
   - RED (C1): `extract/tests.rs` `overlapping starts`, `left: 1, right: 2`. GREEN (C1): `banana`/`ana` = 2, `ban` = 1, `Ana` = 0, `ééé`/`éé` = 2, `e` = 0.
   - Hosted JSON through the real `TenantEvidence::validate` that both the final classifier and the in-loop review call: `pg_hosted_files::quotes_must_occur_once_in_pinned_evidence` rejects `/text` `ana` as repeated and accepts `ban` (C4).
   - Pull request: `blocks::agent::tests::pull_request_quotes_count_overlapping_occurrences` (C2) GREEN. **TDD violation:** this test was written after the shared counter; its RED was not observed.
3. **Every rejection is actionable together** — FIND-TASK-001-6, one-message correction authority. Extend the existing Vala reviewer integration fixture with at least 21 short invalid citations that fit the current byte ceiling. One correction identifies every refused position/reason, repeats no reference/quote/evidence, and lets a corrected answer complete within the existing turn budget. No extra independent loop or public count limit.
   - **Evidence — PASS.** Fix: `MAX_LISTED_CITATIONS` and the `and N more` line are removed from `citation_review`; the only bound is the Agent loop's existing `bounded_correction` (16 KiB) on every correction turn.
   - RED (C3): 22 refused citations listed through `citations[19]` then `- and 2 more citations`. GREEN (C3): one correction lists `citations[0]` (unissued reference) and `citations[1]`–`[21]` each with its reason, omits the valid `citations[22]`, never contains the invented reference, and the corrected answer completes in three model calls.

## Verification owners and checks

Use repository-managed Postgres and existing scoped journey wrappers; inspect `mise.toml` for exact setup and test selectors. Cargo-backed commands run sequentially. Existing focused owners:

```sh
mise exec -- cargo nextest run --locked -p wyrd-loader --lib -E 'test(=extract::tests::quoted_counts_exact_occurrences_at_the_location)'
mise exec -- cargo nextest run --locked -p vala-verify --test integration -E 'test(=blocks_agent::check_agent_corrects_invalid_citations_in_one_message)'
```

Confirm the package/test identifiers from source before running and record exact selectors for any added assertions. Run the narrow affected real hosted quote journeys, the three-language sharing-policy journeys when their shared fixture or observed behavior changes, and affected owner tests. Run format/lints, `codegen:check`, and affected docs/type/dependency/tenant checks where touched. The ordinary focused Rust authoring command is preserved in `findings-validation.md`.

### Commands and results

Candidate commits `740b067c1`, `9b14374ae`, and the journey commit after them, on `5bb5039c6`. Postgres-backed commands ran as `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && <command>"`.

- C1: `mise exec -- cargo nextest run --locked -p wyrd-loader --lib -E 'test(=extract::tests::quoted_counts_exact_occurrences_at_the_location)'`
- C2: `mise exec -- cargo nextest run --locked -p vala-verify --lib -E 'test(=blocks::agent::tests::pull_request_quotes_count_overlapping_occurrences)'`
- C3: `mise exec -- cargo nextest run --locked -p vala-verify --test integration -E 'test(=blocks_agent::check_agent_corrects_invalid_citations_in_one_message)'`
- C4: `cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all -E 'test(=pg_hosted_files::quotes_must_occur_once_in_pinned_evidence) | test(=pg_hosted_artifacts::artifact_evidence_and_code_reach_every_consumer)'`
- C5: `cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=verifier_building_blocks::uploaded_artifacts_are_reused_by_service_judges)'`
- Owners: `-p wyrd-server --test integration` `test(/^pg_hosted_(files|artifacts)::/)` 26/26; `-p wyrd-server --lib` `test(/verification::hosted/)` 48/48; `-p wyrd-loader -p vala-verify` all pass; the two Skald `structured_output` review tests 2/2.
- `mise run fmt`, `mise run lints`, `mise run codegen:check`, `git diff --check`: clean. No benchmark was run. The three-language sharing-policy journeys were not rerun: their fixture and observed behavior are unchanged.

**Open, outside this task:** `cargo nextest run -p wyrd-spec` has 10 failures (`card::verifier::validate::tests::*` ×8, `verification::execution::tests::plain_verdict_schema_is_portable`, `verifier_fixtures::fixture_verifiers_satisfy_the_staged_contract`). They reproduce with `execution.rs` restored to `5bb5039c6`. Cause: the generated Verdict citation now requires `quote`, while the tests' hand-written slot-and-locator schema, the portable-schema expectation, and a fixture Verifier's hand-written check schema omit it, so `check_agent_schema` refuses them. Whether a hand-written schema without `quote` is still admitted is a contract decision, so nothing was changed.

TDD: test-first for the loader count, hosted text/Artifact quotes, hosted JSON overlap and the 21-citation correction; violated for the pull-request test as noted above.

Record actual RED/GREEN/results in the existing task record. Use test-first execution for these corrections; preserve all disclosed TDD violations without historical RED fabrication. Return implementation evidence to the maintainer; do not launch review, commit, merge, push or deploy.
