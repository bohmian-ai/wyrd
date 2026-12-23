---
id: TASK-008
kind: implementation
status: review
spec: SPEC-verification-workflow-ui
spec_revision: 13
requirements: [REQ-002, REQ-003, REQ-004, REQ-005, REQ-006, REQ-009, REQ-012, REQ-014, REQ-017, REQ-021, REQ-023, REQ-024, REQ-025, REQ-026, REQ-027, REQ-028, REQ-029, AC-016, AC-017, AC-018, AC-019, AC-020, AC-021, AC-022, AC-002, AC-007, AC-008, AC-009, AC-011, AC-014]
depends_on: [TASK-002, TASK-005, TASK-007]
---

# Complete the production PR and code-review UI

## Outcome

Complete the missing PR and code-review experience within Wyrd's verification
UI, using the finalized design and approved Svelte mock. A user opens a PR,
selects its current or historical review, reads findings and pinned evidence,
understands remediation and suggested changes, inspects the authored analysis,
records structured feedback, and returns without losing context. This must work
in the actual production UI for retained reviews, independently of GitHub delivery.

The existing PR page and generic execution inspector are groundwork, not proof
that this experience is implemented. A delivered report must be readable in
Wyrd even when it was returned only as ordinary step output. The task closes
that producer-to-screen gap and the missing report/findings/feedback presentation.

The canonical multi-stage example and `mise run dev:full` support implementation
inspection and connected verification. They are not the task's primary product
outcome, and a working demo alone does not complete the PR/code-review UI.

## Contract and dependency inputs

The maintainer approved [spec revision 11](../spec.md) and directed this task's
revision. It authorizes the bounded details inspection, structured-feedback API
and named forced-RLS feedback table/migration alongside the full production UI.
The report-consumer and feedback authority changes are synchronized in
`architecture/wyrd-design.md` and `architecture/wyrd-security-posture.md`.
No spec revision, authority synchronization or product decision remains pending.

Use the [finalized design](../design/notes.md),
[reader journey](../design/task-008-code-review-proposal.md#reader-journey-and-presentation-decisions),
[implementation owners](../design/task-008-code-review-proposal.md#connected-implementation-flow-and-owners)
and [approved mock](../design/mock/README.md). The
[diagnosis](../design/code-review-diagnosis.md) explains the original omission.
Requirements are defined by the approved spec; scenarios below exercise them.
Rejected revision 10 is historical and supplies no independent authority.

TASK-002 supplies the shared execution inspector and details loader. TASK-005
supplies accepted current/pinned PR review-set membership and member navigation.
TASK-007 supplies retained PR context and independent delivery status after queue
cleanup. Consume their actual integrated outputs. This task does not restart
unrelated discovery, waiting/approval or Settings implementation, nor certify
those tasks' unresolved acceptance gaps. Preserve the current merged shell,
Settings routes and authorization boundaries from main.

## Product implementation and ownership

Implement the connected presentation first-class in the existing PR route and
shared execution inspector. Do not build a parallel PR dashboard or another
verification runtime. Use the approved mock for layout, wording and interactions;
Mitari is a workflow reference, while Wyrd branding and output structures govern.

| Part of the journey | Reuse, extend or build |
|---|---|
| PR identity, current/pinned review set, policy and independent member status/verdict | Extend existing ReviewSets/PR composition with discoverable report entry links and exact return context. No aggregate PR verdict or eager loading of every report. |
| Exact execution, graph, requirements and retained outputs | Extend the shared inspector: display ordinary completed step values separately from publications, preserving result and producer identity. |
| Report summary, coverage, limitations and expandable findings | Build the missing structured presentation for the existing CodeReviewReport. Include ID, title, severity/confidence, explanation, all locations/evidence, remediation, raw JSON and an unapplied replacement disclosure. |
| Source/evidence and canonical report selection | Reuse select_report and retained-source validation. Extend existing completed-details with authoritative read-time selection/source references; do not reimplement those decisions in the browser. |
| Sweep/critic/consensus analysis | Reuse graph and instance selection to inspect captured authored values, then return to the exact finding. Completed aggregates are never relabeled as an earlier attempt's output. |
| Comments and delivery | Show report content used for GitHub COMMENT delivery separately from recorded execution-level delivery. Reuse delivery behavior; do not invent discussion readback or per-comment receipts. |
| Structured feedback | Add real per-finding UI and the agreed typed backend capability. Reuse principals, trusted-parent authorization, transports and the existing verification/SQL owners. |
| Styling and code | Extend canonical Wyrd tokens and one shared safe code renderer to match the agreed severity palette, light code surfaces and language-specific highlighting. |

### Backend work serving the UI

- `wyrd-spec` report/execution contracts and server `VerificationControl` own the
  optional completed-details inspection extension. The existing captured output
  remains the report payload. Preserve unique/no-retained-envelope/invalid/
  ambiguous/unavailable results and references to the selected producer/item;
  do not recursively guess from JSON or pick the last step. Reuse trusted executed
  Verifier metadata internally without requiring definition access from the user.
- Extract reusable source-resolution results from existing GitHub presentation
  validation. Reference retained source with correct commit/path/side/line/context
  offsets; never fetch live HEAD as replacement evidence. Keep provider formatting
  and delivery/retries with the existing GitHub owner. Missing optional inspection
  must not erase generic details or a readable report with unavailable source.
- Implement the agreed structured-feedback contract under the verification service:
  one current correct/incorrect/not_actionable assessment and optional note per
  authenticated principal and exact execution/result/report-producer/item/finding.
  Authorized review readers can read; author-only correction requires parent read
  plus executions:write. Retain principal kind and actor/delegation attribution.
  After authorization, identical assessment/note saves return the current receipt
  without another write, duplicate or revision increment, even with an older
  revision. Different values require the current revision; a stale edit conflicts
  and preserves newer feedback. Read back current state before another save.
  Use database timestamps; failed
  saves preserve existing data and form input. Do not mutate the report/verdict/
  delivery. Follow the design's note bounds, retention and failure semantics.
- Existing outputs and delivery cannot store mutable author-owned assessments.
  The design selects one new tenant-qualified PostgreSQL control record/table
  owned by wyrd-sql with forced RLS, exact-target/author uniqueness and no copied
  report/source or queue-row cascade. Approved REQ-027 names `wyrd.verification_finding_feedback` and migration
  `20261125000000_verification_finding_feedback.sql`; add that new migration
  without editing applied migrations. Keep feedback after queue cleanup and principal
  deactivation; unavailable report evidence cannot become orphan finding proof.
- Serve inspection in the existing execution details read on every surface that
  already carries it. Serve feedback over HTTP only: the UI host reads and saves
  it through `/v1/verification/executions/{id}/feedback`. Add no SDK, CLI or MCP
  feedback surface; the MCP App adapter's feedback read is refused like its
  other reads without an MCP tool. Regenerate wire projections from their owners.
  No UI-only durable workflow or browser credential is introduced.

### UI integration and presentation

Reusable loaders, actions and report/value/code/feedback components belong in
`wyrd-ui/packages/ui`; URL selection, route composition and Back context belong
in the SvelteKit host. Support existing portable Node/MCP App adapters and use
the current shared host shell rather than copying the mock shell into production.
Use existing generated types/validation and bounded on-demand reads/previews.

Apply the agreed critical red / high orange / medium gold / low slate scale with
uniform labeled badges independent of status/verdict tokens. Light mode has light
code surfaces. Code uses path/format-specific highlighting, exact escaped text,
line attribution and readable anchored-line colors; unknown languages stay plain.
Update canonical brand sources/generators. Reuse a shared renderer; the prototype's
sibling node_modules import is not a production dependency pattern. REQ-026
authorizes the repository's Shiki 4.3.0 dependency at the UI package owner; update
its lockfile through the package manager and share one bounded renderer. Preserve both
themes, narrow/wide layouts, keyboard navigation, focus and safe bounded previews.

Excluded: discussion threads/replies, GitHub discussion synchronization, resolve/
apply/commit actions, automatic fixes, a new finding schema/report store/runtime,
PR-wide combined judgments and unrelated verification UI redesign.

## Ordered acceptance scenarios and evidence

These entries are the implementation evidence record. Each scenario starts from
its actual input, drives the production consumer, and records assertion locations,
exact focused command, observed RED/GREEN and limitations in place. Existing
uncommitted work may already implement pieces: assess it against the design and
report its real history rather than inventing RED or treating it as accepted.
TASK-006A's TDD waiver does not transfer. No runtime evidence is claimed here.

1. **Captured output is discoverable.** Basis: REQ-023/AC-016 and REQ-005/006; design Existing
   retention to existing completed read. Complete actual work whose ordinary
   captured values include scalar/array/null/false/zero and fanout values, with
   no report publication. Open it through the real details loader and shared
   inspector. Values are visible separately from publications with correct result/
   step identity; selecting another invocation does not misattribute the aggregate.
   Tier: real-server/client plus portable loader/component proof. First failure:
   ordinary output is omitted from completed details presentation.
   **Evidence:** PASS. Commit 91979b0e9. Captured `null` step outputs were
   decoded as absent (`StepResult.output`, `Option<Value>`); fixed in wyrd-spec
   with unit test `verification::execution::tests::a_captured_null_output_is_not_a_missing_output`
   (RED `left: None, right: Some(Null)`, then GREEN; wyrd-spec 817/817). Real-server
   UI test `ui-library.integration.test.ts` "a completed execution shows each
   step's captured value apart from publications, through every host" (Node and
   MCP executors): 0/false/null/list/fanout values in details and each step's
   "Final step output"; the fanout item 1 invocation keeps its producer while the
   aggregate stays `[2,4]`; no publication shown. Rendering preceded its test (TDD gap).

2. **The PR opens its exact readable review.** Basis: REQ-025/AC-018 and REQ-002/004/005/012;
   design Reader journey. From actual accepted multi-member/current/historical
   PR sets, use the report entry to open the same execution page with its ordinary
   report selected and details loaded on demand. Read summary/coverage/limitations,
   expand findings, inspect all source/evidence/remediation and unapplied changes,
   open raw JSON, follow authored stages and return to the finding and pinned PR.
   Copy/reload links and test an unknown finding without silently substituting
   another. Preserve independent member verdicts and exact source/result identity.
   Tier: production BFF/browser over real records and portable-host integration.
   First failure: the connected report/findings experience is missing.
   **Evidence:** PASS. Production browser over a real server and Postgres:
   `ui-pages.integration.test.ts` "a person follows a pull request into its code
   review report…" admits PR 7 of `acme/web` through the GitHub App mock serving
   its exact source (`serveRepository`), runs the real extraction and review step,
   then opens the PR, follows its review-set member, selects the report and reads
   summary, severity counts and incomplete coverage. It opens F-1 with its located
   head line, evidence, TypeScript label, unapplied suggestion beside the retained
   current line and inline GitHub placement, reads F-2 without a location, opens
   the raw value, follows the producer step and Back to finding, reloads, copies the
   link, gets an unknown F-9 with nothing opened in its place, and returns to the
   pinned set. Multi-member and historical sets are walked in the same browser by
   "a pinned earlier review set member keeps its recorded GitHub delivery…".
   Server: `pg_github_delivery` (15/15 PASS); component: `ui-library.test.ts`.

3. **Selection, evidence and unavailable states are authoritative.** Basis:
   REQ-024/AC-017 and REQ-005/006/009/014/021; design Authoritative review inspection. Drive the
   actual completed-details reader with accepted unique/no/invalid/ambiguous
   reports, consumed envelopes, declared fanout, final repeats and excluded failed/
   discarded/earlier attempts. Verify shared source placement for commits/sides/
   renames/context offsets and unavailable/invalid anchors. Include clean versus
   incomplete zero-findings reviews, missing captured values and unreadable internal
   definition metadata. Capture-specific wording needs a retained reason; otherwise
   report unavailable captured content without inferring authorship. Generic facts
   remain readable; no provider IO, rerun or changed verdict occurs. Tier: existing
   pure selector/source tests plus real-server details and connected UI journeys
   across shipped consumers. First failure: no authoritative UI inspection projection.
   **Evidence:** PASS at server and component tier. wyrd-spec report selector units
   (5/5); `pg_github_delivery::each_execution_selects_its_report_from_its_accepted_final_outputs`
   (no report, two envelopes, consumed envelope, fanout, malformed, final repeat,
   discarded speculation) and `a_code_review_report_becomes_one_check_and_one_comment_review`
   (commit mismatch, out-of-range and unknown-path anchors; retained source pointer);
   `ui-library.test.ts` "each review inspection state the server returns reads as
   itself" and "a code review report reads as findings with retained excerpts".
   Not separately run: rename/context-offset placement in a browser.

4. **Review content and delivery remain distinct.** Basis: REQ-025/AC-018 and REQ-009/021; design
   Comments and delivery. Open retained reviews with delivery pending/delivered/
   failed/skipped, including historical work after scheduling cleanup. Report
   content remains available. Inline/suggestion eligibility and summary-only/
   rejected anchors reflect server facts, not claimed GitHub receipts. Inspection
   neither posts a comment nor changes delivery or verdict. Tier: existing delivery/
   retention server journeys plus actual browser presentation. Existing delivery
   behavior requires regression proof, not duplicate delivery implementation.
   **Evidence:** PASS. `pg_github_delivery` delivery journeys (pending, delivered,
   permanent refusal, lost answer, removed access, waiting, cancelled, and
   `a_delivered_execution_reads_the_same_after_queue_cleanup`), 15/15; the main
   journey asserts feedback and inspection never re-deliver the review or change
   the outcome. Browser (commit ab31793d1): report content and the GitHub placement
   line render for a completed execution, and its verdict is unchanged after feedback.

5. **Feedback works on the real finding.** Basis: REQ-027/AC-020 and REQ-014; agreed structured-feedback contract. User and Service principals save,
   reload and revise their own assessment through real server/storage; authorized
   readers see attributed feedback for that exact finding. Exercise required choice,
   optional note/bounds and failed-save recovery. An identical saved value,
   including a stale-identical retry, returns the current receipt with no write
   or revision increment. A stale differing value conflicts without overwriting
   newer feedback; readback allows the UI to offer an informed correction.
   Read-only users read but cannot write; parent-read plus executions:write permits
   only one's own assessment. Another author/admin cannot overwrite it. Exercise
   it over HTTP and the portable/host UI flow. No report, verdict or delivery
   mutation occurs. Tier: real Postgres/server journey plus production browser. First failure: durable feedback and controls are absent.
   **Evidence:** PASS. HTTP: `pg_github_delivery::a_code_review_report_becomes_one_check_and_one_comment_review`
   (user save, identical replay, conflict without revision, revise, stale conflict,
   unknown finding, editor read-only). Browser (commit ab31793d1): required choice, save, reload, revise,
   stale-page conflict leaves the newer value, viewer's save refused and nothing
   stored, unknown finding opens nothing, verdict unchanged. Run twice, both PASS.
   Ruling needed: a viewer sees the form until the server refuses the save.

6. **Retained reads and feedback preserve access boundaries.** Basis: REQ-024/027, AC-017/020 and REQ-003/005/014/021. Reopen actual review/report/
   feedback after queue cleanup and author deactivation. A Repository-authorized
   reader without definition/configuration grants can inspect it. Compare another
   Repository sharing the Verifier, foreign tenant, missing parent access, invalid
   target and same finding ID in another execution. Exercise forced RLS and current
   permissions through real reads/writes; metadata/counts/source/feedback do not
   leak. Unavailable evidence is not an empty success or authority to create new
   feedback. Tier: managed-Postgres server journey.
   **Evidence:** PASS over HTTP (commit 017e2e3b2):
   `pg_github_delivery::feedback_keeps_its_boundaries`, called from the main
   delivery journey. Covers queue cleanup and author revocation, a
   Repository-only reader (reads, cannot save), and Verifier-only,
   other-Repository-family and foreign-tenant readers (`EXECUTION_NOT_FOUND` on
   read and save). Empty targets are refused, the same finding ID on another
   execution is not found, and no refusal changes the feedback. Mutation check:
   removing the save authorization fails the journey.

7. **Production UI matches the agreed design.** Basis: REQ-026/AC-019 and REQ-004/006/014, AC-009;
   design/mock and agreed severity/highlighting decisions. Capture actual PR and
   report/finding/evidence/suggestion/feedback screens beside the mock at matching
   narrow/wide widths in light and dark. Inspect four distinct uniform severity
   badges, actual contrast, light code fields, language-specific escaped tokens,
   faithful text/lines, plaintext fallback, keyboard/focus and bounded scrolling.
   List any remaining mock differences for maintainer disposition. Tier: brand/
   component checks plus real browser screenshots and visual inspection. A screenshot
   of a mock, gallery or inert fixture does not establish production completion.
   **Evidence:** PASS after maintainer rulings. Production captures at
   1440/390 in light and dark from the PR journey (`execution-report-pull-request`)
   and the feedback journey (`execution-report-feedback-saved`, `-viewer`), beside
   the mock's `report-findings` captures from `selfcheck.mjs --shots`. Matching:
   four uniform severity badges, light code surfaces, TypeScript-labelled excerpts
   with escaped tokens and exact line numbers, located/evidence excerpts with their
   retained pointers, the collapsed unapplied suggestion with current and replacement
   lines, the GitHub placement field, raw value and feedback form. Fixed: the
   limitations list used the page's larger body size instead of the mock's 13px.
   Differences for ruling:
   (a) summary counts are inline badges, the mock uses a boxed count grid;
   (b) the feedback block sits flush with the finding border, the mock indents it;
   (c) a directly run completed step shows "not run" (direct runs record no
   invocations);
   (d) the mock's Reviewed source and GitHub delivery side cards are absent; the
   pull request, head and delivery show in the execution header instead;
   (e) the mock's per-finding "How the pipeline reached it" trail and "N candidates
   not in the report" section are absent; the analysis is reached through the graph
   and producer step, as this task's ownership table assigns;
   (f) anchors carry no "changed line"/"context" role chip;
   (g) at 390px the graph's edge label runs past the graph panel's right edge.
   Rulings and outcome: (a) fixed, the counts are the mock's boxed grid (`.metrics`
   and `.metric` match the mock's CSS); (b) fixed, the feedback block sits in a
   finding field with the other fields' indent (a child component's root is outside
   the report's scoped `.finding > :not(summary)` margin); (c) fixed, a settled step
   with no recorded invocation reads `not recorded`, not `not run`, because the
   compact status cannot tell a direct run's step that ran from one that never did
   (`ui-library.test.ts` updated); (d) and (e) accepted as differences; (f) fixed,
   `AnchorSource::Retained` carries `changed`, whether the anchor lies in a
   head-side diff hunk, from the same placement delivery uses, and each excerpt shows
   `changed line` or `context` (`presentation::tests` asserts true for the inline
   location and suggestion and false for context and base-side anchors; the unit and
   browser report tests assert both chips); (g) not reproduced: the graph clips its
   content (`overflow: clip`), and the dev:full review execution at 390px paints
   nothing outside the graph panel with no horizontal page scroll, so nothing was
   changed. Captured again on the dev:full execution at 1440px: boxed counts and the
   indented feedback block.

8. **Canonical stages demonstrate the delivered UI.** Basis: REQ-028/AC-021 and REQ-017/AC-011;
   design Canonical authored example. Extend the shipped and canonical review with
   one extraction/context, eight find-only sweeps, independent critic, distinct-
   support consensus and one final ordinary report. Execute through real engine/
   extraction with controlled providers, retaining accepted/rejected reasoning.
   Observe actual stage outputs and invocations; cover fewer/exactly three distinct
   supporters, duplicate/invalid references, complete candidate accounting,
   clean/high findings and incomplete coverage under authored policy. Keep the
   canonical delivered revision and actual dev pin consistent. Tier: existing
   server/extraction/delivery and canonical app journeys. YAML formatting is not
   proof of execution. This supplies representative records, not a new engine.
   **Evidence:** PASS. `pg_github_delivery::the_review_example_requires_three_sweeps_to_publish_a_finding`,
   `the_review_example_fails_on_a_high_finding_and_comments_its_fix`, and
   `the_review_example_cites_the_pinned_pull_request_it_passes` (PASS): real engine
   and extraction with controlled providers, eight sweeps, critic, two versus
   three distinct supporters, clean, high and incomplete reports.
   `the_review_example_refuses_a_critic_that_misaccounts_candidates` (PASS): a
   duplicate reference, an unknown reference, an unaccounted candidate and a
   representative outside its support each fail the consensus step with its
   reason, leave the verdict inconclusive (Check `action_required`) and publish no
   finding. `the_review_example_keeps_accepted_findings_that_share_an_id` (PASS):
   two accepted findings with one ID both reach the report, the later renamed
   `F-1-s0i1`, instead of the consensus discarding the review. Pin: `wyrd-example-py`
   main is `a0763ff`, and `scripts/dev/example-app.sh` pins it; `review/code-review.yaml`,
   `reviewer.yaml` and `critic.yaml` at that commit are byte-identical (`cmp`) to
   `examples/review-a-pull-request/{verifier,reviewer,critic}.yaml`. Scenario 9's
   `dev:full` run executes that pinned pipeline for real: `pr`, eight `sweeps`
   items, `critic`, `consensus` and `report` all succeed and the report reads in
   the production UI.

9. **Maintainer can inspect implementation through dev:full.** Basis: REQ-029/AC-022 and AC-009. Start normal mise run dev:full
   without external GitHub/model credentials. It automatically executes the local
   canonical PR review and prints exact PR/report links; Repositories and Verify
   reach the same records. Using the existing development login, inspect the
   implemented journey and save/reload feedback through the actual backend.
   Only GitHub integration and the LLM provider are mocked; Wyrd server/UI/SDK,
   execution, authentication, Postgres/Bifrost and feedback are real, on the same
   stack as the other workload. No separate test server, fixture executor, fake
   inserted result or new signup substitutes. Failures stay visible. Tier:
   development startup and actual production browser/backend walkthrough. This is
   one inspection/verification scenario, not TASK-008's primary outcome.
   **Evidence:** PASS. Without `WYRD_GITHUB_APP_ID`, `dev:full` starts the local
   GitHub App `target/debug/dev-github` (`wyrd-testing`'s `GithubAppMock` on
   `127.0.0.1:8090`). It serves `bohmian-ai/wyrd-example-py` from the pinned
   checkout through git, with pull request #1 from `a0763ff` into its parent
   `3222cf1`, and writes the server's `WYRD_GITHUB_*` settings before the server
   starts. Once the server is ready it connects tenant `dev` through the App's
   install page with the dev admin key. `review_repository.py --review 1` then
   declares the Repository through the SDK, requests the review with
   `GithubConnection.review_pull_request`, waits for the verdict and prints the
   links. MockServer's existing `[wyrd-demo-fail]` sweep and critic expectations
   answer the model. Run with `mise.local.toml` ignored (no GitHub credentials):
   `review       pull request #1 admitted: …/repositories/wyrd-example-py/pulls/1?set=…`
   and `review       #1 failed; report …/verify/executions/<id>?node=report`.
   The steps are `pr`, `sweeps` (8 items), `critic`, `consensus` and `report`, all
   succeeded; the verdict is failed with "The review found critical or high
   issues."; GitHub delivery shows delivered. The first run surfaced a real
   failure, kept visible: the mock sent local-offset commit dates, extraction
   refused them, and the verdict was inconclusive with that reason on `pr`. The
   mock now writes UTC as GitHub does. Production browser (Playwright, signed in
   as development / development-local): Repositories and Verify list
   `wyrd-example-py`; the printed pull request link lists one review-set member
   whose link opens the same execution as the printed report link; the report
   shows the scripted summary, 1 high finding and complete coverage. Feedback
   `Correct` with a note is saved and, after reload, reads `Correct · revision 1`
   with its note. The scripted finding has no location, so this run does not
   exercise inline placement (scenario 2 does).

10. **Preserve live acceptance and honest closeout.** Basis: existing AC-009/011
    and TASK-004A's live developer scenario. Record actual GitHub App/installation/
    relay and production-browser passing/failing PR/delivery proof separately from
    scenario 9, including the new report reader. Missing prerequisites remain
    NOT RUN. Completion claims must identify remaining live/integrated obligations;
    passing local examples, narrow tests or earlier task reviews do not certify
    the whole verification UI. Tier: carried-over live user journey.
    **Evidence:** NOT RUN; existing live requirement remains open.

## Test owners, verification and handoff

Use existing owners before adding fixtures or runners: wyrd-spec report selector
unit tests; server `tests/integration/pg_github_delivery.rs` and verification
inspection tests; production UI `ui-library.test.ts`, `ui-pages.test.ts`,
`ui-library.integration.test.ts` and `ui-pages.integration.test.ts`. Do not
duplicate PR UI journeys in SDK, CLI or MCP tests. The uncommitted code-review browser scaffold is candidate
work to assess, not accepted proof. Do not restore main's removed dev-harness
integration suite or adopt the standalone dev:review test server as dev:full.

Existing exact regressions referenced for reuse (not execution claims):

```sh
mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E 'test(=verification::report::tests::selection_counts_each_retained_final_output)'
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration -E "test(=pg_github_delivery::the_review_example_cites_the_pinned_pull_request_it_passes) | test(=pg_github_delivery::the_review_example_fails_on_a_high_finding_and_comments_its_fix) | test(=pg_github_delivery::the_review_example_requires_three_sweeps_to_publish_a_finding)"'
```

Read TESTING.md and owning mise task bodies before execution. Register actual new
selectors before their RED runs; use managed Postgres and required client/UI setup
rather than ad hoc credentials. Run focused tests for changed behavior, relevant
format/lint/type lanes, `mise run ui:check`, production UI build and generator/
catalog checks, `mise run codegen:check`, applicable SQL migration/RLS/schema proof,
`mise run check:deps`, `mise run check:tenant-isolation` and example checks.
Full shipped-surface aggregates belong to integrated change review; add no benchmark
or broad gate merely for planning. Use the existing scenario entries for evidence.

Preserve all unrelated working changes. Adopt useful uncommitted report rendering,
example/provider work only after checking its behavior against this task/design.
Private component/field names, validator factoring and test layout remain owned by
implementation. A required public/persisted or authority change beyond the agreed
inspection/feedback scope returns to specification rather than expanding this task.
External canonical example publishing/pin delivery requires a concrete available
revision; this planning request authorizes no commit/push. No implementation or
whole-UI acceptance is claimed by task authoring or comprehension review.

Contract status: approved spec revision 13 and synchronized authorities govern
this task. All product decisions, including idempotent feedback saves and stale
edit handling, are settled. Status ready means implementation can proceed under
this contract; it does not claim implementation or acceptance evidence.

Authoring verification: independent comprehension found no remaining explanation
gap or contradictory gate in the revised spec, task and owning architecture.
Document links, obligation mappings and git diff --check pass. Runtime evidence
remains NOT RUN in the scenario entries; approval is not implementation acceptance.
