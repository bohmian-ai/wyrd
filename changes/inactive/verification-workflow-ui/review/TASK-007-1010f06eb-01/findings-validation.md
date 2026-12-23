# TASK-007 independent findings validation

## Immutable subject and independence

Validated base `5eb3241d60e230637f3d8686a505cc2ffcb1b785` and candidate `1010f06eb123cf1f7ff13459c17200461f58bfc4`. HEAD remained the candidate during validation. Read the independent behavior/domain reports, original candidate task, assigned revision-8 contract, preserved revision-8 specification, revision-9 delta, governing UI/review instructions, relevant architecture and candidate source. Dirty workspace sources were not substituted for the committed candidate. Only this report was written.

The revision-9 delta adds REQ-022/AC-015 and TASK-006A; it preserves the delivery and retained-inspection promises assigned to TASK-007. Its TDD waiver is expressly limited to TASK-006A.

## Proposed findings

**B-001: REJECTED as a blocking acceptance finding.** Candidate `ui-library.integration.test.ts:3056` adds a `TASK-007:` prefix and task-derived fixed idempotency keys; earlier task-owned tests have similar prefixes. Root AGENTS and TESTING do direct authors to avoid task references. However, the tests already describe the complete observable behavior, and the proposed finding establishes no execution, assertion, ownership, hidden-document dependency or mandatory executable-gate failure. Its correction is solely naming cleanup. The task-review instruction explicitly excludes subjective/style-only rounds and requires a concrete material consequence for retained blockers. A naming-only remediation round is not justified here. This rejection does not claim the prefixes comply with the authoring guidance. It creates no remediation task, optional work item or stable finding ID.

The domain reviewer proposes no blocking finding. Independent source checks found no basis to promote the screenshot concerns to an unreported durable-behavior defect. **Retained blocking findings: none.**

## Coverage and proof validation

| Existing obligations | Independent cross-check | Reconciliation |
|---|---|---|
| REQ-002/020/021, AC-007/014: exact retained association after cleanup | `get_execution` restores PR context from the retained input only after `retained` resolves and authorizes the trusted parent; it selects recorded result identity. `after_queue_cleanup` compares status/context/result/delivery and checks no new queue row/provider call. New host and browser tests select the earlier generation, change head, and reopen that exact member. | PASS. |
| REQ-005/009/020/021, AC-005/007/014: authority and visibility | `inspection.rs:535` opens the tenant connection, resolves queue/accepted/direct/retained parent and turns parent-read denial into execution-not-found. `service.rs:318–332` refuses a missing required queue-free input record rather than fabricating context. Reported real-server assertions cover minimal Repository scope, Verifier-only/foreign refusal, and direct grant revocation; browser test compares hidden and unknown executions. | PASS within recorded execution limits. |
| REQ-005/006/009, AC-002/005: independent delivery and verdict | `VerificationExecution.svelte:361–377` renders only the returned delivery field; it does not alter verdict or choose a primary retained output. Existing component and actual-provider tests cover pending/delivered/skipped/failed, reason/problems, absent non-PR delivery and unchanged result identity/provider requests. | PASS. |
| REQ-009/014, AC-005/008: honest read failures and supported hosts | New browser proxy returns exact 503 visibility and 500 problem codes; assertions demand no delivery or failed/queued provider state and verify recovery. Host test reaches real Node/MCP, example load route and built MCP artifact. Built artifact permits only actual read tools and uses a scoped principal. | PASS. |
| REQ-002/014, AC-007/008/014: pinned URL/interaction behavior | Browser assertions cover refresh, reload, exact copied URL in a new page, browser Back, keyboard member/PR navigation, touch at 390px and horizontal-overflow limits. Host assertions distinguish current from pinned selected generation and compare repeat reads. | PASS. |
| AC-009: approved visual differences | Inspected the supplied mobile cancelled capture and mock execution capture, candidate component, and the task's enumerated differences. Captures and the interaction assertions exist, but no maintainer approval of the enumerated differences is recorded. | UNRESOLVED pending maintainer ruling. |

Separate security/data/lifecycle expertise was necessary and supplied by the domain reviewer. The primary covers remaining rules, presentation, hosts and browser failures. A further broad repository, abstraction, recovery or invariant reviewer is unnecessary: this candidate range adds tests/evidence, and the domain inspection traces the underlying retained lifecycle/security seam. There is no material new service topology, shared algorithm or abstraction requiring another specialty. No missing selected report remains.

## Delivery questions and visual approval boundary

- **Later delivered after an earlier in-progress refusal is intended.** The wire documents a current-state outcome. `delivery.rs:356–366` selects exact execution/revision/event, `inputs.rs:391` queries those exact values, and the fenced writer retains earlier outcomes. Architecture specifies one outcome per accepted revision plus cancellation. The current projection changes; the earlier record is not erased. Attempt-history presentation is not required.
- **Pending can persist without a recorded outcome.** `get_execution` returns pending only when the exact delivery reader returns no record; query errors propagate. The wire defines pending by absence of a recorded current-state outcome. No timeout, eventual-delivery promise or automatic skipped inference is assigned. The UI correctly overrides ordinary queued wording.
- **Keep delivery out of the member table.** Neither approved mock nor assigned requirement requires that column; the finalized design excludes per-member status hydration for lists. Exact execution inspection supplies the required fact.
- **Delivery reason/anchor presentation is typed and escaped.** It discloses fixed mappings, not raw provider payload. One precision for the wording ruling: `Superseded` covers newer source or PR closure, whereas the current phrase mentions only newer source. A neutral phrase covering both is a bounded content decision, not authority for new delivery semantics.
- **The red cancellation error is an execution error.** Candidate `VerificationExecution.svelte:382–384` places `status.error` outside the delivery description. The mobile capture nevertheless places it immediately below pending with no explicit execution label. Labeling/grouping it as “Execution error” is a concrete presentation recommendation for the maintainer. It is not evidence of a failed GitHub delivery or a reason to change backend status.
- Header composition, illustrative generation IDs and unreadable-Verifier naming remain with TASK-002/005; this review does not expand TASK-007 to implement those differences.

The UI skill expressly requires listing differences and obtaining the user's ruling. The validator cannot supply that approval. If no ruling arrives, recommend **BLOCKED solely on AC-009's missing visual approval**, rather than SPEC_REVISION_REQUIRED: the delivery contract itself is settled. If the maintainer requires the proposed label/content edits, record that as the maintainer's bounded presentation direction, not an independently discovered finding.

## Verification and TDD limits

No fresh runtime execution is claimed. Recorded exact selectors and outcomes were checked against actual candidate assertions and the real dependency boundaries. The caller's `mise exec` attempt fails before execution because the orca shim is invalid; unrelated uncommitted work also prevents treating this workspace as a pristine candidate run. The task candidly reports the browser run with unrelated unstaged hunks, first-GREEN regression additions and assertion-strength mutations. These limits must remain visible in the verdict.

Feature behavior has recorded pre-fix RED for retained projection and delivery rendering. Later consumer/regression cases were added after those implementations and passed first run; wrong fixture assumptions and later mutations are not historical RED. Preserve this chronology separately from behavioral acceptance. Do not demand retroactive RED, unnecessary production changes or a fabricated failing run. No new production code is introduced by the supplied range, and an already-implemented consumer regression does not become a missing feature merely because its first test run is green.

No benchmark or broad aggregate is required by this bounded task. No new production hot-path wait is introduced by the supplied test/evidence delta. Domain inspection covers the prior retained read projection and its existing asynchronous provider owner.
