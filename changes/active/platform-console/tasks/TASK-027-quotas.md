---
id: TASK-027
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 7
requirements: [BILL-2, ADM-3, STORE-1, AC-6]
depends_on: [TASK-026, TASK-021]
---

# Change an operator quota without resetting usage

Combine 021’s operator session with 026’s measured usage in existing tenant policy routes, cache and ingress budget owner. Supply effective limits and expected revision to 029. No hosted authority required.

**[Focused proof](README.md#focused-checks)** — Focus `server_platform/platform_admin_e2e::tenant_policy` and the Resources browser view. Reuse fixed-statement and tighter-limit cases. Exercise actual admission.

## Acceptance

1. **BILL-2, ADM-3** — Read both allowances, current consumption, freshness and limiting source. Raise the Free operator limit from 5 to 8 GiB. Preserve counters and unrelated overrides. Deny tenant self-elevation. Race edits, reread and reconfirm on stale revision.

2. **BILL-2** — Submit with a tighter workspace rule and again when the operator override is effective. Observe the appropriate refusal and admission without repricing history or charging Free overshoot. Preserve override provenance for plan changes.

## Execution evidence

A platform operator opens Workspaces → a workspace → Resource limits, sees what the workspace has used, the limit in force and who set it, and raises it. The raise admits new work after replicas refresh and changes no counter, price or unrelated rule.

### Behavior

- `wyrd.tenant_policies` gains `plan_resources`, beside the tenant's rules and the operator's (STORE-1, Policy and subscription). An operator budget is a total that replaces the plan default for the same resource and period. It survives a plan change, and removing it restores the current plan default. The tenant's rules always apply as well. The same rule decides the member limit.
- A tenant session cannot change the operator rules or the plan defaults. PostgreSQL refuses the write.
- A refusal by a plan default names the origin `plan`.
- `GET /platform/tenants/{tenant_id}/policy` answers with the operator's rules, every source's budgets, which one limits each resource, and measured use with its time. `PUT` is unchanged and still refuses a stale revision with `WYRD_SPEC_409_CONFLICT`.
- Admission still reads only the replica's cached policy. No request-path wait on PostgreSQL is added.

### Acceptance

| Criterion | Proof |
|---|---|
| 1. Both allowances, use, freshness, limiting source | `an_operator_raises_a_plan_allowance_without_resetting_usage`; browser case |
| 1. Raise 5 to 8 GiB, keep counters and unrelated rules | same two; the browser case also keeps an unrelated limit above 2^53 digit for digit |
| 1. Tenant self-elevation denied | same journey (its own 8 GiB rule changes nothing, 401 on the platform route); `a_plan_change_preserves_overrides_and_tenant_rules` (42501) |
| 1. Racing edits, reread, reconfirm | two concurrent writes at one revision: one 200, one 409, then reapplied; browser conflict and reload |
| 2. Refused by a tighter workspace rule, admitted by the override | real OTLP exports in the same journey: refused by `plan`, admitted at 8 GiB, refused by `tenant`, admitted again |
| 2. No repricing, no charge for Free overshoot | the month's pricing revision and zero estimate are equal before and after the raise |
| 2. Override provenance across plan changes | same journey and the SQL test |

### Budgets

The page costs one HTTP request. The operator read stays at four statements, with 1 rule and with 50 (`policy_reads_cost_fixed_statements_however_many_rules`). `cache_and_policy_reads_use_their_indexes` covers its plan.

### Commands

```sh
mise run fmt:check
mise run check:tenant-isolation
mise run codegen:regen
mise run codegen:check
mise run ui:check
git diff --check
mise exec -- cargo clippy --locked -p wyrd-spec -p wyrd-sql -p wyrd-server-auth -p wyrd-server-platform -p wyrd-testing --all-targets -- -D warnings
mise run dev:test -- wyrd-server-auth 'test(tenant_policy::tests)'
scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-sql --lib --test integration --run-ignored=all --no-tests=fail -E "test(/pg_tenant_policies::/) | test(/tenant_policies::pg_tests::/)"'
mise run dev:journey -- server_platform 'test(platform_admin_e2e::tenant_policy)'
flock /tmp/wyrd-identity-providers.lock env WYRD_UI_VISUAL_OUT_DIR=/tmp/task-027-shots WYRD_UI_FILTER="a platform operator raises a workspace's limit without resetting its use" mise run test:identity:ui
```

Results: 7 policy unit tests, 14 SQL tests, 8 server journeys and 120 UI tests passed. The Resources Chromium case passed.

### Visual comparison

Compared at 1440, 1280 and 390 pixels, light and dark, with `design/new_style/quota/{c,blocked,saved,remove,narrow,dark}.png`. Differences:

- "Plan allowance" replaces "Free plan", and there is no plan badge, because core stores no plan name. A deployment without a plan shows neither.
- The header omits the page's clock and the "Platform administrator" label. Each card carries its own measurement time.
- The unit is in the field's label, and the narrow breadcrumb shows only Workspaces and Resources.

### Limits

- Nothing in production writes `plan_resources` yet. Until a plan owner does, the column is empty and behavior is unchanged. Tests write it through `ResourceWrite::Plan`.
- The operator read runs its three metadata statements one after another, not in one wave as the delivery plan's ceiling suggests, because the rules and retention belong to different schema owners and one transaction proves they share a revision.
- The preview is computed in the browser from the policy it read. The server alone decides admission.
- The page raises or removes a limit. It refuses a total at or below the plan allowance, as the study does. The API still accepts one.
