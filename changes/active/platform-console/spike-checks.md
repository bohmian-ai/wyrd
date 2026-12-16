# Parallel spike work and evidence

[Approved scope](spec.md#approval-scope-for-revision-4) · [Paired audit](design/react-runtime-audit.md) · [Design](design/notes.md#spike-scope-update--2026-12-16)

## Starting state and integration

Use this checkout’s committed packet, including the five reference PNGs
in `design/refactor/`. The [final review](review/rev4-spike-recheck/verdict.md)
covers revision 4 of both tasks. Its checksum identifies the original
planning workspace before these checkout instructions and cleanup of
whitespace and broken historical links in design notes. The approved spec, tasks,
render files and review records are unchanged.

The common UI code baseline is `2e3712c5bb076bae572a68610d93b67b437ddbdf`.
Start both task branches at the same published `spike/platform-console`
commit containing this packet. Checking out the earlier code baseline
alone would omit the tasks. Use a separate worktree per implementer.
Preserve the spike branch and integrate both results there. Keep full
Git history for the historical comparisons in TASK-001. Paths in the tasks start at
`crates/wyrd/wyrd-server/wyrd-ui/` unless stated otherwise.

- TASK-001 owns route loaders, actions, revalidation, URL parsing, transitions,
  board state and query construction. It also wires restored controls and
  their accessible states in the existing markup. It owns shared package
  changes, MetricsExplorer, ReviewReportDrawer, Home, PR and settings data.
- TASK-002 owns typography, theme, login, tenant navigation and Recent,
  ShellFrame, execution presentation, TraceWaterfall and inspector layout.
  Use the current props on the spike. No second loader, local result cache or
  new query. TASK-002 alone edits tenant-layout.tsx, preserving its identity
  refresh and letting TASK-001 change settings counts at tenant-settings-layout.
- Both branches can render Verify, execution, Observe and trace detail from
  day one. TASK-001 owns tenant-verify.tsx, tenant-verify-execution.tsx,
  tenant-observe.tsx and tenant-observe-trace.tsx through their calculations
  and callbacks. TASK-002 changes their returned layout and component
  composition only. Keep the current ShellFrame tools/status/children,
  LiveTraceWaterfall selection callback and execution select/link signatures.
  In RecordTable keep TASK-001 behavior and TASK-002 density. In
  VerificationExecution retain TASK-001 selection-to-data requests and
  TASK-002 rendering. Layout the existing filters area on the visual branch.
  Style the real WHERE editor after combination. Never fake matching data.
- TASK-001 owns the board proxy and all existing journey changes.
  TASK-002 may capture reply status on the same entry on its isolated
  branch for the stale switch proof. Retain just TASK-001's status
  field and callback at integration. TASK-002
  adds visual tests in the named DOM files and uses the running host for
  captures. If a real-browser test needs the shared board fixture, append
  a separately named test at the end of board.integration.test.ts. Keep
  both additions on integration. Do not broaden the Rust harness file list.

Run each branch's first proof independently and finish its focused checks
against its own base. The person combining the changes takes the verified
TASK-001 result first and layers TASK-002's view edits onto it. For shared
JSX retain the live state, refusal branches, handlers, URLs and form bindings
from TASK-001 inside TASK-002's layout. Bind its editor, graph and inspector
to those actual owners. Confirm one frame, one selected ID, one support
request per change and one accessible instance of each action. Do not take
either route wholesale. The combined checks in TASK-002 are milestone
evidence, not a prerequisite to starting either task.

## Test protocol

Use the spike's mise environment. Before focused Vitest runs from repository
root, prepare the linked SDK and built UI package in that checkout.

```sh
mise run ts:build
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui install --frozen-lockfile
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui package
```

Rebuild the package after shared edits. Each command marked planned below
names a test to write during implementation. For every behavioral step
write that test first, run against the current behavior, record the wrong
observable result, make the smallest fix, rerun and refactor. Characterize
already working variants before touching them and repeat afterward. If a
new helper is missing drive the existing public caller first. Build errors,
empty filters, unavailable data and timeouts prove nothing. Use the step's
command again after refactoring. Append actual selector, SHA or working
diff identity, assertions, RED, GREEN, repeat results and limits under that
step. Record only real observations. Do not commit screenshots over references.

For a board test use the exact title following the step's filter in
`app/lib/board.integration.test.ts`. The wrapper starts the real PostgreSQL
fixture and production BFF with Chromium. Its Rust owner
`identity_ui_e2e::board_ui_journey` passes WYRD_UI_BOARD_FILTER to Vitest.
Require the inner title to run. The Rust wrapper alone is insufficient.
The board starts without verification workers. Keep its cancelled and
pending members intact. Use TASK-001 step 3’s dev:full for settled runs.
Use the same origin, signed-in contexts and seeded times as the existing
tests. Run existing controls before new mutations on the shared board server.
Keep step 5 before new execution seeds. Keep step 7's two-Service
check before graph and log-correlation trace ingest. Isolate subsequent
ingest with unique names/IDs and explicit scopes. Preserve this order
when combining board files. Keep the A/B 70/3 controls, seed dedicated matching subsets of 1/50
for counts and more than one page for pagination. Use the fixture's existing
credential exchange and public HTTP helpers for additional seed data.
Gate the actual proxy response by matched operation and request identity,
observe the expected intermediate UI, then release it. Do not use sleeps.
Never include credentials, cookies or raw protected bodies in evidence.

## Read proof

Capture each action from just before navigation until the response, hydration
and dependent requests settle. Isolate a single tick for Live. Extend the board
recordingProxy in app/lib/board.integration.test.ts. Its baseline
Upstream stores method/path/sql only. Assign each request a sequence
before forwarding, decode query params from the existing buffered body,
record status and completion sequence on the upstream response, and
attach an awaitable release gate to a matching response before piping it.
Always release and clear gates in finally. Keep streamed bodies intact.
Use this recorder for upstream method, path, query text, ordered typed binds,
response status and start/finish order. Count browser document and data
requests separately. Assert the expected ID or error and the exact operations,
including 404s, redirects and identity. Use delayed siblings to prove overlap.
A positive matched query must register. Inject a duplicate in the test
recorder control and require the count assertion to reject it.

Repeat [the audit method](design/react-runtime-audit.md#method-and-limits)
with identical fixed windows, roles, records and warm session across the
spike, repaired and combined hosts. Count Oracle sealed cuts and request
SQLx events independently of HTTP, excluding background activity. Record
the exact query, sample count and waves. Use INV-005's Svelte comparison for
restored behavior. Never make a latency target from the local timings.
For changed query shapes inspect plans on large seeded data with the same
binds, checking bounded scans, pushdown and intended pruning. Preserve the
existing server owners' StatementCapture and EXPLAIN proofs for unchanged
operations. Run the existing PostgreSQL owner controls against the
repository test lifecycle from the spike root.

```sh
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cargo nextest run --locked -p wyrd-server --test integration -E "test(=pg_card_declaration_route::card_read_statements_do_not_grow_with_referencing_cards) | test(=pg_analytics::dashboard_pins_cost_constant_statements_whatever_the_panel_count)"'
```

Check both matches. wyrd_testing::StatementCapture observes SQLx inside
Rust handlers, never DataFusion. No PostgreSQL statement changes here.
For the changed UI-generated Bifrost statements use step 5's recording
executor at 1/50 as the UI statement capture and replay each recorded
SELECT with EXPLAIN via the same authorized query endpoint and params
outside the counted interval. Compare to the unfiltered plan, including
bounded input and event/result time predicates, selected join, predicate
before aggregation and no added sort or full-history scan. Run on the
populated dev:full dataset after a successful batch. Do not claim proxy traffic proves internal counts. Where an
owner probe or required plan cannot be obtained, report the exact missing
evidence and keep the check open. INV-004 excludes server and harness Rust
edits. No full verification-engine work, new endpoint, dependency, SDK or
brand revision, unrequested benchmark or general UI rollout.

## Repeat controls

From each checkout run the focused tests again and `mise run ui:check`
(typecheck, package build and Vitest). For UI-only changes this is the
owner lane. Keep existing formatting and run `mise exec -- git diff --check`.
For the combined milestone run these sequentially, using one build at a time.

```sh
mise run ui:check
mise run test:board:ui
mise run test:identity:ui
```

Preserve the existing board controls for dashboard brush/reset, tenant
changes, paging, Live, authority changes, exact Verifier links, cancellation
origin and model paging. Keep login/SSO, recovery, session binding and
refusal coverage. Use the full board and identity selections above for the
integrated run. Broader unrelated suites belong to change review.

## Worker-backed browser tests

For TASK-001 steps 2–3 only. These planned tests need workers, which
the board server deliberately omits. Use a fresh `mise run dev:full`
(default local GitHub and MockServer) per selector, after running the
ordinary review control on an unchanged stack. Use only this disposable
development tenant. Never target real GitHub. Run the focused commands
from a second terminal at the same checkout. Prepare the production
host and Chromium once per changed build.

```sh
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui build
mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec playwright install --only-shell chromium
```

Plan `app/lib/spike.integration.test.ts` alongside board.integration.
Extract the existing recordingProxy and production BFF launch into shared
test support parameterized by server/origin, retaining the board defaults.
Use the dev server at 127.0.0.1:8080 and the printed UI origin. Map
Chromium to the isolated recording BFF as in the board test. Sign in
through the local development User form. No fake execution response.
Use 300s bounded readiness polling of status and authorized queries,
outside request marks. Allow the enclosing Vitest test longer than
the readiness wait. Always close browser, child, proxy and mock rules.

For setup only, run a temporary Python fixture with the existing
`target/dev/wyrd-example-py-venv/bin/python` under mise from the repository
root. Use the SDK's existing local dev configuration. Follow
`scripts/dev/review_repository.py` for connection view, Repository
declaration and GithubConnection.review_pull_request. Reuse the dev
Repository name, host and repository_id. Declare temporary Verifier
YAMLs with distinct names and exact references, then the next selected
Repository revision bound to just those Verifiers on pull_request.
Do not invoke the script's single-binding assertion or wait for all
members to settle. Verify the new selected version and bound UIDs
before admission. Review local PR 1 with a fresh per-case idempotency
key. Return host, repository ID, generation, admitted execution IDs
and exact Verifier refs to Vitest. Use the public SDK only. Leave
example files, Rust, migrations and SDK code unchanged.

### Execution fixture

Use the `SIGNED_REVIEW` Verifier in pg_github_pull_request_extraction.rs
as the approval shape. The paging-only version omits pr and changes,
keeping the independent signoff action and approved requirement.
For the execution case use pr, signoff and an independent Agent step
draft after pr. Use tool_names [fs.write, publish], the installed mock OpenAI deployment and the Agent
input binding pattern in examples/review-a-pull-request/verifier.yaml.
Bind pr to steps.pr.output.pr. Put a unique test marker and {{pr}}
in a single user message. Keep the gateway route and gpt-4o, omit the
example reviewer’s response_format and other prompt inputs.
Give draft only fs.write and publish as in pg_durable_verifier_work.rs
agent_publications_reach_a_recovered_consumer.

Use a higher-priority, marker-specific OpenAI chat expectation on
dev:full's MockServer, matching the existing request path and response
envelope in tests/fixtures/mockserver/expectations.json. Gate the first
response with a test callback until Chromium reads running and the
pending signoff. Release a tool call to fs.write for /work/report.md
containing exactly `spike-report` in UTF-8, then publish with name report
and that path, then a final message. Sequence responses by tool messages
and distinguish retries by tool call IDs. Wait for the real publication
and approval. Never simulate status, a decision, bytes or continuation.
Remove only this test's expectations in finally.
