# TASK-008 proposal: readable PR reviews and retained analysis

Status: finalized by the maintainer on 2026-11-25.
Recorded by approved specification revision 11 and TASK-008; architecture is synchronized.
Date: 2026-11-25. This is the design supplement; spec revision 11 owns requirements.

Current baseline: merge `70627eb41`, including origin/main `57665045e`.
The diagnosis inspected `d74c51184e56fd617467a9c805075156b77fcbe9`; historical
citations remain explicit. Uncommitted implementation is considered separately. Mitari comparison:
`7fe248acbc3f5b28d8d01efef5fdccdc09041d18`; its three cited files were clean at
inspection. Canonical example identity and dirty-file limits are recorded below.

## Outcome

A maintainer opens a PR, selects an exact recorded review, reads its findings,
source evidence and suggested remediation, follows the authored stages that
produced it, and records structured feedback on a finding. The same content
remains readable when GitHub delivery fails or the
review becomes historical. A successful provider write is never the substitute
for a readable Wyrd report.

Use the existing PR review-set navigator and shared execution page. Add a
structured reader for the existing `CodeReviewReport`; keep ordinary captured
step values and named publications independently inspectable. Extend the existing
completed-details read with server-derived review inspection metadata so the UI
does not implement report selection or source validation. Demonstrate extraction,
eight find-only sweeps, independent criticism, deterministic consensus and one
final report in the canonical example. These example choices do not become
engine invariants.

## Diagnosis review and evidence

### Reuse, extend and build

The maintainer's understanding is substantially correct: the verification
internals exist. The missing product connection is retained result -> authorized
inspection -> readable review. The bounded backend addition below projects
existing decisions; it does not build a second report or verification system.

| Responsibility | Decision for TASK-008 |
|---|---|
| DAG, parallel/fanout/repeat, retries, settlement | Reuse unchanged. |
| `CodeReviewReport`, findings, anchors, remediation and suggested edits | Reuse the existing contract unchanged. |
| Ordinary step-value retention and completed-details operation | Reuse storage/read; extend UI presentation. |
| Canonical report selection | Reuse `select_report`; expose its result through the existing read. |
| Retained source validation | Extend the existing pure presentation owner to return reusable source references; reuse its validation in delivery and inspection. |
| Authorization, tenancy, capture, retained parent and queue cleanup | Reuse existing owners; add connected regression proof. |
| Check/COMMENT formatting, delivery retries and recorded delivery status | Reuse unchanged; display separately from report content. |
| Shared inspector and PR review-set/member navigation | Extend existing components, portable loader and host URL state. |
| Structured report reader and review-inspection response metadata | New presentation and additive read projection only. No new report storage, finding schema or workflow engine. Feedback storage is separate below. |
| Canonical example | Extend authored YAML/Agents using existing primitives, keeping one final report envelope. |
| Structured finding feedback | Selected for TASK-008. New typed backend behavior and UI controls are needed; report delivery does not provide it. Reuse existing identity, execution authorization and client transport owners. Discussion threads are excluded. |

The [diagnosis](code-review-diagnosis.md) correctly separates four failures.
Source inspection during this design confirms the producer/consumer gap and
the missing acceptance connection. No fresh production runtime pass is claimed.

| Verified fact | Evidence and consequence |
|---|---|
| The standard report is ordinary output. | [`report.rs`](../../../../crates/wyrd-spec/src/verification/report.rs), module contract and `select_report`. Publishing a separate file is unnecessary and does not test this path. |
| The baseline inspector omits that output. | `git show d74c51184:crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/components/VerificationExecution.svelte`, completed record at lines 525–537. Invocation publications at lines 501–521 do not reveal `StepResult.output`. |
| Details already return captured values. | [`StepResult`](../../../../crates/wyrd-spec/src/verification/execution.rs) and [`VerificationControl::get_execution_details`](../../../../crates/wyrd/wyrd-server/src/components/verification/service.rs). The existing authorized read supplies the missing generic value presentation. |
| Canonical selection is server logic. | `select_report` counts every accepted successful final step, each fanout item separately, including consumed envelopes; it ignores failed/skipped outputs and earlier repeat results. A client that picks the last step or recursively searches arbitrary JSON changes the contract. |
| Source placement is already validated. | [`github/presentation.rs`](../../../../crates/wyrd/wyrd-server/src/components/github/presentation.rs), `Source::retained`, `Source::place`, and `place`. Source comes from retained full/active comparisons and context spans, including base-side and renamed paths. Reuse this owner instead of implementing browser validation. |
| Delivery has only execution-level outcomes. | [`GithubDelivery`](../../../../crates/wyrd-spec/src/verification/execution.rs) contains status, reason and finding anchor problems. It supplies neither GitHub discussion threads nor per-comment receipts. |
| Repository readers may lack Verifier-definition access. | [`retained`](../../../../crates/wyrd/wyrd-server/src/components/verification/service/inspection.rs) enforces trusted parent read; [current security authority](../../../../architecture/wyrd-security-posture.md) and [PR authority](../../../../architecture/wyrd-design.md) preserve that separation. Report visibility must not depend on a browser Card-definition read. |
| The live prerequisite is still open. | [TASK-004A scenario 8](../tasks/TASK-004A-dev-repository-review.md) and specification AC-009 distinguish actual App/relay/browser proof from controlled providers. This design does not close it. |

The Mitari comparison is also supported by direct local inspection:
`/home/thorrester/Documents/GitHub/mitari-platform/app/utils/fathom_version.py`
selects dependency-context plus sweeps/critic/consensus; `app/verifiers/intensity.py`
sets standard to eight sweeps and three distinct supporters. In
`app/llm/deep_check_v6.py`, the active path returns around line 7020 before the
legacy fix-generation section. Its opening module description still describes
fix stages, so that description alone would give the wrong workflow. Wyrd
should reuse the review responsibilities, not copy Mitari's orchestration,
organization settings, billing, cleanup/rewrite stages or private schemas.

## Reader journey and presentation decisions

Follow-up UI direction: use light code surfaces in light mode, including retained
source, JSON and suggested replacements. The prototype aliases existing light
surface/ink tokens; production must update the canonical brand token source and
regenerate its consumers. This is an explicit departure from the current
`palette.json` light `--code-bg: #12141c` choice, authorized by the maintainer's
UI note. The maintainer selected the [dedicated severity scale](notes.md#agreed-severity-scale):
critical red, high orange, medium gold, low slate, with the recorded light/dark
values. Use the same badge treatment across the four levels, preserving visible
labels. Keep severity tokens separate from status/verdict tokens. This supersedes
the earlier shared-red/fill-versus-outline proposal. Claude has applied the
selected scale to the prototype; production brand tokens are unchanged.

**Selected feedback scope:** the maintainer chose structured feedback only for
TASK-008: correct, incorrect, or not actionable, with an optional note. Attribute
feedback to the authenticated actor and exact execution/report/finding, separately
from the accepted report and authored verdict. Feedback neither rewrites the
report nor changes the verification outcome or GitHub delivery. Discussion
threads, replies and GitHub discussion synchronization are excluded.

GitHub COMMENT delivery already exists; structured finding feedback is new
backend behavior. The maintainer accepted the structured-feedback contract below. The session-only prototype establishes no durable
storage, permissions or API behavior.

1. **PR.** Keep the current source identity, current/pinned set, policy and member
   table. Each member retains its independent status/verdict. Add **Open review
   report** alongside **Open execution** for PR members. The report link targets
   the same exact execution with report selection; it is available without
   prefetching every member's details. A member with no retained standard report
   gets an honest state there, not a dead link or fabricated findings count.
2. **Execution.** Keep lifecycle, authored verdict, source pins, graph, requirements
   and Back context. Add a discoverable **Code review report** selection beside
   **All retained outputs**. Report links load completed details on demand, so a
   user need not know the producer step or click a second load button. Ordinary
   navigation need not eagerly load details. Report-specific loading/refusal must
   not replace readable status, graph or other inspector sections.
3. **Report.** Follow the maintainer's explicit direction to use conventional
   code-review presentation and local Mitari as a workflow reference. Wyrd's
   approved mock, Evidence Thread brand, tokens, typography, components and
   styling conventions remain the visual authority. Improve scanability and
   interaction using normal code-review conventions rather than copying Mitari's
   layout or appearance. Use a compact report
   summary and expandable finding rows, as in Mitari's
   `templates/app_run_detail.html::render_finding_card`: title/severity/location
   remain scannable; expanding a finding reveals rationale, evidence, locations
   and proposed fix. All displayed facts come from Wyrd's defined report,
   completed-output, publication, evidence and delivery structures; no Mitari
   fields or semantics are imported. Always show summary,
   coverage and limitations before findings. List finding ID, title, severity and
   confidence. Select/expand a finding to read its
   explanation, all locations and supporting evidence, remediation and optional
   suggested replacement. Keep a raw-value disclosure. IDs are report-local:
   the shareable identity is execution + report producer/item + finding ID.
4. **Evidence.** Show commit, path and inclusive lines for each anchor, with an
   explicitly retained excerpt where available. Original and replacement remain
   distinct; label a replacement **Unapplied suggestion**. No editor, apply,
   commit, resolve, reply or provider-write action is introduced. Missing,
   refused, unavailable, binary/omitted and out-of-range source get distinct
   explanations where the server can establish them. Never fetch current HEAD
   as a substitute for retained source or silently move an invalid anchor.
5. **Pipeline.** Follow a report's producer into the graph; select sweep items,
   critic and consensus to inspect retained analysis. The generic inspector
   exposes captured completed step values separately from publications. Sweep
   votes/rejections remain analysis, never additional canonical report envelopes.
   Retained final aggregates are labeled completed-step values, not output of an
   arbitrary selected attempt. Publications keep exact producer/item/iteration/
   attempt identity. An earlier invocation is never assigned the aggregate.
6. **Comments and delivery.** Finding explanations and suggestions are report
   content used to prepare GitHub's `COMMENT` review. Name this **Review content**,
   not a live discussion inbox. Keep **GitHub delivery** separate, displaying only
   recorded execution-level status/reason/anchor problems and the reviewed commit.
   A link may open the exact PR/commit; it must not claim an unserved comment URL
   or per-finding receipt. Report content remains readable after a failed/skipped
   delivery. Pending delivery is not a missing report or a changed verdict.
7. **Return.** Report/finding selection and the exact pinned set/return route live
   in host URL state. Reload and a copied link reproduce selection. Back restores
   the actual prior PR/discovery state. An unknown finding remains explicitly
   missing; never silently select a different finding on a stale deep link.

The structured reader is a contextual inspector, not another PR dashboard.
All outputs remain peers in generic inspection. Recognizing a standard report
does not create a general primary-output rule or a new finding schema.

## Connected implementation flow and owners

### Existing retention to existing completed read

Normal execution already records `StepResult.output` subject to capture.
`ResultBatchBuilder` stores the outcome in Bifrost; `get_execution_details`
resolves the selected result through the existing authorized retained reader.
Keep these records and capture behavior. Do not add a report table, duplicate
retention family, migration, new runtime or a delivery prerequisite for reads.

For ordinary values, the portable loader already calls
`verification.get_execution_details`. Extend its presentation to render the
returned completed values, including scalar, array and explicit JSON null.
An absent optional output says **No captured value is available**, unless an
existing returned reason establishes a more specific cause. It does not say
the step produced nothing. Keep publications under their own name.

### Bounded backend prerequisite: authoritative review inspection

Add an optional review-inspection projection to the existing completed-details
response, with contracts in `wyrd-spec`, assembled by `VerificationControl`.
It is read-time derived metadata, not a new persisted outcome or endpoint.
Preserve the existing details fields and decode historical records normally.
Old responses lacking the extension mean review inspection is unavailable;
the client may still render raw values, but must not guess canonical selection.

The projection communicates these semantic facts; final Rust/wire field spelling
and private factoring belong to implementation:

- **Selection:** one valid report, no retained envelope, invalid report, ambiguous
  reports, or inspection unavailable with a safe reason. Supply candidate step
  IDs/fanout item indexes and invalid diagnostics. One valid selection references
  the existing completed output; avoid copying the full report payload twice.
- **Source resolution:** for each selected report location/evidence/edit anchor,
  return the shared validator's availability/rejection and a reference to the
  retained extraction range that holds it. That reference identifies the source
  step, JSON location and inclusive lines in already-returned extraction content;
  it must distinguish file text from a context span's original line offset.
  This lets the UI slice a bounded excerpt as formatting without deciding whether
  an anchor is valid. No provider access is required. If retained source is
  absent, the report remains readable with unavailable evidence.
- **No capture inference:** no retained envelope is a statement about readable
  retained values, not proof that the action authored no report. Display that
  limit explicitly. Report invalidity/ambiguity does not change verdict.

Use `select_report` unchanged as the selection authority and reuse the exact
executed Verifier's fanout declarations via its trusted server-side identity.
Do not make a caller-supplied spec authoritative, compile a Prompt, or require
the reader to gain Card-definition permission. A missing internal definition
makes the projection unavailable while preserving generic completed details;
never fall back to assuming every array is a fanout or a report list.

Extract reusable pure source-resolution behavior from the existing GitHub
presentation owner so inspection and delivery use the same rules; keep GitHub
request formatting in delivery. Add the source-reference result to that owner,
not a second anchor implementation in Svelte. A projection failure is isolated
from generic details except where the existing permission/storage read itself
fails. It adds no permission bypass: parent/sensitive-content authorization
must cover every returned metadata field and excerpt reference.

HTTP, Rust/Python/TypeScript SDKs and MCP expose the same details extension.
Regenerate consumed wire types through existing generators. Author any required
Python stubs normally. No UI-only durable operation is introduced. This read
projection does not add waits to verification execution or delivery's verdict
path; registry/query reads stay in the existing inspection request.

### Portable UI and host composition

The portable `packages/ui` loader consumes the projection and existing details;
the shared execution component owns report rendering and generic value display.
Reuse exported wire types and generated validation facilities; the uncommitted
component-local Zod report decoder is not a replacement for server validation.
The SvelteKit host owns URL state, report links, selected finding and return
context. Update supported Node/MCP App adapters and action schemas together.
The PR route composes the same report entry point, without fetching all member
payloads or inventing a PR-wide verdict/report aggregation.

Respect existing preview limits (currently 65,536 characters/bytes in the
relevant UI paths), disclose truncation and preserve exact raw identity. Do not
stringify large values merely to discard all but the preview. Escape report and
source content; no raw HTML injection. Retain keyboard navigation, focus, narrow
layout scrolling and both themes from the existing mock/brand.

The maintainer requires language-specific syntax highlighting rather than a
generic JSON-like treatment. Reuse one shared code renderer for source excerpts,
current/replacement suggestions, generic values, declarations and supported
Markdown fences. Select language from source paths or explicit format/fence
metadata; unsupported languages remain plain text. Preserve exact text and line
attribution while rendering escaped tokens, with readable syntax colors on both
normal and anchored-line backgrounds. The prototype reuses the docs site's
installed Shiki 4.3.0 core and a bounded grammar set through a single initialized
owner. Its old JSON regex cannot handle Python/TypeScript/Rust syntax. Production
must extend the existing UI code owner and declare any earned dependency there;
the mock's cross-directory package borrowing is not a production import pattern.

### Structured feedback: recommended durable contract

**Agreed contract (2026-11-25).** Keep one current assessment per authenticated
principal per exact finding, readable by authorized review readers and revisable
only by its author. This supports useful feedback without discussions or voting.

- **Identity and validation:** tenant, execution, selected result, report producer
  step/fanout item and report-local finding ID. Resolve against the selected valid
  retained report on the server. Reject missing/invalid/ambiguous reports, unknown
  findings and mismatched identities; caller JSON never establishes the report.
  A new execution never inherits feedback for an older same-ID finding.
- **Value and attribution:** `correct`, `incorrect` or `not_actionable`, with an
  optional plain-text note of at most 2,000 Unicode scalar values. The author is
  the authenticated subject principal; retain actor/delegation attribution using
  existing owners. User and Service principals use the same operation, with kind
  shown explicitly. Callers cannot choose another author or claim human authorship.
- **Authority:** read requires existing `executions:read`, trusted-parent visibility
  and sensitive-content checks. Write additionally requires `executions:write` on
  that parent, through shared authorization and ordinary audit. The parent for PR
  work is the retained Repository, never a separately readable Verifier definition.
  Only the author can revise their value, including for administrators. Extend
  existing execution-resource semantics; do not add a UI role or implicit grant.
- **Corrections and failures:** return a revision and database-owned timestamps.
  Identical assessment/note saves return the current receipt without a write,
  duplicate or revision increment, even with a stale expected revision. Different
  values require the current revision; stale changing edits refuse without
  overwriting. The UI reads current feedback before another save. Failed
  saves preserve the previous value and editable form. Keep only the current
  assessment: no edit history, deletion action, discussion, or vote score. Permission
  audit is not an assessment-content history.
- **Storage and retention:** recommend one new tenant-qualified PostgreSQL table,
  owned by `wyrd-sql` through `VerificationControl`, with forced RLS and a unique
  exact-target/author key. Store assessment, note, revision, identity and timestamps;
  never copy report/source payloads. Mutable conditional correction earns this new
  control record; step outputs and delivery records cannot support it. It survives
  queue cleanup and principal deactivation, retaining author ID without a live
  account join. Retain until tenant deletion for this bounded design. If retained
  report evidence becomes unavailable, do not expose an orphan assessment as proof
  of a finding or accept new writes. No queue-row cascade, retention scheduler,
  Bifrost history mirror or report store is proposed. Approved REQ-027 names the feedback table and new migration; its forced RLS,
  authorization, corrections and retention are settled.
- **Surfaces and UI:** typed bounded list/read and conditional own-assessment write
  through HTTP, Rust/Python/TypeScript SDKs, CLI and explicitly scoped MCP writes.
  Paginate other authors' current assessments. Fetch for the expanded finding,
  not every PR member or collapsed finding. Show Your feedback and attributed
  feedback from others, with loading, unavailable/refused, save/change and conflict
  recovery states. No feedback is distinct from unavailable feedback. Existing
  host/portable executors carry the operations; the browser holds no credential.
  The mock's Admin/Viewer toggle is not a production authorization decision.

Private feedback would suit personal notes; append-only history would suit a
requirement to inspect past corrections. Both change the user journey and are
alternatives, not assumptions. Shared current assessments are recommended here.

### Reconciliation with merged main

Compose PR/execution routes inside the current tenant layout's shared host
`Shell`, `Icon` and authenticated name block. Keep reusable report components
in `packages/ui`; do not import the host's `$app` shell into portable components.
The new host `Pill` represents administration status, not severity; preserve
approved report geometry and dedicated severity tokens in the brand generator.
Reuse host overlays where appropriate. Settings uses `(admin)` route groups and
current session/access boundaries: preserve those imports and GitHub entry points.
The prototype's shell remains a visual reference, not a second production shell.

Main removed `pg_dev_repository_review.rs` from integration: local full-stack
rehearsal is developer tooling. Use current real-server journey owners, including
`pg_github_delivery.rs`, plus the production browser rehearsal; do not restore the
deleted dev suite as a release gate. Current `ui:check` includes the repository's
example UI synchronization. After merging: codegen PASS, UI 11 files / 124 tests
PASS. These establish the merged baseline, not the new projection/feedback or live
App/relay/browser acceptance, which remains NOT RUN.

### Canonical authored example

Use one extraction of the pinned PR and its existing dependency/source context.
Do not add a second indexer or pretend extraction supplies findings. Make its
context responsibility visible in labels and retained values. Eight independent
find-only sweeps receive the same frozen evidence; the critic validates/groups
all candidates against that evidence. Consensus counts distinct sweep supporters,
retains rejected decisions/reasons and emits ordinary analysis. Only the final
report step emits `format: code_review`. The authored requirement keeps today's
policy: incomplete coverage is inconclusive; complete reviews with critical/high
findings fail; otherwise pass. These are authored rules, not UI calculations.

For this bounded example, the critic selects an unchanged representative finding
and its report-local ID for each supported group. It accounts for every candidate
exactly once; duplicate groups/support references, invalid references and duplicate
accepted IDs are explicit errors, never silently clean reviews. Count each sweep
once per group. Incomplete successful analyses carry their limitations forward;
failed required stages use existing failure semantics and cannot yield a clean
report. No automatic fixes, post-fix verification, retry policy redesign or
intensity setting is added.

Update Wyrd's shipped example and the canonical `wyrd-example-py` review files
together. Local canonical checkout is currently `2457f5d...` with uncommitted
candidate changes; `dev:full` still pins `3222cf1...` in
[`example-app.sh`](../../../../scripts/dev/example-app.sh). Updating either
working tree does not update that pin. Implementation must deliver a concrete
canonical revision and update the pin when authorized to commit/publish it;
until then record this dependency and do not claim `dev:full` ships the new flow.
No commit or push is authorized by this design request.

## Real implementation review through dev:full

The maintainer explicitly rejected the gallery proposal. `mise run dev:full`
must make a real review example accessible in its normal production UI, without
requiring an external GitHub connection or manually opening a PR. Reuse its
canonical Python app, production SDK/server, Postgres/Bifrost, development User
and existing MockServer. Do not substitute fixture-rendered components, stored
fake outcomes, a second server, or the standalone `dev:review` test harness.

Agreed boundary: actual Wyrd server/UI, production SDK, Postgres/Bifrost,
execution, inspection and feedback; only GitHub and the LLM provider are mocked.
No real model credentials or new model-access fallback policy are required.

Agreed flow: local GitHub protocol responses supply a fixed repository,
PR and pinned source; local scripted model responses drive actual canonical
sweeps/critic/consensus execution. Supported development provider configuration
and normal App authorization/admission APIs establish the local review. The
normal UI reads its actual retained report/evidence and writes durable feedback.
Startup prints exact PR/report links; the example also appears in Repositories
and Verify. Clearly label local provider inputs and scripted model responses.
This is not independent review of a real remote PR or live GitHub acceptance.

Extend the canonical app setup and update its delivered revision/pin. Reuse the
current development login; avoid the standalone scaffold's unqualified signup
path. Prove the experience by starting `dev:full` without external GitHub
credentials, navigating its printed links, inspecting actual retained stages,
and saving/reloading feedback. No implementation or runtime pass is claimed here.

## Existing uncommitted work disposition

Preserve all working changes. Adopt individual pieces only after checking them
against the approved follow-up, rather than treating the working tree as a design.

- Generic output/report rendering is useful groundwork, but lacks authoritative
  selection/source resolution and the complete designed journey.
- The eight-sweep/critic/consensus candidate is useful groundwork. Validate
  distinct support, accounting and failure behavior through actual execution.
- The subsequent maintainer/Factory-requested test correction removed the literal
  YAML assertion formerly at `pg_github_delivery.rs:994`. The helper now checks
  that the completed sweep step succeeded with eight item outputs, alongside the
  existing nine-model-call assertion. All three example integration scenarios
  pass against repository-managed Postgres. This closes the formatting finding;
  it does not approve the candidate pipeline or close production UI acceptance.
- The local `dev:review`/browser scaffold is a candidate rehearsal only. The
  recorded signup 403 requires diagnosis through the existing onboarding/test
  owner. Do not bypass authorization or alter production onboarding to make a
  rehearsal pass. The scaffold's test-only provider and server are not live App
  or relay evidence.
- Unrelated Observe/discovery/task-review changes are outside TASK-008. They
  remain present; do not revert, certify or absorb them into this proposal.

## Ordered implementation and observable proof

One outcome-complete TASK-008 can own the bounded backend prerequisite, consumer,
example and connected proof. Order the work rather than making disconnected
backend/UI tasks. Begin each behavioral scenario with the failing consumer test;
preserve honest evidence where existing uncommitted production predates RED.

1. **Ordinary completed values:** real captured step outputs reach the existing
   portable loader/component; JSON null/false/zero and fanout arrays render.
   No-publication wording cannot conceal them. Earlier attempts retain their
   publication identity and do not inherit the completed aggregate.
2. **Authoritative inspection:** pure selector/source tests and real-server
   completed-details reads cover one/no/invalid/ambiguous report; consumed
   intermediate envelopes, fanout items, final repeat outputs, failed/discarded
   attempts and missing internal definition. Reads never rerun or rejudge work.
   HTTP/SDK/MCP results agree and verdict remains unchanged.
3. **Readable review:** PR member -> exact execution report -> finding -> retained
   source/evidence -> remediation/suggestion -> sweep/critic/consensus -> Back.
   Test the canonical ordinary output, without a separately published report file.
   Include multiple members/sets, deep-link refresh and missing finding ID.
4. **Truthful variants:** complete zero findings, incomplete zero findings,
   uncaptured output, source refusal/unavailability, malformed/ambiguous reports,
   historical/superseded review and pending/failed/skipped delivery remain distinct.
   Source commit/base/rename/context boundaries and unsupported edit ranges never
   show a fabricated excerpt or applied change. Inspect both themes, wide/narrow
   and keyboard operation against the proposed mock after its approval.
5. **Canonical policy:** execute shipped YAML through the real engine/extractor
   with controlled provider responses. Observe eight sweep invocations, one
   critic, explicit rejection/accounting and one report envelope. Exercise below
   threshold, exactly three distinct supporters, duplicate support, incomplete
   coverage and clean/high-finding verdicts. Check both Wyrd and canonical example
   sources and verify the actual developer pin's contents.
6. **Authorization/retention:** Repository-only reader without Verifier-definition
   or GitHub-config access reads the report after queue cleanup; another Repository
   and foreign tenant cannot read candidates, counts, diagnostics or source.
   Capture restrictions and unavailable storage do not become empty success.
7. **Production-browser rehearsal:** real SDK -> WyrdTestServer + repository
   Postgres -> retained outcome -> production BFF/browser. Navigate from the PR,
   inspect content/stages and return. Controlled GitHub/model responses are labeled
   as such. Record commands, IDs, actual screenshots and limitations.
8. **Feedback:** real clients save, reload and revise an assessment, and another
   authorized reader sees it. Exercise stale revision, identical retry, note bounds,
   foreign tenant/Repository, read-only authority, invalid target, same-ID findings
   in separate executions, Service attribution and queue cleanup. Verify real
   Postgres persistence/RLS, matching HTTP/SDK/CLI/MCP semantics and browser failure
   recovery. Report bytes, verdict and delivery remain unchanged. These scenarios
   exercise the agreed feedback contract.
9. **Live acceptance carryover:** finish TASK-004A's actual developer App,
   installation/relay and production browser walkthrough for passing/failing PRs,
   including GitHub delivery and the new report reader. A missing prerequisite
   stays NOT RUN; neither the mock nor scenario 7 closes this requirement.

Existing owners/runners: `wyrd-spec` inline report tests; server integration
`tests/integration/pg_github_delivery.rs` and verification route tests;
`wyrd-ui/src/lib/ui-library.test.ts`, loader/host integration tests and the
candidate `code-review.integration.test.ts`; SDK/MCP journey suites for the
details extension. New tests receive actual names/selectors at implementation,
not invented here. Existing focused selector regression:

```sh
mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E 'test(=verification::report::tests::selection_counts_each_retained_final_output)'
```

Design-time execution on 2026-11-25: PASS, exactly one selected test (813 skipped),
using `env -u __MISE_SHIM` before `mise` to remove this terminal's stale inherited
shim marker. This verifies the existing selector, not the proposed projection,
mock, production reader or complete review journey.

Backend integration runs require the repository Postgres lifecycle wrapper and
the server `integration` target, as documented in `TESTING.md`; confirm actual
focused selectors before execution. Run `mise run ui:check` for production UI,
`mise run codegen:check` for wire/schema/catalog changes and the affected Rust,
Python/TypeScript format/lint/type/journey lanes. No benchmark or broad `gate`
run is added to this bounded design. Mock build/selfcheck are prototype evidence
only and are recorded separately.

## Specification handoff and decisions

Recommend the composition, comments meaning, server inspection projection and
canonical example above. They settle the presentation and owner boundaries
without prescribing private helper signatures. Costs are a bounded public details
extension across clients, shared server source-resolution factoring, a richer
example with nine model calls and real connected acceptance work.

The cheaper alternative is generic output display plus per-value report formatting
with no canonical report entry point. It fixes invisibility but leaves report
selection/source validity to the reader and does not satisfy the requested PR
journey. A separate PR dashboard or GitHub discussion integration adds independent
state/behavior without solving this missing execution consumer more directly.

Approved spec revision 11 supersedes revision 9's UI-only exclusions only for
the bounded inspection/feedback additions and related agreed presentation/example
work. The owning Prompt paragraph now permits authorized execution inspection;
completed-details and security authority define shared selection/source validation
and separate mutable feedback with author-only correction and forced tenant RLS.
The named table/migration, write authority, retention and idempotent no-op behavior
are settled. These are approved design changes before implementation, not authority
changes made to justify code drift. TASK-008 binds to that approved revision.

The task's product goal is the complete missing production PR/code-review UI.
Canonical example and dev:full execution provide representative records and a way
to inspect/verify that implementation; they do not replace the product outcome or
separate live GitHub acceptance. No material decision remains open.

The maintainer has approved and finalized this recommendation. Their follow-up explicitly settles conventional code-review
presentation with the local Mitari UI as reference; no separate visual-world
exploration is needed. The maintainer has now accepted the structured-feedback contract above.
The recommendation and overall follow-up design are finalized. Private
component names, validator factoring, exact safe wire field names and test names
remain implementation-owned; none changes the selected behavior above.

## Delivered prototype and verification

The [existing Svelte mock](mock/README.md) now includes the proposed PR/report
extension, created with Claude Code Opus 5.5 and reconciled with the maintainer's
Wyrd-brand/internal-structure direction. It uses conventional expandable findings,
retained evidence and an unapplied replacement disclosure. Generic inspection
also lists completed values separately from publications. This extension remains
proposed; it is not evidence of a production implementation.

Review entry points on the local repository-root preview server:

- [PR and recorded sets](http://127.0.0.1:8767/changes/active/verification-workflow-ui/design/mock/dist/#/repositories/refund-worker/pulls/57).
- [Report and selected finding](http://127.0.0.1:8767/changes/active/verification-workflow-ui/design/mock/dist/#/x/exe-c0de5703?sel=report%3A&finding=F1).

Final verification on 2026-11-25:

- `env -u __MISE_SHIM mise exec -C changes/active/verification-workflow-ui/design/mock -- node build.mjs`: PASS. Existing toolchain warnings concern unprocessed `@theme` and bundle size; no build error.
- `env -u __MISE_SHIM mise exec -C changes/active/verification-workflow-ui/design/mock -- node selfcheck.mjs`: PASS, 37 browser checks, including the ordinary-values discovery assertion added during final inspection.
- Captures in `/tmp/wyrd-verification-mock-HHHHQy`: PR/report in both wide themes,
  report at 390px, and expanded suggestions in both wide themes/light narrow.
  The final screens were visually inspected; the narrow page has no horizontal
  document overflow (source/table/graph content retains its own bounded scrolling).
- The mechanical design scan reported three existing accent-border rules at
  `app.css:111`, `:185`, `:201`; they are unchanged approved mock conventions,
  not new report findings. No generic scan recommendation overrides Wyrd's brand.
- Proposal relative links and `git diff --check`: PASS.

The mock intentionally simulates server reads and only models head-side/context
source resolution; the README records that limit. Its analysis schemas are
example-authored values, not new Wyrd wire contracts. No production file, approved
specification or task was edited for this design. No commit or push occurred.
The live App/relay/browser acceptance and the proposed backend/UI behavior remain
implementation work, with the existing selector's focused PASS recorded above.

Follow-up requested specifically from Claude Code Opus 5.5: the mock now contains
per-finding GitHub placement explanations and structured feedback with validation,
saved/change state, preview read-only behavior, and exact-finding isolation. It
also includes a critical finding beside high/medium/low. The initial distinct
badge treatments were subsequently superseded by the agreed dedicated severity
colors with uniform outlines. The existing light-code override was verified
across excerpts, current/replacement code, raw JSON and generic previews. The
mock build and 42 browser checks pass; captures in
`/tmp/wyrd-verification-mock-u4q6uV` cover wide/narrow light/dark form and saved
states. Feedback is stored only in the mock's session state and is lost on
reload. This is UI design evidence, not a durable feedback implementation.

Language-highlighting follow-up: Claude's shared grammar-backed renderer replaces
the mock's JSON regex and plain code blocks. The build and 44 browser checks pass,
including language selection, escaped markup, exact text/line preservation,
readable token contrast in both themes, and disabled code ligatures. Source,
suggestion, Markdown-fence and TOML captures in
`/tmp/wyrd-verification-mock-1DUaaS` were inspected across wide/narrow layouts.
The mock starts grammar state at the excerpt boundary, so a construct opened
outside the shown range can be colored incorrectly; production should preserve
surrounding grammar context where the retained source provides it. No production
file or dependency was changed by this prototype follow-up.


Latest severity verification after the main merge (2026-11-25): Claude Code
Opus 5.5 applied Option A using dedicated prototype tokens and uniform 2px
outlined badges with surface fill. Build PASS; browser selfcheck PASS, 44 checks;
screenshot-only run has no page errors or escaped requests. Actual badge contrast
is at least 4.92:1 in light mode and 6.64:1 in dark mode. The fill preserves this
contrast over hover/open-finding backgrounds. Captures:
`/tmp/wyrd-verification-mock-k9kdcg/severity-{summary,finding}-{wide,narrow}-{light,dark}.png`.
The root also inspected both wide summaries and both narrow expanded findings
from the equivalent full-check captures in `/tmp/wyrd-verification-mock-2jVEnj`.
Production palette/generator changes remain implementation work. This evidence
supersedes the earlier shared-red and fill-versus-outline prototype treatment.
