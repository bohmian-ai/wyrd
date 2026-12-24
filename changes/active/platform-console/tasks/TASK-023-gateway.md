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

## Execution evidence (code commit `c1f1d1f00`, base `576cc7bd4`)

| Criterion | Proof |
|---|---|
| 1. Independent sections, cursors, frozen bounds | Board `Gateway overview frozen window and independent sections` holds costs and the model table, refuses latency, and sees the other sections drawn first. It pages 51 models on one frozen window and discards a late page. Board `Gateway deployments and negotiated prices` pages 201 deployments with one configuration read per page and no usage read. |
| 2. Controls | Board `Gateway controls independent drafts and principal budgets` pages 101 Users with one choices read, defaults to Report only, refuses a duplicate subject, target and period, checks fallback rules, and keeps the fallback draft through a refused and a successful budget save. Vitest `gateway.test.ts` covers the policy helpers. |
| 3. Controlled calls and READ-3 | `gateway::usage::gateway_usage_reports_controlled_calls` compares admitted, refused, failed, unpriced and fallback calls, known cost, exhaustion, and historical rates. The `counts` section supplies counts and cost in one Bifrost statement with no configuration or principal lookup. `gateway_usage_pages_models_within_its_budget` pins the model page's cost. The Controls case overspends a reporting budget, switches it to Reject, and then gets a real 429. |

Results on `c1f1d1f00`:

- `mise run test:board:ui`: Account 10 passed, 2 skipped; Board 37 passed, 1 skipped. The skipped cases are outside the core suite.
- Library tests for `wyrd-spec`, `wyrd-server-auth`, `wyrd-server-analytics`, `wyrd-server-gateway` and `wyrd-server-platform`, including the PostgreSQL administration and invocation cases: 1195 passed.
- `wyrd-sql` integration (`principal|gateway`): 27 passed. `pg_openapi_contract`: 30 passed. `pg_principal_roles`: 28 passed. Gateway journeys except Vault: 24 passed.
- `fmt:check`, `codegen:check`, `ui:check` (118 tests), `docs:check`, `check:deps`, `check:tenant-isolation` and Clippy `-D warnings` on all targets of the seven affected crates: passed.

No migration changed. Admission, settlement and invocation code is unchanged, so no hot-path wait was added.

Live-server screenshots of the four pages and the budget editor were compared with the studies at 1440 and 390 pixels, with a sample checked at 1280 and in dark. Differences:

- Links to Roles, Secrets and Observe calls are omitted because this slice has no confirmed destination for them. The deployment inspector links to its recorded usage instead.
- Capture is shown read-only; editing it belongs to TASK-024.

Open for the architecture owner: `architecture/wyrd-design.md` still says principal choices return "id and label only". The approved spec (ADM-4, "existing principal IDs with kind") and the finalized [budget editor design](../design/notes.md) ("Include kind on the existing principal choices read") require `kind`, so this slice returns it. The architecture sentence needs a separate correction and was not edited here.
