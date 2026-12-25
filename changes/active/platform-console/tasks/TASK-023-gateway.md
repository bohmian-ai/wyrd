---
id: TASK-023
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [ADM-4, Q-1, AC-5]
depends_on: [TASK-004]
---

# Inspect Gateway costs and enforce principal budgets

Extend `GatewayAdministration`, usage projections and existing in-memory admission and settlement. Use principal IDs from 002. Supply configuration, controls and one bounded summary to 025, and a controlled call to 024.

**[Focused proof](README.md#focused-checks)** — Focus `wyrd-server-gateway` PostgreSQL administration and invocation cases and Board. Use the [Gateway read table](../design/product-reads.md#gateway) and existing budget controls.

## Acceptance

1. **ADM-4** — Load deployments from configuration alone. Hold or refuse one Overview panel and observe successful siblings. Page models and principal choices with real cursors and frozen bounds. Keep drafts and saves independent.

2. **ADM-4** — Edit fallback, pricing and workspace, role, User and Service account budgets. Reject duplicate subject, target and UTC period. Default to Report only. A budget never authorizes invocation.

3. **ADM-4** — Drive controlled calls. Compare admitted, refused and unpriced results, spend, exhaustion, freshness and historical rates. Supply count and cost together without fetching full panels or additional principal data.

## Execution evidence (code commits `95b228613`, `e516c0971` and `c089c83b8`, base `576cc7bd4`)

| Criterion | Proof |
|---|---|
| 1. Independent sections, cursors, frozen bounds | Board `Gateway overview frozen window and independent sections` holds costs and the model table, refuses latency, and sees the other sections drawn first. It pages 51 models on one frozen window with the exact cursor the first page returned, and discards a late page. Board `Gateway deployments and negotiated prices` pages 201 deployments with the returned cursor, one configuration read per page and no usage read. |
| 2. Controls | Board `Gateway controls independent drafts and principal budgets` seeds 101 viewers, appends the next choices page with the returned cursor and no other request, and offers exactly the loaded Users. It saves budgets for an appended User, a Role and two Service accounts, defaults to Report only, refuses a duplicate subject, target and period, checks fallback rules, and keeps the fallback draft through a refused and a successful budget save. It also checks the shown refresh time against the server's. Board `Gateway controls two waves, exact amounts and newer edits` covers the read waves, identity resolution and saves described below. Vitest `gateway.test.ts` covers the policy helpers. |
| 3. Controlled calls and READ-3 | `gateway::usage::gateway_usage_reports_controlled_calls` compares admitted, refused, failed, unpriced and fallback calls, known cost, exhaustion, and historical rates. The `totals` section supplies counts and cost in one Bifrost statement with no configuration or principal lookup. `gateway_usage_pages_models_within_its_budget` pins the cost of every summary section and of the model page. The Controls case overspends a reporting budget, switches it to Reject, and then gets a real 429. A Service account with a budget and no Role is still refused with 403. |

### Review findings closed

| Finding | Correction | Regression |
|---|---|---|
| F-01 | The model page holds the caller's authority from before its first statement and checks it again when the whole response is ready. An enrichment that fails with 401, 403 or unavailable authorization refuses the response. Other enrichment failures still leave a partial page. | `gateway::usage::gateway_usage_refuses_a_caller_revoked_mid_read` revokes the caller through the public route while both enrichments hold rows, and gets 401 without model data. The same read without a revocation succeeds. |
| F-02 | Configuration, choices and the month count start together when Controls opens. Only missing names wait. | The two-wave Board case holds configuration and sees the other two reads finish. After release, one names read follows: 4 requests in 2 waves. |
| F-03 | The names batch sends `limit=200`. A stored principal is neither a User nor a Service account in the editor until its kind is known. If it cannot be identified, its id is kept. | The same case stores 102 principals beyond the first page, with a User sorted last. It opens that User's budget while names are held, sees no kind selected, and sees User after release. |
| F-04 | A save clears a section's draft only if that draft is still the one submitted. The Gateway page owns each section's save beside its draft, so closing the section or opening another Gateway page keeps the save under way. Saves of one section also run one after another, even after leaving Gateway and returning. | The same case edits the section while the reply is held. The edit stays unsaved and the next save stores it. It then holds a save before it is sent, opens Limits and Deployments, returns, and edits: Save stays disabled until the held save finishes, and the newer policy is the one stored. After leaving Gateway and returning, a newer save is not sent until the held one finishes, and is stored last. |
| F-05 | Budgets accept and show any plain decimal the server stores. Prices convert per million tokens by moving the decimal point in the text. | The same case saves an untouched `0.000001` budget amount. The prices case saves a prefilled `1.2345678901234567` unchanged. |
| F-06 | A page of principal choices read every account in the workspace. Each table now contributes at most one page through its workspace-and-id index. A batch of named ids is looked up by primary key, one id at a time in id order, so no choices read sorts. | All six summary sections report the expected figures at 1 and 51 models, with priced and unpriced calls for each, for one Bifrost statement and no PostgreSQL lookup. The day under test always lies within one UTC month, so the unpriced month holds those calls. The same capture does see the Controls view's lookups. Analyzed plans of every usage statement open only the window's hourly files. A following page skips files holding only earlier models, and a selected deployment skips an hour of the window holding only another deployment's calls. The mid-read test shows the page statement alone, then both enrichments overlapping. `principal_choices_read_only_their_page` analyzes the first page, a later page and a 200-id batch over 80,000 accounts. Pages use only the workspace-and-id index and the batch only the primary key. Each visits at most 201 rows of either table, counting rows it filters out, and no plan has a sort. The test also resolves Users and Service accounts named out of order and twice, and gets each once in id order. `principal_choices_page_and_resolve_referenced_ids` pins one statement at 1, 50 and 200 rows. |
| F-07 | The Board cases assert the behavior named in the table above, count requests only after traffic settles, and cover the visual matrix. | Board `Gateway pages at every width and theme`. It showed that a long deployment name pushed the narrow Deployments list off the screen. Names now wrap, and the case fails without that wrap. |

The budget editor also says that other eligible fallbacks can still run when a rejecting budget blocks an attempt.

Results on `95b228613`:

- `mise run test:board:ui`: Account 10 passed, 2 skipped; Board 39 passed, 1 skipped. The skipped cases are outside the core suite. Two earlier runs of this commit failed while the shared host was overloaded: one in three Metrics cases, one in the Account password-change case. Each failure was a one-second poll timing out, and no Gateway case failed. The passing run used the same commit once the load had dropped.
- Library tests for `wyrd-spec`, `wyrd-server-auth`, `wyrd-server-analytics`, `wyrd-server-gateway` and `wyrd-server-platform`, including the PostgreSQL administration and invocation cases: 1195 passed.
- `wyrd-sql` library and integration (`principal|gateway`): 34 passed. `pg_openapi_contract`: 30 passed. `pg_principal_roles`: 28 passed. Gateway journeys except Vault: 25 passed.
- `fmt:check`, `codegen:check`, `ui:check` (121 tests), `docs:check`, `check:deps`, `check:tenant-isolation` and Clippy `-D warnings` on all targets of the seven affected crates: passed.

Results on `e516c0971`, limited to what the second review's corrections affect:

- Board `Gateway controls two waves, exact amounts and newer edits`, run alone through `mise run test:board:ui`: passed. The full suite was not rerun.
- `principal_choices_read_only_their_page`: passed. `gateway::usage`: 3 passed.
- `ui:check` (121 tests) and `fmt:check`: passed. Clippy was not rerun.

Results on `c089c83b8`, limited to the principal choices query:

- `wyrd-sql` `principal_directory` tests, including `principal_choices_read_only_their_page`: 3 passed.
- `fmt:check` and Clippy `-D warnings` on all targets of `wyrd-sql`: passed.

No migration changed. Admission, settlement and invocation code is unchanged, so no hot-path wait was added.

VIS-1: live-server screenshots of the four pages, the deployment inspector and the budget editor were taken at 1440, 1280 and 390 pixels in light and dark, 36 in all, and compared with the studies. Differences:

- Links to Roles, Secrets and Observe calls are omitted because this slice has no confirmed destination for them. The deployment inspector links to its recorded usage instead.
- Capture is shown read-only; editing it belongs to TASK-024.

`architecture/wyrd-design.md` now says principal choices return "id, kind and label only" (PR #264), which matches the `kind` this slice returns.
