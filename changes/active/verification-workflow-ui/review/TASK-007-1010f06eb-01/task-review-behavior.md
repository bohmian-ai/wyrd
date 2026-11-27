# TASK-007 independent behavior review

## Subject and authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verification-workflow-ui-resume`.
- Base: `5eb3241d60e230637f3d8686a505cc2ffcb1b785`.
- Candidate: `1010f06eb123cf1f7ff13459c17200461f58bfc4`; HEAD remained that identity during inspection.
- Original task: `changes/active/verification-workflow-ui/tasks/TASK-007-delivery-status.md`, as committed in the candidate.
- Approved contract: revision 8, preserved at candidate `spec-revisions/revision-8.md`; `05fc05138a` also has approved revision 8. Candidate revision 9 (`71355c1048`) adds TASK-006A without replacing TASK-007's delivery requirements.
- Read root AGENTS, spec-driven-development, maintainer style, agent-docs index, TESTING, wyrd-ui skill and testing reference, assigned spec sections, resume-005-007 design, and relevant delivery architecture. No nested server/UI AGENTS and no root `.codegraph/` exist.

The supplied range changes two integration tests and evidence only. This review follows the existing delivery component, loader and host routes consumed by those tests rather than treating the three-file diff as the entire task implementation. Backend retained authority, canonical records, and provider outcome selection are separately assigned to the domain reviewer; this report does not substitute for that specialist.

## Navigation map

`VerificationControl::get_execution` provides the execution state → `loadExecution` (`packages/ui/src/lib/execution.ts:193`) performs one status read and returns immediately on refusal → shared `VerificationExecution.svelte` presents independent status/verdict/delivery → Node/MCP executors, example `/view/load`, built `ui://wyrd/view`, and production BFF route consume that same loader/component. `ReviewSets` / `loadReviewSets` supplies exact selected generation and member IDs; execution `pull_request.open` carries the recorded generation back to its PR.

Relevant assertions: component `ui-library.test.ts:4168`; existing actual provider tests `ui-library.integration.test.ts:2850,2944`; newly added host/history test `:3056`; production browser `ui-pages.integration.test.ts:3107` (task evidence uses working-tree line 3125 because unrelated preceding hunks are unstaged).

## Coverage assessment

| Assigned promise | Source and assertions | Assessment |
|---|---|---|
| REQ-002 / AC-007 / AC-014 exact execution and pinned PR history | Shared component `:353` includes `generation`; host test asserts current differs from selected earlier generation and compares status/context/result/delivery to pre-cleanup values on two reads. Browser opens PR → earlier set → member, changes head while open, refreshes/reloads/copies exact member URL, returns by Back and keyboard to pinned generation among three sets. | PASS for UI behavior, subject to domain proof of retained producer. |
| REQ-005/006/009 delivery independent of judgment/output handling | Component `:361–377` reads only `status.github_delivery`; `:378` resumes ordinary facts; publications remain in the same existing inspector. Component test covers delivered, failed, skipped, pending, denied definition, unchanged status/verdict, no section for non-PR work. Actual provider test `:3039–3053` compares exact selected result and confirms unchanged execution/result counts and provider request log. | PASS for affected presentation/consumer scope. |
| REQ-009 failed status reads never become provider outcomes | `loadExecution:196–197` returns status refusal before any dependent reads. Component test `:4233–4236` and production browser fault proxy (503 visibility and 500 internal) assert exact code and no delivery state; recovery reload returns actual pending. | PASS. |
| REQ-014 / AC-008 supported hosts and credentials | Host test `:3056` uses actual Node/MCP reads; example server route answers selected set/member and does not return its API key; built artifact runs through AppBridge answered by real MCP as scoped reader, asserting selected set/pending delivery and read-only tool names. Browser uses production build/BFF and cookie session with scoped principal. | PASS for affected read parity; no new write workflow. |
| REQ-020/021 and retained authorization UI consumption | Tests remove actual terminal scheduling row, flush retained records, read old member, distinguish current/selected generation. Unauthorized Node and browser reads match unknown execution and absent set; no delivery/source fields. | PASS for consumer proof; backend enforcement/visibility coverage belongs to domain report. |
| AC-009 visual and interaction evidence | Browser captures both modes at 1440 and 390; helper asserts document has no horizontal overflow. Keyboard Enter and touch context exercise selected member and pinned return. Mock source `ExecPage.svelte` and supplied `exec-pr-light.png` have no delivery presentation. Supplied production `repositories-execution-pinned-delivery-light-390.png` inspected directly. Task explicitly lists all remaining differences. | UNRESOLVED: required maintainer visual rulings are absent. Reviewers cannot manufacture those approvals. |

## Screenshot questions

1. A delivery fact is required by REQ-009, despite its absence in the mock. Its implementation is therefore behaviorally justified; visual placement remains an explicit maintainer ruling under wyrd-ui.
2. The mobile screenshot visibly places the red `pull_request_superseded` execution error immediately beneath delivery `pending`, without a label naming it as the execution's error. Source `VerificationExecution.svelte:382–384` confirms it is `status.error`, outside the delivery `<dd>`. The wire data is correctly separated. This is a concrete presentation question for the maintainer: labeling it “Execution error” or grouping it with execution status would disambiguate it. I do not convert a possible reader inference into a new server requirement.
3. Delivery reason/anchor wording is an exhaustive text mapping of typed reason enums (`:49–63`), rendered as escaped text (`:367–371`); it does not emit raw provider errors or markup. The mock does not supply those words. Exact wording remains a visual/content ruling.
4. The component explicitly overrides the shared pending mark's ordinary “queued” word with “pending” (`:366`). This is correct for REQ-009. Whether the backend may remain pending indefinitely until a record exists is a domain-authority question, not permission for the UI to infer skipped or failed.
5. Neither approved PR member table nor implementation includes delivery. The task introduces no delivery list hydration or member-table column. Keeping it in exact execution inspection preserves the approved scope.
6. Header composition, sample set-ID spelling and unreadable-Verifier fallback belong to TASK-002/005. Sample IDs are explicitly illustrative in the spec. Do not expand this task to redesign those owners.
7. Earlier in-progress refusal followed by terminal delivered is an outcome-selection question assigned to domain review. The UI displays the returned canonical projection; no attempt-history UI is authorized here.

## Proposed finding for independent validation

**B-001 — VIOLATION: task identifiers remain in TASK-007's test source.**

- Authority: root AGENTS Code (“Never cite plans, tasks, or agents in code”), and TESTING.md:310–312 (“A test must not name a plan … Describe the behavior”).
- Location: `ui-library.integration.test.ts:2850,2944,3056` test names; related task-specific idempotency fixture values at `:2980,2987,2994,2998,3067,3069`.
- Trigger/consequence: executing or maintaining these long-lived tests continues to surface `TASK-007`, an active-packet identifier that disappears at completion, although the names already contain complete behavioral descriptions. This directly violates explicit repository test-authoring policy; this is not a request to shorten or restyle the tests.
- Smallest correction: remove the task prefix from these task-owned tests and use behavior-based fixed idempotency keys. Update focused selectors in the task evidence if they select the removed prefix; preserve all assertions and unrelated test hunks. No production change is justified by this finding.
- Classification confidence: source-proven explicit rule violation; validator should assess materiality and avoid creating a style-only remediation round. This proposal does not by itself challenge runtime correctness.

No other blocking implementation defect was established in my assigned UI behavior boundary. In particular, the absence of first-run RED for an already implemented consumer does not justify manufacturing production changes.

## Evidence and process limits

Recorded GREEN runs in the immutable task are evidence, not fresh executions by this reviewer. I inspected their actual assertions and dependency boundary. No new runtime qualification was run: the shared tree contains unrelated unstaged sources/tests, and the caller reports mise fails before executing commands because its orca shim is invalid. The recorded browser run was conducted with unrelated unstaged hunks present; inspected hunks concern Verify WHERE UI rather than the PR/execution path, but no pristine candidate execution is claimed. Retain this limit in the verdict rather than silently claiming a clean rerun.

TDD is separate: scenario 1's backend projection and scenario 3's rendering have recorded behavioral RED before their fixes. Scenarios 2, 4, and 5 add connected regression proof after those implementations and lack historical behavioral RED; the recorded wrong test assumptions and later mutations do not supply it. The assertion-strength mutation of the pinned return link is useful proof, not test-first history. Revision 9's waiver is explicitly TASK-006A-only and does not waive TASK-007. Preserve this process history; do not require retroactive RED or gratuitous production churn.

No performance benchmark is authorized or needed for the test-only supplied range; no new hot-path wait is introduced by these tests. Backend retained-read wait scope belongs to the separately assigned domain review.

## Recommendation

Behavioral UI consumer coverage is credible and source-backed. AC-009 is not complete until the maintainer rules on the enumerated differences. Obtain domain review and independent validation of B-001 before the final verdict. Review does not implement, commit, or grant visual approval.
