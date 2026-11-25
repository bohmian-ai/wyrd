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
`rum::a_batch_lands_once_with_server_context` reads `bifrost.rum.events` directly. It shows `application_id`, `subject_card_uid` (the exact Service version) and `release` stamped by the server, plus timeline, sessions and error groups. `mise run test:rum:journey` (runs `cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(/^rum::/)'` on repository Postgres): 3 passed.
RED observed: the first run failed at `rum.rs:182` (`retry ingests: WriterUnavailable { table: "bifrost.rum.events" }`). Scribe rejected the retry terminally because it restaged its fenced batch id with a fresh `ingested_at`. Fixed in 557fe3919: rows now carry the receipt's durable `accepted_at`. Then GREEN.
Not yet covered: the Python and TypeScript (N-API) surfaces.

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

`mise run test:rum:journey` (runs `cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(/^rum::/)'` on repository Postgres): 3 passed. TDD: these tests were written after the implementation and passed on their first run, so no RED was observed.

### S02a — Browser collection

Maps: REQ-027.

Install the browser-safe entry, initialize configured collection and trigger actual navigation/SPA, fetch/XHR, error/named-action/performance events. Assert real relay/server delivery without native/privileged imports.

Proof owner/tier: Real browser SDK → relay → server journey plus browser unit cases;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02b — Host controls

Maps: REQ-027.

Start stopped or stop active collection, clear queued data and restart with configured sampling/session/filter/redaction. Assert documented host controls without mandatory consent wiring or accidental sensitive scraping.

Proof owner/tier: Real browser SDK → relay → server journey plus browser unit cases;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S02c — Vitals and endpoint failure

Maps: REQ-027.

Exercise latest/final per-view vital samples, unsupported APIs and endpoint outage. Assert units/coverage, missing unknown and bounded nonblocking batching/retries/drop diagnostics.

Proof owner/tier: Real browser SDK → relay → server journey plus browser unit cases;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03a — Allowed trace propagation

Maps: REQ-028.

Issue allowed application API and third-party requests. Assert only configured origins receive W3C context, backend correlation respects authority and untraced resources remain valid.

Proof owner/tier: Browser → real application relay/server trace/Bifrost → RUM explorer journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S03b — RUM analysis

Maps: REQ-028.

After TASK-003 integrates, inspect real session/error/performance views and shared charts, then revoke viewer/payload rights. Assert refusal and no RUM data in platform diagnostics.

Proof owner/tier: Browser → real application relay/server trace/Bifrost → RUM explorer journey;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S04a — Matching map upload

Maps: REQ-029.

Upload matching release/path or debug-ID artifacts with scoped CI client/CLI and generate a real browser error. Assert private exact-identity resolution with original stack/status preserved.

Proof owner/tier: Actual CI-tool/client → storage/inventory/index → resolver → browser error journey; owner seam tests for bounded parsing;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: `rum::source_maps_resolve_privately_and_late`. A `rum_source:write`-only CI principal uploads a map through `Rum::upload_source`. The error then resolves to `webpack://src/math.ts:1:1` `add`. The minified frame and the original stack are preserved, and `sourcesContent` never appears in the response. Bounded parsing is covered by `components::rum::source_map::tests` (3).
RED observed for the `sourceRoot` join: `resolves_minified_locations` failed, then GREEN after the fix. `mise run test:rum:journey` (runs `cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(/^rum::/)'` on repository Postgres): 3 passed.
Limits:
- debug-id artifacts are validated on upload but not used for resolution;
- the CLI `wyrd rum sourcemaps` and a real-browser error are not yet built.

### S04b — Late and mismatched maps

Maps: REQ-029.

Upload a mismatch then the correct late map for an existing error. Assert no mismatched resolution, reprocessing on correct arrival and no arbitrary frame-URL fetching.

Proof owner/tier: Actual CI-tool/client → storage/inventory/index → resolver → browser error journey; owner seam tests for bounded parsing;

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: the same journey uploads two mismatched maps, one for another release and one for another path, and the error stays `unmatched`. A late, correct map then resolves the already-stored error at read time. Resolution reads only uploaded private objects, keyed by release and URL path, and never fetches frame URLs. `mise run test:rum:journey` (runs `cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(/^rum::/)'` on repository Postgres): 3 passed.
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

`mise run test:rum:journey` (runs `cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(/^rum::/)'` on repository Postgres): 3 passed. TDD: written after the implementation; no RED observed.

### S05a — Configured expiry

Maps: REQ-001, REQ-028, REQ-029.

Configure tenant event/map retention and expire via actual owners. TASK-009 owns event-table physical expiry under REQ-031; this scenario consumes its reviewed Forge/policy output. Source artifacts remain with the existing object inventory/storage cleanup owner. Assert cleanup and unavailable mapping after early artifact expiry without hidden copies or an imposed RUM default; no tenant event policy means retain.

Proof owner/tier: Real retention/storage/API/browser journey and full integrated meter seam; no imposed 30-day or consent gate, no new benchmark/framework requirement.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence (artifact half only): `rum::source_maps_resolve_privately_and_late` deletes the matching map with `Rum::delete_source`. The error's mapping becomes `unavailable`, the live list shrinks, and a repeat delete returns `WYRD_RUM_404_NOT_FOUND`. The object is deleted from storage and recorded as a `Deleted` `ObjectFact` (origin `rum_source`) in the tenant object inventory. `mise run test:rum:journey` (runs `cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(/^rum::/)'` on repository Postgres): 3 passed.
AWAITING_DEPENDENCY: the event half needs TASK-009's tenant-expirable declaration (REQ-031). Usage-meter wiring needs TASK-004 (`UsageSource::OtherManaged`, `ObjectFact.intake_id`).

### S05b — Setup and presentation

Maps: REQ-001, REQ-028, REQ-029.

Exercise install/relay/config diagnostics and actual explorer empty/error/denied/populated states in both modes/narrow widths. Assert the developer journey works without adding a consent policy engine.

Proof owner/tier: Real retention/storage/API/browser journey and full integrated meter seam; no imposed 30-day or consent gate, no new benchmark/framework requirement.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

### S05c — Shared accounting before review

Maps: REQ-001, REQ-028, REQ-029.

With TASK-003 and TASK-004 integrated, collect/retry actual events and upload/reconcile maps, then read real usage. Assert accepted data counts once and sampled-away events add no stored ingress. This must pass before TASK-008 full review; closeout rechecks rather than supplies missing task proof.

Proof owner/tier: Real retention/storage/API/browser journey and full integrated meter seam; no imposed 30-day or consent gate, no new benchmark/framework requirement.

RED target: the missing behavior asserted above through this actual consumer path;
record the exact failing assertion/command before implementing it.

Evidence: pending implementation.

## Verification and handoff

Browser-safe TypeScript unit/Playwright fixtures, real application/ingest/read machine journeys, source-map CLI/storage integration and production RUM browser runner.

Owning lanes: `mise run ui:check`, `mise run ts:test:unit`, `mise run ts:typecheck`, `mise run test:bifrost:journey:server`, `mise run test:storage:e2e`, `mise run codegen:check`, `mise run check:tenant-isolation`.
Use the focused subset while iterating, plus applicable format/lint/typechecks and
changed storage/SQL/dependency boundaries from the runbook. Full integrated journey
lanes belong to closeout; do not rerun broad aggregates as a checklist per scenario.
For every new test record its exact supported runner/selector before RED, with
repository-managed services. Do not add benchmarks or weaken gates.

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
