# TASK-005 UI boundary review

Subject: base 48fe50d43; candidate 6799e991c91c12fe5e509debd7c5b9ce0f671e55; direct cumulative diff. Approved spec revision 4. Source remained unchanged.

## Scope and authority

Reviewed Gateway page, four tabs, Controls and Pricing actions, shared chart and console styles, Settings navigation, Secrets binding/context additions, query construction/shaping/execution, and relevant component/browser assertions. Authority: AGENTS.md; spec REQ-001, REQ-017–019 and REQ-030; implementation-plan.md Orchestrator decisions and Maintainer hard rules; local wyrd-ui skill; revised task-review skill, TESTING.md, implementation-execution.md and spec-driven-development.md from the maintainer-specified worktree. Required proof, not historical RED order, governs this report.

Navigation: gateway/+page.server.ts loads public administration resources through the browser session and executes lib/gateway.ts reads through nodeExecutor. That executor batches independent reads with Promise.all, uses the real Bifrost SDK, and collects bounded results. Gateway service administration handlers read tenant Postgres state or cached enforcement state, not Bifrost. BrowserSession forwards only the current tenant cookie; query/service.rs oracle_context binds caller.data_tenant_id into AuthorizedQueryContext. SQL does not need a request-provided tenant predicate. Four tab components consume those outputs. Secrets retains its existing credential owner and gains deployment links only.

## Independent Bifrost query audit

Counts below count actual submitted SQL queries, not the number of executor batches or REST calls. Administration calls add no hidden Bifrost SQL reads.

| Route or interaction | Bifrost queries | Other page REST reads | Source and behavior |
|---|---:|---:|---|
| Gateway Overview initial load/reload | 2 concurrently | 1 | +page.server.ts:67–72; lib/gateway.ts overviewReads/loadOverview. One grouping-sets call scan; one unnested usage aggregation. |
| Overview range/deployment selection | 2 per navigation | 1 | URL navigation re-runs Overview load; deployment bound as $3 on both reads. |
| Deployments initial load/reload | 0 | 4 | Deployment, credential, fallback and status reads issued together. |
| Deployments d open/close within the loaded tab | 0 | 0 | Selection is client URL state; server load tracks tab, not d. |
| Controls initial load/reload | 1 | 7 | Month unpriced count concurrent with deployment, governance, fallback, capture, principals, roles and status. |
| Controls draft edits/discard/client validation refusal | 0 | 0 | Local state only. |
| Enhanced successful Limits/Budgets save | 1 on invalidation | 7 on invalidation, plus action GET governance and PUT | govern reads current policy, writes one replacement, enhance update invalidates page. |
| Enhanced successful Fallback/Capture save | 1 on invalidation | 7 on invalidation, plus one PUT/DELETE | No Bifrost query in action itself. |
| Pricing initial load/reload | 0 | 3 | Deployments, status and governance concurrent. |
| Pricing model detail open/close within the loaded tab | 0 | 0 | Selection is client URL state; server load tracks tab, not model. |
| Enhanced successful price/remove override | 0 | 3 on invalidation, plus GET governance and PUT | Action itself uses no Bifrost query. |
| Secrets initial/context load and key selection | 0 | Existing owner reads plus one deployment read | Changed provider block requests credentials and deployments concurrently. |

Client-side failed validation submits nothing. An enhanced action failure updates its form without successful-action invalidation; its action may already have performed a governance GET, but does not add Bifrost SQL. Full-document native POST renders the route selected by its action URL and executes that route's normal load.

SvelteKit tracks individual searchParams.get dependencies: changing only d or model does not invalidate this page's server load. The installed matching task worktree runtime confirms this in src/utils/url.js make_trackable and src/runtime/client/client.js has_changed. A direct document reload with those parameters still has the tab's normal initial-load count.

Both Overview reads bind started_at >= $1 and < $2, using hour/six-hour/day aligned windows for 24h/7d/30d. Controls binds UTC month start and now. These predicates reach the base gateway.calls scan; deployment filtering is parameterized. Aggregates are in SQL: counts, DECIMAL cost sums by currency, DECIMAL token sums by model/dimension, exact percentile_cont over actual call latency rows. Shape code selects grouping-set rows and formats them; it does not sum averages or combine currencies. Succeeded-series subtraction and failed percentage derive from already aggregated counts. Missing buckets remain gaps and missing prices remain unknown. Limits of 5,000 result rows and one count row are bounded; SDK collect errors rather than silently truncating oversized results.

No N+1/per-row query, serial independent Bifrost reads, or duplicate SQL request was found. Overview's two same-table/time scans have different cardinalities: the usage scan unnests dimensions while the call scan retains one row per logical call for counts and exact percentiles. Naively merging them would duplicate calls. The current bounded separate aggregates do not constitute an established defect. The permitted count(*) FILTER workaround avoids the known list-column scan pushdown issue.

lib/gateway.test.ts:69–103 directly calls the real page load with a recording executor. It pins Overview to one batch/two requests, both time and deployment predicates, range parameters, maximum rows, exact percentile expressions, one REST read; Controls to one query and seven REST reads; Deployments/Pricing to zero queries. It does not execute the real query transport or assert interaction invalidation counts. Source confirms the same load path handles those interactions; no query-count regression test is missing.

## Mock fidelity and behavioral proof

Compared Gateway.svelte, GatewayOverview.svelte, GatewayDeployments.svelte, GatewayControls.svelte, GatewayPricing.svelte and LineChart.svelte mock source with production counterparts, including labels, table columns, action placement, validation, empty states, URL selections and component CSS. LineChart preserves geometry, tokens, series dash/marker order and latest-value legends. Gateway tabs, Overview columns, Controls forms and Pricing structure follow the mock. Shared console styles supply the copied mock patterns rather than a replacement UI library.

Accepted exceptions were applied: omitted sample chips; real save/error wording; deployment name without unavailable display name; omitted unsurfaced grant holders; cooldown pill; Observe's available service filter; deployment-specific pricing rows; no partly-unpriced pill and tier note; no unsupported override note; enforcement revision explanation; unavailable catalog; enforcement-budget consumption; mock Limits columns; Secrets context links; 280px select cap. No additional concrete mock-only deviation is retained. Spec-required omissions and incorrect deployment facts below remain independently reviewable despite source-level visual similarity.

ui-pages.integration.test.ts:4552–4689 exercises real server/provider and production BFF: two unpriced calls, token sums, override creation and prospectively known cost, exact interpolated p95, section-preserving Limits/Budgets saves, override removal, Secrets round trip, and reader action refusal preserving governance. captureGateway records desktop 1440 and phone 390 in both modes and asserts no document horizontal overflow. gateway.test.ts covers multiple currencies, missing buckets, refused Overview read and enforcement-consumed budget amount. These assertions do not cover the omitted or incorrect projections below.

## Proposed blocking findings

### UI-1 — MISSING: Overview omits recording freshness/health

Authority: REQ-018 requires inspecting recording freshness; REQ-017 requires recording saturation/failure visible as loss/health. Scenario S01c and S04a/S05b cover this investigation outcome.

Location: gateway/+page.server.ts:67–72; gateway/Overview.svelte:31–138. Starting condition: an authorized administrator investigates usage after metadata shedding or delayed staging. Trigger: open Overview. Expected: inspect the recording owner's last-staged/loss health alongside eventually visible call figures, without deriving it from analytics. Actual: Overview loads only deployments plus two analytical queries; none of its return data or markup contains recording health/freshness. Status serves recording.staged/dropped/last_staged_at/last_dropped_at/last_drop_reason, but no Gateway tab renders recording. The administrator cannot tell that a low count reflects lost or stale recording.

Smallest correction: project the existing status owner's recording view into the investigation UI with unknown/unavailable states and replica scope, and exercise that real public-owner-to-browser path. Reuse status; do not add a metadata store or persistence wait. The mock does not waive an explicit spec requirement.

### UI-2 — MISSING: Budgets omit remaining/reset/refusal state

Authority: REQ-018 requires each applicable quota/budget's configured limit, current consumption, remaining allowance, applicable reset and refusal reason. The maintainer ruling removes consumption/remaining/reset columns for Limits only; it does not exempt Budgets. S04b applies.

Location: gateway/Controls.svelte:121–130 and 204–240; gateway/+page.server.ts:105. Starting condition: a configured day/month budget exists and status returns consumed, remaining, resets_at and refusal_code. Trigger: open Controls. Expected: inspect that budget's enforcement limit/consumption/remaining/reset/refusal with freshness and approximation. Actual: spent selects only consumed/currency/refreshed_at; the table renders editable amount and known cost so far. Remaining allowance, reset and refusal code are discarded even though the existing status contract supplies them. An administrator cannot determine when a blocked budget resets or the refusal it causes from the UI.

Smallest correction: expose the missing budget enforcement fields through the existing Controls presentation, preserving the accepted mock Limits card and separating unsaved draft amount from stored enforcement state; prove known and unknown values through a focused real browser journey. No policy or cluster-ceiling change is required.

### UI-3 — INCORRECT: Deployment presentation turns unknown health into admission and cooldown into credential failure

Authority: REQ-001 requires safe denied/unavailable presentation; REQ-018 requires honest enforcement state and explicitly replica-local cooldown. Accepted difference 6 authorizes displaying a cooldown pill, not inventing a key failure.

Location: gateway/Deployments.svelte:21–29 and 65–74. Starting conditions and triggers:

1. Deployment list succeeds, but credentials or status read fails, for example status cannot load its snapshot. Opening Deployments discards both independent problems: missing cooldown defaults to false and state falls through to green Admitting calls. A revoked credential with unavailable credential read is likewise presented as admitting. Expected: unavailable state remains unknown rather than healthy.
2. An active credential's deployment is cooling down following provider failure. Open its detail. The reason correctly says this server tries fallbacks, but the shared note appends “New calls are refused until the deployment uses an active key” and links to Secrets. That key is already active and replacing it does not clear provider cooldown. The pill also lacks a replica-local qualifier until the detail is opened.

Consequence: the page can report a healthy deployment when its inputs are unavailable and direct an administrator to change a valid key for a provider cooldown.

Smallest correction: retain unavailable credential/status state and render it explicitly; distinguish credential refusal from replica-local cooldown when forming the row and detail explanation. Preserve existing Secrets identity and lifecycle. Add focused assertions for partial read failure and active-key cooldown, with a real browser path for the delivered status projection.

## Execution limits

Attempted focused component command under the approved mise environment:

    MISE_STATE_DIR=/tmp/wyrd-task005-review-mise MISE_TRUSTED_CONFIG_PATHS=/home/thorrester/Documents/GitHub/wyrd-worktrees/review-TASK-005-r1 mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/gateway.test.ts

pnpm attempted dependency-state installation and failed before vitest with ERR_SQLITE_ERROR unable to open database file. This is a setup limit, not a product finding. No production/test edits or builds were made. Browser rendering and screenshots were not independently re-executed; supplied execution evidence and actual source/assertions were inspected. Candidate HEAD was rechecked unchanged.
