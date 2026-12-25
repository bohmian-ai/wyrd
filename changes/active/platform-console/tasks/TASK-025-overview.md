---
id: TASK-025
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [ADM-2, READ-3, AC-5, AC-6, AC-I]
depends_on: [TASK-019, TASK-020, TASK-018, TASK-023, TASK-026]
---

# Reconcile workspace health from authorized sources

Compose 019’s counts and invitations, 020’s providers, policy and expiration, 018’s GitHub state, 023’s deployments, controls and Gateway summary and 026’s Usage summary. Use their existing query options. Own Settings landing and integration links only.

**[Focused proof](README.md#focused-checks)** — Extend `server_platform/pg_principal_roles::console_overview_owner_costs` at composition and Board. Reuse eight measured source baselines. Measure actual depth, not the historical estimate.

## Acceptance

1. **ADM-2** — Open Settings with nonzero traffic, multiple ingress sources and standalone storage. Compare amounts and time windows with authorized sources. Show only supported attention links, keep Account deep links and refuse each summary independently.

2. **READ-3, AC-I** — Observe ten product requests in one wave, two parallel analytical statements and the eight individual metadata budgets plus at most four report reads. Count cold session and retries separately. No full reports, panel fan-out or per-row reads.

## Execution evidence

Base `1a87910fa`. No migration, API route or contract was added or changed, so `codegen:check` was not run. `/settings` now opens Overview; `/settings/account` keeps Account.

| Item | Proof |
| --- | --- |
| 1 | `Settings Overview matches the pages that own its figures` (Board): real Gateway calls, a different known amount of ingress for each of the seven sources, stored standalone objects and an invitation the server recorded as undelivered because its mail relay refused the connection. It compares each named source and the total with the recorded amounts, the page's answers with the full Usage report and the Gateway counts and costs sections, and checks both time windows, every link, the four kinds of attention item and the Account page. |
| 1, refusals | `Settings Overview reads once and refuses each section alone` (Board) refuses each of the ten reads in turn and expects every other figure, link and attention item to stay unchanged. A role without the permissions for five of them gets the server's own refusals beside the sections it may read. With invitations, budgets and deployments all refused, the page says they could not be checked. |
| 2, browser | The same case: one session read, then ten reads that overlap in one wave, and no other request. Every request the page sends is counted, the shell's included, so an added read fails the case. A fresh return reads nothing. A failing read sends two automatic retries, then one on Retry, and no sibling is read again. |
| 2, server | `pg_principal_roles::console_overview_owner_costs` pins the reads below at 1 and 50 rows, then issues all ten together. |
| VIS-1 | Both cases capture the page at 1440, 1280 and 390 in both themes, compared with `design/new_style/workspace-overview`. |

### Measured cost

| Read | PostgreSQL statements | Tenant transactions | Bifrost statements |
| --- | --- | --- | --- |
| Access counts | 2 | 1 | 0 |
| Invitations | 2 | 1 | 0 |
| Company connections | 1 | 1 | 0 |
| Login policy | 3 | 1 | 0 |
| Gateway deployments | 2 | 1 | 0 |
| Gateway controls | 3 | 1 | 0 |
| Table expiration | 1 | 1 | 0 |
| GitHub connection | 1 | 1 | 0 |
| Gateway totals | 0 | 0 | 1 |
| Usage summary | 3 | 2 | 1 |

- All ten together cost 18 PostgreSQL statements (15 for the eight owners and 3 for Usage) and two Bifrost statements.
- Each of the eight runs in one transaction, so its depth is its statement count; the deepest is three. The Usage summary issues its three together, which `a_reports_metadata_and_aggregates_each_run_as_one_wave` pins, and then its aggregate.
- The first Usage summary may also look up the usage table's definition. It is pinned at four statements or fewer.
- With read cuts locked, both analytical statements wait at the same instant while the eight metadata reads answer.

### For review

- **Header name.** The shell does not send its `GET /principals/me` on Overview, so a cold load costs the stated eleven requests: the session read and ten Overview reads. The header shows a profile already read in this session. On a cold load it shows the username, or the workspace name for an SSO-only user, until another page reads the profile.
- **Password sign-in** reads "Allowed by policy" or "Not allowed", where the study shows "Enabled". The deployment can also turn passwords off, and none of the ten reads reports that.
- **Exhausted budgets** of one person or Service account read "Account … budget", because the name needs a principal lookup. Controls shows it.

### Moved with the change

- Usage source labels, deployment status, budget exhaustion, GitHub state labels and the retention in force each have one definition, shared with the page that owns them.
- The lock probe moved from the Scribe usage test to `wyrd_testing::lock_waits`, and that test uses it there.
- Two Account cases opened Account through the rail's Settings link and now use the account menu; the visual case expects the rail to open Overview. The warm-return case also waits for Registry's own read before it measures the return.

### Review corrections

The first independent review of `770aada23` returned `FIX_REQUIRED` with three findings.

| Finding | Correction | What fails if it returns |
| --- | --- | --- |
| A spend just below its budget was called exhausted, because both amounts were rounded to floats | `isExhausted` in `spa/features/gateway/policy.ts` compares the decimal text exactly. Overview and Controls both use it. Floats remain only in the Controls meter, percentage and remaining tooltip. | `a budget is exhausted once its known cost reaches it, to the last digit` covers `100000` against `100000.000000000001`, equality, one digit over, whole amounts past 2^53 and unknown cost. |
| Usage proof accepted understated or missing sources and ignored labels | The launcher records 2 to 8 GiB of ingress, a different amount per source. The case expects all seven label and amount pairs and their total. Each source must also lie, to the byte, between full reports read before and after the page. | A swapped label, a missing source or an understated amount. Other journeys may write a few MiB to this tenant. That does not change the displayed decimal place, and a source nobody wrote to must match both reports exactly. |
| Refusal proof did not check that permitted sections survived | The case records every figure, value, link and attention item on an unrefused page and checks that each of the ten reads supplies at least one. Each refusal must leave exactly the others, in order. The restricted role is held to the same list. | Any refusal that hides or changes another read's figure, including Usage refused beside Gateway totals and the reverse. |

The recorded ingress enters through the outbox emitter Scribe uses when it publishes. Metering of real writes stays covered by the Scribe usage tests.

### Commands

```text
mise run ui:check
mise exec -- cargo clippy --locked -p wyrd-testing --all-targets -- -D warnings
mise run dev:journey -- server_platform 'test(pg_principal_roles::console_overview_owner_costs)'
mise run dev:journey -- scribe 'test(a_reports_metadata_and_aggregates_each_run_as_one_wave)'
flock /tmp/wyrd-identity-providers.lock env WYRD_UI_VISUAL_OUT_DIR=/tmp/t025-shots WYRD_UI_BOARD_FILTER='^Settings (Overview|security studies)|^Account cold load|^Delayed identity' mise run test:board:ui
mise run fmt:check
mise exec -- git diff --check
```

All passed. After the review corrections, these passed again:

```text
mise run ui:check
flock /tmp/wyrd-identity-providers.lock env WYRD_UI_VISUAL_OUT_DIR=/tmp/t025-shots WYRD_UI_BOARD_FILTER='^Settings Overview|^Gateway controls' mise run test:board:ui
mise exec -- cargo clippy --locked -p wyrd-testing --all-targets -- -D warnings
mise run fmt:check
mise exec -- git diff --check
```

The server statement journeys were not repeated, because no server code changed.
