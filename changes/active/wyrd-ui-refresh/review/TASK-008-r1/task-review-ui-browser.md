# TASK-008 r1 — Browser and UI boundary

Subject: base `7a875f1fb`, candidate `fbd2d725663449ade9a33256917d9b1b27e1b25c`; cumulative two-dot diff. Source and tests remained unchanged.

Authority read: approved spec revision 4, TASK-008, root and TypeScript SDK AGENTS.md, maintainer style, Browser RUM architecture, UI brand DESIGN.md and wyrd-ui skill. Used the revised external wyrd-task-review skill, TESTING.md, implementation-execution.md and spec-driven-development.md, plus the current external implementation-plan.md. The 2026-11-26 no-mock ruling applies: Browser is assessed against existing approved idioms and the spec. Historical TDD ordering is not a finding. No benchmark requirement was imposed.

## Boundary coverage

- REQ-027/S02a–c: followed browser-only package export, configuration, session/sample/filter controls, navigation, resource hooks, error capture, web-vitals callbacks, delivery queue/retries and diagnostics. The entry imports only web-vitals at runtime and type-only generated contracts. Source-level byte accounting uses JavaScript string length rather than UTF-8 bytes; this is recorded as an audit observation, without a separate retained defect proposal in this report.
- REQ-028/S03a–b: followed browser trace allowlists and relay fixture into real server ingestion, then URL-driven explorer loads, session/error drawers, performance, permission refusal and trace navigation. Existing assertions exercise actual Chromium, the built browser entry, customer relay using the Node SDK, WyrdTestServer/Postgres/Bifrost and the production BFF.
- REQ-029/S04a–c, S05a–b: inspected real-browser resolved error and event-only source-hidden assertions, setup/relay reference and UI mapping statuses. Server artifact custody/expiry is covered by the separately assigned data boundary.
- Presentation: source uses Crumbs, pagehead, tabs, segmented range, tables, Drawer and EmptyState; light/dark tokens and narrow layouts preserve the same structure. Test capture covers light/dark at 1280 and 390. This review could inspect the capture code and recorded results, but did not independently render screenshots. No approved RUM mock exists, so no mock-gap finding is proposed.

The existing browser unit tests cover many happy/negative paths but do not exercise the two supported lifecycle/resource cases below.

## Actual Bifrost query audit

Owner chain: rum/+page.server.ts lines 30–47 → server-side admin read/browser session transport → components/rum routes → service.rs → RumSql → ScheduledQueryCaller. Application listing is Postgres, not Bifrost. The page has no separate BFF data endpoints or client-side analytic aggregation.

| Page or interaction | RUM HTTP reads | Actual Bifrost statements when the table exists |
| --- | --- | --- |
| Empty tenant | applications | 0 |
| Sessions/app/range load | applications + sessions | 1 |
| Errors load | applications + errors | 1 |
| Performance load | applications + performance | 3, concurrently |
| Session drawer from Sessions | applications + sessions + timeline | 2, concurrently |
| Error drawer from Errors | applications + errors + error detail | 2, concurrently, plus map metadata/object work |
| Close drawer | applications + selected tab | 1 for Sessions/Errors, 3 for Performance |
| Explicit URL combining Performance and a drawer | applications + performance + detail | 4; detail independent of the tab |

Without app in the URL, selection waits for the applications list. With app, reads start concurrently. No per-row Bifrost N+1 exists. Opening/closing drawers reruns the underlying list; each load does one list read. Performance runs three scans over the same application/time range, separated by kind (vital, view and resource); session/error detail adds another same-table/range scan. This is the concrete combinable-read boundary for reconciliation with the maintainer hard rule. It does not justify a new generic query framework.

RumSql adds application_id and half-open ingested_at predicates to every statement. Tenant restriction is supplied by service.rs query's tenant-bound SystemReadAuthority, rather than literal tenant SQL. Grouping, exact percentile_cont and latest-vital row_number occur in SQL. The service sums the already grouped sampling-rate view counts to produce total/supported coverage. No approximate percentile is used. Domain review owns the tenant authority and persistent-data correctness check.

The production browser test counts forwarded HTTP operations (ui-rum.integration.test.ts lines 375–418); the SQL test every_read_is_few_pruned_bounded_statements counts generated statement strings and checks predicates/aggregation. Together these document current counts, but neither counts executed Bifrost statements at the runtime boundary. This distinction should be preserved in the final query-proof assessment.

## Proposed findings

### UI-BROWSER-01 — Stopped collector transmits on page lifecycle events

Classification: INCORRECT. Authority: REQ-027 start/stop/clear host controls; browser.ts stop documentation and Browser RUM reference explicitly say stop collection and delivery. Scenario S02b intends those controls to govern delivery.

Location: sdks/wyrd-sdk-ts/wyrd/src/browser.ts lines 736–741 (visibilitychange/pagehide), 513–525 (deliver), 778–784 (stop).

Starting state and trigger: a started collector holds a queued action; the host calls stop(), then the user hides or navigates away from the page. Expected: delivery remains paused and the queue remains available for start() or clear(). Actual: both lifecycle handlers call deliver(true) without checking state, and deliver has no stopped-state guard; nextBatch drains and POSTs the retained event while diagnostics still say stopped. A normal host consent/pause decision therefore does not prevent the next lifecycle event from transmitting its queue.

Focused current-source reproduction: `MISE_STATE_DIR=/tmp/wyrd-review-ui-mise-state MISE_CACHE_DIR=/tmp/wyrd-review-ui-mise-cache mise exec -- node --input-type=module`. The harness read the candidate browser.ts, stripped TypeScript with node:module stripTypeScriptTypes, replaced only web-vitals registration with no-op callbacks, and used an EventTarget page plus a recording fetch. initBrowserRum(signals=['action'], session.storage='memory', flushIntervalMs=60000) → addAction('queued_before_stop') → stop() produced state=stopped, queued=1, delivered=0, sent=0. Dispatching pagehide produced state=stopped, queued=0, delivered=1, sent=1. The candidate source was not edited.

Smallest correction: enforce paused delivery at the existing delivery owner for lifecycle and timer entry points, preserving queued data, restart delivery and clear semantics. Closure: stopped visibilitychange and pagehide send nothing; start delivers the retained event once; clear prevents later delivery. Add focused browser unit coverage and exercise the stopped lifecycle in the existing real-browser relay journey. This finding was requested for an independent source check and is confirmed by this boundary review.

### UI-BROWSER-02 — Reusing XMLHttpRequest creates phantom resource events

Classification: INCORRECT. Authority: REQ-027 fetch/XHR resource collection; REQ-028 measured resource/performance exploration. Scenario S02a covers real XHR resources but only creates a fresh object for one send.

Location: sdks/wyrd-sdk-ts/wyrd/src/browser.ts lines 697–714, especially abort/loadend registration at 705–712.

Starting state and trigger: an application reuses a completed XMLHttpRequest object for a second request. Expected: one resource event per completed request, with that request's URL, status, timing and correlation. Actual: each send adds permanent abort and loadend listeners. The second completion fires the first request's retained listener and its new listener. Subsequent requests amplify duplication and carry stale URL/start/trace fields, corrupting request counts and performance distributions.

Focused reproduction used the same current-source Node harness approach and an XMLHttpRequest EventTarget whose send dispatches loadend. One object sent GET /first, then GET /second; after flush, captured resource paths were exactly [/first, /first, /second], all on the fixture shop origin. This demonstrates the listener ownership defect; real XHR/browser integration remains the required closure tier.

Smallest correction: retire each request's abort/loadend hooks when that request settles, using the existing instrumentation owner. Preserve abort/error status and tracing behavior. Closure: reuse one actual browser XHR for several successful requests and an abort followed by success; assert exactly one resource per request, accurate URL/outcome/trace, and no stale listeners changing later requests. A focused unit and extension of the existing browser→relay→server journey suffice; no new framework or durable state is needed.

## Execution and limits

- `mise run ts:test:unit` could not start: mise attempted a trusted-config symlink under read-only ~/.local/state. Redirecting MISE_STATE_DIR and MISE_CACHE_DIR to /tmp made mise exec available (pnpm version 11.20.0).
- This review checkout has neither browser dist nor installed Vitest. The warm task worktree has dependencies, but pnpm exec there attempted a temporary write in that read-only worktree and failed EROFS. These are setup limits, not product findings. No full browser journey was rerun.
- Two focused current-source in-process reproductions above executed successfully and emitted the stated outputs. They are structural/behavioral defect evidence, not a replacement for the existing full browser journey requirement.
- Supplied S02/S03/S05 evidence records four passing real-browser tests and thirteen browser unit cases. Their assertions and dependency boundaries were inspected. Screenshot render claims remain supplied evidence, not independently observed pixels.
- No production source, tests, package files or generated outputs were changed. Only this review report was written.

Boundary recommendation: FIX_REQUIRED for UI-BROWSER-01 and UI-BROWSER-02, pending separate findings validation and overall coverage reconciliation.
