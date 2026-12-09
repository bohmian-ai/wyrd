# UI refresh design preview

The remaining `wyrd-ui-main-integration` pages, ported from its approved canvas
(`changes/active/wyrd-ui-main-integration/references/canvas/`) into one Svelte preview inside the Wyrd shell, plus the
new tenant Settings pages (Usage, Billing, LLM Gateway) the platform console's Performance page, and the tenant Observe Overview:

| Hash | Source |
|---|---|
| `#/home` | `Home.dc.html` |
| `#/service` | `Service.dc.html` |
| `#/service/charts` | `ServiceCharts.dc.html` |
| `#/data` | `Data.dc.html` |
| `#/model` | `Model.dc.html` |
| `#/query` | an analytics workspace replacing `Query.dc.html` and `QueryChart.dc.html` (see below) |
| `#/observe` | new: tenant Observe Overview, `?range=1h|6h|24h|7d&environment=…&service=…` (`src/observe/Overview.svelte`) |
| `#/observe/logs`, `metrics`, `traces`, `setup`, `#/cards/service?name=…&version=…` | Observe signal pages, telemetry setup and Service Cards, shown as reference placeholders that name the filters they would open with |
| `#/settings/usage` | new: tenant ingress Usage (`src/admin/Usage.svelte`) |
| `#/settings/billing` | new: SaaS Billing (`src/admin/Billing.svelte`) |
| `#/settings/gateway` | new: LLM Gateway, tabs `?tab=deployments|controls|pricing` (`src/admin/Gateway*.svelte`) |
| `#/settings/secrets` | PR 244's Secrets page, reproduced so Gateway credential links land (`src/admin/Secrets.svelte`) |
| `#/platform/performance` | new: platform Performance, `?section=memory|verification|bifrost|gateway` (`src/admin/Performance.svelte`) |
| `#/settings/people`, `service-accounts`, `roles`, `sign-in`, `integrations`, `#/account` | PR 244 pages, shown as reference placeholders |
| `#/platform/overview`, `workspaces`, `providers`, `mail`, `admins`, `secrets`, `#/platform/traces?id=…` | PR 244 console pages and the platform trace view, shown as reference placeholders |

Each canvas page in `src/pages/` is the board's markup with every colour and font replaced by a brand token from
`theme.css`, so the preview renders in light and dark. The board's one gradient (the Data and Model hero) is dropped,
and the shell uses the product logo instead of the canvas's WYRD tag. Values are the canvas's illustrative values.
Links between these pages work; links to other pages open a placeholder.

```bash
mise exec -C changes/active/wyrd-ui-refresh/design/mock -- node build.mjs              # writes dist/
mise exec -C changes/active/wyrd-ui-refresh/design/mock -- node selfcheck.mjs          # every page and state, with assertions
mise exec -C changes/active/wyrd-ui-refresh/design/mock -- node selfcheck.mjs --shots  # also screenshots to $TMPDIR
```

Open `dist/index.html` over any static server; add `?mode=light` for light mode.

## Limitations

- Controls inside the canvas pages are static, as in the canvas: chart-type pickers, the chart editor, filters and Run
  do nothing. The page tabs navigate, and the Query chart-type buttons switch the real `Chart`.
- Query is an analytics workspace, not a canvas port: a schema browser of the tables `bifrost.list_tables` returns
  (`bifrost.traces.spans` described field for field), the SQL panel with its `$n` binds (its bottom handle resizes it by
  drag or ArrowUp/ArrowDown), and the results below. `?q=by-service|over-time|tokens` picks an example;
  `?view=chart|details` picks the view. Results is a typed grid in the brand's table vocabulary (type marks, row numbers, aligned numbers, page sort as `RecordTable` sorts authored SQL); Chart is the package's `Chart` with a builder over `ChartInputSchema` (type, x, y, series, unit, title); Details
  is the `BoundedQueryResult` terminal, the `bifrost.query` request and the columns. Run, the editor and the time range
  are static. Nothing shown comes from outside those contracts.

### Narrow screens: Home, Service and Query

Below 900px (the shell's own breakpoint) Home stacks its summaries under the action list and scrolls the Services table
inside its panel; Query gives SQL and results the full width and folds the schema browser and examples behind a
**Schema and examples** disclosure (a button with `aria-expanded`, closed by default, opened by Enter or Space; filter,
tree and examples work unchanged when open). Query's header, result tabs and footer wrap, and the SQL editor, result
grid and Details panels scroll in place. Service's component diagram gives its leaf column 220px, so badges such as
`✕ grounded` stay inside their node, and a badge row wraps rather than bleed. Desktop is unchanged: Home, Query and
Service at 1440px render pixel-identical to before; at 1000px Query keeps the schema beside the work.

`selfcheck.mjs`'s responsive pass checks page width, Service badge containment, Home action-row width and order, and
Query's full-width workspace, disclosure keyboard open/filter/close and desktop schema at 1440, 1000, 768, 390 and
320px in both modes; `--shots` writes `responsive-*` screenshots.

These layouts are mock-authored. Production's tenant home (`wyrd-ui/src/routes/t/[tenantKey]/+page.svelte`) is a
heading and one line, its Query page (`…/query/+page.svelte`) has no schema pane and renders `RecordTable`, and its
Card detail (`…/cards/detail/+page.svelte`) has no component diagram. The mock imports only the package `theme.css`
and `Chart`, neither involved in these defects.

## Administration pages

### Baseline: PR 244

The current branch head (`b80c67cb6`) does not yet contain PR 244's administration refactor. The new pages extend
PR 244 at head `9a5e481f` from exact snapshots of its `src/lib/Shell.svelte`, `settings/(admin)/+layout.svelte`,
`platform/ui/+layout.svelte`, `src/lib/console.css` and `settings/(admin)/secrets/+page.svelte`:

- Every new page sits in `src/admin/Shell.svelte`, PR 244's shared shell without SvelteKit: a left rail with the
  mark and wordmark, a collapse control that narrows it to icons, the destinations in groups, Settings (tenant only)
  and the name block, which opens the person's own page and carries the light/dark control. Below 768px the rail
  becomes a wrapping top bar. The canvas pages keep the canvas shell unchanged.
- Tenant Settings is PR 244's section list beside one work region, with its groups unchanged (Access: People,
  Service accounts, Roles; Security: Sign-in, Secrets; Workspace: Integrations) and **LLM Gateway**, **Usage** and,
  for a SaaS workspace only, **Billing** added to Workspace. The name block reads alice · ui-live and opens
  `#/account` (Your account is not a Settings section).
- The platform console uses the same Shell with the muted plane word (**Wyrd platform**), PR 244's destinations
  (Overview, Workspaces, Sign-in providers, Mail, Admins, Stored secrets) plus **Performance**, no Settings link, and
  the name block Morgan Lee · Platform admin. It never shows alice or ui-live.
- `src/admin/admin.css` copies `console.css` scoped under `.ui-admin`, the host's `.app-control`/`.app-input`/
  `.app-problem`, and a short block neutralizing the canvas-board globals in `src/app.css`. `Icon.svelte` and
  `Overlay.svelte` stand in for PR 244's `$lib/icons` and `$lib/Overlay.svelte`, which this branch lacks.
- PR 244 pages the preview does not reproduce (People, Service accounts, Roles, Sign-in, Integrations and the other
  platform destinations) open a page that says so. The platform trace view and Observe are likewise reference
  destinations.

The older `changes/active/authorization-model/design/mock/src/Console.svelte` predates PR 244 and was not followed.

### Preview environment

The preview bar selects the environment; it lives in the query string so reloads and screenshots keep it, and the
bar shows only the controls that apply to the current page:

| Parameter | Values | Affects |
|---|---|---|
| `mode` | `dark` (default), `light` | every page |
| `deploy` | `self-hosted` (default), `saas` | Settings: Billing listed, plan on Usage |
| `billing` | `authorized` (default), `admin-only` | SaaS: a workspace admin without billing permission sees Usage but no charges, invoices or payment |
| `plan` | `overage` (default), `hard-cap` | SaaS plan policy beyond the allowance |
| `catalog` | `current` (default), `stale` | Gateway Pricing catalog freshness |
| `telemetry` | `live` (default), `stale`, `unconfigured`, `denied` | Performance |
| `observe` | `populated` (default), `empty`, `partial`, `error`, `denied` | Observe Overview |

Page state is in the hash: Usage `?period=2026-10&view=table`; Gateway `?tab=…&range=24h|7d|30d&deployment=…&d=…&model=…`;
Billing `?invoice=…`; Secrets `?key=…&replace=…&confirm=…&drawer=add`; Performance `?section=…&range=1h|6h|24h|7d&replica=wyrd-0`.

Every value is sample data and every page says so. Saving on Gateway Controls, Pricing overrides and the Secrets
actions change only the open tab, and say that nothing was sent. Billing's Download and Change, the CSV export
(a `data:` URL built in the page) and every chart make no request.

### What each page shows and why

- **Usage** counts uncompressed accepted ingress once, at acceptance, by source (Bifrost telemetry, verification
  evidence, Gateway capture, file and artifact uploads at their uploaded length). Storing, publishing, compacting,
  replaying, replicating and reading never count again. Retained storage (physical compressed bytes, the accepted
  data they hold, and the ratio) is reported apart. Self-hosted shows consumption only. SaaS adds the plan's
  allowance and policy as presentation of an enterprise plan; this UI enforces nothing. The overage sample's
  September exceeds the 500 GB allowance; under the hard-cap preview the same periods stop accepting at the
  allowance (the crossing day is cut, later days accept nothing, and the page says when the allowance was reached),
  so no period's accepted ingress exceeds it and no invoice charges overage.
- **Billing** (SaaS, billing permission) shows the current period's estimate separately from issued invoices, the
  plan and version, the usage freshness and the payment method. Billing permission is distinct from workspace
  administration. The plan, allowance, base price and overage rate are illustrative, not a settled catalog.
- **LLM Gateway** follows `wyrd-spec`'s gateway contracts: `ProviderDeployment` (adapter, credential binding, model
  allowlist, `Open`/`Granted` access, where grants live in Roles); `GatewayGovernancePolicy` (limits by workspace or
  principal and target; budgets by workspace, role or principal per UTC day or month; one currency shared by budgets
  and active prices; unknown-cost admission); `GatewayFallbackPolicy` (one rule per scope, ordered `deployment/model`
  candidates, never itself); `GatewayCapturePolicy` (nothing, metadata, or redacted request and/or response). The
  Gateway's model is `deployment/model`, not a Card Model. Token kinds stay in separate columns; costs keep their
  currency (the summaries sample moved from a EUR to a USD negotiated price on 1 Nov, so 30 days shows both); unpriced
  calls are counted and their cost reads Unknown, never 0. Pricing shows the genai-prices snapshot the server refreshes
  hourly in the background, the last good snapshot when stale, immutable per-call price versions, tenant overrides,
  and conditional catalog rates Wyrd does not represent as partly unpriced. Keys are created, replaced, revoked and
  re-encrypted only in Secrets.
- **Performance** charts existing metrics: `bifrost_resource_memory_bytes`, `wyrd_process_resource_plan`,
  `bifrost_resource_acquisitions_total`, the `bifrost_scribe_*_memtable_bytes`/`staging_live_bytes` gauges,
  `wyrd_verification_queue_depth`, `_active_runs`, `_run_attempts_total`, `_run_failures_total`,
  `_run_duration_seconds`, `bifrost_gate_requests_total`, `_request_duration_seconds`, `_rejections_total`,
  `bifrost_scribe_persistence_publication_seconds`, `bifrost_forge_active_tasks`, `_task_failures_total`,
  `wyrd_gateway_requests_total{operation,outcome}` and `wyrd_gateway_request_duration_seconds{operation,outcome}`
  (emitted in `wyrd-server/src/components/gateway/invocation.rs`, with the settled call outcomes `succeeded`,
  `failed`, `cancelled` and `timed_out` from `wyrd-gateway`'s `outcome_name`), `wyrd_gateway_provider_failures_total`
  and `wyrd_gateway_secret_resolution_failures_total`. With all replicas, gauges and percentiles draw one line per
  replica (percentiles are never averaged across replicas) and counters are summed. All of it comes from one sample
  per-replica series per metric (`src/admin/perf-data.js`): the Replicas table reads each replica's last non-null
  sample of the charted series, fleet lines are the sum of those series, "in range" counts sum their increments,
  and counted gauges (runs, tasks) are whole numbers. A stale backend ends every series at the same last sample.
  Labels are bounded (replica, mode, outcome, pool, op, adapter, reason); none is a tenant. Trace links stay in the
  platform console. Nothing here sets a target, threshold or tuning goal; the one dashed rule is the existing
  managed-memory plan.

### Observe Overview

`#/observe` is the tenant Observe landing page for ML engineers and data scientists: what their services did at
runtime over one range. It sits in the shared Shell with Observe current in the rail (the canvas shell's Observe link
opens it too) and adds an **Overview** tab before the product's Logs, Metrics and Traces tabs; there is no GenAI tab.

- **Filters:** range (1h, 6h, 24h default, 7d), environment and service live in the hash and apply to every figure;
  Clear filters resets them, and Back restores them.
- **Summary:** requests, error rate (with the error count), p95 duration, error logs and services reporting. Requests,
  errors and latency count root spans from services that send traces; the line under the stats names the services
  that send none. A missing signal reads "No traces", "No logs" or a dash, never 0.
- **Charts:** the existing `LineChart`: requests per bucket by environment, error rate, and p50/p95 latency (p50
  cobalt, p95 lime, per the brand's duration roles). A bucket with no sample is a gap.
- **Services:** the dominant table, one row per Service Card version and environment, ordered by error spans. The
  name opens the Service Card (support-desk v2.3.0 opens the sample `#/service` page; others a reference page);
  Traces, Logs and Metrics open those signals with the row's filters, and only for signals the service sends.
- **Recent failures and Signal coverage:** failed root spans with Trace and Logs links, and per signal the services
  reporting, the latest record, and which services send none.
- **States:** `observe=empty` (no telemetry, with a setup link), `partial` (traces 38 minutes behind: figures say
  "through 13:52 UTC", charts end in a gap, coverage marks traces Delayed, and retrieval-api in staging stopped
  reporting), `error` (`WYRD_SERVER_503_SERVICE_UNAVAILABLE`, nothing shown rather than zeros) and `denied`
  (`WYRD_PERMISSION_403_DENIED_RBAC`, no service names). Filters that match nothing show their own empty state.
- **Not claimed:** no targets, SLOs, health verdicts or Evidence. Latency across services in `src/observe/observe-data.js`
  is a request-weighted mean of per-bucket quantiles, standing in for the server's pooled quantile. There is no Save
  chart action, since the saved-query/chart backend is still being researched.

### Assumptions to settle before the spec

- **Unit:** Usage shows decimal GB (10⁹ bytes) with the exact byte count beside it; the GB-versus-GiB choice is still
  open in the design notes. Memory on Performance is GiB (2³⁰), labelled as such.
- **Refusals on Performance:** `wyrd_gateway_requests_total` counts settled calls only, so Performance shows no
  policy-refusal series; the tenant Gateway Overview's "Refused by policy" comes from its call analytics, not this metric.
- **Queue depth:** `wyrd_verification_queue_depth` describes the shared queue, so it is drawn once rather than summed
  across the replicas that report it.
- **Label values:** verification failure outcomes (`timeout`, `error`, `lease_lost`, `cancelled`), Bifrost rejection
  reasons and memory pool names are illustrative values of the real labels.
- **Telemetry backend:** Performance assumes a configured Prometheus-compatible backend for history (the notes'
  open question 8); "unconfigured" is what the page shows without one.
- **Billing denial:** the denied states reuse `WYRD_PERMISSION_403_DENIED_RBAC`; the billing and platform-telemetry
  permissions they imply do not exist yet.
- **Pricing currency:** an override in a second currency is refused, following `GatewayGovernancePolicy::validate`'s
  one-currency rule. Catalog prices are assumed to be USD.
