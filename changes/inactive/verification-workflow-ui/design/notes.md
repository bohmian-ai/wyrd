# Verification workflows and repository UI

Status: finalized — maintainer finalized the PR/code-review reader follow-up on 2026-11-25.
The prior visual design, revision-8 decisions and revision-9 task-local input-wait
agreement remain settled outside this bounded follow-up.

## Compact MCP discovery — TASK-009

The maintainer aligned with the decision-complete MCP design and directed its
addition as TASK-009 in this packet. The [finalized supplement](task-009-mcp-notes.md)
and [implementation proposal](task-009-mcp-discovery.md) record the seven direct
tools plus search/inspect/read/write facade, complete on-demand operation access,
journey-selected surface policy, and focused real-server proof. No compatibility
mechanism, live agent A/B evaluation or performance threshold is included.
Approved spec revision 12 records this additive scope; earlier UI decisions stay
settled. TASK-009 consumes TASK-008's complete operation set.

## Code-review reader — 2026-11-25

### Current baseline and agreed feedback contract

Main is merged as `70627eb41` (origin/main `57665045e`), with local work restored.
The proposal now uses the current shared host shell, Settings routes and session
boundaries, preserves portable report components and does not restore the deleted
dev-harness integration suite. Post-merge UI 124 tests and codegen passed; new
behavior and live acceptance remain unproved.

The maintainer agreed to continue palette application and proposal reconciliation.
Claude Code Opus 5.5 owns the bounded prototype palette update; production remains
outside this design turn.

The [feedback recommendation](task-008-code-review-proposal.md#structured-feedback-recommended-durable-contract)
was accepted by the maintainer on 2026-11-25: one current assessment per
principal per exact finding, shared with authorized readers, author-only correction,
parent read plus `executions:write`, conditional revision and a new RLS-protected
PostgreSQL control record retained until tenant deletion. It exposes matching
client operations and never changes report/verdict/delivery. Discussion, vote
scores and edit history are excluded. This persisted/public contract is now authorized by approved spec revision 11,
including the named migration. No feedback decision remains open. The maintainer
finalized the recommendation and explicitly directed spec approval and TASK-008
revision on 2026-11-25. Owning architecture is synchronized and TASK-008 is ready
for implementation under that contract.

### Agreed severity scale

The maintainer selected Option A after reviewing the two palette designs:
critical red, high orange, medium gold, low slate. Use dedicated severity tokens
and the same badge treatment for all four levels, with visible severity labels.
Severity describes finding impact and does not imply a verification verdict;
status/verdict colors remain independent.

| Severity | Light ink / border | Dark ink / border |
|---|---|---|
| Critical | `#B91C1C` | `#F87171` |
| High | `#C2410C` | `#FB923C` |
| Medium | `#A16207` | `#FACC15` |
| Low | `#475569` | `#94A3B8` |

These values meet at least 4.5:1 label contrast against the light/dark panel
backgrounds shown in the comparison. Check the actual final surfaces as well.
This supersedes the shared-red/fill-versus-outline proposal. Claude has now
applied the agreed colors with uniform outlined badges to the mock. Canonical
production brand tokens are unchanged. Option B (purple critical/red high) was
not selected. The overall design, color choice and structured-feedback contract are finalized.

The maintainer also requested better, language-specific code highlighting.
Claude's mock extension reuses the docs site's installed Shiki grammars through
one shared renderer instead of the former JSON regex/plain code blocks. Source
and suggestions use the source path's language; structured values and authored
declarations use explicit JSON/YAML/TOML metadata. Unknown languages remain plain
text. Wyrd theme tokens style the syntax roles, with light surfaces in light mode;
source bytes, indentation, line numbers and anchors remain unchanged. Production
implementation must use the UI package's dependency owner, not borrow a sibling
node_modules path as the prototype does. No production dependency was added.
The subsequent Option A update also builds and passes all 44 browser checks;
screenshot-only verification has no page errors or escaped requests. Badge label
contrast on actual surface fill is at least 4.92:1 light / 6.64:1 dark. Uniform
surface fill protects the gold/orange labels over hover/open-finding fields.
Latest severity captures are in `/tmp/wyrd-verification-mock-k9kdcg`; wide
summaries and narrow expanded findings were inspected in both themes.
The language-highlighting build and 44 browser checks also pass. Wide/narrow light/dark source,
suggestion, Markdown-fence and TOML captures in
`/tmp/wyrd-verification-mock-1DUaaS` were inspected. Token contrast is checked
against both normal and anchored-line backgrounds; code ligatures are disabled
so operators such as `<=` stay visually faithful. The prototype tokenizes an
excerpt from its first shown line; surrounding grammar context is a documented
limitation to address in the production renderer where retained source permits.

Maintainer UI feedback: light mode must use a light code surface. The mock now
aliases light code tokens to the existing light surface/ink tokens; dark code
surfaces remain appropriate in dark mode. This explicitly revises the brand's
current dark-code-in-both-modes choice for the proposed design. Production work
must change the canonical palette/generator, not copy the prototype override.
Critical/high originally shared the danger text class. The earlier
solid-red/outlined-red distinction is superseded by the agreed scale above;
changing badge treatment did not address the maintainer's color concern. The
primary report includes a critical finding for direct comparison.

Existing delivery creates GitHub COMMENT reviews and eligible inline findings;
Wyrd has no finding discussion or structured-feedback contract. The maintainer
selected structured feedback only for TASK-008: correct / incorrect / not
actionable plus an optional note,
linked to exact execution/report/finding, stored separately from original report
and verdict. Discussion threads, replies and GitHub discussion synchronization
are excluded. The subsequent agreed contract above settles attribution, reads/writes,
author-only correction and persistence through the shared server/client
surfaces. Approved revision 11 names the new storage and migration. Existing
report delivery and verdicts remain independent of feedback. No production
feedback behavior has been implemented.
The light-code/severity update builds and passes the same 37 browser checks;
light/dark report captures in `/tmp/wyrd-verification-mock-jFv8aw` were inspected.

The maintainer then explicitly requested Claude make the UI changes. Opus 5.5
added working simulated feedback forms (required assessment, optional note,
validation, saved/change state, read-only preview), isolated by execution/report
producer/item/finding. Saved feedback survives navigation and resets on reload;
it never mutates the report, verdict or delivery. Per-finding GitHub placement
wording now explains inline comments/suggestions versus Check-summary content
without claiming per-comment delivery receipts. No discussion UI is introduced.
The mock build and 42 browser checks pass. Wide/narrow light/dark feedback and
severity captures in `/tmp/wyrd-verification-mock-u4q6uV` were inspected. These
are prototype interactions only; durable feedback and authorization use the subsequently agreed contract;
production implementation now follows approved revision 11.

The maintainer requested review of the [diagnosis](code-review-diagnosis.md),
source-backed verification research, a decision-complete TASK-008 recommendation,
and an Opus 5.5 extension of the existing Svelte mock. The
[implementation proposal](task-008-code-review-proposal.md) records the connected
PR -> exact execution -> report/findings/evidence/remediation -> authored analysis
-> return journey, source evidence, bounded server read projection, canonical
eight-sweep/critic/consensus example and required proof.

Recommend keeping the shared inspector, making ordinary completed values visible,
and adding a structured reader for the existing report contract. Reuse server
selection/source validation through the existing completed-details operation;
do not duplicate it in the browser. Review content used for GitHub COMMENT
delivery stays distinct from delivery status and is not a discussion-thread UI.
No new engine, finding schema, report store or separate PR dashboard is proposed.

This recommendation and mock extension are now maintainer-approved under
revision 11. Prior approved mock surfaces remain settled outside this extension.
TASK-008 owns the agreed missing product experience and bounded backend work. Preserve and assess
the existing uncommitted work separately. No fresh production acceptance is
claimed; the actual developer App/relay/browser requirement remains open.

The maintainer then directed conventional code-review UI using local
`mitari-platform` as reference. Its actual `templates/app_run_detail.html`
report workbench and `render_finding_card` provide the presentation pattern:
compact context/summary, expandable findings, rationale, locations and proposed
fix. Adopt that convention inside Wyrd's existing shell and inspector, preserving
Wyrd's schema/severities and separating unapplied suggestions from delivery.
The maintainer clarified that Mitari is reference material, not visual authority:
Claude must follow and improve within Wyrd's established brand/styling conventions
and defined internal output structures, using conventional code-review patterns.

The proposed [Svelte extension](mock/README.md) is now built and browser-checked:
37 checks pass, including the connected review journey and ordinary values listed
separately from publications. Wide light/dark and narrow screens were inspected.
The [proposal's prototype evidence](task-008-code-review-proposal.md#delivered-prototype-and-verification)
records commands, captures and simulation limits. This is design evidence only;
it does not approve the recommendation or close production/live acceptance.

## Task-local waits — 2026-11-24

The maintainer requires established step-engine behavior: report a consuming
step's missing input immediately while independent steps continue and the run
stays running. The [decision-complete proposal](input-wait-reporting.md) reviews
the diagnosis and records the wire/retention/engine/client/UI flow, transitions,
compatibility, proof and required specification scope revision. It changes
reporting through existing owners, preserving existing parked-run semantics.
The maintainer agreed to the proposal and requested the spec revision and task.
Approved revision 9 records the bounded backend exception; TASK-006A implements
it with behavioral verification and the explicit no-TDD-ordering exception.
The owning architecture section is amended; runtime implementation is not part
of this planning turn. No fresh runtime verification is claimed.

## Task revision handoff — 2026-11-23

The maintainer requested `wyrd-plan` revisions based on the recommendations and
agreed approach. That selects the recorded-selection fallback without definition
access, truthful approval lifecycle wording, host/coarse hints with authoritative
submission refusal, and the agreed retained-status correction. These decisions
are finalized for specification/task handoff. The subsequent instruction to
revise, approve and commit explicitly approves specification revision 8; it does
not certify runtime implementation or independent task acceptance.

Tasks [005](../tasks/TASK-005-pr-review-sets.md),
[006](../tasks/TASK-006-waiting-and-approval.md) and
[007](../tasks/TASK-007-delivery-status.md) now contain the selected connected flow
and ordered test-first scenarios. TASK-003 remains implemented. TASK-007 begins
with the bounded backend projection repair and then consumes its existing status
response in the UI; it adds no predecessor to TASK-005/006 and no extra task file.

The maintainer's explicit instruction to revise, approve and commit resolves the
prior specification blocker. Approved revision 8 aligns REQ-003/020, clarifies
the fallback/approval/delivery behavior and assigns REQ-021/AC-014's retained-status
repair to TASK-007. All three revised tasks reference revision 8; their proposed
status still distinguishes planning from implementation/acceptance. Revision 7
is archived unchanged. The separate PR-write permission alignment issue in
REQ-019 remains outside these read/UI tasks.

Planning verification: local reference targets and diff whitespace were checked;
no runtime test was run or claimed. One independent comprehension reader read
the current spec and all three revised tasks together, without design/code or
conversation context. Its visual-proof wording concern was corrected: AC-009
requires comparison evidence; rulings on remaining mock differences come from
`wyrd-ui`, not an invented additional blanket acceptance gate. The same reader
then checked revised spec 8 and tasks 005–007 together and found the former
contradictions resolved, REQ-021/AC-014 mapped and no remaining comprehension
gap. This is document comprehension evidence, not runtime or task acceptance.

## Tasks 005–007 audit and resumption proposal — 2026-11-23

The maintainer requested a full audit and proposal for revising/resuming the
remaining tasks, and confirmed TASK-003 is implemented. The
[audit and proposal](resume-005-007.md) records current source/recorded evidence,
specification contradictions, connected implementation flow, verification and
four proposed presentation/contract choices. It supersedes the preliminary
checkpoint's recommendation where more specific; it does not rewrite the
approved spec or tasks or claim fresh runtime qualification.

Recommendation: align the UI spec with trusted Repository-parent visibility,
then revise 005–007. Reuse existing scoped SQL/domain reads, completed discovery,
the inspector and host actions. TASK-005 owns PR sets and the affected readable
execution navigation when a referenced Verifier definition is unavailable;
006 consumes existing approval occurrences and implements the UI action with
exact-Verifier approve plus parent read; 007 displays existing delivery state
separately from verdict. Keep unsupported/unknown facts truthful instead of
adding backend fields, permission preflights or provider workflows.

Agreed on 2026-11-23: correct the existing backend status projection to retain PR
association/generation and delivery state after scheduling-row cleanup, using
Bifrost and the existing response. This is a bounded prerequisite for TASK-007;
it does not restart TASK-003 or block all TASK-005/006 work. The proposal records
the cleanup/scoped-reader proof and distinguishes retained execution data from
PostgreSQL-owned registry/auth/live coordination. No PostgreSQL-free request or
whole-UI availability promise is introduced.

The subsequent planning request selects recorded selection without a readable
definition graph, approval lifecycle wording instead of unserved timestamps,
and coarse action hints with authoritative submission refusals. The supplement
contains the details and costs. No settled visual decision beyond these specific
permission/missing-field cases is reopened. The revision handoff above records
the proposed tasks and explicit revision-8 approval.

## Resume checkpoint — 2026-11-23

Historical reconstruction before revision-8 approval; the current handoff above
supersedes its next-step and readiness recommendations.

Read-only reconstruction of the stopping point; the approved visual design and
product decisions below remain unchanged. No fresh runtime verification ran.

- TASK-001, TASK-001A and TASK-002 are marked complete in the current working
  tree. TASK-003/003A, TASK-004/004A/004B and TASK-005A also contain substantial
  implementation evidence despite their proposed headers; do not restart them
  from those headers alone. TASK-003 still records visual/acceptance gaps.
- The interruption was TASK-005's retained PR review-set read. TASK-005A had
  delivered the request and membership retention, but table-level Bifrost
  permission could expose another Repository's members and counts. The local
  [authorization exploration](authorization-model.md) led to the separate
  [authorization-model completion record](../../../completed/2026/authorization-model.md).
- Current security authority now makes the Repository the trusted read parent
  for PR sets, executions and evidence, with visibility applied before counts
  and pagination. A separate referenced Verifier read is unnecessary for these
  reads; opening its definition remains independently authorized. This
  supersedes the earlier proposed per-member Verifier read prerequisite.
- The earlier authorization TASK-001/002 reviews were carried into the
  [completed record](../../../completed/2026/authorization-model.md). The merged
  baseline retired the active packet on 2026-11-24 by maintainer direction;
  administrative closeout does not establish final integrated verification or
  deployment readiness. Preserve that record's qualification limits.
- Stored-secret encryption is a separate packet, integrated into authorization
  history. Its active packet and remaining review/lifecycle work must not be
  mistaken for completed change acceptance or for new verification UI scope.

Recommended next step: reconcile TASK-005's stale read prerequisite and related
source alignment against the current approved authorization contract, preserving
the settled UI design. Re-establish the connected journey: a user granted one
Repository sees only its sets/counts/members and opens one exact execution;
another Repository stays hidden. Use that evidence to decide TASK-005 readiness,
then resume its PR context and rendering. TASK-006/007 remain later waiting/
approval and delivery-status work. This checkpoint does not approve a spec
revision, task activation, implementation or review.

## TASK-005 backend readiness — resumed 2026-11-19

Historical checkpoint. TASK-005A subsequently delivered admission/retention;
authorization-model supplied parent-based reads. Revision 8 and the current
TASK-005 replace the activation assumptions in this section.

On 2026-11-19 the maintainer requested specification approval for the backend
prerequisite tracked by TASK-005A. This approves the prerequisite's scope:
same-commit fresh reviews and complete retained membership, including refusals.
The maintainer then selected the recommended explicit Wyrd PR-wide request
through HTTP, Rust/Python/TypeScript SDKs and MCP. Approved specification
revision 7 records that agreement under REQ-019/020 and AC-013; TASK-005A
implements it. Existing admission and Scribe owners retain request identity and
complete membership, including refusals, through existing verification records.
Current caller Card/read and per-Verifier/read/run checks gate the request; execution
keeps the selected declaration's accountable authority. No GitHub Re-run hook,
UI rerun action or migration is authorized. Exact wire names, retained metadata
layout and query mechanics are implementation-owned within those contracts.

The maintainer requires all backend prerequisites to be delivered before
TASK-005 starts. The [backend readiness investigation](pr-review-set-backend-readiness.md)
finds a missing same-commit rerequest operation and an admission-refusal path
that does not stage its member input into Bifrost. Grouping retained successful
admissions by generation is possible, but is not yet proof of complete sets.
Interrupted handoff and authorized membership/history queries also need real
journey proof. TASK-005 remains proposed until TASK-005A delivers it. Owning
Trigger/security/Bifrost authority is reconciled alongside revision 7 before
runtime implementation. The earlier finalized visual decisions below remain
settled. This supplement is the bounded exception to earlier UI-only statements.

TASK-005A extends existing admission and retention owners only; verification
execution and other hot paths remain outside its scope. Existing repository
performance rules apply without adding a separate benchmark assignment.

## UI query consolidation — TASK-004B

The maintainer requested [TASK-004B](../tasks/TASK-004B-ui-query-consolidation.md)
on this branch, to execute after TASK-004A finishes. The
[query audit and selected implementation](ui-query-consolidation.md) record
the original SQL, consolidation budgets, independent section loading and
result equivalence, request budgets and existing engine execution diagnostics.
Scope covers every existing page and route through shared read owners; there
is no new domain API and other tasks remain independent. The maintainer then
explicitly requested EXPLAIN support through the existing query operation;
revision 6 adds this bounded backend exception before consolidation verification.
[Verification decisions](query-verification.md) exclude benchmark runs,
`dev:full`, storage experiments and SLO requalification.
The plan claims no implementation or measured improvement.

The approved UI design below is preserved. The server supplements are
TASK-003A's [retained queued execution statuses](verify-status-events.md) under
specification revision 4, and TASK-004A's
[verdict and pinned PR citation correction](dev-repository-review.md#verdict-and-pr-citation-correction)
under revision 5. The maintainer agreed that valid check verdicts remain
unchanged, invalid supplied output/citations are explicit validation errors,
and pinned PR extraction is citable through the review and final check. These
bounded exceptions qualify the earlier UI-only scope; they add no migration,
new endpoint or unrelated runtime behavior.

The centralized visual design remains approved and `design/mock/` remains the
sole approved mock. The user finalized the existing-read, UI-only approach on
2026-11-12 and requested revised tasks. Specification revision 3 records that
agreement; TASK-001 stays complete and TASK-002 through TASK-007 remain proposed.

Verify discovery opens exact workflow pages. Repositories is a separate visible
workspace; the existing Cards UI is not redesigned. Repository identity remains
a native Card. Ordinary, session, drift, PR and approval-wait examples share the
same graph and contextual inspector. The original canvases remain references.

## Problem

The original verification UI explains declared Verifiers and completed judgments.
Generic long-running workflows also need discoverable active executions,
inspectable parallel/repeated work, retained intermediate outputs and human
approval. Repository onboarding must connect those same verification primitives
to GitHub without treating every connected repository as a registered or active
Repository Card.

This is a separate change packet: `verification-workflow-ui`. The original UI spec/tasks and canvases remain linked references until their
overlapping scope is explicitly transferred; they were not silently revised.
Superseded mock folders were removed with user authorization after approval of
the centralized mock.

## Desired outcome

One Verify workspace combines the original dashboard with the shared execution
inspector. A check's recorded content determines its contextual detail; code
review, drift and session inspection do not become competing verification apps.
See the [consolidation proposal](consolidation.md) and
[reference index](README.md) for the combined visual plan and working prototype.

An administrator connects the deployment's GitHub App. A team declares a normal
versioned Repository policy outside the UI. An engineer finds its queued,
running, waiting or completed verification in Verify or follows a PR link,
understands the workflow, inspects exact retained outputs, makes an authorized
approval decision or cancels unfinished work, and reopens the same evidence
later. All verification workflows use the same viewer.

## Reopened UI-only contract alignment (2026-11-12)

The user agreed this approach and requested task revisions on 2026-11-12.
The direction is to adapt the approved UI to
existing verification state and stored data, accounting for the resource-scaling
contract changes. Do not redesign the server to support the UI.

Fixed boundary: no new server fields, endpoints, domain query services, storage,
execution logic or authorization changes. The earlier proposed status-context,
drift-context and discovery API extensions are rejected. This finalized boundary
supersedes those earlier implementation proposals. Do not remove approved visual
features merely to simplify this investigation.

Retained data already lives in Bifrost. Compact VerificationResult is a response
projection, not deletion of detail from storage. Reuse existing Bifrost query
operations and existing domain status/details/invocation/publication/action
operations under their current permissions. UI responsibilities are field
projection, loading/availability, graph/inspector rendering, selection/navigation
and supported-host adapters.

The field-to-existing-read map carries this agreement into the revised tasks.
Record unsupported or undelivered inputs as specific external dependencies; do
not turn them into backend implementation assignments or invent state. [Source research](contract-alignment-research.md) is the current
map and supersedes the discarded backend-expansion proposal.

TASK-001 remains complete. TASK-002 needs result/details/live-record adapter work,
missing runtime presentation and shared graph adaptation for current Step types.
TASK-003 should use existing permitted Bifrost queries instead of its proposed
new server discovery APIs. Other tasks consume those same components/read owners;
existing external capabilities remain dependencies, not work for this UI packet.
The task revisions preserve IDs/order and expose remaining input dependencies
without changing their server owners.

Specification revision 3 records the user-agreed boundary. TASK-002 through
TASK-007 are revised as proposed work; TASK-001 keeps its historical completion
and revision-2 proof. No production code or branch integration is part of this
planning pass.

## Agreed decisions

- User direction: consolidate all verification into one decisive UI, including
  the original dashboard, Verifier Card, drift and session views. Preserve their
  content rather than treating the workflow-only prototype as their replacement.
- Preserve the approved Wyrd visual system and existing verification canvases.
  The workflow mock was approved on 2026-11-09; repository and real Svelte Flow
  previews were approved on 2026-11-10.
- Use Svelte Flow with custom Wyrd nodes/edges and automatic layered layout.
  Keep the graph above its contextual inspector. Status updates preserve graph
  position, viewport, selected node and exact output producer.
- Author workflows through YAML/SDK and Repository policy through normal
  TOML/YAML declaration. The viewer is read-only apart from authorized domain
  actions; it is not a visual workflow editor.
- Verify lists active and completed executions, with lifecycle-status filtering
  alongside verdict and existing filters. Each execution is individually openable
  and has a copyable exact link.
- A combined PR link shows the latest review set by default, with earlier sets
  selectable. Each set can include several Verifier executions. Exact execution
  and explicitly selected historical-set links stay pinned.
- All outputs appear equally, using their actual names. No author-selected
  primary output, filename heuristic or final-step shortcut.
- Authorized users can cancel unfinished work and Approve/Reject a pending
  human-approval occurrence in the existing inspector. Accepted progress and
  publications remain inspectable after cancellation.
- Manage repositories as native Cards with ordinary exact versions and selected
  policy. Registration, selected policy, GitHub access and automatic verification
  readiness are distinct. Viewing an old version never activates it.
- Provide admin GitHub integration settings, a repository index and Repository
  Card detail with verification activity/PR context. Reuse Verify for execution
  investigation; no separate PR dashboard or repository-specific DAG viewer.
- The Rust server owns durable behavior, permissions, verdicts, membership,
  approval, cancellation, recovery and provider delivery. UI components and
  loaders share the existing browser/SDK/MCP host boundaries.

## Constraints and non-goals

Code review is an authored workflow, not a Verifier kind. The generic UI adds no
finding/report schema or preferred-output contract. The backend's optional
standard report for GitHub delivery does not make that output primary in the UI.

No new workflow runtime, registry, scheduler, browser execution ledger, approval
dashboard, event bus or PostgreSQL table. No App-key upload, tenant App creation,
second manual connection-confirmation feature or separate integration-disable
product. No UI-only permissions or fresh-login policy. Do not reclassify sensitive
Bifrost payloads or use public SQL to bypass domain read permissions.

The selected native Repository/deferred-input/approval/GitHub semantics remain
external backend contracts. The refreshed source map records revision 7 and
distinguishes approved semantics from actual delivered operations. Its dedicated installation table is backend-owned;
this UI packet adds no table. That work is a delivery and
authority-update dependency; design approval does not imply it is implemented.

## Implementation proposal

### Shared Verify discovery and navigation

Use existing bounded Bifrost queries and delivered domain operations for the
summary/filter and review-set presentation required by the approved list. The current results-only
list cannot discover executions that have no result yet. Reuse accepted execution
and admission records; do not have the browser enumerate status for every ID or
assemble review membership from timestamps, names, commit SHA alone or caller
session/group text.

The list carries exact execution/Verifier/subject identity, status, nullable
recorded verdict/result selection, existing correlation fields and repository/
PR/review-set association where applicable. Filters, facets and charts describe
the same authorized population. Status and verdict filters combine normally;
running/waiting work has no verdict, and incompatible combinations are empty.

Review membership comes from the server's exact selected Repository policy,
source and review occurrence. The general PR link follows its current review
set across source updates. History selection and individual execution links
remain exact. Live list refresh never replaces an open exact execution or
selected historical inspection. Consume that association only when an existing authorized surface supplies it;
missing accepted membership remains an external dependency. No review engine,
server projection or Card kind is added here.

Latest user direction: selecting a list execution opens its workflow page,
preserving list filters/range/position on return. The current mock has no quick
drawer; the earlier drawer remains a reference, not a required extra click.
Reuse the approved simple, session and drift
inspection modes. The same definition graph can render without runtime coloring;
only recorded state for the selected execution supplies runtime status/verdicts.

### Svelte Flow graph and contextual inspector

Render the exact declared inputs, dependency edges, steps, attached requirements
and whole-Verifier requirements. Independent branches stay visibly parallel.
Use collapsed authored step nodes for fanout/repeat, with item/iteration/attempt
selection in the inspector instead of expanding every instance globally.

Dagre is the demonstrated starting layout choice. Compute layout from topology
and dimensions, not progress. Use Svelte Flow for viewport and interaction;
disable dragging, reconnecting, deleting and other authoring gestures. Keep
keyboard/focus behavior and a usable mobile pan/zoom surface.

The inspector shows a selected step's recorded state/reason and instances, or a
requirement's verdict, reason, actual, citations and judge. Inputs start collapsed.
Action success, requirement verdict, speculative disposition and overall execution
status are separate facts. Selecting another instance pins outputs to that exact
producer. New failures or publications do not steal the user's selection.

### Outputs, waiting and decisions

List retained publications as metadata; fetch bodies only when opened. Preview
bounded JSON, safe text/Markdown and directory manifests; download other files
through authorized domain operations. No raw HTML execution, whole-tree download
to paint a list, workspace-edit stream or token stream is implied. Partial and
discarded work is attributable and never presented as a successful judgment.

Show waiting-for-evidence input names and waiting-for-approval messages separately.
A blocked branch can coexist with running peers; waiting is nonterminal and has
no final verdict. Approval inspection identifies the exact server-issued occurrence,
step/item/iteration and current decision state. Expiry follows the execution's
original deadline, cancellation or supersession; the UI shows recorded expiry
and lifecycle wording, not timestamps absent from the wire contract.

For authorized pending approvals, show Approve and Reject with an optional reason.
Submit the existing server action with that occurrence identity; show pending,
denied/error, and authoritative accepted decision states. Exact-Verifier approve
and trusted-parent read are both required; host/coarse operation hints never
establish exact authority. No new login ceremony is introduced. A stale/expired/conflicting
occurrence is refreshed and explained, never silently applied to a newer occurrence.
An ambiguous submission is resolved through the recorded decision/readback rather
than automatically issuing a new decision. The same execution resumes under its
existing accepted authority; the UI never starts replacement work.

Cancel uses the existing domain action for unfinished queued/running/waiting work.
Disable duplicate pending submissions and read back server state. If the execution
finishes first, preserve its terminal result. Cancellation retains progress and
publications and does not promise to retract provider IO already sent.

Denied, unavailable, missing, empty, not-yet-visible, skipped, expired and terminal
error states stay distinguishable. GitHub delivery status is separate from the
verification verdict; delivery retry never becomes execution retry.

### GitHub settings and Repository Cards

Settings → Integrations → GitHub consumes the existing singular connection flow:
Connect → provider install/authorization → server callback-completed association.
Support both Wyrd-first and GitHub-first entry. Show safe connection/access state,
manage-access navigation and authorized disconnect. No second manual confirmation
or App-secret forms. Disconnect/access removal explains affected cancellation
while evidence and registered Cards remain retained.

The repository index displays registered Cards and accessible provider repositories,
with clear no-Card states. Stable provider identity joins bounded display projections;
it grants no authority. Card read permission and integration read permission remain
independent. If access state is unavailable, do not guess readiness.

Repository detail reuses the Card header/version navigation and shows selected
policy, provider access, declared exact Verifier bindings and activation, read-only
policy, and recent verification activity. A disconnected or access-revoked Card
remains inspectable through authorized Card reads. Empty verified_by means no
future automatic verification, not disconnection. Viewing another version changes
only the displayed policy. TOML reconstructed from a Card is labeled as a projection,
not presented as the original source file.

### Connected flow, inputs and consumers

| Actor and input source | Existing owner produces | UI consumer and observable outcome |
|---|---|---|
| Administrator starts Wyrd/GitHub onboarding | Server-verified tenant connection and repository access | Settings shows authoritative access; no Cards/bindings appear merely from connecting. |
| Team declares TOML/YAML through public authoring | Registered exact Repository graph, selected policy and bindings | Repository Card shows separate registration/access/readiness and exact versions. |
| GitHub sends an eligible PR event | Ordinary queued Verifier executions with frozen source/policy and membership | Verify discovers unfinished work; combined PR link opens the current set. |
| Engineer selects an execution | Authorized exact state, invocations and selected result | Graph/inspector show recorded progress without inventing a verdict. |
| Engineer opens an output or citation | Exact producer publication or authorized evidence | Bounded readable content with original identity; list predicates do not restrict exact citation reads. |
| Authorized user approves/rejects or cancels | Server-accepted decision/cancellation receipt and updated state | Pending/race/refusal handled locally; no duplicate work and retained evidence remains readable. |
| Work completes or GitHub delivery retries | Selected terminal judgment and separate delivery state | Final verdict stays stable; reopening shows the same accepted evidence. |

### Ownership and reuse

Use one component/loader implementation across the gallery, conventional UI,
custom consumers and supported MCP App artifact. Extend the existing closed read
contract, Node/MCP executors and host action intents. Existing server operations and
normal SDK/MCP projections remain the read/action owners; this packet adds UI
adapters and no server contract or durable workflow.

This packet owns the shared verification viewer, summary/review-set
UI queries/adapters over existing surfaces, Repository presentation and GitHub
connection UI. The backend
pipeline packet owns its engine/integration semantics and authority amendments.
Transfer overlapping verification scope from original TASK-007 and repository
scope from TASK-009 through explicit spec/task reconciliation. Retain their
session/drift, exact evidence, host and journey obligations. Broader Changes/
collaboration work stays in the original UI packet.

## Evidence and rationale

Approved visual references:

- [Centralized mock](mock/dist/index.html) and [build/check instructions](mock/README.md)
  are the sole approved combined visual target.
- Original [Verifier](../references/original-canvas/Verifier.dc.html),
  [Verify](../references/original-canvas/Verify.dc.html),
  [session](../references/original-canvas/VerifySession.dc.html)
  and [drift](../references/original-canvas/VerifyDrift.dc.html) canvases preserve
  the original foundation. Copies are byte-identical to the old packet's sources.
- [Composition](consolidation.md) records the connected experience;
  [retained rationale](mock-brief.md) explains the corrections that prevented
  chart/layout drift and incorrect Repository navigation.

[Source alignment](source-alignment.md) records inspected owners, callers/tests,
missing projections, authority boundaries and exact prototype check commands.
The refreshed source map records UI `9c38fdfc3`, resource-scaling `443a79337`
and newer integrated backend `54aa8f4a9`. Earlier 2026-11-10 worktree/revision
references are historical evidence, not current dependency-delivery claims.

The graph-plus-inspector pattern was informed by GitHub Actions and Airflow;
local Mitari and official CodeRabbit/Devin documentation informed the separation
of provider access, configuration and activity. Wyrd retains its own Card and
verification contracts. The earlier recommendation to pin every combined PR link
was rejected in favor of latest-by-default with history. All outputs remain equal,
even where backend GitHub delivery understands an optional standard review report.

The centralized mock passed 28 browser checks and independent visible-click
inspection. These establish prototype behavior only; user approval establishes
the visual direction. No production UI/backend journey has been run.

## Observable success

Implementation must prove the following through the real public server and
supported browser/SDK/MCP paths, using existing test owners:

- Connect a repository, declare its policy, trigger a PR and discover actual
  queued/running verification through the same normal development workflow.
- Open intermediate output, change item/iteration/attempt, refresh and observe
  exact identity preserved without node/viewport jumps or invented verdicts.
- Exercise waiting with a running peer; approve/reject an exact occurrence,
  include expired/stale/denied decisions, and observe authoritative continuation
  of the same execution. No decision may affect a replacement source/occurrence.
- Cancel unfinished work and race completion; reopen retained progress/outputs.
- Navigate current and previous review sets, including rerequest on the same
  commit and a new PR head. Membership is exact; historical selection stays pinned.
- Inspect a registered-but-inaccessible Card and a connected-but-undeclared
  repository. Viewing a historical Card never selects it. Disconnect changes
  access/unfinished work without deleting Cards or evidence.
- Denied/foreign/unavailable reads and unsafe or oversized previews fail visibly
  without disclosure, follow-on sensitive reads, invented emptiness or verdicts.
- Preserve existing session/drift judgments, exact trace citations and host parity.
  Verify keyboard, mobile and light/dark behavior against the approved references.

These observations are proof requirements for the agreed flow, not claims that
those tests already exist or pass. Planning fixes exact selectors after owner
revalidation; no prototype replaces a real user journey.

## Standards conflicts and dependencies

No departure from the client/server, tenancy or sensitive-payload standards is
approved. Native Repository and approval permissions need their owning approved
backend authority amendments. The original UI task's results-only list and older
repository configuration must be explicitly superseded by the new spec. A mock
never overrides those contracts by itself.

## Remaining implementation-owned choices

The combined mock and behavior are approved. There are no remaining product
decisions for this design. The spec records UI behavior over existing public read/action
owners and the explicitly approved bounded backend supplements. Missing input
capability outside those supplements is a dependency, not a new backend assignment.
Exact internal query/layout/cursor mechanics remain implementation-owned. Do not
add another storage or orchestration owner.

Resolve the prototype's zoomIn/zoomOut anomaly during production integration
rather than blindly copying its setViewport workaround. Off-screen keyboard
selection needs usable viewport behavior. Node sizing, grouping mechanics,
refresh scheduling, component decomposition and supported-host packaging remain
ordinary implementation work within the accepted visual contract.

## Handoff

The [specification](../spec.md), approved revision 8, preserves the original
visual/scope agreement and records current parent-based authorization,
definition-independent inspection, approval presentation and TASK-007's bounded
retained-status correction. Revised TASK-005–007 carry the connected inputs,
consumers and proof. Existing implemented discovery/inspection is reused;
specification approval is not a claim that the remaining tasks are implemented.

Revision 7 settles the same-commit input as an explicit Wyrd PR-wide request
through HTTP/SDKs/MCP. TASK-005A delivers its replay identity and complete
retained membership, including admission refusals, before TASK-005 starts.
There is no UI rerun action or new server history read. Other tasks depend only
on their named inputs. Integration and real input proof, not task status,
establish readiness.

The connected flow is Verify → exact workflow → contextual evidence → return;
Repositories → policy/activity/PR review set → the same execution; Settings →
GitHub connection. The approved mock passed 28 real-browser checks, including
visible navigation from default Verify through Repository detail, Settings and
no-Card instructions. Production proof remains the real journeys listed above,
not simulated fixture checks. Wide tables scroll internally and wide workflows
support zoom/pan. Production viewport/keyboard behavior needs real-host validation.

The original canvases remain unchanged. The three superseded mock folders were
removed with user authorization; `mock/` is the sole mock. No production code,
commits, staging or pushes are part of this cleanup.


## Finalized code-review handoff — 2026-11-25

The maintainer explicitly finalized this follow-up. The
[TASK-008 proposal](task-008-code-review-proposal.md) records the connected flow:
PR member -> exact execution -> retained ordinary report -> findings/source/
remediation -> authored analysis, with separate delivery status and durable
structured feedback. Reuse existing runtime, retention, report schema, selector
and source validation; add the authoritative inspection projection, report reader
and agreed feedback capability. The canonical example exercises eight sweeps,
critic, consensus and one report. Approval of this design does not assert live
acceptance or authorize production implementation ahead of the revised spec.
Private component/field names, source-validator factoring and test names remain
implementation-owned. No material design question remains open.

The maintainer rejected `/_gallery` and requires a real runnable review example
in the normal `mise run dev:full` environment. The review must use the same
production server, Postgres/Bifrost, SDK, authenticated tenant and production UI
as the canonical example workload. No separate test server, fixture executor,
synthetic result insertion or manual external GitHub/PR setup satisfies this.

Agreed development boundary: `dev:full` runs the actual Wyrd server, UI,
production SDK, Postgres/Bifrost and feedback persistence. The only mocked
integrations for this review example are GitHub and the LLM provider. No real
model credential is required and no new missing-model fallback policy is added.
The maintainer clarified this after an incorrect interpretation that proposed
a real model provider; that interpretation is rejected.

Extend the canonical example setup with a deterministic local PR served through
the existing development MockServer/provider boundary. Configure
local GitHub protocol endpoints through supported development configuration,
establish its local App connection through ordinary authorization flows, declare
the Repository and execute the canonical extraction/eight-sweep/critic/consensus
review through normal APIs. Provider inputs/responses are scripted; execution,
retention, report inspection and feedback are real. Print direct PR/report URLs
in `dev:full` startup output and retain normal navigation through Repositories
and Verify. Feedback survives reload through the real backend. Use the current
development User login rather than adding another signup path. Keep external
GitHub acceptance separate and clearly identify the local provider example.

The maintainer agreed to this integration for TASK-008. This records the required
outcome and agreed mechanism, without implementing it or claiming it works.
The existing `dev:review` scaffold may supply provider examples, but must not boot
a second `WyrdTestServer` or replace the normal `dev:full` stack. Update the
canonical example revision/pin as part of the authorized delivery. Connected proof
must start `dev:full` without external GitHub credentials, follow its printed PR
link in the production browser, inspect actual retained stages/report/source,
save feedback and verify it after reload. Existing workflow/identity owners apply.


Specification/planning handoff: [revision 11](../spec.md) is approved by the
maintainer's explicit instruction; [TASK-008](../tasks/TASK-008-code-review-reader-and-feedback.md)
is ready and bound to revision 11. Rejected draft 10 and approved revision 9 are
archived. Architecture and branding guidance are synchronized before code work.
The goal is the full production PR/code-review UI; canonical/dev:full examples
are supporting inspection and verification, not the primary outcome.

Feedback saves are idempotent: after current authorization/target checks, identical
assessment/note returns current saved state without a write, duplicate or revision
increment, even with an old expected revision. Different feedback requires the
current revision; stale changing edits refuse without overwriting. Readback lets
the user see current feedback before another save. No decision remains open and
no new idempotency ledger or retry service is proposed. These agreements supersede
earlier draft/pending-authority language in the historical design record.
