---
id: TASK-007
kind: implementation
status: complete
spec: SPEC-verification-workflow-ui
spec_revision: 8
supporting_spec: SPEC-authorization-model
supporting_spec_revision: 9
requirements: [REQ-002, REQ-005, REQ-006, REQ-009, REQ-014, REQ-020, REQ-021, AC-002, AC-005, AC-007, AC-008, AC-009, AC-014]
depends_on: [TASK-002, TASK-005]
---

# Retained PR context and independent GitHub delivery status

Review: **PASS** at `d74c51184` on 2026-11-25, including the R1 correction. See the [accepted verdict](../review/TASK-007-R1-d74c51184-01/verdict.md).

## Outcome and activation

A person reopens a PR execution after its scheduling row is gone and still sees
the same PR/generation, recorded verdict, outputs and GitHub delivery outcome.
Provider failure or retry changes delivery facts, never the verification
judgment. Another Repository's execution remains indistinguishable from unknown.

Approved revision 8 explicitly assigns the bounded backend read correction to
this task under REQ-021/AC-014, preserving current retained-parent authority and
existing response fields. Record the integrated dependency inputs before
implementation; approval is not proof that queue-free inspection already works.

This task includes the backend read correction as its first test-first scenario;
its UI scenarios consume that output. This is one complete delivery-inspection
outcome, not a new backend service or a separate placeholder prerequisite task.
TASK-005 supplies PR context/navigation and TASK-002 the shared inspector/status
loader. The backend scenario can be prepared independently of TASK-005, but
integrated UI completion consumes it. Nothing here blocks 005 or 006.

## Existing owners and connected implementation

Use the [agreed retained-status correction](../design/resume-005-007.md#maintainer-agreement--retained-status-correction)
and selected TASK-007 design. Current `VerificationControl::get_execution`
initializes `pull_request`/`github_delivery` absent when no queue row remains
and loads recorded delivery only when PR context is present. This is why the
retained data needs its existing projection corrected; receipt cleanup alone
does not prove queue-free inspection.

Extend the existing status/retained record reader and GitHub delivery reader.
After existing caller authorization, obtain exact PR source/generation/member
association from accepted Bifrost input records and recorded delivery from the
existing canonical records for that execution's accepted state/revision.
Keep the selected result identity and retained parent; never select an arbitrary
latest result, consult live GitHub, recreate a queue row or start verification.
No new endpoint, response field, migration, storage family or provider workflow.

The returned existing `VerificationExecutionState` is consumed unchanged by
HTTP, Rust/Python/TypeScript SDKs, MCP and the shared Node/MCP UI reader.
Current grants and sensitive-content checks apply before disclosure, including
after source Card/queue cleanup; missing/unprovable parents remain hidden.
The correction must preserve ordinary non-PR/direct/status behavior. It does
not move identities, Card definitions, permissions or live coordination out of
PostgreSQL and does not promise operation through a PostgreSQL outage. Retained
evidence cannot depend on leftover scheduling rows; eventual Bifrost visibility
must remain an explicit availability condition.

Then project `ExecutionData.status.github_delivery` into the existing execution/
PR context: pending/delivered/skipped/failed, recorded reason and sanitized anchor
problems, separate from status/verdict and equal ordinary retained publications.
No GitHub-configuration permission is required for an otherwise authorized
execution read. Non-PR work has no delivery section. Reuse existing exact
selection and refresh; do not add a second delivery read, poller, provider retry
button, credential or specialized report dashboard.

A delivery value of failed is a successful read of provider failure. A refused
status read is not failed verification or a provider outcome. The existing
wire returns one status projection: do not promise separately denied delivery
inspection. Keep independent readable parts where current loader boundaries
allow, without showing revoked content as current or inventing empty success.
Private record-reading/query/helper choices remain implementation-owned.

## Ordered acceptance scenarios and evidence

Each entry is the evidence record: append assertions, exact focused commands,
observed RED/GREEN and limits in place. Preserve real source records and callers;
fixtures alone cannot establish queue-free retained projection.

1. **Reconstruct the same status after queue cleanup.** Admit real PR work,
   complete it, record actual provider delivery and retain its inputs/accepted
   state/selected result/outcome in Bifrost. Capture the public status, then
   remove the terminal scheduling row through the existing owner-supported
   cleanup or appropriate test seam while keeping Postgres available.
   As a Repository-scoped reader reopen the execution: PR source/generation/
   members, verdict/result identity and recorded delivery match the pre-cleanup
   read. Retained progress/publications remain readable; no queue row, new
   execution or provider request is created. Include the accepted failed/skipped
   outcome variants needed to prevent a non-delivered fact becoming pending.
   **Map:** REQ-002/005/006/009/020/021, AC-002/005/007/014;
   authorization-model REQ-006 and architecture's retained execution/delivery
   contract. **Tier/owner:** real-server `pg_github_delivery.rs` and existing
   inspection tests with repository Postgres/Bifrost and controlled provider.
   Current queue-free absent PR/delivery fields should produce behavioral RED.
   Fix only this read projection before later UI scenarios.
   **Evidence (2026-11-24).** Dependency inputs: TASK-002 inspector/loader and
   TASK-005 PR context at `e031fbd11`. Assertions:
   `pg_github_delivery.rs` `after_queue_cleanup` (deletes the terminal row via
   the superuser pool, asserts one row deleted, re-reads and compares
   `status`/`pull_request`/`result`/`github_delivery`, no new execution, queue
   or `delivery_requests` row) used by
   `a_delivered_execution_reads_the_same_after_queue_cleanup`,
   `a_new_head_during_delivery_skips_every_later_write` (skipped/superseded)
   and `a_permanent_refusal_is_a_visible_failed_outcome` (failed/github_refused).
   Command (`<sel>` = each `test(=pg_github_delivery::…)`):
   `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration -E "<sel>"'`.
   RED: all three failed at `pg_github_delivery.rs:634` "pull_request is
   retained" (left `null`). GREEN after `service.rs` reads the PR association
   from the Scribe-acknowledged input record (`ExecutionRecord::pull_request`,
   `inputs.rs`) when no queue row remains, returning
   `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` if that record is not visible:
   those three, `a_recorded_outcome_outlives_its_retry_receipts` and
   `pg_github_pull_requests::pull_request_inspection_requires_repository_read`
   pass; non-PR queue-free regressions
   `pg_durable_verifier_work::failures_read_back_from_state_instead_of_the_queue_payload`
   and `pg_deferred_evidence::task_input_waits_are_reported_while_an_independent_step_runs`
   pass. Commit `5215b54d9`. **Mechanical deviation:** no owner deletes terminal
   `wyrd.verifier_executions` rows, so the server tier deletes the row directly
   and SDK/UI tiers use the new test seam `remove_settled_execution_row`.
   Work that never checkpointed (superseded, draft, closed or access-lost
   members; one claimed and fenced, the rest never ran): **RED** with
   `WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND` after cleanup
   (`pg_github_pull_requests.rs`, read after the queue-row delete). Fix
   (commit `70f4d5b6d`, design `999245ba5`): input records now store the
   subject's `subject_kind`/`subject_name` (read beside the queue row at
   admission), each cancellation stores its queue error on its terminal
   `status` event, and `retained()` proves the parent from the input record and
   takes status/error from the newest terminal `status` event once the queue
   row is gone; such work is read-only. **GREEN:** the end of
   `pull_request_lifecycle_admits_supersedes_and_ends_through_the_webhook`
   deletes all ten cancelled rows and asserts `status`, `error`,
   `pull_request` and `github_delivery` unchanged
   (`cmd('test(=pg_github_pull_requests::pull_request_lifecycle_admits_supersedes_and_ends_through_the_webhook)')`).
   Regression: `-E 'test(/^pg_(github|durable_verifier_work|verification_|deferred_evidence)/)'`
   197 passed; wyrd-sql `pg_verifier_executions` 42 passed; `wyrd-server --lib`
   680 passed; `lints`, `check:tenant-isolation`, `check:deps`,
   `git diff --check` clean. **Limit:** records written before `70f4d5b6d`
   carry no subject kind/name, so such work stays hidden after cleanup;
   refused PR members still record no error on their status event.


2. **Preserve authority and public consumers.** Against those same retained
   records, readers without the Repository parent, a shared-Verifier-only
   reader and another tenant obtain ordinary not-found/no hidden data. A
   minimal custom Repository Card-read role succeeds without Verifier-definition
   or GitHub-configuration access. Revocation affects the next read. Observe the
   corrected existing status through HTTP and real Rust/Python/TypeScript SDK/
   MCP consumers; preserve ordinary/direct non-PR reads and explicit retained
   availability failures.
   **Map:** REQ-005/009/014/020/021, AC-007/008/014; authorization-model REQ-004/006/007.
   **Tier/owner:** current server inspection, SDK verification and MCP journey
   owners; reuse their fixtures/runners and add actual selectors before RED.
   A new projection bypass or consumer loss should fail; unchanged authorization/
   decoding can be already-green regression proof with no manufactured churn.
   **Evidence (2026-11-24).** Server: `pull_request_inspection_requires_repository_read`
   (`pg_github_pull_requests.rs`) after queue-row delete asserts verifier-only
   reader 404, a directly granted custom role holding only
   `executions:read` on the Repository's exact scope (no Verifier or GitHub
   configuration grant) reads equal `status`/`pull_request`/`result`/`github_delivery`,
   `revoke_role` refuses it within `AUTHORITY_PROPAGATION` as
   `WYRD_PERMISSION_403_DENIED_RBAC` (route-level, names no execution), and
   another tenant's admin reads 404. Same command as scenario 1 with
   `test(=pg_github_pull_requests::pull_request_inspection_requires_repository_read)`: GREEN
   (commits `9f07f9c70`, `0c0a6ac3a`). Diagnoses: (a) an immediate read after revoke
   returned 200 — cause: cache refresh is notification-driven, bounded at 5s
   (`wyrd-security-posture.md` "Current authority and freshness"); (b) still 200
   after 5s — cause: `bootstrap_user` binds roles with `RoleSource::Idp` and
   `revoke_role` deletes only `source = 'direct'` bindings, silently returning
   `Ok`; fixed in the test by a direct `grant_role`. **Risk:** the same silent
   no-op makes `crates/wyrd/wyrd-testing/tests/bifrost/server/verification_runtime.rs:3073`
   prove nothing about its revoked runner (outside this task's write set).
   Consumers (already-green regression proof, added after the server fix; the
   Rust SDK selector FAILED at `deferred_evidence.rs:530` with `service.rs`
   restored to `5215b54d9~1`, establishing assertion strength):
   Rust `WYRD_REG_E2E=1 mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=deferred_evidence::pg_tests::a_person_approves_the_pending_signoff)'"`;
   Python `… -- bash -lc "mise run db:migrate:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q tests/integration/test_deferred_evidence.py -k approves"`;
   TypeScript `… -- bash -lc "mise run db:migrate:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/deferred-evidence.test.ts -t 'approves the pending signoff'"`;
   MCP `… -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-mcp --test mcp -P journey --run-ignored=all -E 'test(/github::.*an_agent_approves_a_pending_signoff/)'"`.
   All GREEN (commit `71ceaa21e`). `py:typecheck` found the Python
   `ExecutionState` stub lacked `github_delivery`; added `GithubDelivery`/`AnchorProblem`
   TypedDicts. `fmt`, `lints`, `py:format`, `py:lints`, `py:typecheck`,
   `ts:lints`, `ts:typecheck` pass. Not run: `check:deps`, `check:tenant-isolation`.


3. **Render recorded delivery independently.** Load that corrected status through
   shared Node/MCP UI executors and the inspector. Present pending/delivered/
   skipped/failed with recorded reason/problems, separately from the unchanged
   verdict and equal ordinary publications. Non-PR work has no section. Missing
   details or an unreadable Verifier definition does not erase readable delivery;
   a status refusal is a status refusal, not a fabricated provider state.
   **Map:** REQ-005/006/009/014, AC-002/005/008. **Tier/owner:** component cases in
   `ui-library.test.ts` and actual records through
   `ui-library.integration.test.ts`. Missing delivery rendering should produce
   RED; no new read op is needed.
   **Evidence (2026-11-24).** Component: `ui-library.test.ts` "a pull request
   execution shows its recorded GitHub delivery apart from its verdict, and
   other work shows none" covers delivered, failed (`github_refused` + anchor
   problem), skipped (`superseded`), pending (never "queued"), refused Verifier
   definition, no section for non-PR work, one status read only, and a refused
   status read showing its code with no delivery. Command:
   `cd crates/wyrd/wyrd-server/wyrd-ui && pnpm --filter wyrd-ai-ui build && pnpm exec vitest run src/lib/ui-library.test.ts -t "a pull request execution shows its recorded GitHub delivery"`.
   RED: `[data-github-delivery]` null at `ui-library.test.ts:4185`. GREEN after a
   "GitHub delivery" fact in `VerificationExecution.svelte` (StatusMark + one new
   `delivered` mark in `observe.ts`; reason and anchor words are display
   mapping). `mise run ui:check` GREEN (119 tests). Commit `ef5c858eb`.
   Real records: the uncommitted TASK-007 test in `ui-library.integration.test.ts`
   (`WYRD_UI_INTEGRATION=1`, `removeSettledExecutionRow`, Node and MCP executors,
   Repository family viewer) was **RED** (the superseded member read 404 after
   cleanup) and is **GREEN** after `70f4d5b6d` with `ts:build:testing` rebuilt
   (`uiInt('src/lib/ui-library.integration.test.ts', 'TASK-007')`); commit
   `b0f398bf4`.


4. **Follow actual provider outcomes without re-verifying.** Use existing
   backend-controlled success, permanent refusal, lost-answer/retry/recovery and
   superseded/access-removed skip scenarios. The browser/shared hosts consume
   their actual retained delivery facts; recorded verification result/outputs
   stay attributable and no UI read triggers a retry, recomputation or provider
   write. Distinguish the earlier outcome from any newer execution's delivery.
   **Map:** REQ-002/006/009/014, AC-005/007/008. **Tier/owner:** existing server
   delivery fixtures, UI host integration and production BFF/browser journeys.
   Reuse backend reconciliation evidence and add RED for missing connected UI
   association/refresh behavior, not a second retry engine.
   **Evidence (2026-11-24).** Seam: no existing TypeScript control produced a
   failed or skipped delivery. The shared `wyrd_testing::github::GithubAppMock`
   already owns the faults `pg_github_delivery.rs` uses, so
   `native-testing/src/github.rs` projects three of them unchanged:
   `failNextDeliveryRequest(request, 'refuse' | 'lose_answer')`,
   `stallNextDeliveryRequest(request)` (`NativeHeldAnswer.arrived()`/`release()`)
   and `deliveryRequests()`. No new fault logic, server change or contract.
   Assertions: `ui-library.integration.test.ts` "TASK-007: refused, recovered and
   superseded GitHub deliveries read as recorded through the Node and MCP hosts,
   and reading changes nothing" (`ci-gate` on `acme/api`). PR 7: terminal Check
   update refused, so `failed`/`github_refused` with verdict `passed`. PR 8: the
   update's answer is lost, retried and recorded `delivered`. PR 9: a new head
   during the stalled update, so the earlier execution reads
   `skipped`/`superseded` and the newer one `waiting` with its own `delivered`
   in-progress Check. Settled rows are removed with `removeSettledExecutionRow`.
   Then a Repository-family viewer reads all four through Node and MCP:
   `status`/`pull_request`/`result`/`github_delivery` equal the pre-cleanup reads,
   the inspector's `data-github-delivery` and `data-verdict` match (`:3042`),
   and only read ops are issued. Distinct executions in `execution_inputs`, the
   `results` count and every GitHub request are unchanged after the reads
   (`:3053`). Pending, never "queued", for a member superseded before any
   attempt is proven by the earlier TASK-007 test (`:2850`, scenario 3).
   Command (`<name>` = test name substring):
   `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-library.integration.test.ts -t '<name>'"`,
   after `mise run ts:build:testing`, `build:server` and the `wyrd-ai-ui` build.
   **RED:** none was behavioral. The first run failed because a refused
   *in-progress* Check create (`POST`) recorded `failed`, and the later terminal
   create then recorded `delivered`. That was the test's wrong assumption, not
   missing UI behavior, so the faults now target the terminal `PATCH`.
   Scenario 1 built the reads and scenario 3 the rendering, so this is
   regression proof of real records. Assertion strength: mutating
   `VerificationExecution.svelte` to render `failed` as `pending` fails at
   `:3042`; restored. **GREEN** (commit `5eb3241d6`). `fmt`, `lints`,
   `check:deps`, `check:tenant-isolation`, `ui:check` (121 tests, svelte-check
   0 errors) pass. **Observation for the maintainer:** when GitHub refuses an
   in-progress Check and a later terminal write succeeds, the recorded outcome
   becomes `delivered` and the earlier refusal is not shown. That matches
   "latest recorded outcome", but nothing records it as a ruling. **Limits:**
   `skipped`/`access_removed` is not driven through a UI host. It needs an
   `installation` `deleted` webhook control the TS mock lacks; it rests on
   `pg_github_delivery::removed_access_during_delivery_skips_every_later_write`,
   with the shared skipped rendering proven above. The production BFF/browser
   journey is not exercised here (see scenario 5).


5. **Reopen pinned history and compare the approved context.** Follow TASK-005's
   earlier set/member link after queue cleanup, refresh/copy/reload and return
   while the PR changes. Exact execution/delivery association remains pinned;
   inaccessible reads disclose no provider detail. Exercise Node/MCP/custom/
   built-artifact read parity and desktop/mobile, both themes, keyboard/touch,
   long/error/unavailable states. Use existing provider/PR context composition,
   not a new management page.
   **Map:** REQ-002/009/014/021, AC-005/007/008/009/014. **Tier/owner:** existing host and
   production-browser integration tests plus visual comparison. Missing history/
   delivery wiring should produce RED; record AC-009 comparison evidence and get
   the maintainer's ruling on remaining mock differences under
   [wyrd-ui](../../../../.agents/skills/wyrd-ui/SKILL.md#matching-an-approved-mock).
   **Evidence (2026-11-24).** Host parity, GREEN (commit `0e36ce7f9`):
   `ui-library.integration.test.ts` "TASK-007: a pinned earlier review set and
   its member keep their recorded GitHub delivery through every host after the
   queue row is removed and the pull request moves on" (`:3056`). Head A's
   member is superseded before starting (`cancelled`, delivery `pending`), and
   head B passes. The member's row is removed, then a `synchronize` webhook
   gives the PR head C. Through Node and MCP, two reads (first and refresh) of
   `{repository, number, generation: A}` keep `selected` on A while `current`
   moves on (`:3107`). The member's `status`/`pull_request`/`result`/
   `github_delivery` equal the pre-cleanup read. The custom app
   (`examples/ui-app` `/view/load`) returns the same set and member without its
   key. The built artifact draws both panels through MCP read tools only, with
   `data-github-delivery="pending"`, never "queued" (`:3144`). A viewer of
   another Repository gets `WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND` for the
   member, and for the pinned set an answer identical to a never-reviewed PR's
   (`:3161`); neither carries `github_delivery`, the repository name or a SHA.
   Same command as scenario 4. No RED: TASK-005 and scenario 1 already supplied
   this wiring, so the first runs failed only on test assumptions (MCP's read
   tool is `cards.get`; an outsider's set read is `empty`). The pin is
   distinguished by asserting `current ≠ A` beside `selected = A`. No loader
   mutation was run, because `observe.ts` holds another task's uncommitted
   changes.
   Production browser, GREEN (commit `ac4a2f867`; maintainer approved adding
   it to `ui-pages.integration.test.ts`; only this hunk was staged, so the
   file's other uncommitted hunks stay unstaged):
   "a pinned earlier review set member keeps its recorded GitHub delivery in the
   browser through reload, copy link and Back while the pull request moves on"
   (`:3125`). Long Repository name
   `settlement-reconciliation-and-refund-eligibility`. The BFF runs behind a
   loopback hop (the Access unavailable pattern). A Repository-family reader
   opens the PR, selects the earlier set (`?set=`, "You are viewing earlier
   review set") and its member: `cancelled`, delivery `pending`, never
   "queued". The PR then receives head C. Refresh, reload and Copy link (the
   clipboard holds the exact member URL, opened in a new page) keep the same
   execution and delivery. Back returns to the pinned set, which still has the
   `aria-current` row among three (`:3238`). Keyboard: Enter on the member link,
   then Enter on the member's `<repo>#7` button, returns to the pinned set
   (`:3248`). Touch: a 390px `isMobile`/`hasTouch` context taps through with no
   sideways scroll. The hop answers the member read with
   `WYRD_VALA_503_QUERY_VISIBILITY_UNAVAILABLE` and then with
   `WYRD_SPEC_500_INTERNAL`. Each page shows its code, with no delivery fact and
   no "failed" or "queued" (`:3270`); once the hop stops, the page reads
   `pending` again. A reader of another family gets the member as
   `WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND`, identical to a nonexistent id
   (`:3291`), and the pinned PR as "No review set is retained", with no
   delivery or SHA. `captureRepositories` asserts no sideways scroll and
   captures 1440 and 390 in both themes.
   Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && env WYRD_UI_INTEGRATION=1 WYRD_UI_CAPTURE_DIR=<dir> pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.integration.test.ts -t 'a pinned earlier review set member keeps'"`,
   with `wyrd-ai-ui` built first (`buildUi()` builds only the app). No
   behavioral RED: it passed on the first run, because TASK-005 and scenario 1
   supplied the wiring. Assertion strength: dropping `generation` from the
   inspector's `pull_request.open` input fails at `:3248`; restored and
   rebuilt. `ui:check` passes (121 tests, svelte-check 0 errors).
   **AC-009 side-by-side** (mock `selfcheck.mjs --shots`: `exec-pr`, `pull-482`
   at 1440 light/dark and `pull-482` at 390; production: `repositories-{pull-pinned-delivery,execution-pinned-delivery,execution-delivered,execution-pinned-unavailable,execution-pinned-error}-{light,dark}-{1440,390}.png`).
   Differences, each awaiting the maintainer's ruling; none was restyled:
   (1) The mock execution page has no GitHub delivery element. Production adds
   a "GitHub delivery" fact (status mark, reason, anchor problems) to the
   facts row, after Pull request.
   (2) On the cancelled member, the execution error ("✕
   pull_request_superseded: a newer source…", red) renders directly under the
   GitHub delivery fact at 390. It can read as a delivery failure, though it
   is the execution's status error.
   (3) The mock has no wording for delivery reasons or anchor problems.
   Production maps `github_refused`, `superseded`, `access_removed` and anchor
   problems in `VerificationExecution.svelte`.
   (4) The mock has no pending state. Production shows "○ pending" and keeps it
   indefinitely for work superseded before any attempt.
   (5) Neither the mock's nor production's PR member table shows delivery.
   Confirm it stays out.
   (6) Out of TASK-007's scope, reported only (owned by TASK-002/TASK-005):
   - Mock execution header: Verifier `name@version` title and description, an
     inline facts line (PR title, review set link, started, triggered by), and
     Copy link/← Verify/Cancel buttons with a PR-context banner. Production
     instead has a boxed facts grid and Refresh/Copy link in the breadcrumb
     bar, with no review-set id or PR title in the facts.
   - Mock set ids are `rs-482-3`; production shows truncated generation UUIDs.
   - A reader without the Verifier grant sees a truncated Verifier UID in the
     member table where the mock shows a `name@version` link.


## Verification and handoff

Server owners: `components/verification/service.rs`, its retained inspection/
input readers and `components/github/delivery.rs`. Test owners include
`pg_github_delivery.rs`, existing inspection/verification SDK and MCP journeys.
Preserve the existing receipt-retention regression, which is a different case
from scheduling-row cleanup:

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration -E "test(=pg_github_delivery::a_recorded_outcome_outlives_its_retry_receipts)"'
```

Add new server and shipped-consumer selectors before their first RED run; do not
invent test names in planning. Use current integration runners in TESTING.md
and mise. UI owners are `ui-library.test.ts`, `ui-pages.test.ts`,
`ui-library.integration.test.ts` and `ui-pages.integration.test.ts`.
Read `wyrd-ui`; prepare current `ts:build`, `ts:build:testing`,
`build:server` and UI build before managed-Postgres UI integration with
`WYRD_UI_INTEGRATION=1`. Run focused affected/new tests, `mise run ui:check`,
UI build, and catalog regeneration/`mise run codegen:check` if schemas change.
For changed Rust run `mise run fmt`, `mise run lints` and applicable
`check:deps`/`check:tenant-isolation`; preserve existing SDK wire contracts.

Record any added/moved external waits and justify their owner boundary. No
verification execution, gateway, Oracle or Scribe hot-path change is assigned;
a need to modify those paths returns to the approved scope rather than widening
this status-read repair. Add no benchmark or unrelated broad gate. Full
shipped-surface lanes belong to integrated change review.

Planning and specification approval are not implementation, runtime
qualification or independent task acceptance.
