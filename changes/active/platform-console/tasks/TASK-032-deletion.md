---
id: TASK-032
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [BILL-5, ADM-3, STORE-1, AC-6]
depends_on: [TASK-030, TASK-021]
---

# Undo or complete voluntary workspace deletion

Use 021’s workspace lifecycle and 030’s cancellation and payment state. Keep removal with existing Bifrost, object, identity and metadata owners. Use the voluntary request time independently of delinquency.

**[Focused proof](README.md#focused-checks)** — Use platform lifecycle and Identity deletion cases against real isolated workspace data. Use fixture time, current holds and restart readback. Preserve protected resources. For the restore case use the [isolated restore procedure](../../../../architecture/operations/reliability-and-recovery.md#restore-ordering) and [deletion decisions outside the recovery point](../design/new_style/usage/anniversary-billing.md#L60).

## Acceptance

1. **BILL-5, ADM-3** — Require recent human workspace admin proof, typed name and immutable ID. Reject stale or mismatched confirmation. Show consequences and export, notify admins, stop renewal and fence ordinary activity immediately.

2. **BILL-5** — Undo during the 30-day window. Preserve accrued usage and ongoing expiry without silent resubscription. Recover pending removal on restart and block irreversible action until cancellation, payment and holds permit it.

3. **BILL-5, STORE-1** — After eligibility recheck, verify revoked access, fenced writes and removal across live owners. Track retained copies through backup expiry separately. A completed request alone cannot prove deletion.

4. **BILL-5, STORE-1** — Restore an isolated deployment from a consistent point when three populated workspaces were active. Since that point one deletion is pending, one completed and the third workspace is unaffected. Before admitting traffic, verify both later decisions have been reapplied from outside the rollback point. The pending workspace retains its original recovery deadline and activity fence. The removed workspace remains inaccessible. Verify the unaffected tenant can still read its data and confirmed billing and metering identities match the pre-restore records. A restart against current state cannot establish this.

## Execution evidence

An administrator opens Settings, reviews what deleting the workspace means, signs in again, and types its name. The workspace stops at once. For 30 days any administrator can sign in and restore it; paid billing stays off. After that the server removes it from Postgres, Bifrost and object storage, and says "removed" only after a pass that found nothing left. Restoring an old backup does not bring it back.

### Behavior

- `platform.workspace_deletions` and `platform.workspace_holds` (migration `20261212100000`, STORE-1 "Identity and lifecycle") hold the state, requester, deadline, holds and removal progress. Both lead with `data_tenant_id`, force RLS and are readable only by an operator session. No migration outside STORE-1 was needed.
- The request needs a human browser sign-in from the last five minutes, the `policy:write` and `users:manage` permissions, the exact name and the immutable ID. An API key is refused whatever its role.
- One transaction schedules the return to Free, moves the workspace to `deleting`, advances its authorization revision, cancels queued verifier work and starts the clock. Its keys stop at that commit; tokens already issued stop when each server hears of the new revision. Only the deletion read, the undo and the session list still answer, for a signed-in person.
- Undo works until the stored deadline by the database's clock. It keeps the paid period, its use and its end date, and leaves the move to Free scheduled.
- A checkout opened before the deletion and paid later, even after an undo, buys its period and does not renew. A plan chosen after the undo renews.
- Removal starts only from `pending`, after the deadline. Under the row's lock it checks again for a hold, a paid period still running, and an unsettled checkout or cycle, and stores which of them stopped it.
- Removal runs in passes: Bifrost catalog, Postgres rows, objects. A pass can be repeated after a crash. The first pass that removes nothing marks the workspace `removed`. The date its last backup copy expires is a separate field, absent while the operator has not said how long backups are kept.
- Every decision is also written as a new object outside the database, with every hold and its release. A request, an undo and a hold change are confirmed only once that write succeeded, and irreversible work starts only then.
- A request, an undo, a hold change, the end of a removal and a replay each lock the workspace's directory row first, so a hold changed while the first deletion is being scheduled is always in the journal, and no two of them wait for each other. A hold changed after an undo is a new decision too.
- Replaying a decision stops renewals only when the database had lost the deletion request itself, as the request did. An undo or hold change replayed over a known request leaves billing alone, so a plan bought since keeps renewing. Replay takes the billing row before the directory row, as scheduling does.
- If the write fails the change has still taken effect, but the caller gets a 503 with reason `not_recorded`, and so does every read of the deletion until the background pass has written it, about 15 seconds after the journal is back. An entry that already exists for the same revision must hold the same decision, holds and deadline included; only who was told may differ.
- At start the server puts back any decision its database lacks, before any role runs. If it cannot read them it does not start.
- That place is `WYRD_DELETION_JOURNAL_URL` and has no default. Without it the server refuses to schedule a deletion with a 409 naming the setting. If it names the deployment's own bucket or directory, also through a link or a parent directory, or a path that cannot be resolved, the server does not start.
- Workspace administrators with a contact address are emailed. A deployment without a mail relay says so before the request and on the recovery page, and sends the email if a relay is configured while the deletion is pending.
- This lifecycle has its own table and clock, and reads nothing of nonpayment. `WorkspaceDeletions::request` without a recovery window starts the same removal for an erasure an operator approved. No route calls it that way yet; that is TASK-031's.
- Surfaces: browser routes for the workspace and platform routes for holds. No CLI, MCP or SDK operation, since only a person may ask.

### Acceptance

| Criterion | Proof |
|---|---|
| 1. Recent human administrator, exact name and ID | `an_administrator_schedules_and_undoes_a_deletion`: an administrator's API-key token, a viewer, a name with a trailing space, another workspace's ID and a six-minute-old sign-in are each refused, and the workspace still answers a query |
| 1. Consequences and export | browser case "deleting: an administrator verifies, schedules and undoes a workspace's deletion" |
| 1. Notify | same journey: without a relay the read says nobody can be emailed; once one is configured each administrator gets one email through it. The browser case and a DOM test cover the wording |
| 1. Fence at once, stop renewal | same journey: the key, an access token already issued, the session's other routes and the client query are refused while another workspace answers; Free is scheduled |
| 2. Undo, usage and expiry kept, no resubscription | same journey: period dates and use are unchanged and Free stays scheduled after the undo; a second undo is a 409 |
| 2. No resubscription by a late payment | `a_checkout_from_before_a_deletion_never_restarts_renewals`: a checkout opened before the deletion and paid after the undo ends in Free; a plan chosen afterwards renews |
| 2. Restart | same journey: after a restart the deadline is the same and the fence holds |
| 2. Blocked by hold, payment, cancellation | `removal_waits_for_holds_and_billing` (each named, at SQL); `a_removal_waits_for_holds_and_proves_every_store_is_empty` (a hold, through the platform route) |
| 3. Removal verified in every live store | same removal journey: no file, no unexpected table row and no catalog table is left. An object written after removal began is removed too. Another workspace keeps its rows and files |
| 3. Backup copies apart | same journey: `copies_expire_at` is 35 days after `removed_at` |
| 4. Isolated restore | `a_restored_backup_learns_every_later_deletion_before_it_serves`: database, objects and the server's volume are copied with the server stopped and three workspaces active. One deletion is then scheduled and one finished, and all three are replaced by the copy, which knows of neither |
| 4. Decisions reapplied first | same journey: the first requests to the restored server find the removed workspace refused, the pending one fenced with its original deadline, and the third reading its rows. The copy's data of the removed workspace is removed again |
| 4. Billing and metering | same journey: the billed workspace's operations, provider references, invoices, corrections and use equal the values read before the copy. So do the identity, source, time, bytes, rows and objects of every metered delivery of that workspace and of the unaffected one |
| 4. No confirmed decision is lost | `only_a_recorded_decision_is_confirmed_and_survives_a_restore`: with the journal broken, a request, an undo and the reads after them answer 503; once recorded, a database restored from before each one learns it |
| 4. Released holds | `a_lost_decision_is_put_back_as_it_was_made`: a hold in the backup and released afterwards no longer blocks removal |
| 4. Hold changes racing the first request | `a_release_racing_the_first_request_survives_a_restore`: the release is open while the request runs; the first journal entry per revision is replayed into a database where the hold is in force, and removal starts. `a_hold_changed_after_an_undo_is_a_new_decision` |
| 4. Later purchases kept | `a_replayed_hold_leaves_a_plan_bought_after_the_undo_renewing`: undo, buy Team, back up, place a hold, restore. The restored server has the hold, and Team has no scheduled change. A lost request still stops renewals: `a_restored_backup_learns_every_later_deletion_before_it_serves` ends in Free |
| 4. Fails closed | same journey: a damaged journal entry stops the start |
| 4. No deletion a restore could undo | `nothing_is_deleted_without_a_separate_journal`; `overlapping_stores_are_recognized`, with links, nested directories and paths that cannot be resolved |
| Shared removal for operator approval | `an_approved_erasure_removes_one_workspace_only` |

### Budgets

- A workspace's own read is at most three statements (the third asks whether there is a mail relay) and the operator's five, the same at 1 and 50 holds. The test also fails if it captures none (`deletion_reads_cost_fixed_statements`).
- Among 5,050 deletions and 20,200 holds, the deletion read and the active-holds read use their primary keys and the background claim its partial index, with no sequential scan or sort (`deletion_reads_and_the_claim_seek_their_indexes`).
- No hot-path wait is added. Whether a workspace is being deleted travels in the policy cache that is already read there. That column first made the cache refresh scan every tenant; `cache_and_policy_reads_use_their_indexes` caught it, and it is now a lookup by key.

### Limits of this proof

- The journeys end the 30 days and make passes due with SQL. The rest runs through the real server.
- The journeys' billed workspace is the pending one. The unaffected workspace has metering but no paid plan.
- The server can tell that the journal is a separate store, not that the operator never rolls it back. The deployment guide says so.
- Usage, storage and audit tables, and the billing records, stay until their own retention.
- A hold on a workspace that never had a deletion is kept outside the database only once one is requested.
- The restore copies a stopped deployment on local storage. It does not exercise a cloud bucket or point-in-time recovery.
- The "removal running" page is covered by a DOM test, not a browser capture.

### Visual comparison (VIS-1, AC-1)

Captured from the real pages at 1440, 1280, 820 and 390 pixels in both themes (64 captures in `/tmp/t032/shots`), and compared with the approved `lifecycle` and `workspace-overview` studies.

| Page and states | Finding |
|---|---|
| Settings Overview | Matches: Delete workspace is the last card, with one sentence and Review deletion. |
| Verify, review | Matches: consequences, export and confirmation in the study's order, stacked at 390. |
| Scheduled, administrator access required | Matches: days left, deadline and Restore. Someone who is not an administrator sees the state without the action. |
| Restore, restored, recovery ended | Matches, with no action once recovery ended. |

Differences kept on purpose:

- Section headings, the alert icon, the soft danger button and the wordmark are the console's shared ones.
- The confirmation shows the immutable ID where the study shows the plan name, and says "Plan renewals stop" since the plan varies.
- The pages have no timestamp or external-link arrows; their links stay in the console.
- The study says all administrators are notified. The review page says so only for those with a contact address, and without a relay asks the administrator to tell them. The scheduled page has one extra line in that case. Both fit at 390 and in both themes.
- The restored page offers Open workspace, not Sign in again, because the session is still valid.
- The sign-in step says Continue to sign-in, not one provider's name.

### Commands and outcomes

Database lanes ran through `scripts/postgres/with-test-postgres.sh` after `db:migrate:all:inner`.

| Command | Outcome |
|---|---|
| `cargo nextest run -p wyrd-sql -p vala-sql`, filtered to deletion, removal, subscriptions, tenant policies, resolver, authority, drift baselines, dispatch, pull requests and executions | 81 of 82. `cache_and_policy_reads_use_their_indexes` failed on this change's own query; fixed as described under Budgets |
| after that fix, `cargo nextest run -p wyrd-sql -E 'test(tenant_polic) \| test(workspace_deletion)'` | pass, 21 of 21 |
| `cargo nextest run --lib` over `wyrd-auth`, `wyrd-server-auth`, `wyrd-server-http`, `wyrd-storage` and the affected modules of `wyrd-server-platform`, `wyrd-server-verification`, `wyrd-spec` and `wyrd-server` | pass, 462 of 462 |
| `wyrd-testing` journeys `platform_admin_e2e::tenant_policy`, `pg_openapi_contract`, `pg_principal_roles` | 85 of 86. The route inventory did not list the six new routes; they were added, then `pg_openapi_contract` passed in full, 30 of 30 |
| `wyrd-testing` journeys `tenant_policy::deletion` | pass, 4 of 4, on the final tree. Two earlier runs failed the metering comparison: the test's backup left out the server's volume, which holds accepted rows not yet published. The backup now copies it |
| `cargo nextest run -p vala-sql -E 'test(tenant_removal)'` | pass, 1 of 1, rewritten last: it puts a row of two workspaces in every tenant-keyed `vala` table and removes one. It fails when one removal statement is taken out |
| `mise run ui:check` | pass, 180 tests; 181 after the review fixes |
| `flock /tmp/wyrd-identity-providers.lock` with `WYRD_UI_BOARD_FILTER='Settings Overview' mise run test:board:ui` | pass, 2 cases |
| `flock /tmp/wyrd-identity-providers.lock` with `WYRD_UI_FILTER='^hosted: \|^(deleting\|ended):' mise run test:identity:ui` | pass, 4 cases |
| Clippy, all targets, `-D warnings`, on the 13 touched crates | pass before the last fixes. Afterwards only `mise run lint:crate` ran, on `wyrd-sql`, `vala-sql` and `wyrd-testing`: pass. That covers their libraries, not the test files changed since |
| `mise run codegen:check`, `check:deps`, `docs:check`, `fmt:check`, `scripts/check_tenant_isolation.py` | pass |
| After making the separate journal mandatory: `wyrd-storage` library, `tenant_policy::deletion` and `pg_openapi_contract` | pass, 111 of 111 |
| After the same change: the four Identity cases above, `codegen:check`, `check:deps`, `docs:check`, `fmt:check`, tenant isolation, and `lint:crate` on `wyrd-storage`, `wyrd-server-platform`, `wyrd-server` and `wyrd-testing` | pass |
| `mise run lint:workspace:governance` | **fails**, 35 files over the 2,500-line limit against its base `5d9a0ab7f464`. Seven were touched here, and all were over the limit before this change. `wyrd-auth/src/authority.rs` (2,537 lines) grew by 21 and `wyrd-server/src/config.rs` (5,605) by 7. Both additions belong to the type they extend, so neither file was split |

After the review fixes:

| Command | Outcome |
|---|---|
| `WYRD_REQUIRE_SPA=1 cargo clippy --locked --all-targets -- -D warnings` on the 13 touched crates, on the final tree | pass |
| `cargo nextest run` over the `wyrd-storage` library, `wyrd-auth` mail, `wyrd-sql` deletion, tenant policy and subscription, `vala-sql` tenant removal, and the `tenant_policy` and `pg_openapi_contract` journeys | 9 of the `tenant_policy` journeys did not start: the browser run beside it was rebuilding their binary (`No such file or directory`). Everything else passed |
| `wyrd-testing` journeys `platform_admin_e2e::tenant_policy`, run alone | pass, 29 of 29 |
| `flock /tmp/wyrd-identity-providers.lock` with `WYRD_UI_FILTER='^(deleting\|ended):' mise run test:identity:ui` | pass, 2 cases, 64 captures refreshed |
| `mise run codegen:check`, `check:deps`, `docs:check`, `fmt:check`, `scripts/check_tenant_isolation.py` | pass |
| After comparing whole journal entries, rewording the recovery page and dropping an unneeded holds index: `wyrd-sql` deletion tests, `tenant_policy::deletion` journeys, `ui:check` | pass, 6 of 6, 7 of 7 and 181 of 181 |
| On that same final tree: the clippy, browser and contract commands above | pass |

After the second review (hold changes racing the first request):

| Command | Outcome |
|---|---|
| the two new `wyrd-sql` tests before the fix | both fail: the replayed hold is still in force, and the revision stays |
| `cargo nextest run -p wyrd-sql -E 'test(workspace_deletion)'` | pass, 8 of 8 |
| `wyrd-testing` journeys `tenant_policy::deletion` | pass, 7 of 7 |
| Clippy, all targets, `-D warnings`, on `wyrd-sql` and `wyrd-server-platform`; `docs:check`, `fmt:check`, `scripts/check_tenant_isolation.py` | pass |

After the third review (a replayed hold cancelled a later purchase):

| Command | Outcome |
|---|---|
| the new journey with replay stopping renewals every time, as before | fails: Free is scheduled after Team |
| the restore journey with replay never stopping renewals | fails: nothing is scheduled |
| `cargo nextest run -p wyrd-sql -E 'test(workspace_deletion)'` | pass, 8 of 8 |
| `wyrd-testing` journeys `tenant_policy::deletion` | pass, 8 of 8 |
| Clippy, all targets, `-D warnings`, on `wyrd-sql`, `wyrd-server-platform` and `wyrd-testing`; `docs:check`, `fmt:check`, `scripts/check_tenant_isolation.py` | pass |
