# TASK-007 verdict: FIX_REQUIRED

Behavioral implementation and recorded proof support acceptance. **The maintainer has approved the AC-009 disposition, requiring an “Execution error” label/grouping before completion.** The visual approval blocker is resolved; this bounded presentation correction remains outstanding. It is maintainer direction, not an independently discovered defect. No stable finding IDs are retained. The follow-up is [TASK-007-R1-label-execution-error.md](TASK-007-R1-label-execution-error.md).

## Immutable subject and authority

- Repository: `/home/thorrester/Documents/GitHub/wyrd-worktrees/verification-workflow-ui-resume`.
- Base: `5eb3241d60e230637f3d8686a505cc2ffcb1b785`.
- Candidate: `1010f06eb123cf1f7ff13459c17200461f58bfc4`; HEAD was rechecked unchanged after independent validation.
- Original task: `changes/active/verification-workflow-ui/tasks/TASK-007-delivery-status.md` at the candidate.
- Approved assignment: SPEC-verification-workflow-ui revision 8, approved at `05fc05138`, also preserved in `spec-revisions/revision-8.md`. Candidate revision 9 adds the separate TASK-006A contract and preserves TASK-007's assigned requirements. Its TDD waiver applies only to TASK-006A.
- Governing authority: root AGENTS; `changes/spec-driven-development.md`; `agent_docs/maintainer-style.md`; `TESTING.md`; `architecture/wyrd-design.md` delivery/retained execution contracts; `architecture/bifrost-design.md` retained revision/event records; `architecture/wyrd-security-posture.md` trusted parent and current authority; `wyrd-ui/SKILL.md`; finalized `design/resume-005-007.md` and approved mock source.

The supplied four-commit range adds tests and evidence. Acceptance also covers the underlying TASK-007 implementation already present at the base. This is a first task review; no prior TASK-007 verdict or remediation closure is carried forward.

## Independent review assignments

- `behavior_rev`: complete assigned requirement/scenario and UI/host/browser/evidence review; [behavior report](task-review-behavior.md).
- `domain_rev`: retained status and delivery lifecycle, Repository/tenant authority, visibility failures and current-state provider outcomes; [domain report](task-review-domain.md).
- Fresh `ponytail_rev`: independently validates both reports, coverage, specialist applicability and proposed findings; [validation report](findings-validation.md).

No additional repository/abstraction/recovery specialist was needed: the primary owns remaining rules and UI failure paths, while the domain specialist covers the material persistent-data/security/lifecycle boundary. The supplied range introduces no new service topology or substantial abstraction. All selected reports were obtained. The orchestrator reconciles their results without substituting its own discovery or validation. Navigation and workspace boundaries are recorded in [review context](review-context.md).

## Reconciled acceptance matrix

| Existing requirement / task scenario | Implementation and proof | Result |
|---|---|---|
| REQ-002/005/006/009/020/021; AC-002/005/007/014; scenario 1 | Existing retained inspection/input owners restore exact PR context and accepted result after queue removal. `pg_github_delivery.rs::after_queue_cleanup` and its delivered/failed/skipped callers compare state/context/result/delivery and assert no new queue/provider work. `pg_github_pull_requests.rs:875` checks ten cancelled never-checkpointed members. Recorded behavioral RED and GREEN are in the immutable task. | PASS |
| REQ-005/009/014/020/021; AC-007/008/014; scenario 2 | Trusted retained parent is authorized before projection; minimal Repository role succeeds without Verifier/GitHub configuration access. Verifier-only/foreign readers stay hidden; direct grant revocation is tested within authority propagation. Real Rust/Python/TypeScript/MCP selectors and ordinary non-PR regressions are recorded in the task. | PASS |
| REQ-005/006/009/014; AC-002/005/008; scenario 3 | `VerificationExecution.svelte:361` displays returned delivery independently; non-PR has no section. Component `ui-library.test.ts:4168` checks all four states, recorded reasons/problems, refused definition and status failure. Actual retained records flow through Node/MCP. | PASS |
| REQ-002/006/009/014; AC-005/007/008; scenario 4 | Actual refusal/lost-answer recovery/supersession records are compared through Node/MCP at `ui-library.integration.test.ts:2944`, preserving judgments and provider request counts. Access-removed producer is covered by the server test and shared skipped consumer branch; its absence from a dedicated UI-host drive is explicitly disclosed and does not leave a distinct branch unproved. | PASS |
| REQ-002/009/014/021; AC-005/007/008/014; scenario 5 | New host case at `ui-library.integration.test.ts:3056` uses real Node/MCP, custom example and built artifact. Browser case at committed `ui-pages.integration.test.ts:3107` exercises earlier set/member, changed head, refresh/reload/copied URL/Back, keyboard/touch, scoped refusal, exact 503/500 codes and no fabricated delivery. Captures cover both modes at 1440/390 and overflow assertions. | PASS |
| AC-009; scenario 5 visual comparison | Maintainer approves the delivery fact, existing reason/anchor wording, pending state and no member-table delivery column; requires explicit execution-error labeling/grouping. Other reported differences stay with TASK-002/005. Required label/grouping is not yet implemented or verified. | FAIL — approved presentation correction outstanding |

Detailed source checks and disposition of the sole proposed finding appear once in `findings-validation.md`. No validated blocking finding remains. The only required source change comes from the maintainer's subsequent AC-009 ruling. No historical RED recreation is required.

## Screenshot and provider dispositions for the maintainer

The maintainer subsequently answered the review's exact disposition question with “Approve recommended disposition.” That question accepted the delivery fact, reason/anchor wording, pending state and no delivery column; required an “Execution error” label/grouping; and left TASK-002/005 differences with their owners. This records those approvals without expanding the selected correction.

1. **Delivery fact:** approved as captured. REQ-009 requires it although the mock lacks it.
2. **Cancelled execution error:** explicit “Execution error” labeling/grouping is required. It is correctly sourced outside the delivery field but visually follows pending on mobile. This is a bounded presentation decision, not a reason to change delivery or cancellation semantics.
3. **Reason and anchor words:** existing wording approved by the selected disposition. Fixed typed mappings are sanitized and escaped. The later suggestion to say “superseded or closed” is not added to the required follow-up: the quoted approval question explicitly accepted the existing reason/anchor wording.
4. **Pending:** approved as captured, never `queued`. It means no outcome recorded for the selected current state; no timeout or eventual attempt is promised. A never-attempted cancelled member can remain pending indefinitely. Do not infer a skipped outcome in the UI.
5. **PR member table:** keep delivery out. The approved mock does so and the finalized design excludes per-member status hydration to render lists. Delivery belongs to the exact execution inspection in this task.
6. **Other owners:** header composition, sample set-ID formatting and unavailable Verifier naming remain with TASK-002/005. Sample IDs are illustrative. These reported differences do not expand TASK-007.
7. **Earlier refused Check followed by delivered:** intended for the current-state projection. Architecture retains one outcome per accepted revision, plus cancellation, and the reader selects the exact revision/event. A later terminal success changes the displayed outcome; it does not delete the earlier retained refusal. A delivery-history UI is not required.

The original verdict was BLOCKED while the asynchronous approval was pending. This administrative update records the subsequent explicit approval, with HEAD still at the reviewed candidate. Discovery and validation reports remain unchanged as the independent review history. The required label/grouping correction is recorded as maintainer direction, not relabeled as an independently discovered finding. Unaffected review coverage carries forward; implementation has not started.

## Verification and TDD history

No fresh runtime execution is claimed. Reviewers inspected actual committed assertions and real dependency boundaries against the task's recorded commands/results, including reported `ui:check` with 121 tests and zero type errors. The review-time `mise exec` attempt failed before execution with `orca-linux.AppImage is not a valid shim`. The caller's browser run included unrelated unstaged hunks; that disclosed run is not represented as a pristine candidate rerun. The unrelated working tree was neither modified nor accepted as candidate source.

Behavioral verification and TDD compliance are separate. Retained projection and rendering have recorded pre-fix behavioral RED. Later consumer/regression tests were added after implementation and were initially GREEN; fixture/setup failures and later mutations do not establish historical RED. Preserve those chronology limitations and any TASK-007 test-first process violation. The TASK-006A-only waiver does not apply here. Do not demand retroactive RED or gratuitous production changes.

No new production hot-path waits are added by the supplied test/evidence delta. The bounded retained inspection reads and existing asynchronous provider owner were covered by the domain review. No benchmark or broad aggregate is authorized or required for this task review.

Review does not implement, stage, commit, merge, push or deploy. The completion gate remains unpassed until the required execution-error presentation correction is implemented and verified.
