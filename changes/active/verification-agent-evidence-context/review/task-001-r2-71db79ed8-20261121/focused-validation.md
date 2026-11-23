# Focused independent validation — R2 admission and text-quote proof

Subject: prior candidate `5bb5039c6f36a50b5c0a0f1a33d0885094a3e02a` → immutable candidate `71db79ed83c4561e19c585ab85fef3adb1c9583c`, with original base `958d367f31700be3a896d9f12a17770afe77a211` retained as context. Read the task-review skill, subject, root rules, relevant workflow/testing/maintainer guidance, current owning citation architecture, prior verdict and R2 implementation evidence. CodeGraph preceded source inspection; focused reads covered source it omitted. This report independently validates two proposals from `r2_validator`; it does not conduct a new broad discovery pass.

## Proposed FIND-TASK-001-9 — CONFIRMED, with classification clarified

**REGRESSION at the raw-schema admission owner, plus a required red-lane completion violation; not a contract ambiguity.**

The supported user workflow is a check Agent whose authored raw JSON Schema produces a closed Verdict with `outcome`, `reason` and `citations`, and each citation declares `slot` and a supported `locator`, without a `quote` property. This Agent cannot highlight text, but it still produces valid canonical citations. The previously accepted user limitation says a hand-written schema cannot quote unless it declares `quote`; it does not withdraw raw-schema admission. Current `docs/src/content/docs/reference/verifier-card.md:180` explicitly states that a raw JSON Schema keeps its declared citation shape. Current citation authority (`architecture/wyrd-design.md:1868` onward) makes the quote optional; `Citation` itself (`execution.rs:1828–1834`) has `Option<String>` with a serde default. The original R1.3 addition has no requirement to force all raw schemas to add a quote member.

The source-proven path is:

1. `crates/wyrd-spec/src/card/verifier/validate.rs:897–914`: a direct, non-named JSON Schema check must satisfy `fits(schema, shape)` for one of `verdict_shapes()`; otherwise registration returns validation rule `check_agent_schema`.
2. `validate.rs:1242–1250`: `verdict_shapes()` derives both admission targets from `Verdict::response_format`.
3. `crates/wyrd-spec/src/verification/execution.rs:1541–1561`: `PLAIN_VERDICT` extends the model-facing Citation `required` list with both `locator` and `quote`. The nullable required field is the intended named provider shape; optional domain presence does not imply that every authored schema must emit it.
4. `crates/wyrd-spec/src/card/verifier/schema_path.rs:185–240`: `fits_object` explicitly requires every typed required field to be declared and required in the authored schema. Consequently, the existing supported raw schema that lacks `quote` fails `complete`, regardless of the fact that its values decode correctly as canonical Citations.

The existing authored `verdict_schema()` at `validate.rs:1539–1562` demonstrates the supported shape directly: its closed citation properties and required set are `slot`/`locator`, without quote. The reported failing validation tests follow this fixture, and the production admission branch is the same one used by real declarations. This is not merely a stale expected test string. The validator independently reproduced nine failing `wyrd-spec` library tests; this focused reviewer did not rerun them or restore source to compare ancestry. The tenth fixture integration failure is supplied implementation evidence, not a fresh execution claimed by this report.

**Expected:** existing raw schemas without quote remain admissible, with no quote capability; schemas that declare quote must type it compatibly. Named Verdict formats retain their quote-aware nullable model schema. Invalid outcomes, missing mandatory Verdict fields, unsupported shapes and incompatible quote declarations remain refused.

**Actual consequence:** a supported author cannot declare such a Verifier/Agent graph because admission rejects its response schema. The changed generated response format and unchanged admission target were coupled across the R1 seam; the newly reported affected red lane justifies reopening this exact unchanged R1 area during R2 review.

**Smallest correction:** repair the distinction between semantic raw-schema admission and named provider projection at the existing `verdict_shapes`/schema admission owner. Preserve the strict named schema and canonical decoder; do not mask the regression by adding quote to every old handwritten fixture, changing architecture, weakening the general shape matcher, or removing refusal assertions. The portable named-schema expectation should accurately include the intentionally generated quote field/null form, while the raw-schema fixture should continue proving supported omission. Run the affected exact validation tests and fixture declaration gate; focused declaration proof should assert acceptance without quote, compatibility when quote is present, and rejection of invalid schemas.

## FIND-TASK-001-8 remaining evidence — CONFIRMED, narrowed to EVIDENCE_GAP

**The implementation defect is corrected.** `TenantEvidence::located` now avoids appending raw line units when extraction already yielded lines. The new real dependency tests cover the faulty producer accurately:

- `crates/wyrd/wyrd-server/tests/integration/pg_hosted_files.rs:611–676` uploads Text bytes and exercises unique, repeated and range-limited quotes through the actual `TenantEvidence::validate` implementation. It also checks overlapping JSON quote matches.
- `pg_hosted_artifacts.rs:342–401` uses a declared ordinary text Artifact, checks that the bytes resolve as Text, and directly asserts accepted whole-source/range quotes through the same evidence reader.

Those are credible real-storage integration proofs and should be carried forward. They do not run a judge producing a Verdict through verification, nor observe a stored text-format quote or a final requirement outcome. In both tests the assertion boundary is the reader's returned `Vec<Option<String>>`.

The added SDK journey establishes a different seam: `sdks/wyrd-sdk-rust/tests/integration/verifier_building_blocks.rs:2919–3018` publishes a Markdown source but deliberately mounts `extracted/handbook.md.json`; the mock judge reads `/inputs/handbook.json` and quotes the resulting reference. It then asserts the stored canonical quote. This is valid storage/SDK proof for the JSON-extraction path, but it bypasses the Text branch that was broken. Its passing pre-fix behavior therefore cannot falsify recurrence of FIND-8.

R2 observable closure 1 explicitly asks for ordinary text File/Artifact quotes accepted and stored through real hosted journeys. Root AGENTS Testing 1 and `TESTING.md` require a user journey for a user-observable capability and prohibit substituting lower-tier seam checks for missing journey behavior. Composing a direct Text reader test with a separate JSON-extraction storage journey does not exercise the affected format from accepted input through judge, classification and stored result.

**Retain FIND-TASK-001-8 as an evidence gap only**, with implementation closure recorded separately. The smallest remaining scope is focused real SDK/server proof using ordinary text evidence that reaches the repaired Text producer, a judge supplying the quote, and stored canonical quote/rejection assertions. Whole-source and line-range cases plus an actual repeated text quote should use the existing journey/host owners; no new production abstraction is justified. Prefer one existing focused journey with grouped cases to multiple broad suites.

No independent production defect is inferred in required-citation policy. Its existing unchanged classifier and prior proof remain usable. If the focused text journey includes a required-citation check, its observed accepted/rejected outcomes can close the requested policy seam economically; a separate policy-only fixture or new policy behavior is unnecessary. Do not require rerunning every language or unrelated suite when their fixture/behavior did not change.

## Limits and preserved decisions

No Cargo command, benchmark, source mutation, task edit or generated-artifact change was made by this focused reviewer. The source traces establish the admission defect and the proof boundary; fresh execution results belong to `r2_validator` and supplied R2 evidence. Benchmark FIND-5 remains deferred and nonblocking. Capacity and identity test exclusions remain honored. Preserve the disclosed TDD violations, including the pull-request overlap test written after the shared counter; no historical RED repair is requested.
