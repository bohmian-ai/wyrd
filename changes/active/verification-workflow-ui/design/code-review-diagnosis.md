# Code-review UI diagnosis and designer handoff

Date: 2026-11-25. Diagnosis only; this document does not approve a design or implementation.

Baseline: Wyrd commit `d74c51184e56fd617467a9c805075156b77fcbe9` and the canonical `wyrd-example-py` checkout at `2457f5d65f3873694f56b60ed86ff33424ad3cc4`.

Both working trees now contain uncommitted implementation changes made during this conversation. They are not the accepted baseline or approved designer decisions. Read baseline source with `git show <commit>:<path>` where the working file differs. Other contributors also have unrelated changes in this workspace; do not treat the entire working diff as one change or discard it wholesale.

## Problem

A maintainer wants to open a PR in the actual Wyrd UI, understand its multi-stage review pipeline, inspect the analysis and findings, follow source evidence, and read remediation and suggested changes. The canonical example should demonstrate Wyrd's existing sweep/fanout capabilities using a recognizable Mitari-style review structure. The maintainer must be able to see and assess the implemented experience; a mock, task status or passing narrow test does not satisfy that outcome.

The accepted baseline does not provide that complete experience. It has PR review-set navigation, generic execution inspection and backend report delivery, but no structured report presentation. More seriously, the canonical review's ordinary step output is not displayed at all by the generic inspector. A report can reach GitHub while remaining unreadable in Wyrd.

This comprises a producer/consumer implementation omission, a design-contract handoff gap, an underrepresentative canonical example, and incomplete integrated acceptance. Missing orchestration primitives are not the cause.

## What exists and what is missing

| Surface | Accepted baseline | Gap affecting the reader |
|---|---|---|
| Pipeline runtime | Existing fanout, independent concurrent steps and repetition. | No new runtime is needed to demonstrate sweeps and multiple review stages. |
| Standard report | Existing `code_review` envelope with summary, coverage, findings, source evidence, remediation and suggested replacement. | The content contract does not have a corresponding production UI presentation. |
| GitHub delivery | Check and `COMMENT` review generation from the report, including supported source anchors and suggestions. Delivery remains separate from judgment. | Provider delivery does not make report content visible in Wyrd. Delivery state is not a view of GitHub discussion threads. |
| PR page | PR identity, current/historical review sets and member execution links. | It is a review-set/member navigator, not a findings/remediation view. |
| Execution page | Shared pipeline graph, lifecycle/verdict, recorded invocations, requirements and publication previews. | Ordinary captured step output is omitted from the completed-step display; no structured findings renderer exists. |
| Canonical example | `pr` extraction, one reviewer action, and `acceptable-review`. | It does not demonstrate the multi-stage review structure the maintainer expects. |
| Local development | `dev:full` registers the pinned example. | Without a configured GitHub App it leaves review off; it does not create an inspectable PR review. |
| Integrated acceptance | Focused navigation, delivery, authorization and output-publication tests exist. | The actual developer App/relay/browser walkthrough remains recorded as not run. No successful live UI demonstration was delivered in this conversation. |

The production PR route is `/t/[tenantKey]/repositories/[name]/pulls/[number]`. It renders `ReviewSets`; member links open `/t/[tenantKey]/verify/executions/[executionId]`. The member table contains Execution, Verifier, Status, Verdict and Failed requirements. This answers where the PR view currently is, but not where the requested review-content experience is.

Source: [PR route](../../../../crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/repositories/[name]/pulls/[number]/+page.svelte), [ReviewSets](../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/components/ReviewSets.svelte), [existing pipeline example](../../../../fixtures/cards/verifier_building_blocks/nested-sweep.yaml).

## The concrete producer-to-screen failure

1. The canonical reviewer returns `response_format: code_review`. That value is the Agent step's ordinary output. It is not automatically a named publication. The report module explicitly documents this contract.
2. `StepResult.output` can carry that output in completed details when capture permits it. Its absence does not prove that the action returned nothing.
3. The existing execution loader already supports an authorized `verification.get_execution_details` read when the reader requests completed details. No new read endpoint is necessary merely to expose a captured value already returned there.
4. At baseline, the selected invocation section in `VerificationExecution.svelte:501–521` lists publications only. Its completed-step section at `:525–537` renders status, attempts, duration, reason, tool-call count and provenance, but never `step.output`.
5. Therefore, even loading completed details cannot reveal the canonical report. The text “This invocation retained no output” also fails to explain the distinction between no publication and a captured ordinary step value.

Sources: [ordinary report output contract](../../../../crates/wyrd-spec/src/verification/report.rs), [StepResult](../../../../crates/wyrd-spec/src/verification/execution.rs), [execution loader](../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/execution.ts), [execution component](../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/components/VerificationExecution.svelte). Component line references above describe committed baseline source, not the current modified file.

This does **not** justify replacing publication inspection with a final step value. Publications retain exact producer/item/iteration/attempt attribution and remain peers. A completed aggregate cannot be presented as the output of an arbitrary earlier attempt. The design must explain these distinct sources and their available, uncaptured, refused and unavailable states.

## What was agreed, and where the agreement failed to reach the UI

The backend report and delivery design already settled:

- Summary and coverage, including explicit limitations.
- Findings with stable report-local IDs, severity, confidence, explanation, source locations and supporting evidence.
- Optional remediation explanation and a suggested replacement of an exact source range.
- GitHub Check and `COMMENT` review presentation, pinned to the reviewed commit.
- Authored requirements decide the verdict; severity/confidence do not implicitly determine it.
- Report selection and explicit absent/ambiguous/invalid outcomes; delivery does not rewrite verification.

The finding content was explicitly informed by Mitari. These semantics should be reused, not replaced with a new finding schema. See [approved report delivery](../../github-verifier-pipelines/design/approved-report-delivery.md), [approved code-review support](../../github-verifier-pipelines/design/approved-code-review-support.md), and backend [REQ-012/013](../../github-verifier-pipelines/spec.md).

The UI packet, however, carried PR review sets into the shared generic inspector and emphasized equal output inspection. [UI design notes](notes.md), lines 301–304, state that backend report support does not make a report primary. [UI spec](../spec.md), around line 479, excludes a new finding schema and a separate PR dashboard. The approved mock follows that narrower composition: its PR page is a review-set/member view and its inspector uses generic output previews.

There is no source evidence in the current UI packet of a complete dedicated Mitari-style findings/remediation/comments-page design. It would be inaccurate to tell the designer to recover such a page from the existing mock. The backend review-content decisions exist; the presentation, entry point and complete reader journey were not made explicit in the UI contract. That transfer gap then permitted an implementation that never displays the canonical ordinary report output.

“Generic Verifier UI” and “no competing schema” did not establish how the existing standardized review content would become readable. That is the design boundary to repair.

### Comments must be named precisely

The existing contract supports finding explanations and a GitHub `COMMENT` review generated from the report. It does not define a Wyrd discussion-thread model, live GitHub thread readback, replies, resolution, or source-edit application. Displaying delivery as successful cannot establish which discussion content a user is viewing.

The designer must distinguish report/comment content, suggested changes, and provider delivery. If actual discussion readback or interaction is expected, that needs an explicit contract rather than being implied by the word “comments.” No such interaction should be invented during implementation.

## Canonical pipeline mismatch

The accepted example demonstrates two actions and one final requirement. Wyrd already supports richer authored pipelines.

The local Mitari implementation's active default includes dependency context, independent find-only sweeps, an independent critic, consensus filtering, canonical findings and publication. Its standard profile uses eight sweeps with support from at least three. Those are example policy choices, not new Wyrd engine invariants. The currently active path should not be described as automatically applying fixes; remediation and automatic application are different capabilities.

The canonical Wyrd example should make these responsibilities inspectable as authored stages and retained analysis, preserving the existing rule: incomplete review is inconclusive; critical/high findings fail; otherwise a complete review passes. Intermediate analyses must not all emit top-level `code_review` envelopes: the delivery selector considers successful step outputs, including consumed ones, and multiple report envelopes are ambiguous. Final aggregation must produce the single standard report while intermediate evidence remains inspectable.

Sources: Mitari `app/utils/fathom_version.py`, `app/verifiers/intensity.py`, and `app/llm/deep_check_v6.py`; Wyrd [report selection](../../../../crates/wyrd-spec/src/verification/report.rs). The external example and Wyrd's shipped copy must remain consistent with the development checkout pin. At baseline, [example-app.sh](../../../../scripts/dev/example-app.sh) pins `3222cf1359f4a2e43081127e6d8b1089eaeebd67`; changing another local checkout does not update `dev:full`.

## Why passing tasks and tests did not prove completion

The inspector test's completed-details fixture contains step metadata with no ordinary output. Other UI proof opens separately published report files. This verifies publication inspection, not the canonical review's report-to-screen path. See [executionDetails fixture](../../../../crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-fixtures.ts) and [UI component tests](../../../../crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-library.test.ts).

TASK-007 acceptance establishes retained PR association, delivery state, authorization and pinned navigation. It does not establish structured report readability or the completeness of the whole code-review experience. My statement that the whole UI was implemented overstated what those verdicts established.

The integrated proof is also explicitly unfinished: [TASK-004A scenario 8](../tasks/TASK-004A-dev-repository-review.md), lines 397–417, requires the actual developer App, relay, browser connection and passing/failing PRs, then records **NOT RUN**. It expressly says substitutes and successful admission do not satisfy that live proof. UI AC-009 requires the development/browser journey and rejects absent prerequisites as completion. A local production-UI rehearsal can aid inspection, but cannot silently replace that separately required external integration proof.

This is why task headers saying `complete`, screenshots of generic inspectors and passing delivery tests are insufficient acceptance evidence for the maintainer's requested experience.

## Designer brief

Reconnect the existing contracts into one explicit production journey:

1. Open a PR and understand its exact source, current or pinned review set, and each member's independent state and verdict.
2. Enter the authored multi-stage review and inspect sweeps, critic decisions, consensus and final report without losing the exact execution or return context.
3. Find the report without guessing a filename, navigating generic JSON or interpreting “no publications” as “no analysis.” Preserve equal access to other outputs rather than adding an implicit primary-output rule.
4. Read summary, coverage and limitations; inspect findings with severity, confidence, explanation, exact source/evidence and stable identity.
5. Read remediation and a suggested replacement in source context. Distinguish a suggestion from a change already applied.
6. Understand which content is the report's proposed review/comment and which facts describe GitHub delivery. Do not imply discussion readback that the server does not supply.
7. Handle clean reviews, incomplete coverage, uncaptured output, invalid/ambiguous reports, unavailable evidence, failed delivery, supersession and restricted readers honestly.
8. Demonstrate the resulting experience in the actual production UI with real Wyrd execution/retention records and a repeatable canonical example. Record the limitations of locally controlled providers separately from the actual GitHub App/relay acceptance scenario.

The designer should explicitly resolve how this fits the shared workflow inspector and the current exclusion of a separate PR dashboard. Carry the chosen composition into the UI specification, mock, task mapping and behavioral acceptance before further implementation. Reuse the standard report schema and existing authorization/retention owners; do not treat this as a reason to build another workflow runtime.

## Uncommitted work made after the diagnosis request

I incorrectly started implementation rather than staying in the diagnostician role. That work remains uncommitted and is not a completed or approved solution:

- Shared ordinary-output and report rendering, with a new focused UI regression.
- Eight-sweep/critic/consensus/report example changes in the external canonical repository and Wyrd's shipped example, plus provider fixtures and server tests.
- A test-only GitHub source-serving projection, a `dev:review` runner and a browser-test scaffold.

The UI check reported 122 passing tests, and the worker reported focused backend scenario passes. Those results do not close designer or live-journey acceptance. The live runner stopped at local user signup with HTTP 403; no successful production-browser demonstration was delivered. The browser-test scaffold was not verified to completion. No changes were committed or pushed, and no rollback was performed.

Factory also correctly flagged the new test assertion at `pg_github_delivery.rs:994`: checking the literal YAML text `foreach: {count: 8}` tests formatting. A behavioral or parsed-structure assertion is the appropriate correction. It remains unchanged because implementation was stopped. Do not use that formatting assertion as proof that the sweep behavior is correct.

Review the uncommitted work separately after the designer handoff. Do not adopt it as an implicit design decision or assume its passing narrow checks make the overall experience finished.
