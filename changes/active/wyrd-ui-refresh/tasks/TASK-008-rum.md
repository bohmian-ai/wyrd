---
id: TASK-008
status: proposed
spec: SPEC-wyrd-ui-refresh
spec_revision: 2
obligations: [REQ-001, REQ-027, REQ-028, REQ-029, REQ-030]
start_after: []
review_after: [TASK-003, TASK-004, TASK-009]
---

# Browser RUM, source-map tooling and analysis

## Outcome and scope

An application team installs browser instrumentation and a same-origin relay,
uploads matching source maps in CI and investigates sessions/performance/readable
errors with allowed backend trace correlation. Own application config/ingestion,
browser SDK, build/upload tooling, stack resolver, analysis APIs and explorer UI.
Customer teams own consent, sampling/session policy and event/artifact retention.

## Existing owners and connected flow

Reuse Scribe/Bifrost managed tables, existing service credentials/tenant auth,
ObjectInventory/storage, retention/catalog owners, W3C propagation and shared
analytics from TASK-003. Node/native-backed otel.ts is not the browser SDK; add a
browser-safe entry while reusing eligible facilities. Configured browser events →
customer relay → authenticated app/Service-scoped ingestion → rum.events → explorer;
private uploaded maps → bounded identity-matched resolution/reprocessing. Build
collection/stack machinery once server-side, not inside each app. TASK-003 supplies
saved chart rendering/execution for RUM analytics; TASK-004 supplies actual accounting
for events/source artifacts. Both must integrate before full task review; independent
collection/tooling can start first. `design/decision-recommendations.md` decision 6 overrides withdrawn
consent/session/retention defaults in older RUM research.

## Ownership and dependencies

Own RUM spec/managed table/server/SQL/client resources, browser-only TS entry,
relay/setup examples, source-map upload CLI/client and private artifact indexing,
resolver, RUM queries and Observe RUM routes. Coordinate TS package exports/dependencies,
auth/error/table/route roots, migrations, inventory and shared Observe navigation.
No replay/mobile/public-write-token feature or mandatory customer policy engine.

Each task has one implementer in its own worktree. You are not alone in the
codebase: do not revert another task's work. Coordinate overlap and preserve the
approved spec. `review_after` names real integrated inputs required for complete
review; it does not prevent independent scenarios from starting. Shared-file
coordination and the review/remediation loop are in
[the orchestrator runbook](../implementation-plan.md).

Required predecessor outputs are named above. Early UI/transport fixtures are
development aids only; completion proof must consume those real integrated outputs.

## Ordered acceptance and execution evidence

Follow one RED → GREEN → REFACTOR scenario at a time. Add actual assertion locations,
exact focused commands, observed RED/GREEN results and limitations directly beneath
each entry. Test-owner paths identify runners, not invented test names. Do not
claim missing-behavior RED from setup/compilation errors.

Scenario suffixes divide existing acceptance groups into individual cycles; they
do not add tasks or requirements. Retain existing proof where behavior already
holds rather than manufacturing RED.

### S01a — One application batch

Maps: REQ-028.

Create a real tenant RUM application with allowed exact Service/release, send one typed batch via its authenticated relay and query Bifrost. Assert server-stamped tenant/context/time.

Proof owner/tier: Public config/ingest/client → real WyrdTestServer/Postgres/Bifrost journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: Rust SDK `wyrd_ai::Rum` → WyrdTestServer + Postgres + Bifrost.
`rum::a_batch_lands_once_with_server_context` reads `bifrost.rum.events` directly. It shows `application_id`, `subject_card_uid` (the exact Service version) and `release` stamped by the server, plus timeline, sessions and error groups. `mise run test:rum:journey` runs both of these on repository Postgres:
- `cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(/^rum::/)'`: 5 passed;
- `cargo nextest run --locked -p wyrd-cli --test cli -P journey --run-ignored=all -E 'test(/^rum_journey::/)'`: 1 passed.
RED observed: the first run failed at `rum.rs:182` (`retry ingests: WriterUnavailable { table: "bifrost.rum.events" }`). Scribe rejected the retry terminally because it restaged its fenced batch id with a fresh `ingested_at`. Fixed in 557fe3919: rows now carry the receipt's durable `accepted_at`. Then GREEN.
The same flow on the other SDK surfaces, against a real WyrdTestServer:
- Python `tests/integration/test_rum.py::test_batches_land_once_and_stacks_resolve_for_source_readers` and `::test_foreign_relays_and_invalid_input_are_refused`, run by `mise run py:test:rum:journey`: 2 passed;
- TypeScript `tests/integration/rum.test.ts` ("batches land once and stacks resolve only for source readers", "relays outside the Service and invalid input are refused"), run by `mise run ts:test:rum:journey`: 2 passed.

`rum::ingest_is_scoped_to_the_application_service` pins Service-rooted relay credentials:
- another Card's root gets `WYRD_VALA_403_BIFROST_CARD_SCOPE`;
- no root gets `WYRD_AUTH_403_WORKLOAD_CONTEXT_REQUIRED`.

### S01b — Scope and duplicate input

Maps: REQ-028.

Send malformed/foreign data and retry stable batch/event identities across batches. Assert scoped refusal and once-only typed events through real config/ingest/client paths.

Proof owner/tier: Public config/ingest/client → real WyrdTestServer/Postgres/Bifrost journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `rum::a_batch_lands_once_with_server_context` covers stable retries. A retried batch returns accepted 2 / duplicates 0. The same events under a new batch return 0 / 2. Bifrost holds exactly 2 rows.
`rum::foreign_and_malformed_batches_are_refused` refuses each of these with `WYRD_RUM_400_INVALID_REQUEST`:
- an unregistered release;
- a foreign environment;
- a UUIDv4 batch id;
- a zero sample rate;
- an empty batch.

The same test asserts three more outcomes:
- a reader without `bifrost_record:write` gets `WYRD_PERMISSION_403_DENIED_RBAC`;
- another tenant gets `WYRD_RUM_404_NOT_FOUND` and lists no applications;
- nothing is stored.

`mise run test:rum:journey` (S01a). TDD: these tests were written after the implementation and passed on their first run, so no RED was observed.

### S02a — Browser collection

Maps: REQ-027.

Install the browser-safe entry, initialize configured collection and trigger actual navigation/SPA, fetch/XHR, error/named-action/performance events. Assert real relay/server delivery without native/privileged imports.

Proof owner/tier: Real browser SDK → relay → server journey plus browser unit cases;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: real Chromium loads a loopback shop page that imports `wyrd-ai/browser` from the built `dist`. The only other module is `web-vitals`, through an importmap. The page posts to the shop's same-origin `/rum` relay, which ingests through the Node SDK `Rum.ingest` into a real WyrdTestServer and repository Postgres. Journey: `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-rum.integration.test.ts`, "a shop collects through its relay and the explorer reads sessions, errors, traces and performance" (line 291). The page loaded only `/assets/app.js`, `/sdk/browser.js` and `/vendor/web-vitals.js`, all from the shop's own origin. Relayed batches carry:
- the `initial` view and an SPA `route_change` view;
- `fetch` and XHR resources with method, path and status;
- the uncaught `TypeError` and an unhandled rejection;
- the named `checkout` action;
- LCP in `ms`.

The token query, cookie, form value, request body and XHR query never appear. Diagnostics read `started`, sampled, nothing queued and no failure.

Unit cases cover the rest:
- "the browser entry imports no native addon, Node API or Wyrd client";
- "collects views, resources, errors and actions into one batch at the relay".

Command: `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cd crates/wyrd/wyrd-server/wyrd-ui && WYRD_UI_INTEGRATION=1 pnpm exec vitest run src/lib/ui-rum.integration.test.ts"`: 4 passed. Unit: `mise run ts:test:unit` (`sdks/wyrd-sdk-ts/wyrd/tests/unit/browser-rum.test.ts`: 13 browser cases): 13 passed.
TDD: written after the implementation, so no RED was observed for collection.

### S02b — Host controls

Maps: REQ-027.

Start stopped or stop active collection, clear queued data and restart with configured sampling/session/filter/redaction. Assert documented host controls without mandatory consent wiring or accidental sensitive scraping.

Proof owner/tier: Real browser SDK → relay → server journey plus browser unit cases;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: journey "host controls start, stop, clear, sample, filter and redact collection" (line 456). It shows that:
- `initialState: 'stopped'` records nothing until `start()`;
- `stop()` keeps two queued events, and `clear()` drops them (`dropped.cleared = 2`);
- `signals: ['view', 'action']` leaves out `addError`;
- `normalizeRoute` names views;
- `beforeSend` drops one action (`dropped.filtered = 1`) and redacts `user_id`, so the `setUser` value never leaves the page;
- `sessionSampleRate: 0` relays nothing and reports `sampled=false`.

The S02a journey shows the default collector never sends DOM text, form values, bodies, cookies or queries.

Unit cases cover the same controls: "a stopped collector records nothing until started, and clear drops queued events" and "sampling, filters and redaction apply before events are queued". No consent wiring is required. Commands: as in S02a.
RED observed: the first journey run expected a `route_change` view for `/orders/43`. The configured normalizer names it like the current view, so no new view is the documented behavior, and the journey now navigates to `/cart`.

### S02c — Vitals and endpoint failure

Maps: REQ-027.

Exercise latest/final per-view vital samples, unsupported APIs and endpoint outage. Assert units/coverage, missing unknown and bounded nonblocking batching/retries/drop diagnostics.

Proof owner/tier: Real browser SDK → relay → server journey plus browser unit cases;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: journey "unsupported vitals stay unknown and an endpoint outage never blocks the page" (line 513). It shows that:
- a browser without `PerformanceObserver` reports `vital_support` false for LCP, INP and CLS and sends no vital;
- server performance keeps units `ms`, `ms` and `unitless`, with `supported_views < total_views`, so the view is unknown, not zero;
- while the relay hangs, the page's own `fetch` settles;
- with the relay down, `last_failure` is `status 503`;
- once the relay is up, delivery recovers with no exhausted retries;
- retried copies reuse their batch id, and the stored session holds each event once;
- a batch that never gets through counts `retries_exhausted`.

Unit cases cover the rest:
- "only the latest queued sample of a view's vital is sent, with its unit";
- "retries keep batch and event identity, and failures never block application requests";
- "rejected and exhausted batches are dropped and counted";
- "the queue and batch sizes are bounded".

Commands: as in S02a.
RED observed: the outage journey stalled at delivered 0 / in_flight 1 because a retry's backoff timer was ignored while a longer flush timer was armed. Regression unit test "a retry is not held back by an event queued while its batch was in flight" went RED (delivered 0, in_flight 1, queued 1), then GREEN after efc160e4a.

### S03a — Allowed trace propagation

Maps: REQ-028.

Issue allowed application API and third-party requests. Assert only configured origins receive W3C context, backend correlation respects authority and untraced resources remain valid.

Proof owner/tier: Browser → real application relay/server trace/Bifrost → RUM explorer journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: the S02a journey configures `traceTargets` for the shop's own `/api` path only. It shows that:
- each `/api/cart` request carries a W3C `traceparent` equal to the stored resource's `trace_id`/`span_id`;
- the third-party pixel origin receives no `traceparent` and its stored resource has `trace_id = null`;
- the shop backend exports an OTLP span continuing that trace;
- the session drawer's Trace link opens Observe, which shows `GET /api/cart` to the same reader.

The same journey uploads the shop's private map. The real browser `TypeError` then shows `Resolved` with original frames in `webpack://src/math.ts`, and the page never contains `sourcesContent`. An event-only analyst sees `Resolved` with `rum-source-hidden` and no Original frames region (S04c through the UI). Unit case: "only configured trace targets receive W3C trace context". Commands: as in S02a.

### S03b — RUM analysis

Maps: REQ-028.

After TASK-003 integrates, inspect real session/error/performance views and shared charts, then revoke viewer/payload rights. Assert refusal and no RUM data in platform diagnostics.

Proof owner/tier: Browser → real application relay/server trace/Bifrost → RUM explorer journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: the S02a and S05b journeys cover the session, error and performance views over real data. A `cards:read`-only viewer is refused (`WYRD_PERMISSION_403_DENIED_RBAC`) and sees no RUM rows. Commands: as in S02a.
Shared charts and platform diagnostics (after merging TASK-003/004/009, 0ecd9828b): Rust SDK `rum::shared_charts_run_as_each_viewer_and_platform_diagnostics_hold_no_browser_data`. The test runs on a self-collecting server:
1. The administrator saves a chart over `bifrost.rum.events`, associated with the application's Service family.
2. Run Service-scoped to the release, it returns `[["error",1],["view",1]]` for the author and for a `cards:read` + `bifrost_query:read` reader.
3. A `cards:read`-only viewer gets `Denied` with `WYRD_VALA_403_QUERY_FORBIDDEN`.
4. A `bifrost_query:read`-only principal gets `WYRD_ANALYTICS_404_ASSET_NOT_FOUND`.
5. The platform administrator reads every server trace of the story through `Platform`; there is at least one, and none contains the event's marker message or its session id.
RED observed: step 2 first returned `[]`, because RUM rows left `workload_card_uid` null and the Service population matches it. Fix: RUM rows now stamp the release's exact Service version as `workload_card_uid` as well as `subject_card_uid` (`rum/service.rs` `RowContext::row`; `bifrost-design.md` updated). `a_batch_lands_once_with_server_context` now asserts both columns. Then GREEN. `mise run test:rum:journey`: 7 and 1 passed.

### S04a — Matching map upload

Maps: REQ-029.

Upload matching release/path or debug-ID artifacts with scoped CI client/CLI and generate a real browser error. Assert private exact-identity resolution with original stack/status preserved.

Proof owner/tier: Actual CI-tool/client → storage/inventory/index → resolver → browser error journey; owner seam tests for bounded parsing;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `rum::source_maps_resolve_privately_and_late`. A `rum_source:write`-only CI principal uploads a map through `Rum::upload_source`. The error then resolves to `webpack://src/math.ts:1:1` `add`. The minified frame and the original stack are preserved, and `sourcesContent` never appears in the response. Bounded parsing is covered by `components::rum::source_map::tests` (3).
RED observed for the `sourceRoot` join: `resolves_minified_locations` failed, then GREEN after the fix. `mise run test:rum:journey` (S01a).
Debug-id resolution: `rum::debug_id_maps_resolve_by_build_identity`. The CLI `wyrd rum sourcemaps inject` and `upload` are covered by `rum_journey::injected_maps_upload_and_resolve_by_debug_id`, which builds bundles, injects ids idempotently, uploads with a scoped token, and resolves an error by debug id. A real-browser error that resolves through an uploaded map is covered in S03a.

### S04b — Late and mismatched maps

Maps: REQ-029.

Upload a mismatch then the correct late map for an existing error. Assert no mismatched resolution, reprocessing on correct arrival and no arbitrary frame-URL fetching.

Proof owner/tier: Actual CI-tool/client → storage/inventory/index → resolver → browser error journey; owner seam tests for bounded parsing;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: the same journey uploads two mismatched maps, one for another release and one for another path, and the error stays `unmatched`. A late, correct map then resolves the already-stored error at read time. Resolution reads only uploaded private objects, keyed by release and URL path, and never fetches frame URLs. `mise run test:rum:journey` (S01a).
TDD: written after the implementation; no RED observed.

### S04c — Private source access

Maps: REQ-029.

Read error data under event-only versus private-source authority. Assert event-read alone cannot expose source code; CI upload remains scoped.

Proof owner/tier: Actual CI-tool/client → storage/inventory/index → resolver → browser error journey; owner seam tests for bounded parsing;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: the same journey checks three principals:
- An event-only reader (`cards:read` + `bifrost_query:read`) sees `status=resolved`, `source_access=false` and `frames=None`, and is refused `GET sources` with 403.
- The CI uploader is refused both error reads and map listing with 403.
- The administrator sees the frames.

`mise run test:rum:journey` (S01a). TDD: written after the implementation; no RED observed.

### S05a — Configured expiry

Maps: REQ-001, REQ-028, REQ-029.

Configure tenant event/map retention and expire via actual owners. TASK-009 owns event-table physical expiry under REQ-031; this scenario consumes its reviewed Forge/policy output. Source artifacts remain with the existing object inventory/storage cleanup owner. Assert cleanup and unavailable mapping after early artifact expiry without hidden copies or an imposed RUM default; no tenant event policy means retain.

Proof owner/tier: Real retention/storage/API/browser journey and full integrated meter seam; no imposed 30-day or consent gate, no new benchmark/framework requirement.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (artifact half only): `rum::source_maps_resolve_privately_and_late` deletes the matching map with `Rum::delete_source`. The error's mapping becomes `unavailable`, the live list shrinks, and a repeat delete returns `WYRD_RUM_404_NOT_FOUND`. The object is deleted from storage and recorded as a `Deleted` `ObjectFact` (origin `rum_source`) in the tenant object inventory. `mise run test:rum:journey` (S01a).
Event half (after merging TASK-009): `RumEventsTable::EXPIRATION` is `ExpirationDeclaration::TENANT`, with no minimum and no default, so a tenant without a policy retains every event and no RUM default is imposed. TASK-009's Forge pass expires whole hourly `ingested_at` partitions once a tenant administrator stores a horizon. That generic mechanism is proven on hourly partitions by `partition_expiry::hourly_expiry_keeps_the_straddling_hour` and the wyrd-testing `partition_expiry::` journeys (4 passed).
Proof for this table:
- unit: `tables::tests::table_expiration_resolves_declarations` (`BifrostNamespace::Rum`, events → `TENANT`);
- CLI: `rum_journey::injected_maps_upload_and_resolve_by_debug_id` now runs `wyrd expiration list`, which lists `bifrost.rum.events` with policy and effective `null`, then `set --days 30` (effective 30 days) and `clear` (both `null`).
Limit: no journey expires RUM rows physically. `ingested_at` is server-stamped, so no old RUM partition can be produced through real ingest. Expiry rests on the declaration plus TASK-009's generic hourly proof.
Commands:
- `mise run test:rum:journey`;
- `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all -E 'test(/expiration/)' && cargo nextest run --locked -p wyrd-testing --test forge -P journey --run-ignored=all -E 'test(/partition_expiry::/)' && cargo nextest run --locked -p wyrd-cli --test cli -P journey --run-ignored=all -E 'test(/expiration_journey::/)'"`: 2, 4 and 1 passed.

### S05b — Setup and presentation

Maps: REQ-001, REQ-028, REQ-029.

Exercise install/relay/config diagnostics and actual explorer empty/error/denied/populated states in both modes/narrow widths. Assert the developer journey works without adding a consent policy engine.

Proof owner/tier: Real retention/storage/API/browser journey and full integrated meter seam; no imposed 30-day or consent gate, no new benchmark/framework requirement.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: journey "the explorer names an empty tenant, a missing application and a refused reader" (line 432) asserts:
- the empty state "No browser applications yet" after exactly one read (the applications list);
- "No application named X", listing the real applications;
- a reader with `cards:read` but no `bifrost_query:read` sees `WYRD_PERMISSION_403_DENIED_RBAC`, "Not authorized".

The S02a journey asserts the populated sessions, errors and performance states and the `rum-setup` line (Service, environments). Collector diagnostics (`diagnostics()`) are asserted in S02b and S02c. The setup reference is `docs/src/content/docs/reference/browser-rum.md`. Screenshots of sessions, session, error, error-source-hidden, performance, empty and denied, in light and dark at 1280 and 390, are written by setting `WYRD_UI_CAPTURE_DIR` on the S02a command (28 PNGs reviewed). Commands: as in S02a, plus `mise run ui:check`.
Mock: no approved RUM mock exists (`design/observe-rum-dashboards.md`). The page reuses mock idioms: crumbs, pagehead, tabs, `.seg` range, tables, Drawer, EmptyState. A Browser tab was added to the Observe tabs. A RUM 404 shows the generic notFound problem because RUM codes are not in `ui_problem_examples.json`. These were sent to the orchestrator at the midpoint; no ruling has been received.

### S05c — Shared accounting before review

Maps: REQ-001, REQ-028, REQ-029.

With TASK-003 and TASK-004 integrated, collect/retry actual events and upload/reconcile maps, then read real usage. Assert accepted data counts once and sampled-away events add no stored ingress. This must pass before TASK-008 full review; closeout rechecks rather than supplies missing task proof.

Proof owner/tier: Real retention/storage/API/browser journey and full integrated meter seam; no imposed 30-day or consent gate, no new benchmark/framework requirement.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (after merging TASK-004):
- `usage_source` maps `BifrostNamespace::Rum => UsageSource::OtherManaged` (unit case in `usage::tests::inclusion_excludes_bookkeeping_and_keeps_sources_closed`).
- An uploaded source map's inventory fact carries an `ObjectIntake` keyed by its artifact id (`rum/service.rs` `record`), so its content counts once as `ObjectContent`. A deletion carries none.
- Journey `rum::accepted_events_and_source_maps_count_once_in_usage`: a batch is ingested, retried, and replayed under a new batch id (receipt 0 accepted / 2 duplicates), and one map is uploaded. After the usage projection:
  - `ObjectContent` grows by exactly the map's bytes, with 1 object and 0 rows;
  - `OtherManaged` rows grow by at least 2;
  - Bifrost holds the session's 2 events once.
  - Another projection after deleting the map leaves `ObjectContent` unchanged.
- Sampled-away sessions send nothing, so they store nothing (S02b).

`mise run test:rum:journey`: 7 and 1 passed.
Limit (accepted by the orchestrator): `OtherManaged` also counts the tenant's own audit-log and object-inventory rows, which the ingest and read calls generate. The journey can therefore assert only a lower bound on event rows, not an exact count. Exactly-once counting of event rows rests on the Scribe batch fence, shown by stored-once rows in S01b; on TASK-004's generic proof that an accepted, retried append counts once; and on the meter unit case above.

## Verification and handoff

Browser-safe TypeScript unit/Playwright fixtures, real application/ingest/read machine journeys, source-map CLI/storage integration and production RUM browser runner.

Owning lanes: `mise run ui:check`, `mise run ts:test:unit`, `mise run ts:typecheck`, `mise run test:bifrost:journey:server`, `mise run test:storage:e2e`, `mise run codegen:check`, `mise run check:tenant-isolation`.
Use the focused subset while iterating, plus applicable format/lint/typechecks and
changed storage/SQL/dependency boundaries from the runbook. Full integrated journey
lanes belong to closeout; do not rerun broad aggregates as a checklist per scenario.
For every new test record its exact supported runner/selector before RED, with
repository-managed services. Do not add benchmarks or weaken gates.

### UI Bifrost query audit

The BFF forwards one server read per section. Every server read is tenant-scoped through the caller's connection. Every Bifrost statement filters `application_id` and an `ingested_at` range, is bounded, and aggregates in SQL. `components::rum::sql::tests::every_read_is_few_pruned_bounded_statements` pins this. The explorer journey pins the HTTP reads per load and, since r1, the actual Bifrost executions through `bifrostReadDecisionCount`, which counts the Oracle's audited read decisions.

Since the UI performance remediation, every page read is one `GET /v1/rum/explorer` request; see "UI performance remediation" below for the per-page counts.

| Page load or interaction | Server reads | Bifrost statements |
| --- | --- | --- |
| `/rum`, with or without `?app` | one explorer read (selector page + application + tab) | the tab's 1 |
| `?tab=performance` | one explorer read | 1 |
| open a session or error | one explorer read of that detail only | 1 (error: +1 artifact SELECT, ≤1 object read per distinct map) |
| close a drawer | none | 0 |

Commands:
- `CARGO_BUILD_JOBS=8 CARGO_INCREMENTAL=0 mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=components::rum::sql::tests::every_read_is_few_pruned_bounded_statements)'`: 1 passed;
- the S02a journey (lines 375, 381, 399, 404, 418, 441): no read is repeated, and nothing else is read.

### REQ-030

Architecture and docs were updated in a78dedb26:
- `architecture/wyrd-design.md` § Browser RUM;
- `architecture/bifrost-design.md` (`bifrost.rum.events`);
- `architecture/wyrd-security-posture.md` (RUM authority);
- `docs/src/content/docs/reference/browser-rum.md`;
- regenerated `docs/public/llms*.txt` and `api/errors.md`.

Generated projections: TS error codes and resources, wire types from `wyrd-spec`, and the Python `.pyi`. Commands: `mise run docs:check` (0), `mise run codegen:check`.

### Integration with TASK-001, 003, 004, 005, 006, 007 and 009

`change/wyrd-ui-refresh` 7a875f1fb was merged as 0ecd9828b.

Conflicts were resolved by keeping both sides:
- `wyrd-design.md` and `wyrd-security-posture.md`;
- `wyrd-client` and Rust SDK exports;
- `BUILTIN_TABLES` (now 17) and `ObjectOrigin`;
- `gen_schemas.rs` and `gen_ts_types.py`;
- the CLI client imports;
- `scribe_outbox.rs` (`ScribeTable::ALL` now 13, and the `Rum`/`UsageDelivery` arms);
- the Observe layout tabs (Dashboards and Browser);
- the Python module registration;
- the Rust integration `main.rs`;
- TS `index.ts` (the `Rum` and `Usage` classes).

`card-types.ts` and `index.d.ts`/`index.d.cts` were regenerated (`mise run codegen:regen`, `ts:build`), not hand-edited. The RUM Bifrost read gained `profile: false`. Integration changes are recorded under S03b, S05a and S05c.

Final checks on candidate ad331ad9a, each exit 0 (`CARGO_BUILD_JOBS=8`):
- formatting and static checks: `mise run fmt`, `lints`, `codegen:check`, `check:tenant-isolation`, `docs:check`, `ui:check`, `ts:typecheck`, `ts:test:unit` (159 passed), `ts:format` (no diff), `cargo check --workspace --all-targets --locked`, `git diff --check change/wyrd-ui-refresh...HEAD`;
- focused unit tests: `vala-bifrost-redux` `tables::` (63) and the three usage and declaration selectors; `wyrd-server` `components::rum::` and `scribe_outbox::` (34);
- `mise run ts:build ::: ts:build:testing ::: build:server`, then the journeys:
  - `test:rum:journey` (7 + 1);
  - `ts:test:rum:journey` (2);
  - `py:test:rum:journey` (2);
  - the S02a UI browser command (4);
  - the expiration journeys under S05a.

### r1 remediation (TASK-008-R1)

The review findings are in `review/TASK-008-r1/findings-validation.md`, and the dispositions are in `implementation-plan.md` (2026-11-26). Commands ran with `CARGO_BUILD_JOBS=8`, and Postgres commands ran through `scripts/postgres/with-test-postgres.sh`.

| Finding | Fix | Proof |
| --- | --- | --- |
| FIND-1 paused delivery | `deliver` in `browser.ts` returns without sending unless the collector is `started`. The timer, `flush`, `visibilitychange` and `pagehide` all deliver through it. | Unit: `a stopped collector sends nothing when the page hides, and delivers its queue once after restart` covers both lifecycle events, delivery once on restart, and `clear` before restart. It fails on the pre-fix source. Browser: `a reused XHR records each request once and a stopped page sends nothing as it hides` asserts nothing relayed while stopped, the six held events delivered once on resume, and the cleared action never relayed. |
| FIND-2 XHR reuse | Each `send` adds its own `abort`/`loadend` listeners and removes them when the request settles. A reopen settles any listeners still attached: a request that finished but whose `loadend` has not reached the SDK yet (the app reopened it from its own `loadend`) records normally; an unfinished one records as `aborted`. Application listeners are never touched. | Unit: `a reused XMLHttpRequest records one resource per request` covers success, success, abort, success, a mid-flight reopen, and a reopen from the app's `loadend`. It fails on the pre-fix source and on a retire-only reopen. Browser: the same journey asserts `/api/one` ok, `/api/two` ok, `/api/three` aborted, `/api/four` ok through the real relay. |
| FIND-3 expired object | `resolve` maps a typed `StorageError::ObjectNotFound` to an unavailable map. Any other storage error stays `WYRD_SERVER_503_SERVICE_UNAVAILABLE`. | Rust journey `rum::an_expired_map_object_leaves_the_error_readable` removes the object from storage while its index row stays listed. A source reader and an event-only reader both read the error with `unavailable`, no frames, the original stack and no source text. Replacing the map directory with a file still fails the read with 503. |
| FIND-4 bounded offload | `source_map::off_worker` runs map work on `spawn_blocking` behind a process-wide `Semaphore` of 2 permits, following the `wyrd-auth` KDF pattern. Upload validation and all of read-time decoding and lookup go through it, with no queue or cache. | Unit `components::rum::source_map::tests::map_work_runs_off_the_worker_and_stays_bounded`: two held decodes take both permits, a third waits, every decode runs off the async worker thread, and the peak is 2. The late, mismatched, debug-id and expired-map journeys pass. |
| FIND-5 cleanup owner | No repository cleanup owns completed RUM maps: the storage sweeper only reclaims multipart and idempotency state. The owner is the deployment's bucket lifecycle rule. `reference/browser-rum.md` § Expiring source maps gives the object path `<data_tenant_id>/rum/<application_id>/<artifact_id>` and an S3, GCS and Azure rule scoped to `<data_tenant_id>/rum/`, with a warning not to match the tenant prefix, which also holds Cards and Bifrost. It also notes that an expired map stays listed and counted until it is deleted through the route. The `wyrd-design.md` retention bullet now names this owner. | Documentation, plus the FIND-3 journey, which removes the object exactly as a lifecycle rule would. |
| FIND-6 execution counts | The UI journey fixture exposes `reads()` over the existing `bifrostReadDecisionCount` probe. | `ui-rum.integration.test.ts` lines 382–455 and 480. Each tab load, open drawer and closed drawer issues exactly the planned Bifrost executions (table below); any extra execution fails the exact assertion. |
| FIND-7 Python contracts | `wyrd/rum/__init__.pyi` defines a TypedDict for every RUM input and result, with `RumEvent` as a union tagged by `kind`. Required fields are required, and `#[serde(default)]` or skipped `Option` fields are `NotRequired[... \| None]`. `release` is required on `RumSourceArtifactIdentity`, and no `Any` or `Mapping[str, Any]` remains. `tests/integration/test_rum.py` now uses these types, with a `cast` for its deliberately malformed batch. | `tests/typecheck/rum_contracts.py`: valid batch, range, identity and typed reads pass `assert_type`. `ty` must reject a missing `release`, an unknown `kind`, an unknown resource `outcome`, and indexing nullable `frames`; unused ignores are errors, so each rejection is checked. |
| FIND-8 `# Errors` | Accurate `# Errors` sections were added to every changed fallible RUM item: `wyrd-client` `read`/`send`/`encode`; `wyrd-spec` `text`/`bounded`/`measure`/`trace_hex`; the routes `application`/`body`/`query`; the service helpers `conn`, `application`, `view`, `stage`, `record`, `delete_object`, `artifact`, `readable`, `query`, `stored`, `RowContext::row` and the `Columns` readers; and `source_map` `vlq`/`shifted`. | Source scan of every changed RUM `.rs` file: no fallible non-test item lacks `# Errors`. `mise run fmt` and `mise run lints` pass. |

Actual Bifrost executions in the explorer journey:

| Flow | Executions |
| --- | --- |
| empty tenant `/rum` | 0 |
| sessions tab | 1 |
| open a session from sessions | 2 |
| close that drawer | 1 |
| errors tab | 1 |
| open an error from errors | 2 |
| performance tab | 3 |
| performance with an open error | 4 |
| close that drawer | 3 |

Checks on this candidate, each exit 0:
- `mise run fmt`, `mise run lints`, `mise run codegen:check` (no contract change), `mise run docs:check` (after `docs:generate` refreshed `llms-full.txt`), `mise run ui:check` (161 unit tests), `mise run ts:format`, `mise run ts:typecheck`, `mise run ts:test:unit`, `mise run py:format`, `mise run py:lints`, `mise run py:typecheck`, and `git diff --check`;
- `cargo nextest run --locked -p wyrd-server --lib -E 'test(components::rum::)'`: 5 passed;
- `mise run ts:build ::: ts:build:testing ::: build:server`, then:
  - `mise run test:rum:journey`: 8 + 1 passed, including `rum::an_expired_map_object_leaves_the_error_readable`, `rum::source_maps_resolve_privately_and_late`, `rum::debug_id_maps_resolve_by_build_identity` and the CLI `rum_journey::injected_maps_upload_and_resolve_by_debug_id`;
  - `mise run py:test:rum:journey`: 2 passed;
  - `mise run ts:test:rum:journey`: 2 passed;
  - `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cd crates/wyrd/wyrd-server/wyrd-ui && WYRD_UI_INTEGRATION=1 pnpm exec vitest run src/lib/ui-rum.integration.test.ts"`: 5 passed.

Earlier usage, expiration and SDK evidence still applies: r1 changed none of those owners.

### r2 remediation (TASK-008-R2, FIND-2 reuse from `onload`)

The record is `review/TASK-008-r2/TASK-008-R2-xhr-onload-reuse.md`. When an application's `onload` handler reopened and resent the XHR, the first request's trailing `loadend` settled the second request while it was only OPENED, and the second request's real completion was then lost.

Fix in `browser.ts`: the instrumentation's `loadend` listener settles only when it sees readyState `DONE`. The XHR spec reaches DONE before every terminal `loadend` (load, error, abort, timeout), so a `loadend` seen in another state is always the trailing event of a request the application has already reopened. The open hook still settles the previous request directly: as finished when it is DONE, and as `aborted` when reopened mid-flight. Application listeners are untouched.

Proof:
- Unit `a reused XMLHttpRequest records one resource per request`. The fake now fires `load`/`error`/`abort` before `loadend`, as browsers do. It adds an `onload` reuse (`/api/seven` then `/api/eight`): after the first request's `loadend`, no `/api/eight` resource exists yet, and both requests then record `ok` with status 200 and 201. The repeated-success, abort-then-success, mid-flight reopen and `onloadend` reopen expectations are unchanged. This case fails on ad9094f56 with `/api/eight` recorded early. Selector: `npx vitest run tests/unit/browser-rum.test.ts -t "reused XMLHttpRequest"` in `sdks/wyrd-sdk-ts/wyrd`.
- Browser journey `a reused XHR records each request once and a stopped page sends nothing as it hides` adds an `onload` reuse (`/api/five` then `/api/six`) through the real relay. It asserts exactly one `ok` resource for each, and 8 held, then delivered, events. Against the ad9094f56 SDK build it fails on the resource list; with this fix it passes.

Checks, each exit 0: `mise run fmt`, `ts:format`, `ts:lints`, `ts:typecheck`, `ts:test:unit` (114), `ui:check` (161), `browser-rum.test.ts` (15), then `mise run ts:build` and `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cd crates/wyrd/wyrd-server/wyrd-ui && WYRD_UI_INTEGRATION=1 pnpm exec vitest run src/lib/ui-rum.integration.test.ts"`: 5 passed. Trace propagation (main journey) and stopped collection (unit and journey) still pass.

### r3 remediation (FIND-2 reuse from `onabort`)

The record is `review/TASK-008-r3/findings-validation.md`. When an application's `onabort` handler, installed before `send`, reopened and resent the XHR, the handler ran before the SDK's abort listener. The patched `open` then finished request one with `aborted` still false and recorded it as an error.

Fix in `browser.ts`: `XMLHttpRequest.prototype.abort` is patched to mark the current request aborted before calling the native `abort`. This is the conventional approach; Datadog's RUM SDK does the same. The mark is the request's existing `onAbort` closure, held in a per-object `WeakMap` and cleared when the request settles. Listener order no longer matters, and the `abort` listener stays for any abort that does not go through `abort()`.

Proof:
- Unit `a reused XMLHttpRequest records one resource per request` adds the order where the application's abort handler reuses the object (`/api/nine` aborted, `/api/ten` sent from `onabort`). It asserts:
  - one `aborted` result for `/api/nine`, with no status;
  - nothing for `/api/ten` until it completes;
  - then one `ok` result for `/api/ten` with status 204.

  Every earlier step and assertion is unchanged. This case fails on 9a0f807cd.
- Browser journey `a reused XHR records each request once and a stopped page sends nothing as it hides` adds the same order through the real relay (`/api/seven` aborted, `/api/eight` ok), now with 10 held, then delivered, events. It fails against the 9a0f807cd SDK build and passes with this fix.

Checks, each exit 0: `mise run fmt`, `ts:format`, `ts:lints`, `ts:typecheck`, `ts:test:unit` (114), `ui:check` (161), `browser-rum.test.ts` (15), then `mise run ts:build` and `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cd crates/wyrd/wyrd-server/wyrd-ui && WYRD_UI_INTEGRATION=1 pnpm exec vitest run src/lib/ui-rum.integration.test.ts"`: 5 passed.

### Earlier final verification (candidate a78dedb26 plus the evidence commit)

Every command was run with `CARGO_BUILD_JOBS=8 CARGO_INCREMENTAL=0`; each exited 0.

Formatting and static checks:
- `mise run fmt`, `mise run py:format` and `mise run ts:format`, then `git diff --exit-code` (no change);
- `git diff --check change/wyrd-ui-refresh...HEAD`;
- `mise run lints`;
- `mise run py:lints`;
- `mise run codegen:check`;
- `mise run check:tenant-isolation`;
- `mise run ts:typecheck`;
- `mise run ui:check`;
- `mise run docs:check`.

Tests and journeys:
- `mise run ts:test:unit`;
- `mise run test:rum:journey`: 5 and 1 passed;
- `mise run py:test:rum:journey`: 2 passed;
- `mise run ts:test:rum:journey`: 2 passed;
- the S02a UI command: 4 passed;
- `mise run test:storage:e2e`;
- `mise run test:bifrost:journey:server`.

`ts:test:rum:journey` and `test:storage:e2e` failed once in the batched run, then passed alone. The first failure was a migration test's `PoolTimedOut` connecting to the test Postgres. The second was an Azurite HEAD 403 during a Card upload. No RUM code was involved.

`test:bifrost:journey:server` had one failure: `verification_runtime::pending_cancellation_records_cancelled_status` expected `value IS NULL`. Since 70f4d5b6d, a cancel status row keeps its error in `value` (`ScribeWrite::status` rustdoc). The test now expects the error. Command: `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && mise exec -- cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all -E 'test(=verification_runtime::pending_cancellation_records_cancelled_status)'"`: 1 passed. The other 65 tests in the lane passed.

Update owning architecture/contracts and consumed generated/client projections
within this task's scope (REQ-030). UI changes use `$wyrd-ui` and compare actual
production against the approved mock where one exists. New durable/client behavior
requires real user journeys on every surface it ships, not disconnected fixtures.

Return IMPLEMENTED with evidence and behavioral/TDD status to the orchestrator;
that is not task PASS. The orchestrator invokes independent Codex `$wyrd-task-review`
on an immutable candidate. On FIX_REQUIRED, the original implementer uses
`$wyrd-implement` with the review-produced remediation, fixes it in the same worktree,
updates evidence and returns for focused re-review. Do not self-review, merge, push,
spawn a reviewer or rewrite approved behavior. A material ambiguity returns
SPEC_REVISION_REQUIRED with the exact missing decision; ordinary private mechanics
remain implementation-owned.

### UI performance remediation (UIPERF-008-1..6)

Requirement: `review/ui-performance-audit/TASK-008.md`. All six findings are fixed; none is disputed. Fix commit: `0203ea967`.

#### Fixes

- **UIPERF-008-1.** `rum_source_artifacts_current` replaces the history read. It is one statement: `unnest` of the requested paths and of the debug ids, each `CROSS JOIN LATERAL ... ORDER BY uploaded_at DESC, artifact_id DESC LIMIT 1`. It returns at most one row per identity, keeps tombstones (`deleted`), and projects only identity, artifact id and deletion. Migration `20261125008100_rum_read_indexes.sql` adds the two non-live history indexes the audit named. The debug-id-to-path fallback is unchanged.
- **UIPERF-008-2.** `map_work` builds the distinct live-artifact work list before any I/O. `resolve_maps` reads each artifact once, including a missing object, which becomes `None` and is never retried. It takes the decode permit before the GET (`source_map::admit`), runs at most `DECODE_PERMITS` at a time (`buffer_unordered`), resolves only that map's frames, and drops the bytes. Mapping status is still computed for event-only readers.
- **UIPERF-008-3 and UIPERF-008-6.** `RumSql::performance` is one statement over one scan of the application's pruned range, so a read is one Bifrost execution, one SYSTEM lookup and one table scan (r1: it was a `UNION ALL` of four scans).
  - The scan groups once, keyed by kind: a vital by view and name, keeping its latest sample (`last_value(value ORDER BY client_time, sequence)`); a resource by name and method, with its exact `percentile_cont` p75 and failures; a view by sampling rate, with per-vital support sums.
  - The outer levels read only that grouped result, never the table again: the vital p75 is the exact `percentile_cont` over the views' latest samples. Window sums over the view rows give total views, per-vital support and the distinct-rate count (one view row per rate). `row_number` per kind keeps the lowest `MAX_SAMPLE_RATES` (16) rates and the slowest resources up to the row limit.
  - Rows are tagged `vital`, `view` (each carries the coverage totals) and `resource`. An empty range returns no rows and zero coverage.
  - `RumPerformance.sample_rate_count` (wyrd-spec, regenerated) gives the true distinct-rate count, and the page shows "and N more rates" when the list is cut.
  - A CTE would not do this: DataFusion inlines each reference as another scan, so every level reads only the level below it.
- **UIPERF-008-4.** New `GET /v1/rum/explorer` (`RumExplorerQuery` → `RumExplorer`, with per-section `problems`). It does one application statement (selector page and selected row together), resolves the event table once, authorizes each section, and runs the view and the detail concurrently. In the UI:
  - `rum/+layout.server.ts` reads the URL untracked and makes the one first-paint read (selector, application, view, drawer).
  - `(explorer)/+layout.ts` tracks only `app`/`range`/`tab` and fetches the view alone through the BFF `rum/explorer/+server.ts`.
  - `(explorer)/+page.ts` tracks only `session`/`error` and fetches the detail alone. Closing a drawer fetches nothing.
  - A first-paint read is reused only for the URL it was read for, until the first navigation away (`spentBoots`, a `WeakSet` of markers that holds no data).
  - A missing `?app=` costs one lookup and no view or drawer read.
- **UIPERF-008-5.** `RumApplicationPage {after, limit}` (default 100, 1..=500) is a keyset page on `(tenant, name)`. Readable Service families are pushed into SQL before the LIMIT (`service_name = ANY`). One extra row is fetched to set a truthful `next_after`. The selected application is read by its key in the same statement, whichever page it is on. The Rust, Python and TypeScript SDK `applications(page)` calls project it. When `next_after` is set the selector shows "More applications"; each click reads the next page once through the BFF `rum/applications/+server.ts` and appends it. Nothing pages automatically.

Managed-column ruling: none applicable, and no query changed. Every RUM statement filters `application_id` (a Bloom key) and the `ingested_at` partition range. None rebuilds Service, version or environment through joins, attribute maps or Card lookups. Adding `service_name =` would be wrong: an application's Service can be reassigned (`upsert_rum_application`), and the filter would hide events ingested under the earlier Service.

#### Closure table

| Finding | Required proof (audit) | Test | Assertion | Selector | Result |
| --- | --- | --- | --- | --- | --- |
| 008-1 | one artifact SELECT; ≤ one row per requested identity under heavy history; deleted latest stays unavailable; indexed probes, not a history scan | `wyrd-sql queries::rum::pg_tests::current_artifacts_probe_one_newest_row_per_identity` | 5,000 superseded uploads per identity → exactly 2 rows; the tombstoned newest debug row returns `deleted = true`; `EXPLAIN` shows only Index Scans on the two history indexes | `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-sql --lib --run-ignored=all -E 'test(/queries::rum::pg_tests::/)'"` | PASS |
| 008-1 | exactly one artifact SELECT per error request, at runtime | `wyrd-ai::integration rum::an_error_read_matches_maps_once_and_resolves_the_reader_once` | 20-frame stack, map uploaded twice → `StatementCapture` over the `get_error` handler span records exactly 1 statement on `wyrd.rum_source_artifacts`; 20 frames resolved | `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=rum::an_error_read_matches_maps_once_and_resolves_the_reader_once)'"` | PASS |
| 008-1, 008-3 | one SYSTEM lookup per Bifrost execution, at runtime | same | same capture: `get_error` span → exactly 1 `wyrd.auth_service_accounts` statement; `get_performance` span → exactly 1 | same | PASS |
| 008-1 | deleted map stays unavailable end to end | `wyrd-ai::integration rum::source_maps_resolve_privately_and_late`, `rum::an_expired_map_object_leaves_the_error_readable` | tombstoned or expired map → `Unavailable`; stack kept | `mise run test:rum:journey` (`-p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(/^rum::/)'`) | PASS (10/10) |
| 008-2 | 50 frames through one absent object → exactly 1 GET; one present object → 1 GET | `wyrd-server components::rum::service::tests::fifty_frames_through_one_map_read_its_object_once` | read counter == 1 for absent and present; absent → `[None]`; present → 50 resolved frames | `cargo nextest run --locked -p wyrd-server --lib -E 'test(/components::rum::/)'` | PASS |
| 008-2 | multi-map concurrency ceiling; one GET per distinct map | `...::distinct_maps_read_once_each_under_the_decode_ceiling` | 16 frames over 8 maps → each id read exactly once; peak in-flight ≤ `DECODE_PERMITS` | same | PASS |
| 008-2 | tombstones never read; work follows distinct artifacts | `...::object_reads_follow_distinct_live_artifacts_not_frames` | 2 work entries for 53 frames; tombstone absent | same | PASS |
| 008-3 | Performance = one Oracle execution; open detail adds one | `ui-rum.integration.test.ts` › "a shop collects…" | `?tab=performance` → `ui.reads() - before == 1`; `tab=performance&error=…` → `2`; close → `0` | `WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-rum.integration.test.ts` (under `with-test-postgres.sh`) | PASS (5/5) |
| 008-3 (r1) | one scan of the events range, from the physical plan | `wyrd-server components::rum::sql::tests::performance_scans_the_range_once` | the statement plans in DataFusion over a table with the events schema; the physical plan holds exactly 1 `DataSourceExec`, and the statement runs over an empty range with no rows. Against the previous `UNION ALL` statement it failed with 4 | `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(/components::rum::/)'` | PASS (9/9); RED on the old statement: `left: 4, right: 1` |
| 008-3 (r2) | exact p75 over each view's final vital; superseded and lower-sequence updates excluded | `wyrd-server components::rum::sql::tests::performance_takes_each_views_final_vital_exactly` | the real `RumSql::performance` statement over a populated in-memory events table: 4 views and 6 LCP samples. v1 is superseded by a later client time (100 → 900); v2 has two samples at an equal client time, where sequence 4 (200) beats sequence 3 (600). The result is exactly `[("LCP", 4, 525.0)]`. Aggregating every update would give 550 over 6 views, and the lower sequence would give 675. Mutation check: `sequence DESC` in the ordering → `("LCP", 4, 675.0)`, failing | `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(=components::rum::sql::tests::performance_takes_each_views_final_vital_exactly)'` | PASS; module `test(/components::rum::/)` 10/10 |
| 008-3 | unsupported coverage, exact totals, rate and resource bounds through the real server | same file › "unsupported vitals stay unknown…"; `rum::performance_bounds_its_rates_and_counts_them_exactly` | `supported_views < total_views`; 17 views → total = supported = 17; 17 rates → 16 listed, count 17; `limit = 1` → 1 resource. This journey seeds no vitals, so the exact-p75 proof is the r2 owner row above | above | PASS |
| 008-4 (r1) | the composed deep-link read runs one application statement, at runtime | `wyrd-ai::integration rum::a_deep_link_reads_its_application_once` | real `GET /v1/rum/explorer?app=storefront&tab=sessions&session=…&applications=true`: `StatementCapture` over the `get_explorer` span records exactly 1 statement on `wyrd.rum_applications`; no problems, the selector page lists `storefront`, the application is `storefront`, sessions lists the seeded session, and the timeline has its 1 event | `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=rum::a_deep_link_reads_its_application_once)'"` | PASS |
| 008-4 | detail only on open; zero calls on close; range change does not list; deep link one read; `app=gone` (with a detail) one read, no doomed reads | `ui-rum.integration.test.ts` › "a shop collects…", "the explorer names an empty tenant…" | hop log equals `[GET /v1/rum/explorer?app=shop&session=…]` (1 exec); close → `[]`, 0 execs; range → `[…?app=shop&tab=sessions]` (no `applications`); deep link → one read, 2 execs; `app=gone&session=…` → one read, 0 execs | as above | PASS |
| 008-5 | bounded page, truthful continuation, refusal of bad sizes | `wyrd-ai::integration rum::applications_list_in_bounded_pages` | limit 2 → `[basket, catalog]`, `next_after = catalog`; next page → `[profile, storefront]`, `next_after = None`; limit 0 and 501 → `WYRD_RUM_400_INVALID_REQUEST` | `mise run test:rum:journey` | PASS |
| 008-5 | family filter before LIMIT; selected app outside the page; one statement | `wyrd-sql queries::rum::pg_tests::application_page_filters_families_before_its_limit` | 30 apps, every 3rd readable, limit 4 → `app-00,03,06,09` plus selected `app-29`; limit 0 → empty; no Seq Scan | pg selector above | PASS |
| 008-5 | selector reaches applications past the first page; selected app past the page stays selected; one request per asked page; no automatic paging | `ui-rum.integration.test.ts` › "a tenant with more applications than one selector page reaches the next page in one request" | 102 apps, `?app=zz-100` → one hop `GET /v1/rum/explorer?app=zz-100&tab=sessions&applications=true`, 101 options, `zz-100` selected; "More applications" → exactly one hop `GET /v1/rum/applications?after=zz-098`, options = all 102 names in order, button gone, `zz-100` still selected | UI file command above | PASS (6/6) |
| 008-5 | zero listing requests on tab or drawer changes | `ui-rum.integration.test.ts` | every post-paint hop lacks `applications=true` | as above | PASS |
| 008-6 | more distinct rates than the bound; exact totals; bounded list with truthful count | `wyrd-ai::integration rum::performance_bounds_its_rates_and_counts_them_exactly` | 17 rates → `sample_rate_count == 17`, `sample_rates.len() == 16` (lowest, in order), each vital 17/17 views; `limit = 1` → 1 resource | `mise run test:rum:journey` | PASS |
| 008-6 | replace the GROUP-BY-means-bounded assertion | `wyrd-server components::rum::sql::tests::every_read_is_few_pruned_bounded_statements` | every read is one statement bounded by LIMIT, or for Performance by `place <= 16` on the rate rows; the result-cardinality proof is the 17-rate journey row above | unit selector above | PASS |

Disclosed limits:
- There is no selector search; the selector pages by "More applications" only.
- `GET /v1/rum/explorer` is an HTTP and BFF surface only; the SDKs project the paged listing, not the explorer.

#### Before → after

H = BFF→Rust HTTP requests. P = task-owned Postgres SELECTs (application/listing, SYSTEM principal per Bifrost execution, artifact match). B = Bifrost executions. Waves = sequential BFF→server request rounds.
- Before counts are the audit's source-derived counts. The pre-fix journey assertions, which ran green at `ea8f60ea1` during the measurement run, match its H and B.
- After counts are this commit's journey assertions (H, B) plus the server code path (P).

Latency is wall time in Chromium. A page load runs from `page.goto` until its section renders. An interaction runs from the click or Escape until its result renders or detaches. Each figure is the median of 5 runs, against the RUM journey's `WyrdTestServer` and repository Postgres, at `ea8f60ea1` and at `0203ea967`.
- Seed: tenant `TENANT`, 1 RUM application (`shop`), 2 sessions, 2 views (`/`, `/checkout`), 4 resources, 2 errors (`TypeError`, unhandled rejection), 1 action, the browser's vitals, and 1 uploaded source map.
- The measurement block was temporary and is not committed.

| Page / interaction | HTTP requests before -> after | SQL/Bifrost statements before -> after | Sequential waves before -> after | Measured load latency before -> after |
| --- | --- | --- | --- | --- |
| `/rum` sessions, no `app` | 2 -> 1 | P3+B1 -> P2+B1 | 2 -> 1 | 181 ms -> 109 ms |
| `?tab=errors` initial | 2 -> 1 | P3+B1 -> P2+B1 | 1 -> 1 (2 -> 1 without `app`) | 188 ms -> 128 ms |
| `?tab=performance` initial | 2 -> 1 | P5+B3 -> P2+B1 | 1 -> 1 (2 -> 1 without `app`) | 218 ms -> 170 ms |
| Session deep link | 3 -> 1 | P5+B2 -> P3+B2 | 2 -> 1 | 136 ms -> 118 ms |
| Error deep link (stack) | 3 -> 1 | P6+B2 -> P4+B2 | 2 -> 1 | 159 ms -> 136 ms |
| Open session drawer | 3 -> 1 | P5+B2 -> P2+B1 | 1 -> 1 | 216 ms -> 104 ms |
| Open error drawer over errors | 3 -> 1 | P6+B2 -> P3+B1; GETs ≤F -> ≤K | 1 -> 1 | 219 ms -> 202 ms |
| Close session drawer | 2 -> 0 | P3+B1 -> 0 | 1 -> 0 | 5 ms -> 5 ms (the old drawer detached before its reload finished; the reload's work still ran) |
| Close error drawer over performance | 2 -> 0 | P5+B3 -> 0 | 1 -> 0 | 194 ms -> 27 ms |
| Change range | 2 -> 1 | P3+B1 -> P2+B1 | 1 -> 1 | 119 ms -> 101 ms |
| Switch tab to performance | 2 -> 1 | P5+B3 -> P2+B1 | 1 -> 1 | 216 ms -> 208 ms |
| Empty tenant | 1 -> 1 | P1+B0 -> P1+B0 | 1 -> 1 | not measured (unchanged count) |
| Missing `?app=gone` with a session | 3 -> 1 | P3+B0 -> P1+B0 | 1 -> 1 | not measured |
| Selector next page (tenant with > 100 applications) | unreachable (only `?app=`) -> 1 per click | -> P1+B0 per click | -> 1 | not measured (new interaction) |

Performance scan (r1). Each Performance row above is unchanged in H/P/B; it scans the events range once instead of four times. Measured comparison: the same workload, `rum::performance_bounds_its_rates_and_counts_them_exactly` (17 views and 17 resources over 17 rates), with a temporary loop of 15 timed `rum.performance` reads after one warm-up. Two runs were made with each statement on the same candidate, swapping only `sql.rs`/`service.rs`. The loop is not committed.

| Statement | Run 1 median | Run 2 median |
| --- | --- | --- |
| previous `UNION ALL`, 4 scans | 93.17 ms | 81.49 ms |
| single scan | 90.43 ms | 79.75 ms |

The single scan does not worsen latency; at this seed size the difference is within run-to-run spread.

Raw runs (ms):
- Before: sessions 181,189,176,181,173; errors 193,174,179,188,191; performance 251,218,213,202,220; session link 136,127,134,144,160; error link 159,171,143,170,155; open session 220,217,216,120,122; close session 5,5,4,5,6; open error 219,223,223,216,209; close error/perf 307,292,190,194,186; range 119,112,133,122,116; tab 209,217,226,206,216.
- After: 139,109,147,98,107; 127,128,130,162,119; 180,241,170,154,143; 134,110,118,115,126; 136,136,119,135,143; 104,104,113,104,114; 6,4,4,5,5; 104,212,200,216,202; 25,27,32,5,27; 101,94,96,106,113; 203,214,208,216,205.

#### Commands (all at `0203ea967` unless noted)

- `mise run fmt`, `mise run lints`, `mise run py:format`, `mise run py:lints`, `mise run ts:format`, `mise run ts:lints`, `mise run ts:typecheck`, `mise run ui:check`, `mise run codegen:check`, `mise run check:tenant-isolation`: all pass.
- `cargo nextest run --locked -p wyrd-server --lib -E 'test(/components::rum::/)'`: 8 passed.
- `cargo nextest run --locked -p wyrd-spec --lib -E 'test(/rum/)'`: 15 passed.
- `wyrd-sql` RUM pg tests (selector above): 2 passed.
- `mise run test:rum:journey` (Rust SDK 10 passed, CLI `rum_journey`), `mise run ts:test:rum:journey`, `mise run py:test:rum:journey`: all pass.
- `(mise run ts:build ::: ts:build:testing ::: build:server && mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-rum.integration.test.ts)`: 5 passed.
- Runtime statement pins and selector paging, after merging `change/wyrd-ui-refresh`: the `rum::an_error_read_matches_maps_once_and_resolves_the_reader_once` selector above, 1 passed; the UI file above, 6 passed; `mise run fmt`, `mise run ts:format`, `mise run ts:lints`, `mise run ui:check`, `cargo clippy --locked -p wyrd-ai --tests --all-features -- -D warnings`, `git diff --check`: all pass.
- r1 (UIPERF-008-3 single scan, UIPERF-008-4 explorer pin): `cargo nextest run --locked -p wyrd-server --lib -E 'test(/components::rum::/)'` 9 passed; Rust SDK RUM journey (`-E 'test(/^rum::/)'`) 11 passed with the new statement, and the new `rum::a_deep_link_reads_its_application_once` passed after its auth header fix; CLI `rum_journey` 1 passed; `mise run build:server` then the UI file, 6 passed (Performance B1, open-detail +1, close 0); `mise run fmt`, `cargo clippy --locked -p wyrd-server -p wyrd-ai --tests --all-features -- -D warnings`, `git diff --check`: all pass. No contract changed, so codegen was not rerun.
- r2 (exact vital proof, after merging `change/wyrd-ui-refresh` at 21a88d55d): the owner selector in the r2 row, 1 passed; `cargo nextest run --locked -p wyrd-server --lib -E 'test(/components::rum::/)'`, 10 passed; `mise run fmt`, `cargo clippy --locked -p wyrd-server --tests --all-features -- -D warnings`, `git diff --check`: all pass. Test-only change: no journey, timing or codegen rerun.
