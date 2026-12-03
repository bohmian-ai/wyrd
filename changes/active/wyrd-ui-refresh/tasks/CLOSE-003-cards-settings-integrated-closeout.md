---
id: CLOSE-003
kind: implementation
status: complete
spec: SPEC-wyrd-ui-refresh
spec_revision: 8
obligations: [REQ-001, REQ-002, REQ-003, REQ-004, REQ-006, REQ-007, REQ-008, REQ-009, REQ-010, REQ-011, REQ-016, REQ-017, REQ-018, REQ-019, REQ-020, REQ-021, REQ-022, REQ-023, REQ-024, REQ-025, REQ-026, REQ-027, REQ-028, REQ-029, REQ-030, REQ-031, REQ-035]
start_after: [CLOSE-002]
review_after: [CLOSE-001, CLOSE-002]
---

# Reconcile Cards, Home and Settings, and verify the integrated UI refresh

## Outcome and scope

An engineer starts with failed executions and observed Services on Home, opens
an exact declaration, investigates through Observe/Verify or configurable charts,
and opens the actual chart query in Query. Administrators use bounded Settings
pages backed by the delivered accounting/policy sources. Browser teams can move
from collected events to sessions, performance and readable errors. These flows
must work together on the integrated candidate, under current permissions.

This final task reconciles original TASK-001–010 and their assigned remediations:
retain correct implementations/tests, implement the remaining approved queries
and consumer behavior, simplify or remove replaced machinery, and verify the
combined three-closeout result. It is not a fresh implementation of those tasks.
Own all non-deferred Card pages, Home, Usage, all four Gateway tabs, administration,
RUM, supporting analytics collections, Query/profile and platform final
reconciliation, required authority/contract updates and integrated proof.

Use the [finalized design](../design/closeout-003/README.md) and its linked
per-page SQL owners as implementation inputs. Later approved page contracts
supersede historical CLOSE-3 query shapes, budgets and deletion prescriptions.
Do not copy the historical draft into production or use a mock as evidence of
current behavior. The SQL folder's CLOSE-001 name does not assign these pages
to the predecessor. Requirements remain defined in [spec revision 8](../spec.md).

Observe/Verify/PR page reconciliation stays CLOSE-002; shared accounting/storage/
policy and adapted PR/Oracle foundations stay CLOSE-001. Experiment remains
deferred to verdict-response-mapping. No failed-requirement facet/column, new
lifecycle reducer, PromQL/custom metric function, generic API/preferences/query
framework, automatic all-pages loop, StatStrip redesign, benchmark campaign or
fourth closeout task. Do not merge or clean up frozen worktrees, adopt the
discarded TASK-001 branch, or add exploration SDK/MCP surfaces for RUM.

## Inputs, existing owners and delivered consumers

Execution starts after accepted CLOSE-002 output is available. Read actual
predecessor task/state/review records at that point; this plan grants no PASS.
[CLOSE-001 state](../closeout-001-state.md) currently records maintainer acceptance
of e3563a285. Consume its reviewed tenant policy/accounting/pricing/storage
projections, retained Oracle fixes and flat PR source. Its remaining Settings
`object_content` consumers and Gateway Settings UI are explicitly assigned here.
CLOSE-002 supplies the common execution-source/accepted-result calculation,
Metrics and SQL-owned chart-time behavior, and reconciled Observe/Verify/PR/UI
adapters. Use these delivered owners, not partial worktree files or a copied
private execution calculation. Do not reopen either predecessor's design.

UI paths below are relative to `crates/wyrd/wyrd-server/wyrd-ui/`. Server paths
are relative to `crates/wyrd/wyrd-server/src/`; SQL paths to
`crates/wyrd/wyrd-sql/src/queries/`. Paths guide discovery, not permitted-write lists.

| Area and existing owner | Input → change → consumer; approved implementation source |
|---|---|
| Card registry/lookup; `cards/{list,lookup,version_query}.rs`; UI `packages/ui/src/lib/cards.ts`, Card detail load/components | Exact readable Cards, manifests and related edges → shared narrow projections, ordered version pages and selected-only content → registry, headers, detail/Versions/YAML/Relationships. [All per-kind owners](../design/closeout-001-sql/cards/README.md), including Repository. |
| Home route and `src/lib/overview.ts`; existing Analytics server/SQL/executor/client owners | Registry inventory, shared selected executions and recorded Service entries → independent Home sections plus personal dashboard selection → real Home and existing Analytics clients. [Home owner](../design/closeout-001-sql/home/overview.md). |
| `src/lib/service-host.ts`, `service-charts.ts`, `subject-host.ts`, detail components; common Analytics/Oracle population planner | Exact declarations → declaration-only Overview/investigation links; family-name population → four removable starters and saved/declared charts. [Service](../design/closeout-001-sql/cards/service.md), [Model](../design/closeout-001-sql/cards/model.md), [Data](../design/closeout-001-sql/cards/data.md). |
| Settings Usage/Gateway routes, `src/lib/gateway.ts`; `components/usage/service.rs`, Gateway administration/views/PriceBook and SQL Gateway owners | Accepted accounting/policy sources and call facts → approved flat report/panel/metadata queries → existing report and four Settings tabs. [Usage](../design/closeout-001-sql/usage/overview.md), [Overview](../design/closeout-001-sql/gateway/overview.md), [Deployments](../design/closeout-001-sql/gateway/deployments.md), [Controls](../design/closeout-001-sql/gateway/controls.md), [Pricing](../design/closeout-001-sql/gateway/pricing.md). |
| Auth/principal SQL and existing compiled account views; Settings layout, Roles, People/Service accounts, AccountDrawer/GrantFields | Accounts/bindings/Groups/roles → bounded pages, batched enrichment and complete permission union → existing admin APIs, pickers and machine callers. [Administration contract](../design/closeout-003/administration.md) and [exact SQL](../design/closeout-001-sql/settings/administration.md). |
| `components/analytics/service.rs`, SQL `analytics.rs` and existing projections | Existing exact assets, current references and viewer authority → paged revisions/references with exact visibility → existing HTTP/client/SDK/CLI/MCP collections; no UI screen. [Contract](../design/closeout-003/analytics.md) and [exact SQL](../design/closeout-001-sql/analytics/collections.md). |
| `components/rum/{service,sql,routes,source_map}.rs`, SQL `rum.rs`, UI server `rum-explorer.ts` and Browser routes | Existing relay/ingest and source artifacts → approved independent event queries and cursor contracts → authenticated HTTP/BFF and TypeScript UI. [RUM owners](../design/closeout-001-sql/rum/README.md). |
| Query route/shared renderer, Oracle profile/protocol/history; platform telemetry adapter/trace reader and `src/lib/performance.ts` | Actual query terminal/profile and safe registered fleet sources → retain/reconcile workbench, history and protected platform views. Existing [Query design](../design/gateway-performance-query.md), [platform design](../design/platform-performance.md) and original TASK-006/007 evidence identify the owners. |

Keep every changed wire contract in wyrd-spec and update its existing consumers
together. This includes Card list ordering, Home Analytics projections, Role and
account access, analytics revision/reference continuation, RUM HTTP/UI types and
Usage/Gateway response changes. Regenerate consumed artifacts from owners;
author Python stubs where needed. HTTP/UI-only count/redacted-list optimizations
stay HTTP/UI-only. Preserve public library exports except the explicitly removed
unused RUM exploration-read exposures. Retain browser/relay/setup/map producers.

Select only the approved compact-count and redacted issuer/Operator/platform
directory behavior from PRINCIPALS afdca2754/bf52bb058/c842f26c9, using the
[disposition](../design/closeout-001-disposition.md) and historical
[salvage references](../design/closeout-proposal-r2/delete-list.md#branch-salvage-by-behavior).
They are read-only behavioral references, not commits/files to import wholesale.
Remove obsolete packed rows/decoders, full-family/all-reader crawls and their
structure assertions only as replaced by the current owning page agreement.
Preserve valid permission predicates, temporal price probes, retained map lookup,
typed report decoding and unrelated exported behavior.

## Acceptance scenarios and execution evidence

This ordered list is the evidence record. Add actual assertion locations,
focused commands/results, candidate/input identity, observed pre-fix failures
when available, and material limitations beneath the applicable entry. Scenarios
describe coverage, not separate implementation cycles. Retain existing correct
proof; do not manufacture tests for unchanged guarantees. Existing real-server
UI owners are `src/lib/ui-pages.integration.test.ts` and
`ui-library.integration.test.ts`; SQL/HTTP/SDK journey owners are named below.
Use WyrdTestServer/repository Postgres and native Bifrost fixtures at connected
boundaries, with pure logic tested once at its owner.

1. **Browse exact declarations and semantic versions.** With readable families
   exceeding the old 500-version cap, prereleases/build ties and neighboring
   denied versions, open registry rows, a header chooser, Versions, a diff and
   Relationships. The shared list owner returns the approved summary projection,
   server SemVer-descending pages; default
   registration ordering remains unchanged. Selected exact versions remain shown
   outside the loaded page; a missing/unreadable root never becomes latest or
   starts dependent reads. Related pages apply visibility before LIMIT, reuse
   outbound refs and never hydrate each row. Exercise the generated precedence
   migration/function/index and typed list option through existing registry
   Postgres/SDK journeys and production UI. Compare ordering against the existing
   SemVer owner, capture fixed page reads and native family/edge plans, including
   numerical prerelease identifiers and equal-precedence UID ties. For
   [Prompt comparison](../design/closeout-001-sql/cards/prompt.md#explicit-version-comparison),
   remove automatic Changed from/diff reads: Versions initially shows choices;
   only selecting an exact counterpart loads it for existing pure `diffPrompts`.
   Preserve counterpart identity and URL comparison/cursor state through Back/
   reload; no inferred predecessor or read of every comparison target. Other
   kinds' existing Files/YAML/version behavior remains intact. (REQ-001/030;
   Cards owners.)

   **Evidence (cards stream, `close003/cards`).**
   - Server: migration `crates/wyrd/wyrd-sql/migrations/20261201100100_card_list_order.sql`
     adds `wyrd.semver_precedence`, the generated `version_precedence` column and the
     `cards_family_version_page`, `cards_registration_page` and
     `cards_kind_registration_page` indexes. `ListCardsRequest.order` is
     `registration_asc` (default, unchanged) or `version_desc` (needs kind and
     name; pages read 51 and show 50; a version cursor is refused by the other
     order). List pages select the summary projection only.
   - SQL owner `crates/wyrd/wyrd-sql/src/queries/cards/list.rs` `pg_tests`:
     `version_pages_follow_semver_precedence_past_five_hundred_versions` (more than
     500 versions, numeric/alphanumeric prerelease ids, `+build` ties broken by
     UID, order checked against the existing `VersionBlock` SemVer owner),
     `version_pages_skip_denied_neighbouring_versions`,
     `orders_refuse_foreign_cursors_and_unnamed_families`,
     `pages_project_the_service_description_only`,
     `list_pages_read_their_order_indexes` (EXPLAIN on the family and registration
     indexes, no sort). `lookup.rs` `pg_tests` keep the related-page owner proofs
     (`related_cards_page_every_relation_in_one_statement_each`,
     `related_cards_bound_pages_of_zero_one_fifty_and_fifty_one`).
     `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner; cargo nextest run --locked -p wyrd-sql --lib -E "test(/queries::cards::(list|lookup)::pg_tests::/)"'`
     → 13 passed.
   - Public client journey: `crates/wyrd/wyrd-server/tests/integration/pg_card_declaration_route.rs:606`
     `family_versions_list_by_semver_precedence_through_the_public_client`; the
     wyrd-server integration lane ran 100/100. Python:
     `sdks/wyrd-sdk-python/tests/integration/cards/test_cards_crud.py::test_prompt_versions_page_highest_precedence_first`
     (`mise run py:test:cards:integration` → 11 passed). TypeScript wire types carry
     `CardListOrder` (`codegen:check` clean).
   - UI: the header chooser is a link whose `chooser` URL param (empty, or a
     cursor) opens one `cards.list` `version_desc` page of 50; closed it reads only
     `cards.get_by_ref`. The selected exact version is always shown, outside the
     page. Versions shows choices only; choosing a counterpart (`compare`,
     `compare_uid`) loads that one Card for `diffPrompts`; a missing counterpart is
     a comparison error, never an inferred predecessor. All tabs, chooser rows,
     compare choices, Used by and Relationships pages are real links, so Back and
     reload keep the state. Unit: `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.test.ts:448` and `:470`
     (zero version reads without a chooser, exactly one with chooser or Versions);
     `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-library.test.ts` "TASK-003: Validated portable rendering"
     and "TASK-003: Dependent loads and safe actions" (closed/open chooser, More,
     loader reads), "prompt definitions and comparisons preserve authored forms"
     (VersionDiff choices/comparison, Used by CardRefs). `mise run ui:check` →
     0 svelte-check errors, 199 vitest tests passed.
   - Browser journeys (`crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.integration.test.ts`): `:1803`
     card browsing and prompt comparison, `:1912` Used by 51 Agents, `:1962` 1001
     Agents (constant 3-read budget, none in Relationships), `:2959` development
     lifecycle Prompt compare. Run with
     `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t '<name>'`
     over the eight touched journeys (`:1803`, `:1912`, `:1962`, `:2032`, `:2959`,
     `:3107`, `:7125`, `:7477`): all eight pass (first run 4 passed/4 failed; the
     failures were stale assertions, fixed and rerun green). The development
     lifecycle failure was the `traceTotal` helper not accepting the "≈" estimate
     mark another commit added to Observe; the helper now accepts it.
   - Host journeys: `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-library.integration.test.ts`
     → 34 passed, 2 failed; both fixed (below and scenario 3) and rerun → 2 passed.
   - Host journey: `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-library.integration.test.ts` "TASK-003: Actual
     four-host foundation proof" now asserts the closed chooser reads no list
     (pre-fix failure observed: it expected `cards.list`).
   - Header registration time (restored; basis: the approved mock shows
     "registered <time> ago" in the Card header,
     `design/mock/src/pages/{Service,Model,Data,ServiceCharts}.svelte:28-29`, and no
     design passage removes it). The UI wire op `cards.get_by_ref` now answers the
     server's exact read `CardRead` (`card`, `created_at`, `updated_at`): the Node
     executor reads `GET /v1/cards/by-ref` through the host session's own GET
     (the SDK `Cards.get` drops `created_at`; no SDK change) and refuses a UID
     mismatch as `WYRD_SPEC_404_NOT_FOUND`; MCP keeps the full `cards.get`
     content. `readExactCard` is the one memoized read; `readCard` and the header
     project from it, so the header adds no read. Every host builds its executor
     as `nodeExecutor(session.client(), (path) => session.api('GET', path))`.
     Assertions: `ui-library.test.ts` header tests (closed header `time[datetime]`,
     open header "registered" text) and the Node by-ref path/UID-mismatch check in
     "execution reads run as the existing SDK, HTTP and MCP operations";
     browser journey `ui-pages.integration.test.ts:1803` asserts "registered" and a
     server `datetime` within the hour. Pre-fix failures observed: the GitHub
     Settings browser journey refused with `WYRD_CLIENT_400_CONFIG_INVALID` (hosts
     built the executor without the session GET, and a browser session has no
     bearer); the host journey "an exact Verifier definition and where it runs
     load through every authorized host" read its fixture as a bare Card. Both
     fixed. Rerun: `mise run ui:check` → 0 errors, 199 passed;
     `ui-library.integration.test.ts` → 36 passed; the nine affected browser
     journeys (`-t` over card browsing, Used by 51, 1001 Agents, exact Verifier,
     GitHub Settings, Service release, Model/Data, completed execution,
     session/drift/cited judgments) → 9 passed.
   - Limitations: no CLI `--order` flag (not in the read set).

2. **Inspect Service, Model and Data declarations.** Open exact versions with
   components, bindings, artifacts, inbound references and differing observation
   permissions. Service Overview renders declaration/configuration, graph and
   bindings using exact Card plus one inbound page, without telemetry/result or
   Verifier-label reads; removed Signals, By-component, attention/pass-rate and
   observed-correlation badges stay absent. Model/Data use exact Card, existing
   manifest and inbound page; no automatic telemetry/drift/all-Verifier crawl.
   Model investigation links preserve exact subject/range; Data follows a
   referencing Verifier to Verify rather than inventing a baseline Data-subject
   query. Selected file reads retain content permission and exact identity.
   Adapt existing real-server Card UI journeys to assert rendered content,
   navigation and absence of removed reads, retaining owner permission tests.
   (REQ-003/004.)

   **Evidence (cards stream).**
   - Removed machinery: `src/lib/overview.ts` service/subject telemetry, drift
     windows, per-subject and per-binding verdict groupings and their readers;
     `readVerification` now serves only Home's workload counts.
   - Service Overview reads `[cards.get_by_ref, cards.related]`; Model and Data
     `[cards.get_by_ref, cards.list_artifacts, cards.related]`; no `bifrost.query`.
     Unit: `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.test.ts:2734`, `:2835` (bindings and one "View
     verification" link over the resolved range), `:2867` (Model "Results in
     Verify" with `subject_card_uid`; Data schema with no drift).
   - Browser journeys: `:7125` Service (overview makes no `/v1/query` requests,
     View verification uses `service_name` over 6h, Versions highest first, a
     cards-only reader sees no errors); `:7477` Model and Data (rendered
     interface/artifacts/download with exact uid, 404 for a missing file, 403 for a
     Bifrost-only reader; Model Verify link `subject_card_uid` over 30d and Observe
     link over 6h; Data shows schema and Declared with its Verifier in
     Relationships as "used by Verifier/latency-drift", no "baseline" inference,
     no Observe/Query action; zero `/v1/query` requests).
     Pre-fix failures observed on the first run: the journey still asserted drift
     and telemetry panels.

3. **Read other Card kinds and Repository readiness.** Follow the distinct
   [Agent](../design/closeout-001-sql/cards/agent.md),
   [Prompt](../design/closeout-001-sql/cards/prompt.md) and
   [Verifier](../design/closeout-001-sql/cards/verifier.md) read sets: each shares
   one exact Card then two bounded related pages. Agent's outbound Prompt page
   intentionally includes specs for displayed definitions; its inbound page
   does not. Prompt Used by shows Agents only, without Route/Service columns or
   nested expansion; Other relationships excludes Agents and has its own cursor.
   Verifier Runs on includes Agent/Service owner specs for declared bindings/
   triggers; Other relationships excludes those kinds. Preserve exact Results
   in Verify navigation and remove the eager newer-version banner. No runtime
   charts, result fan-out or new Versions tabs are added. Mcp, Artifact and
   generic Trigger/Operator/Audit Overview reuse exact Card plus one inbound
   page; Files manifests/content load only on selection and YAML reuses the Card.
   Keep [Audit](../design/closeout-001-sql/cards/audit.md),
   [Operator](../design/closeout-001-sql/cards/operator.md) and
   [Trigger](../design/closeout-001-sql/cards/trigger.md) visible in inventory/kind
   filters. Their dedicated runtime/navigation/dashboard UX remains deferred;
   Audit Card inspection is separate from the existing audit log. Trigger and
   Operator are peer Cards reached through declared references, not Service
   components; do not add them to the Service component list.
   Repository browsing includes readable declared families and authorized
   reachable undeclared repositories, selected policy, version counts and honest
   readiness, through separate bounded page/count reads. Search/readiness changes
   reset the cursor and counts cover the full matching population; removing
   packing/full-version arrays must not erase reach or expose another viewer's
   connection. [Repository detail](../design/closeout-001-sql/cards/repository.md)
   uses the exact Card's `status.repository` for selected policy/access, removes
   `github.get_connection` and keeps Manage connection as an authorized link.
   Missing access/status remains unavailable without guessing why. Keep its
   latest-25 execution preview across Repository versions over the resolved 30d
   range, using shared Verify subject kind/name and optional flat PR metadata,
   then at most one displayed-Verifier label batch (skip when empty): three UI
   operations/three waves, zero connection requests. View all preserves filters/
   range in Verify; activity failure leaves policy readable. PR detail remains
   the delivered CLOSE-002 view. Use existing registry/Repository/GitHub journeys and
   UI consumers, not new dedicated runtime UX for the generic kinds.
   (REQ-001/030; per-kind Cards contracts.)

   **Evidence (cards stream).**
   - Agent/Prompt/Verifier: one exact Card then two bounded related pages with
     disjoint `kinds`; Prompt Used by is Agents only, Relationships excludes
     Agents; Verifier Runs on is Agent/Service, Relationships excludes them; the
     "You are viewing" newer-version banner is gone. Unit `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.test.ts:504`;
     journey `:2032`.
   - Repository detail reads only its Card (`status.repository`); access is
     `granted` when the status names a repository, else `unavailable` with no
     reason guessed; `github.get_connection` is removed; Manage connection,
     Verifier definition and View selected are links. The workspace reads
     `[cards.get_by_ref, bifrost.query, cards.lookup]` (three operations), plus one
     `cards.list` only with the chooser open. Unit `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.test.ts:1425`,
     `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-library.test.ts:4214`; host journey
     `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-library.integration.test.ts:2723` (Node and MCP agree; after
     disconnect the policy is `unavailable` from one `cards.get_by_ref`); browser
     journey `:3107` (after disconnect the detail says "Repository access is
     unavailable." while the index, which still reads the connection, says "No
     connection").
   - Repository index counts: one page statement and one count statement over
     the same filtered rows (`lookup.rs` `repository_listing_pages_and_counts_the_filtered_rows`,
     `five_hundred_families_page_with_their_selected_older_versions`). Pre-fix
     failure observed: the host journey expected `total` 3 for a filter matching
     one row; it is now 1.
   - Audit/Operator/Trigger stay in `CARD_KINDS` filters (compile-time exhaustive
     in `packages/ui/src/lib/schemas.ts`); no generic-kind runtime UX added.

4. **Investigate from Home.** Populate the delivered execution writer/checkpoint
   path, observed Service entries across versions and readable registry versions.
   Opening Home shows ten matching failed executions, twelve Service names
   ranked by errors then traffic with one batched trend read, Card counts/five
   recent registrations and two starter charts. Links open exact evidence or the
   agreed Service-name/range investigation. The recent-failure list uses Verify's
   input-recorded cohort and latest accepted failed verdict; the separate outcome
   chart uses result completion time, including earlier admission/in-range
   completion. Unselected queued results do not become failures in either view.
   No grouped action-needed panels, capped-population counts, browser analytical
   folding or Service pass-rate judgments return. Delay/deny one source: working
   sections render and start their own dependents immediately, without a global
   first-wave barrier or fabricated zeros. Assert seven API/five Bifrost maximum,
   two data dependency waves and empty failures/Services skipping their batch
   requests. Extend the existing Home browser journey; shared selected-result
   semantics are tested once at the delivered owner. (REQ-002.)

   **Evidence (home stream, `close003/home`).**
   - UI: `src/lib/overview.ts` keeps only the design's reads: `readServices`
     (one summary statement, operations = server/consumer spans or roots of a
     recorded `service_name`, ranked errors, operations, name, `LIMIT 12`) and
     `readTrends` (one `service_name IN (...)` statement over exactly those
     names, fixed slots from the range start, missing buckets 0); the two
     `HOME_STARTERS` panels (operations per bucket; completed outcomes by
     verdict through the shared `executionsCompleted()` source in
     `packages/ui/src/lib/schemas.ts`, which reuses CLOSE-002's
     `executionSource`). `src/routes/t/[tenantKey]/+page.server.ts` starts four
     independent chains (Home selection → its execution; failed executions →
     one Verifier lookup; Services → trends; inventory) with no barrier; an
     empty list skips its dependent request. Failures use the delivered
     `executions` RecordTable signal (`verdict = failed`, 10 rows).
   - Unit (`crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.test.ts`):
     `:2690` "Home starts each source at once and each dependent read as soon as
     its own source answers, within seven requests" (holds the Services summary
     while asserting the lookup and the execution already started; 7 requests by
     default, 4 for a saved empty layout with empty sources, a denied summary
     skips trends); `:2846` inventory order. `mise run ui:check` → svelte-check 0
     errors, 15 files / 203 tests passed.
   - Browser (`crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.integration.test.ts:7038`, replaces
     "Home counts what the server lists..."): `:7094` five Bifrost statements
     and only `GET /v1/analytics/home` + `POST /v1/analytics/dashboards/execute`
     on the analytics routes; the starters' answer sums to the administrator
     oracle's operations and holds the failed verdict; the failed execution
     links to `/verify/executions/{id}`; View all opens Verify `verdict=failed`
     over the 6 h range; `ledger` (1 failing server op) ranks above
     `assistant`, its row shows `1 · 100.0%`, Observe (spans, `service_name`)
     and Verify (`service_name`) links; inventory and recent five match the
     server; a Cards-only reader sees `WYRD_VALA_403_QUERY_FORBIDDEN` in place
     of Services, never zeros; phone order and `checkLayout`.
     `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'Home lists failed executions'`
     → 1 passed.
   - Removed: grouped action-needed panel, `readVerification`, `readActivity`,
     `readObserved`, `nameVerifiers`, `failedHref`, the Observe spans panel and
     the per-Service pass rate.
   - Limitation: the first-wave/second-wave timing is proven in the unit test;
     the browser journey checks counts and routes, not timing.

5. **Customize personal Home and Service Charts.** As two users in two tenants,
   remove starters, save/reopen an empty layout, reset Home and edit/copy existing
   dashboards. Home GET does not write; its tenant/principal pointer selects the
   ordinary authorized dashboard. Reset clears only the pointer; unavailable or
   denied selected assets stay explicit, not defaults. A committed create followed
   by failed selection retains that asset ID for retry; no duplicate save or
   compensating deletion. Existing base-revision conflicts preserve drafts.
   Service Charts uses the approved four removable RED/verification starters
   (four logical Bifrost statements), persists removals through dashboard revisions
   and does not run on Overview. Feed roots, server/consumer and other child spans
   across versions: the three RED charts use only server/consumer spans or roots,
   count operations per bucket-second, calculate recorded ERROR share as a SQL
   percentage, and return approximate p50/p95/p99 duration in milliseconds. Assert
   shared filters, range-start bins, at most 200 points per series and honest
   sparse/no-data states; the verification chart counts checkpoint-selected/direct
   outcomes by completion time through the shared source. Family mode aggregates the selected recorded
   Service name across versions; explicit exact mode elsewhere retains UID/direct
   component restrictions. Edited/saved SQL cannot escape the common planner's
   selected population or viewer authority; Open in Query reports actual scope.
   Family edits require family authority; exact-version readers gain no broader
   edit/data grant. Reuse Analytics/Oracle/SDK and browser journeys for pointer
   isolation, pin/archive/conflict/denial, population and saved-empty behavior.
   Assert Home saved-empty skips execution (six API/three Bifrost maximum),
   custom bounds 24 panels/four concurrent reads and request-local deduplication;
   no hidden defaults or extra batches multiply the cap. (REQ-002/003/007–011.)

   **Evidence (home stream, `close003/home`).**
   - Contract (`b4e6af31d`): `ResolvedPopulation` is tagged `exact`
     (`service`, `service_uid`, `component_uids`) or `family` (`service_name`);
     `ExecuteAnalyticsRequest.family`; `AnalyticsHome`,
     `SelectAnalyticsHomeRequest`; `GET|PUT|DELETE /v1/analytics/home`;
     migration `crates/wyrd/wyrd-sql/migrations/20261201110000_analytics_home_selections.sql`
     (RLS, composite FK, cascade on hard delete); Oracle
     `restrict_service_population` adds `service_name = name` to every scan in
     family mode and refuses a scan without the column; family runs need Card
     read on the whole family (`WYRD_REGISTRY_404_CARD_NOT_FOUND` otherwise); an
     unreadable family dashboard is refused, never omitted. Clients: Rust,
     Python (`.pyi` authored) and TypeScript `home`/`select_home`/`reset_home`;
     TS wire types regenerated through `scripts/gen_ts_types.py`.
   - SQL: `crates/wyrd/wyrd-sql/src/queries/analytics.rs`
     `pg_tests::home_selections_are_per_principal_and_tenant` (EXPLAIN on the
     selection key). `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-sql --lib -E 'test(/queries::analytics::/)'"`
     → 2 passed.
   - Server: `crates/wyrd/wyrd-server/tests/integration/pg_analytics.rs:2082`
     `home_points_each_user_at_an_ordinary_dashboard_of_their_own` (GET never
     writes; two users and a second tenant; private, chart and family
     dashboards refused; archived reads but cannot be selected; a revoked grant
     is an explicit refusal until reset; reset clears only the pointer;
     StatementLog counts), `:2372` `family_mode_aggregates_one_service_name_across_versions`
     (both versions counted, SQL naming another Service sees nothing, Open in
     Query reports the family population, exact-version reader refused, saved
     empty family layout stays empty), plus `service_charts_and_their_family_dashboard_run_in_one_request`,
     `unsaved_definitions_run_in_one_request`, `an_associated_save_plans_each_distinct_query_once`
     (24-panel/four-concurrent bounds and request-local deduplication).
     `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration -E 'test(/pg_analytics::(home_points|family_mode|service_charts_and|unsaved_definitions|an_associated_save)/)'"`
     → 5 passed.
   - SDK journeys (`fd9ac36ab`): a teammate selects a shared dashboard, the
     author's Home is untouched, a revoked grant refuses the selection, reset
     returns `{dashboard: null}`. Rust
     `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai --test integration --run-ignored only -E "test(/saved_analytics::/)"'`
     → 1 passed; Python `... -- bash -lc 'mise run db:migrate:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q tests/integration/test_saved_analytics.py'`
     → 2 passed; TypeScript `... -- bash -lc 'cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/saved-analytics.test.ts'`
     → 1 passed.
   - UI: `src/lib/service-charts.ts` holds the four removable starters
     (operations/s = `count / bucket seconds`, ERROR share as a SQL percentage,
     `approx_percentile_cont` p50/p95/p99 in ms, verification outcomes by
     completion through `executionsCompleted`), all over server/consumer
     spans or roots with `service_name = $4`. The Charts tab runs declared
     charts in family mode; starters run in a second request only while the
     family has no saved dashboard, and a saved (even empty) layout replaces
     them. Removals POST the family dashboard (first change) or PUT it with
     `base_revision`. Home's `layout`/`select`/`reset` actions and the
     dashboard page's "Show on Home" use the pointer routes; a failed selection
     after a create returns the created ID for one retry. Query and the editor
     preview hand off `service_name` + `family: true`.
   - Unit: `crates/wyrd/wyrd-server/wyrd-ui/src/lib/service-charts.test.ts:4` (binds, four
     starters, `without`, declared batching 0→[0], 24→[24], 25→[24, 1]);
     `ui-pages.test.ts:2756` (create-then-select, 404 selection keeps the ID,
     retry selects it, a later change revises with `base_revision`), `:2859`
     (saved empty and unreadable selections stay explicit), `:3314` (starters
     only without a saved layout; removal saves without the chart).
   - Browser Home (`ui-pages.integration.test.ts:7139`–`:7185`): removing a
     starter creates one private "Home" dashboard and selects it (one create,
     one select), reopened it runs one saved execution with four Bifrost
     statements (`:7153`); removing the last chart saves an empty revision and
     reopening runs nothing: three Bifrost statements and only `GET
     /v1/analytics/home` (`:7164`); a second principal still sees the starters;
     Reset returns the starters and keeps the dashboard; "Show on Home"
     reselects it.
   - Browser Service Charts (`ui-pages.integration.test.ts:7368`, replaces "a
     Service Charts tab reads only its exact release..."): two releases each
     export an ok 100 ms server root, a failing 300 ms consumer and a failing
     internal child; another Service's trace is excluded. Unsaved: declared
     stat 6 in both versions, five Bifrost statements in two executions
     (`:7441`); population label `service_name = chart-desk · every version`;
     from the captured answers: every bin starts on the range start (15 min
     buckets, ≤200 per series), operations/s × 900 s = 4, errors `[50]`,
     100 ≤ p50 ≤ p95 ≤ p99 ≤ 300 ms, verification empty (no fabricated zero).
     + New chart saves the starters then the chart (5 charts); removing
     Errors saves a revision; reopened, one execution and five statements
     (`:7504`). Open in Query carries `service_name`, runs with status
     `service_name = chart-desk · every version`, saves/reopens exact SQL and
     binds, and SQL naming `assistant` counts 0. An exact-version
     reader/editor gets the refusal (`WYRD_SPEC_404_NOT_FOUND` after the BFF's
     safe mapping) and no family or declared data. The `assistant` family's
     verification starter counts its queued failed execution. Declared edit
     registers 2.1.0 (stat 6). Removing every chart saves an empty layout; reopened
     it runs one statement and one execution (`:7607`).
     `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t 'a Service Charts tab reads its Service name'`
     → 1 passed, including the family-path Cancel step (`:7610`), after the
     Oracle fix below (it failed at that step before).
   - Pre-fix failures observed: the first Charts run read the sign-in Home
     execution as the starters (fixed by clearing the tap); the refusal code is
     the BFF's safe `WYRD_SPEC_404_NOT_FOUND`, not the server's registry code.
   - Removed: `BUILT_INS`, `METRICS`, `chartsDefinitions`, `scopedSelections`,
     `metricCharts`, `costTotal`, custom-metrics and cost UI, the exact
     `service_uid` Query handoff and the preview `scope` input.
   - **Diagnosis: family-path Cancel and the missed deadline.**
     - Symptom: after `■ Cancel` on `/query?service_name=chart-desk` (`:7610`)
       the 14-way self cross join stayed in `bifrost.running()` (`admitted`,
       `cancellationRequested: false`) past its 30 s deadline; not aborted,
       no run answered within 40 s.
     - Evidence: owner repro
       `pg_analytics::an_abandoned_or_overdue_family_run_stops_on_the_server`
       (`crates/wyrd/wyrd-server/tests/integration/pg_analytics.rs`), run with
       `WYRD_LOG=info,vala_bifrost_redux=debug,wyrd_server=debug`: the second
       (overdue) run logged nothing after Scribe tail capture and the test's
       own 40 s `timeout` never fired; nextest reported SLOW >600 s and it was
       killed at about 11 min while governor ticks and Forge passes kept
       running. The diagnostician's re-run found only the test thread busy,
       sampled in `datafusion_physical_plan::joins::cross_join::build_batch`.
       The first (abandoned) leg passed only because it was dropped before
       the join started computing.
     - Cause: Oracle races its read deadline and the caller's cancellation
       against `batches.next()` (`settle_attempt_output`,
       `next_query_stream_event`, `ResultCollector::consume`); those selects
       act only when the poll returns `Pending`. `DataFusion` makes only leaf
       scans cooperative (`EnsureCooperative`); once they are drained,
       `CrossJoinStream` emits batches from memory and is always ready, so the
       `AggregateExec` above consumes the whole join inside one poll that
       never returns. Deadline, cancellation and the dropped request future
       never get control. It depends on the plan shape (a join whose output
       outlasts its scans), not on family scope; the exact-scope browser A/B
       cancelled because it was cancelled before the join was computing.
     - Fix site: the Oracle session template (`vala-bifrost-redux`
       `oracle/session.rs`), which every Oracle planning session, interactive
       and analytical, is cloned from. `YieldingJoins` wraps every join
       (`CrossJoinExec`, `NestedLoopJoinExec`, `HashJoinExec`,
       `SortMergeJoinExec`, `SymmetricHashJoinExec`) in `DataFusion`'s
       `CooperativeExec`, so a join spends the tokio task budget and returns
       `Pending` when it is spent; results are unchanged and the wrapper is a
       built-in proto node, so follower fragments keep it. Other callers
       checked, all through `laned_execution`/`laned_batches`: `BoundedQuery`
       (analytics execute, dashboards, the agent `bifrost.query` tool), the
       gate `/v1/query` stream, Verifier and Drift reads, follower fragments.
       They shared the defect and gain the same yields. The distributed
       planner's join downcasts (`insert_broadcast`, `recursion`) see the join
       below the wrapper, and Oracle's profile walks recurse through it.
     - Diagnostician (fresh, read-only; given only the failing command, the
       trace and the diff): same cause and fix site; called it a local fix,
       not a redesign; preferred the Oracle rule to a fork patch of each
       operator; listed the same callers; asked that the abandoned leg be
       proven while the run is computing.
     - Regression tests: `oracle::session::tests::an_endless_join_yields_to_a_timeout`
       (a 200 ms timeout around a 14-way join elapses; without the rule it
       held its thread for the 30 s guard and failed);
       `mise exec -- cargo nextest run --locked -p vala-bifrost-redux --lib -E 'test(=oracle::session::tests::an_endless_join_yields_to_a_timeout)'`
       → 1 passed. The server repro now drops the request a second into the
       join and requires the run to leave `running()` within 5 s, then
       requires an unattended run to end within 40 s with no result:
       `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-server --test integration -E 'test(/pg_analytics::(an_abandoned_or_overdue|home_points|family_mode|service_charts_and|unsaved_definitions|an_associated_save)/)'"`
       → 6 passed (the repro in 35.5 s). The whole Oracle crate:
       `... cargo nextest run --locked -p vala-bifrost-redux --lib` under
       test Postgres → 1054 passed. `mise run fmt`, `mise run lints` clean.
     - Observed, not changed: the overdue analytics run ends with the edge's
       `WYRD_SERVER_504_REQUEST_TIMEOUT`, not a failed panel outcome, because
       `/v1/analytics/execute` is not a staged edge route and the edge's 30 s
       request timeout starts before the 30 s read deadline. No late result
       reaches the caller either way.

6. **Read accepted ingress and retained storage.** As a usage-only member, select
   each supported month and switch chart/table, legend and CSV. The existing fixed
   report authorizes `usage:read`, then uses its narrow internal tenant-bound
   accounting reader; it does not demand raw telemetry grants or elevate custom
   SQL. Delivered accounting/inventory events produce delivery-deduplicated
   ingress, current completed-object storage and exact monthly standalone
   storage-time/optional estimates, including replay, replacement/deletion and
   month boundaries. Preserve unknown/provisional/backlog/cutoff/pricing semantics;
   missing accounting is not zero and current storage is not month-attributed.
   One report request uses at most three Bifrost and three report metadata SELECTs,
   with the approved warm/cold dependency stages. Presentation toggles reuse it;
   month changes replace it. Denied/cross-tenant calls disclose no raw paths or
   data and denied calls start no report reads. Reuse Usage HTTP/SDK/native owner
   journeys plus the actual Settings page, consuming CLOSE-001 output rather than
   seeding disconnected report-only rows. (REQ-016/030; Usage page contract.)

   **Evidence (gateway stream).**
   - The Settings Usage loader types its report from the generated
     `CardTypes.UsageReport`; the hand-written copy, which lacked
     `storage_period`, `estimate` and `storage.{standalone_bytes,provisional}`,
     is removed. Provisional retained storage shows a "May still change" pill.
     Unit `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.test.ts:1705` (fixture `satisfies CardTypes.UsageReport`).
   - Browser journey `crates/wyrd/wyrd-server/wyrd-ui/src/lib/server/usage.integration.test.ts:55` signs in as a
     member whose only grant is `usage:read` (role and binding created by the
     administrator over `/v1/access`,
     `crates/wyrd/wyrd-server/tests/integration/identity_ui_e2e.rs:698`), opens
     each earlier month (one report load each, `period=` in the URL) and the
     current month, switches chart/table and legend and exports CSV. Pre-fix:
     the journey ran as the administrator, so a usage-only member was never
     exercised.
   - Command (rc=0, 1 passed): `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner >/dev/null && pnpm --dir crates/wyrd/wyrd-server/wyrd-ui build >/dev/null && cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all --no-capture -E "test(=identity_ui_e2e::usage_ui_journey)"'`. Owner proof under the same wrapper
     (rc=0, 8 passed): `cargo nextest run --locked -p wyrd-testing --test scribe --run-ignored=all -E "test(usage::)"`
     (delivery dedup, takeover, late summaries, restart, budget month,
     three-query read budget, principal/start resolved once).
   - No report-owner change was needed, so no contract or generated artifact
     changed. Unaffected by the Overview window change (a11f1985a).

7. **Investigate Gateway calls.** Populate through the existing Gateway execution
   and delivered accounting recorder, including refusal, no/multiple token
   dimensions, unknown prices and separate currencies. Opening Overview or
   changing range/deployment updates every applicable tile/chart and resets the
   model cursor. Count logical calls once, preserve exact cost/currency and
   approximate p50/p95 duration in seconds over all terminal calls, including
   failures/refusals. Label duration “call start to completion”; no browser totals
   or packed GROUPING SETS/tagged rows.
   Seven Bifrost reads plus one deployment-choice metadata SELECT cover the view;
   table paging runs at most three Bifrost reads without reloading other sections.
   Enrichment is one batch per displayed identity set, never per row. Independent
   failure/loading and complete-result/encoded bounds follow the Overview owner;
   overflow is explicit. Adapt existing Gateway browser and native query journeys;
   retain metadata-independent-of-payload recording proof at its shared owner.
   (REQ-017/018/019; Gateway Overview contract.)

   **Evidence (gateway stream).**
   - One resolved window (commit a11f1985a): the Gateway layout loader resolves
     the window once from the clock and redirects to its instant in the URL
     (`at`), dropping any model cursor; a form post renders that window without
     redirecting, keeping the action's status. Tiles, per-currency costs,
     outcomes and approximate p50/p95 latency (captioned "call start to
     completion") stream independently from it, with the deployment choices (one
     metadata SELECT). The page loader never reads the clock: it derives the same
     window from `at` and reads a 51-row keyset model page plus one token and one
     cost batch for the shown pairs, skipped when empty. Paging links keep `at`
     and send an invalidation mask matching `^0+1$`, so only the page node reruns
     (three reads). Range and deployment changes, and choosing the shown range
     again, drop `at` and the cursor, so a new window is resolved for every
     panel and the table. Every read sets `max_bytes` 4 MiB.
     `overviewRead`/`shapeOverview`/`loadOverview` and the packed read are removed.
   - Unit `crates/wyrd/wyrd-server/wyrd-ui/src/lib/gateway.test.ts:157` (redirect to `at`; seven reads in separate
     batches all binding the layout's window; paging forward/back reruns three
     over the frozen window under a different clock; empty page one; failed
     token batch isolated; the page never calls `parent()` and reads nothing
     before the window resolves), `:254` (currencies apart, 403 latency panel in
     place, caption, unknown cost, range links carry no `at` or cursor), `:292`
     (from a later table page the shown range link drops `at` and the cursor;
     two hours later it resolves a new window bound by all four panels and the
     first table page), `:320` (recording health from the view, metadata
     independent of payload).
   - Native/browser `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.integration.test.ts:6007` (real recorder: one
     openai call priced in EUR, price retired, one backup call priced in USD;
     tiles 10/1/1/6, costs EUR 0.2 and USD 0.2 kept apart, each model's cost in
     its own currency; seven statements, approx p95 bounds, equal scan counts,
     deployment filter prunes to at most one file), `:6385` (browser Overview
     caption, p95 within 0.05 s of observed min/max, denied post 4xx), `:6585`
     (52 models: 50 rows, Next 2, mask `^0+1$`, Previous 50; from a later page a
     call made since plus choosing "24 hours" again gives 54 requests in the
     tiles and table page one; deployment change drops the cursor).
   - Command (rc=0, 3 passed): `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t '^(the Gateway Overview reads its calls in seven flat statements, and a deployment filter prunes the other deployments|an administrator reads Gateway calls, prices a model, saves limits and budgets, and follows its key to Secrets and back|an administrator picks a deployment and a principal beyond the first page of choices)$'`.
     `mise run ui:check` rc=0 (203 tests). Unit: `pnpm exec vitest run src/lib/gateway.test.ts` (10 passed).
   - Pre-fix failures observed: deployment-filtered cost reads opened 0 files
     (`cost IS NOT NULL` prunes), so the assertion is at most one file, exactly
     one for tiles; a denied form post returned 200 because Kit streams promises
     (fixed by settling data on non-GET requests), and again 200 once the layout
     redirected posts (fixed by not redirecting non-GET); freezing a
     bucket-aligned `to` left the refresh URL identical within the hour, so Kit
     kept the layout and the tiles stayed at 53 requests (fixed by stamping the
     resolution instant `at`).
   - Limitation: a hand-made form post to an Overview URL without `at` renders
     the panels over a fresh window and no model table (no browser flow does
     this; every form posts from a URL that carries `at`).

8. **Configure Gateway and inspect prices.** With configured deployments, revoked
   credentials, saved policies, future/retired overrides, catalog fallback and an
   off-page selected model, use Deployments, Controls and Pricing plus their
   existing save actions. Read flat typed metadata: Deployments two SELECTs;
   Controls three plus independent monthly unpriced Bifrost aggregate; Pricing
   four normally/five with selected history, skipping an empty price batch.
   Choices/history retain approved paging and off-page selections. Counts do not
   determine enforcement spend: quota/budget state comes from the delivered owner,
   with unknowns, reset/refusal/freshness and replica-local cooldown labelled.
   Stored unsaved edits do not alter these facts. Preserve exact analytics versus
   enforcement price pins, currency and last-good catalog; no runtime snapshot,
   KMS secret read or provider network lookup to render the forms. Secrets links
   retain owner-specific actions with no value read-back. Controls uses the later
   administration contract's on-demand Role pages, superseding its old layout
   Role-array sentence. Use Gateway/Secrets journeys, StatementCapture and native
   metadata/history plans; denied writes save nothing. (REQ-018/019/030.)

   **Evidence (gateway stream).**
   - Commit 62442ad05: Deployments reads its page with credential state and the
     policy row (two SELECTs); Controls the policy row, active currency and
     deployment models (three) plus the monthly unpriced Bifrost aggregate;
     Pricing the policy row, active currency, model identities, one price batch
     for the shown and off-page opened model (skipped when empty) and the opened
     model's history (four/five). SQL-built JSON pages are removed;
     `architecture/wyrd-design.md` records the counts.
   - Statement counts
     `crates/wyrd/wyrd-server/src/components/gateway/pg_administration_tests.rs:2113`
     (`gateway_views_and_section_writes_cost_fixed_statements`); history plan
     `crates/wyrd/wyrd-sql/src/queries/gateway.rs`
     `pricing_listing_seeks_each_model_once_however_long_its_history`. Controls
     pages Roles on demand from `roles.json` (unit `crates/wyrd/wyrd-server/wyrd-ui/src/lib/gateway.test.ts:237`).
     Browser journey `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.integration.test.ts:6385` (prices a model,
     saves limits and budgets, Secrets link and back; denied post is 4xx).
   - Command (rc=0; 17 passed, 1 passed): `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner >/dev/null && cargo nextest run --locked -p wyrd-server --lib --run-ignored=all -E "test(/components::gateway::pg_administration_tests::/)" && cargo nextest run --locked -p wyrd-sql --lib --run-ignored=all -E "test(/queries::gateway::/)"'`.

9. **Browse administration and select any Role.** Create enough eligible accounts,
   Roles and direct/Group holders to exceed a page. People/Service accounts retain
   existing filters, restriction/issuer labels, 100-row paging and full filtered
   status counts. Batch displayed IDs' assignments/first issuer; at most four data
   SELECTs, without per-row enrichment. Roles/pickers search literal name prefixes
   and page 50/read 51 with exact-name lookup independent of page. Distinct eligible
   direct/Group holder counts cover all scopes, include suspended and exclude
   deleted/system holders; duplicate memberships do not inflate them. Existing
   Role edit/delete links, invitation `viewer` defaults and Gateway saved choices
   work beyond the first page, without exhaustive layout arrays/all-pages loops.
   Shell counts use HTTP/UI-only `/v1/access/counts` and two scalar reads; Roles/
   picker pages two. Search/filter changes reset cursors and local failures are
   visible, never count zero. Adapt People/Roles browser journeys plus SQL and
   existing SDK/CLI/MCP Role callers together, preserving built-in safeguards.
   (REQ-035; administration contracts.)

   **Evidence (admin stream, `close003/admin`; commits 351691b8a, ffc37a2a0,
   4210b31c1, 15df25e04, d6a057f70, 86a803567, 276f32d6d, 12ef44766, c7625c79b).**
   - Statement budgets (StatementCapture, two sizes each):
     - Directory: `wyrd-server/src/components/principals/routes.rs:1426`
       `directory_pages_cost_four_reads_at_any_size` covers 1 vs 50 accounts and
       four data SELECTs with batched Roles/first issuer.
     - Roles and picker pages: `components/principals/access.rs:1301`
       `role_pages_cost_two_reads_and_continue_only_their_own_search` covers two
       reads per page, page 50/read 51, exact-name lookup and the cursor scoped
       to its search.
     - Shell counts: `access.rs:1497` `settings_counts_cost_two_reads` covers
       `/v1/access/counts` in two scalar reads.
   - Plans (native EXPLAIN on seeded large tables, on `fixture.tenant_conn()`,
     the role and session production reads them under; no seq scan or sort on
     the owning table):
     - `wyrd-sql/src/queries/auth/principal_directory.rs:422`
       `enrichment_reads_only_the_displayed_accounts`
     - `queries/auth/roles.rs:376`
       `role_pages_and_counts_read_only_the_displayed_roles`; holder counts are
       distinct, include suspended and exclude deleted/system holders.
   - SQL integration: `wyrd-sql --test integration pg_admin_principals::` (17).
   - Machine callers:
     - Rust SDK: `sdks/wyrd-sdk-rust/tests/integration/principal_roles.rs:449`
       `administrators_read_people_roles_and_counts` covers prefix search,
       exact lookup and edits beyond the first page.
     - Python: `test_principal_roles.py:215`.
     - TypeScript: `principal-roles.test.ts:207`.
     - CLI: `principal_journey`, `card_lifecycle`.
     - MCP: the principals/roles/access tools.
   - Browser: `wyrd-ui/src/lib/ui-pages.integration.test.ts:4406` "Roles and
     every Role picker reach Roles beyond the first page…", plus the People
     journeys at :4337 and :4711. The layout `roleNames` array is removed;
     `roles.svelte.ts`, `RolePicker.svelte` and `roles.json` are the shared
     Role page/picker owner that the gateway stream consumes.
   - Commands, all re-run on c7625c79b, all passing:
     - `nextest -p wyrd-sql --lib` on the three plan tests: 3/3.
     - `-p wyrd-sql --test integration 'pg_admin_principals::'`: 17/17.
     - `-p wyrd-server --lib` on the four budget tests plus
       `components::principals::`: 5/5.
     - `-p wyrd-server --test integration 'pg_principal_roles::'`: 12/12.
     - `-p wyrd-ai -P journey --run-ignored=all 'principal_roles::'`: 14/14.
     - `-p wyrd-mcp --test mcp` principals/roles/access: 5/5.
     - `-p wyrd-cli --test cli` `principal_journey::|card_lifecycle::`: 30/30.
     - Python `pytest tests/integration/test_principal_roles.py`: 18 passed.
     - TS `vitest run tests/integration/principal-roles.test.ts`: 17 passed.
     - UI browser `-t` People/Roles/Service-account titles: passing within the
       11/11 run recorded under S11.
     - Every Postgres run wraps in `scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && …"`.
   - Limitation: no pre-fix failure was re-observed in this pass.

10. **Inspect complete account access beside paged provenance.** Select an eligible
    account with more than 50 direct/provider/Group grants, including permissions
    contributed only on later pages. Its existing access endpoint reads exact
    account metadata, full distinct contribution bundles and one grant page:
    three targeted SELECTs. The complete permission summary stays unchanged while
    provenance pages advance; decode source/scope/operations/Group labels without
    tenant-wide binding/group loads. Credentials remain a separately authorized
    request. Successful grant/revoke reloads the summary and first page; refusal
    mutates nothing. Exercise account drawer and existing HTTP/SDK/CLI/MCP callers,
    malformed/mismatched continuation, current authorization and tenant isolation.
    Counts/permissions cannot be inferred from the visible page or failure.
    (REQ-035; administration contracts.)

    **Evidence (admin stream).**
    - Three targeted SELECTs:
      `wyrd-server/src/components/principals/access.rs:1547`
      `access_pages_grants_with_complete_permissions_in_three_reads`. It reads
      account metadata, distinct contribution bundles and one grant page; the
      complete permission summary is identical on every page, including
      permissions contributed only on later pages; a malformed or mismatched
      continuation is refused.
    - Plan: `wyrd-sql/src/queries/auth/role_bindings.rs:929`
      `account_access_reads_only_the_accounts_bindings`, with no tenant-wide
      binding or Group load.
    - SDKs:
      - Python: `test_principal_roles.py:242`
        `test_every_grant_page_carries_the_complete_permissions`.
      - TypeScript: `principal-roles.test.ts:233`.
      - The Rust SDK, CLI (`wyrd principal access`) and MCP callers page
        through the same endpoint.
    - Drawer: AccountDrawer pages grants beside its first page and reloads the
      summary and first page after a change, in the browser journey at
      `ui-pages.integration.test.ts:4406`.
    - Commands and results: as listed under S9; every run passes.
    - Limitation: no pre-fix failure was re-observed in this pass.

11. **Use bounded redacted Settings and policy consumers.** Apply only the assigned
    redacted issuer/Secrets, Operator and platform directory salvage to actual
    HTTP/UI consumers. A page exposes permitted summaries/labels and continuation,
    never sealed secrets/full private configuration; selected mutation workflows
    keep their existing authorization. Replace stale `object_content` bindings
    with CLOSE-001's delivered policy/source projections. Existing tenant policy/
    budget/retention Settings displays and actions consume that owner, including
    missing versus zero and operator-protected rules; HTTP/CLI retention behavior
    remains connected to the same policy/Forge path, with no new SDK/MCP surfaces.
    Reuse existing owner and real-server Settings/expiration journeys; assert
    denial/redaction, bounded list reads and unchanged explicit File/Card deletion
    and tenant-default-retain semantics. Frozen branch state remains untouched.
    (REQ-018/030/031/035; predecessor policy contract and assigned salvage.)

    **Evidence (admin stream; commits 12a2753cd, 317268909, 29cfa42f3, c7625c79b).**
    - Reading recorded (coordinator decision 3). Basis: delete-list.md row
      afdca2754 (salvage is bounded/redacted directories at HTTP/UI
      consumers; "Client-surface expansion" excluded) and
      administration.md:78-81.
      - `GET /v1/operator-connections`, `/v1/admin/trusted-issuers`
        (plus `secret_only`), `/platform/tenants` and `/platform/admins`
        (plus `include_deleted`) gain optional `limit` (1–200) and `after`,
        and answer a page object with optional `next`.
      - Without `limit` each still answers its complete list. The shared
        client, CLI and MCP unwrap the page and keep complete-list semantics.
      - Every UI consumer always sends `limit`. New page/query types stay out
        of the TS wire roots, so there is no SDK/MCP surface.
      - New `GET /platform/overview` (HTTP/UI-only) replaces the console's
        full tenant crawl.
    - Redaction:
      - The Operator connection list selects `view_columns!()` only; sealed
        secrets are no longer read for a list.
      - Issuer pages decode `TrustedIssuerListRow`, which has no secret or
        timestamps; `secret_only` filters on the server.
      - The Secrets unit test (`ui-pages.test.ts:1545`) and the server issuer
        test assert no secret in any page body.
    - Bounded reads (StatementCapture at two sizes, plus refusals with zero
      reads):
      - `components/operators/service.rs:445`
        `connection_pages_are_one_read_at_any_size`: 1 vs 50 connections, one
        read per page; continuation equals provider/name order; no limit gives
        all 50; limit 0/201 → Validation; missing `operators:read` → 403.
      - `components/admin/routes.rs:2380`
        `issuer_pages_are_one_redacted_read_at_any_size`: 1 vs 60 issuers;
        secret-only pages of 20; default answers the complete list.
      - `components/platform/routes.rs:524`
        `tenant_pages_are_one_read_at_any_size`: pages of 1 and 50, one read
        each; `count_active` is one read before and after +60 tenants;
        complete list without limit; refusals read nothing.
      - `components/platform/identity.rs:1165`
        `administrator_pages_are_one_read_at_any_size`: pages of 1 and 50;
        live-only pages exclude deleted; the complete list includes deleted.
      - `http/mod.rs:66` `a_directory_limit_pages_only_when_named`: the shared
        `DirectoryLimit` page/next logic, tested once at its owner.
    - Plans (native EXPLAIN on the role and session production uses; no seq
      scan; bounded pages unsorted):
      - `wyrd-sql/src/queries/operator_connections.rs:379` and
        `queries/auth/trusted_issuers.rs:395`, on `fixture.tenant_conn()`:
        20k neighbor rows, 300 own.
      - `queries/platform/tenants.rs` `tenant_pages_read_the_live_directory_in_index_order`
        and `queries/platform/principals.rs`
        `administrator_pages_read_principals_in_key_order`, on
        `fixture.operator_pool()` (`wyrd_platform`, `app.operator=on`): 20k
        tenants; 20k principals, each with an identity.
      - Root cause of the operator-session plans: the inlined `operator_access`
        policy `wyrd.operator_session()` is an opaque equality the planner
        estimates at 0.5% of rows, so it expected a page of 101 to need the
        whole table and sorted it. Fix in migration
        `20261201100000_platform_directory_pages.sql`: the
        `tenants_live_newest_first` partial index, and `operator_access` on
        `platform.tenants` and `platform.principals` as
        `USING ((SELECT wyrd.operator_session()))`, an InitPlan evaluated once
        per statement. `WITH CHECK` is unchanged. Readiness
        (`schema_check.rs` `verify_row_security`) accepts that form only on
        tables without the tenant policy. The shared function is unchanged:
        tenant reads OR it with `tenant_isolation`, so a global change would
        move tenant estimates.
      - Before (migration's policy change reverted, both tests failing):
        - tenants: `Limit → Sort (created_at DESC, data_tenant_id DESC) →
          Seq Scan on tenants`, Filter `(deleted_at IS NULL) AND
          (COALESCE(current_setting('app.operator', true), '') = 'on')`, est.
          rows 100.
        - principals: `Limit → Merge Join → Sort (p.id DESC) → Seq Scan on
          principals`, Filter `COALESCE(...) = 'on'`, est. rows 100.
      - After (both passing):
        - tenants, first page: `Limit (cost 13.17) → InitPlan Result →
          Index Scan using tenants_live_newest_first`, Filter `$0`.
          Continued page: the cursor row by `tenants_pkey`, then
          `tenants_live_newest_first` with Index Cond
          `ROW(created_at, data_tenant_id) < ROW($1, $2)`.
        - principals, all and live-only continued: `Limit → InitPlan Result →
          Nested Loop → Index Scan Backward using principals_pkey` (Filter
          `$0`, live-only adds `status <> 'deleted'`, Index Cond `id < $1`)
          `→ Index Scan using principal_identities_pkey` (Index Cond
          `principal_id = p.id`).
      - The unbounded issuer read sorts 300 rows, which is expected for the
        complete list and is asserted only for bounded pages.
    - HTTP routes: `tests/integration/pg_operator_connection_routes.rs:414`
      `admin_manages_redacted_encrypted_connections` pages with `?limit=2` and
      `after`; `limit=0`, `limit=201` and a malformed `after` → 400
      `WYRD_SPEC_400_VALIDATION`. Foreign-tenant isolation reads an empty page.
    - Complete lists for client, CLI and MCP:
      - Rust SDK `operator_connections::` journeys: 4/4.
      - Python `test_operator_connections.py`: 4/4.
      - TS `operator-connections` and `operator-connection-refusals`: 7/7.
      - CLI `operator_journey::` (trusted issuer and connection list) and
        `secret_sources::`: 7/7.
      - MCP `operators::` and `discovery::`: 3/3.
    - UI consumers:
      - Secrets reads `/operator-connections?limit=100` and
        `/admin/trusted-issuers?secret_only=true&limit=100`. Each resumes
        from its own key (`operators`, `issuers`; provider keys keep `after`).
        Counts read "· this page" when more exist.
      - The console Overview reads `/overview`. Workspaces reads
        `/tenants?limit=100`. Admins reads
        `/admins?limit=100&include_deleted=false`. Each has a More link.
      - Usage reads `CardTypes.UsageSource`, so `object_content` is gone from
        the UI (`ui-pages.test.ts:1611`, `usage.integration.test.ts`).
    - Policy/retention consumers (CLOSE-001 owners; unchanged here):
      - Expiration browser journey `ui-pages.integration.test.ts:8024`.
      - CLI `expiration_journey::`: 1/1.
      - `platform_admin_e2e::tenant_policy::`: 7/7. Operator and tenant
        sources compose, retention changes and missing vs zero.
    - Re-run after dd62738f3 and e26612354:
      - `-p wyrd-sql -p wyrd-dev-fixtures` (all, including `pg_migration::`
        and readiness refusals): 290/290.
      - `-p wyrd-server` `platform_admin_e2e|pg_operator_connection_routes`
        plus the three capture tests: 123/124 before the stored-secrets fix
        (the flake above). Without the capture tests after it: 121/121.
        `mise run fmt` and `lints` green.
    - Commands, run on c7625c79b unless noted, every run passing:
      - `nextest -p wyrd-sql --lib` on the four plan tests: 4/4.
      - `-p wyrd-sql --test integration`
        `pg_operator_connections::|pg_platform_identity::|pg_migration::`:
        35/35.
      - `-p wyrd-server --lib`, the three new capture tests: 3/3.
      - `-p wyrd-server --lib` admin/operators/platform modules: 35/35.
      - `-p wyrd-server --test integration`
        `pg_operator_connection_routes::|pg_operator_delivery::|platform_admin_e2e::|pg_openapi_contract::|pg_router_smoke::`:
        196/197 first run (route assertion fixed), then the two failures 20/20.
      - `-p wyrd-cli --test cli` as above.
      - `-p wyrd-mcp --test mcp` as above.
      - UI browser `vitest run src/lib/ui-pages.integration.test.ts -t …`
        (Secrets, four console tests, expiration, five People/Roles): 11/11.
      - `mise run test:identity:ui` (onboarding, usage, production BFF): 3/3.
      - `mise run ui:check` (199 unit), `lints`, `codegen:check`, `py:lints`
        and `ts:lints`: green.
    - Limitation:
      - The overview's provider/mail/login reads are fixed-size settings rows.
        Its only directory read is `count_active`, which is pinned at two
        sizes. The handler itself is not captured, because the lib test state
        has no social/mail owners. The console browser tests cover it.
    - Diagnosis of
      `platform_admin_e2e::stored_secrets::a_pass_never_overwrites_or_reenables_a_concurrently_changed_owner`
      (failed in the full selector run on this branch):
      - Symptom: reproduced 1 in 4 isolated runs with
        `WYRD_LOG=info,wyrd_server=debug,wyrd_sql=debug`; the report was
        `changed 8, remaining 1` with only the Gateway `concurrent_change`.
      - Evidence (read-only diagnosis of the traces): in the failing run the
        Gateway replacement's post-commit `warm` took three delayed snapshot
        decrypts, so the revoke committed 1.2s after the replacement (0.4s in
        passing runs). The Operator rotation was queued behind it. It started
        after the pass had read, opened and swapped the second tenant's
        Operator row and committed after the pass finished. The fence never had
        a concurrent change to catch. The Gateway fence in the same run caught
        its change. No stale write won.
      - Cause: test synchronization. The Operator barrier counted all Transit
        decrypts. Gateway `warm` decrypts inflate that count, and the count
        gives no upper bound on when the racer acts.
      - Independence: the branch changes neither the pass
        (`components/platform/stored_secrets.rs`), the swap
        (`human_connections.rs`), Gateway, `wyrd-kms` nor the fixture before
        this fix. Its only edit to the test is the `connections` list key,
        read during setup.
      - Fix (e26612354): `TransitFixture::decrypts_naming` counts decrypts by
        the owner in their associated data. The Operator writes start when
        the pass opens the first tenant's connection envelope and race
        independently of the Gateway writes. Result: 10/10 isolated runs with
        tracing, each `changed 7, remaining 2`, then `current 9`.
    - Removed machinery:
      - The full-row Operator connection listing with sealed secrets.
      - The client-side Secret issuer filter.
      - The console Overview's four reads and full tenant crawl.
      - The Admins client-side deleted filter.
      - The UI `object_content` usage source.

12. **Page existing analytics history and references.** Through existing HTTP,
    shared client, Rust/Python/TypeScript, CLI and MCP, read a target with multiple
    revision/reference pages, mixed asset/family grants and ceilings, archived
    referrers and several target pins from one current referrer. Revisions return
    summaries newest first; references seek asset ID plus target revision and
    apply exact existing-checker visibility before LIMIT. The separate global
    hidden-entry count ignores the cursor, counts entries rather than assets and
    exposes no hidden identities; failures do not become zero. Retain target
    missing/unreadable equivalence, exact pins/archive/copy/save/execution, and
    current-referrer membership. Two/three data SELECTs include target auth load
    for revisions/references; no post-filter/fetch-more or all-history definition
    load. Cursors bind collection/parent/filters and reauthorize. Extend existing
    Analytics SQL and real-server machine journeys; no new UI rendering is needed.
    (REQ-007/008/009/035.)

    **Evidence (analytics stream, branch `close003/analytics`, base `2da1c8d90`).**
    The contract lives in `crates/wyrd-spec/src/analytics.rs`:
    - `COLLECTION_PAGE_SIZE = 50`.
    - `AssetPageQuery { after }`, with unknown query parameters refused.
    - `next_cursor` on `AssetRevisionList` and `AssetReferenceList`.

    The SQL lives in `crates/wyrd/wyrd-sql/src/queries/analytics.rs`:
    - `REVISIONS_SQL` returns revision summaries with no definition, newest
      first, with a seek on `revision < $2`.
    - `REFERENCES_SQL` seeks on `(a.id, x.target_revision)` and applies
      `readable_referrer!()` before `LIMIT`. It reads only referrers whose
      current revision pins the target.
    - `HIDDEN_REFERENCES_SQL` uses the negated predicate. It takes no cursor
      and no limit, and returns only `count(*)` of entries.

    The predicate's inputs come from `AnalyticsService::readable_referrers`
    in `crates/wyrd/wyrd-server/src/components/analytics/service.rs`:
    - It covers the maintainer, analytics All, and each granted or ceiling
      asset scope that `holds` admits.
    - It covers Service Cards Read/Write at All or at a family scope that
      `holds` admits.
    - The existing `access()` check still runs on every returned row as an
      internal-error assertion, never as a filter.

    Cursors are `{collection}.{tenant}.{asset}.{position}`. Every page
    reloads and reauthorizes the target before any read.

    Removed:
    - `REFERENCING_SQL` / `analytics_referencing`, which loaded every
      referrer and counted hidden ones in Rust.
    - The all-history definition load in `REVISIONS_SQL`.

    - Server HTTP: `crates/wyrd/wyrd-server/tests/integration/pg_analytics.rs`
      `revision_and_reference_pages_hold_exactly_what_the_viewer_reads` (l.1528):
      - The target has 52 revisions, paged 50+2, ordered 52..1, summary keys only.
      - carol holds a family grant plus asset grants. She reads 50+4 entries,
        with `hidden` 60 on every page. The exact set includes `both` (pins
        rev 1 and rev 2, two entries), `archived` (archived, still listed) and
        her own asset. `dropped`, whose current revision no longer pins the
        target, is absent.
      - erin holds asset grants withheld by a `cards:read` ceiling. She reads
        30 family entries with `hidden` 84. That count includes both of
        `both`'s entries, so it counts entries, not assets.
      - alice reads 50/50/13 entries with `hidden` 1.
      - Statement counts at 1 and 50 rows are equal: 2 `analytics_`
        statements for revisions and 3 for references.
      - A cross-collection, cross-asset or forged cursor, or `limit=5`,
        returns 400 `WYRD_SPEC_400_VALIDATION`.
      - These all return 404 `WYRD_ANALYTICS_404_ASSET_NOT_FOUND` with no
        `references` or `hidden`: an exact-version-only reader, an auditor
        holding a valid cursor, another tenant, and an absent id.
    - Native plans: `queries::analytics::pg_tests::collections_reach_only_their_target_through_its_indexes`
      (l.950), seeded with 60k assets and references:
      - Revisions use a Limit over an Index Scan on
        `analytics_asset_revisions_pkey`, with no Sort.
      - References use `analytics_asset_references_by_target`,
        `analytics_assets_pkey` and the revisions pkey.
      - The hidden count uses an Aggregate over a `by_target` bitmap and
        `assets_pkey`.
      - No plan has a Seq Scan.
    - Rust SDK: `sdks/wyrd-sdk-rust/tests/integration/saved_analytics.rs`
      `engineer_pages_an_assets_revisions_and_references` (l.294):
      - 52 revisions paged 50+2.
      - 51 referencing charts paged 50+1, ordered by asset id.
      - A grantee of one chart sees 1 entry with `hidden` 50 and no cursor.
      - A revisions cursor on references returns 400.
    - Python (`test_saved_analytics.py` l.90), TypeScript
      (`saved-analytics.test.ts` l.71) and MCP
      (`crates/wyrd/wyrd-mcp/tests/bifrost/mcp/analytics.rs` l.154) each
      check:
      - 52 revisions paged 50+[2,1] with `after`.
      - References returning the chart, `hidden` 0 and no cursor.
      - A revisions cursor on references refused with `WYRD_SPEC_400_VALIDATION`.
    - CLI: `crates/wyrd/wyrd-cli/tests/analytics_journey.rs` (l.189–203):
      - No cursor on single pages.
      - References return the one chart with `hidden` 0.
      - `--after nope` fails on both verbs.

    Commands (all PASS):
    - `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-server --test integration -E 'test(/^pg_analytics::/)'`: 16/16.
    - `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-sql --lib -E 'test(=queries::analytics::pg_tests::collections_reach_only_their_target_through_its_indexes)'`.
    - `mise run build:server`, then `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-ai -P journey --run-ignored=all -E 'test(/^saved_analytics::/)'"`: 2/2.
    - `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-cli --test cli -E 'test(=analytics_journey::pg_tests::engineer_saves_and_runs_analytics_through_the_cli)'`.
    - `mise run py:setup`, then `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cd sdks/wyrd-sdk-python && uv run python -m pytest -q -m integration tests/integration/test_saved_analytics.py'`: 2 passed.
    - `mise run ts:build && mise run ts:build:testing`, then `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc 'mise run db:migrate:inner && cd sdks/wyrd-sdk-ts/wyrd && pnpm exec vitest run tests/integration/saved-analytics.test.ts'`: 1 passed.
    - `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:all:inner && cargo nextest run --locked -p wyrd-mcp --test mcp --run-ignored=all -E 'test(/analytics::pg_tests::an_agent_saves_revises_and_runs_analytics|discovery|connectivity/)'"`: 7/7.
    - `mise run fmt`, `lints`, `codegen:check`, `ts:napi:check`, `py:format`,
      `py:lints`, `py:typecheck`, `docs:check` and `git diff --check` all pass.

    Deviations and limitations:
    - No pre-fix failure was observed, because the tests were written after
      the implementation.
    - The page projection adds `maintainer` and `service_family`, so the
      retained row check can run.
    - `LIMIT` is bound as a parameter (51) rather than a literal.
    - There are no filters for a cursor to bind. Cursors bind tenant,
      collection and parent asset.
    - Count failure propagates as an internal error through `?` and is never
      zero. This is proven by source only; no runtime fault is injected.
    - Under the same-family save rule, a hidden *associated* referrer cannot
      be seen by any target reader, so connected tests cannot reach one. The
      family branch is proven positively (carol, erin), and exact-version
      readers are proven through a target 404.
    - Copy, save, execution and pin behavior are retained by the unchanged
      `pg_analytics` suite (16/16) and the existing SDK journeys.

13. **Explore collected browser evidence.** Feed the real browser SDK/relay/ingest
    path, then use HTTP/BFF Browser Performance, Sessions and Errors. Performance
    runs seven approved section queries with concurrency four and one aggregate
    HTTP response after they settle, not per-panel streaming. Latest per-view
    vital p75s, measured-view counts, units, nullable Unknown values and fixed
    ten-row previews match the page SQL. Remove old measured-of-total/unsupported
    coverage and distinct sampling-rate list fields; retain valid CLS zero and
    the min/max sampling notice. Tiles and slow-page summaries keep their
    different approved cohorts; do not force their totals to match.
    A slow-page filter selects matching session groups while summaries/timelines
    retain all their in-range event kinds. Assert latest-event release/environment
    instead of lexical maxima, and first/last seen plus observed duration rather
    than whole-session lifetime. Errors group exact stored type/message pairs,
    label approximate affected-session counts as estimates, and open paged
    occurrences rather than guessing a representative `latest_event_id`.
    Lists, occurrences and selected timelines use read-51/show-50 cursors; selected
    error is exact. Persist application and resolved absolute ingestion-time range
    through tabs, pages and drill-downs; changed app/range/filter or refresh clears
    obsolete cursors/drawers/responses. Only requested sections read events, local
    failure preserves siblings, root permission failure gates dependent reads and
    closing a drawer reuses parent data. Source maps load only for selected error,
    batch retained metadata once, preserve minified/original/missing/late/deleted
    semantics and require source permission. No frame-URL fetching, per-row stack
    read, polling or ignored generic limit. Existing browser collection, consent/
    sampling/diagnostics/setup/CI map tooling stays functional while unused public
    SDK exploration wrappers are removed coherently. Reuse producer journeys,
    real HTTP/UI, mapper and native fixtures; isolated prior SQL proof does not
    establish connected HTTP/page budgets or published-file pruning.
    (REQ-027/028/029/030; three RUM page owners.)

    **Evidence (rum stream, branch `close003/rum`, base `6d382fa59`).**
    Server SQL lives in `crates/wyrd/wyrd-server/src/components/rum/sql.rs`
    (`RumSql`). Cursors are opaque and bound to the application, window and
    selection, and use read-51/show-50.

    The service is `components/rum/service.rs`:
    - Performance runs seven statements through `buffer_unordered(PERFORMANCE_READS = 4)`
      and returns one aggregate response. A failed section is reported as a
      `RumPerformanceProblem`.
    - The explorer reads only the requested sections. A failed section settles
      into `problems` while its siblings still answer. A failed application or
      permission check returns before any event read.

    Removed:
    - The SDK read wrappers in `wyrd-client`, Python (`.pyi`/PyO3) and
      TypeScript (napi).
    - The generic `limit` parameter.
    - The coverage and sampling-rate list fields.

    The remaining surfaces are `Rum` lifecycle, ingest and source methods.

    - Rust HTTP journeys in `sdks/wyrd-sdk-rust/tests/integration/rum.rs`:
      - `performance_reads_seven_sections_from_each_views_latest_vitals` (l.1353):
        - seven reads at two sizes
        - latest-per-view p75 and measured views
        - INP Unknown is null; CLS `Some(0.0)` is kept
        - ten-row pages and resources
        - page `lcp_views` (2) differs from the tile (3)
        - sampling min/max 0.25/0.5
        - an injected failure gives one problem with six sections present
      - `collected_events_read_in_bounded_pages_over_http` (l.1811):
        - 52 sessions paged 50+2
        - latest-event release and environment, first/last seen: the focus
          session's earlier events are release `1.9.0`/production and its
          latest is `1.10.0`/canary (both registered versions of the root
          Service), and the summary shows `1.10.0`/canary, which the lexical
          maxima (`1.9.0`, `production`) would not
        - cursor refused for another window or filter, a forged value, or the `limit` param
        - `page=/checkout` keeps whole sessions
        - a 53-event timeline is paged
        - exact type/message groups paged, with `sessions_estimate`
        - explorer statement counts: group 2, direct URL 3, session drawer 2;
          `error_type` without `message` gives 400
      - `a_deep_link_reads_its_application_once` (l.1691): 2 reads.
      - `an_error_read_matches_maps_once_and_resolves_the_reader_once`
        (l.1599): one SYSTEM lookup across seven statements, and a map only
        for the selected error.
      - The existing source-map journeys (l.577, l.642) are retained.
    - Real-browser UI journeys in
      `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-rum.integration.test.ts`
      (browser SDK → shop relay → `Rum.ingest` → server → production BFF,
      with a counting hop):
      - l.297:
        - collection, trace correlation
        - redirect to a resolved window, boot is 1 read
        - session 1, deep link 2, close 0
        - range button gives a new window, 1 read
        - group occurrences 1, error 1 with resolved map
        - Performance 7 with tiles and sampling
        - error over Performance 8, close 0
        - an analyst without source permission sees the mapping only
      - l.495: a refused reader with a group+error URL reads 0 events.
      - l.586: a timeline read through the BFF.
      - l.745, 52 sessions at sample rates 0.5 and 1:
        - boot 1; Next 50 is 1 read over the same window
        - timeline 1, next page 1, Escape 0 (list cursor kept)
        - Performance 7: LCP 300ms with 1 view, INP Unknown with 0, CLS 0 with 1,
          "Sampled at 50%–100%"
        - slow page `/checkout` gives one session with 4 events, 1 read
        - groups 1+1+1; occurrences 1, next 1; error 1; close 0
        - direct URL is 1 request of 3 reads
        - a forged `occurrence_cursor` shows `WYRD_RUM_400_INVALID_REQUEST`
          in its panel while the 50 groups render, 1 read
        - Refresh and range each give a new window, clear the group, 1 read
    - Unit and component tests in `src/lib/rum-host.test.ts`:
      - URL readers: page only on Sessions, no cursor on Performance,
        group only as an Errors pair, error wins over session
      - window resolution, href defaults
      - one failed Performance panel shows its code while the tiles, the
        Unknown, CLS 0, the sampling text and the slow-page link render
    - Contract and generated changes:
      - wyrd-spec RUM page/explorer shapes
      - regenerated `card-types.ts`, `index.d.ts`/`.d.cts`
      - `rumInvalid` added to `gen_schemas.rs` problem examples, which
        regenerates `ui_problem_examples.json` and `packages/ui/src/lib/problems.json`
      - the BFF keeps its `field` detail

    Commands, all passing:

    | Command | Result |
    |---|---|
    | `mise run test:rum:journey` | 13/13 Rust SDK and CLI journey passed |
    | `mise run ts:test:rum:journey` | 2/2 |
    | `mise run py:test:rum:journey` | 2/2 |
    | `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-rum.integration.test.ts` | 7/7 |
    | `mise run ui:check` | 202 tests, 0 svelte-check errors |
    | `mise exec -- cargo nextest run --locked -p wyrd-server --lib -E 'test(/components::rum::/)'` | 8 |
    | `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked -p wyrd-sql --lib -E 'test(=queries::rum::pg_tests::current_artifacts_probe_one_newest_row_per_identity)'` | 1 |

    These also pass: `codegen:check`, `ts:napi:check`, `fmt`, `lints`,
    `py:format`, `py:lints`, `py:typecheck`, `docs:check`, `git diff --check`.

    Limitations:
    - Concurrency four is proven by source (`PERFORMANCE_READS`), not timing.
    - UI panel isolation is proven by a component render and by the forged-cursor
      section failure. The TS test harness has no query-fault control, and
      adding one would widen its eight documented controls.

14. **Run and reopen the actual Query execution.** Enter authored SQL/typed binds
    or open a Home/Service/Observe chart in Query. Preserve actual SQL, population,
    chart and resolved range; do not impose built-in restrictions on authored SQL
    or blanket time predicates on every scan. Run once, inspect typed results and
    the same terminal operator graph/Details, export, cancel and reopen history.
    Assert no second execution populates/reopens profiles, no late result replaces
    a cancelled run and available partial metrics remain honestly labelled.
    Retain distinct operators/stages, actual/estimated/unknown values, compute
    versus wall time, bounded redacted retention and current source permissions
    after revocation. Correct integrated drift at existing owners; otherwise
    retain focused workbench, Oracle profile and shipped-surface journeys.
    (REQ-006/025/026.)

    **Evidence (query-platform stream, branch `close003/query-platform`, base
    `1482bd5b3`, which contains CLOSE-001, accepted CLOSE-002 `e1c339f74` and
    CLOSE-003 scenarios 1–3, 12 and 13).** No integrated drift was found, so no
    production or test code changed. Every assertion below is existing proof,
    rerun on this base.

    - Handoffs keep the actual SQL, binds, population and resolved range:
      - Every handoff builds `query?sql=…&params=…&back=…` from the chart's
        executed SQL and binds. Builders: `src/lib/overview.ts::queryHref`
        (Home), Observe `overview/+page@[tenantKey].svelte:129`,
        `observe/+layout.svelte:192`, `observe/+page.svelte:53`,
        `observe/dashboards/[id]/+page.svelte:148`, `verify/+page.svelte:144`,
        and Service Charts `cards/detail/ServiceCharts.svelte:95`, which also
        passes `service_uid`.
      - `query-host.ts::readQuery` takes the shown range from ISO `$1`/`$2`
        binds. It does not apply a default, and it does not re-resolve a
        relative range.
    - Authored SQL is not rewritten. `runRequest` sends the SQL and binds
      exactly as written, with `row_limit`/`max_rows` and `profile: true`, and
      adds no predicate (source inspection). The only population restriction
      is the explicit Service-scoped path, `/analytics/execute` with
      `selections.scope.service_uid`, applied at the Oracle planning owner.
    - Browser journeys in `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.integration.test.ts`:
      - Observe handoffs:
        - `:929` Observe Overview: the Requests chart opens Query. The test
          asserts the SQL has `parent_span_id IS NULL`, `Bind $1` equals the
          Overview range start, one Run succeeds with 2 rows, and `← Back`
          restores the exact Overview URL.
        - `:260` traces and spans: the test asserts the list's SQL has
          `(status_code = 2)`, `Bind $1` equals the range start, a rerun
          succeeds with 1 row, and Back works.
      - Service handoff, `:7261` Service Charts:
        - The handoff carries `service_uid` and 3 binds, and Population shows
          the exact release.
        - The scoped Run reports `chart-desk@2.0.0 · 1 declared component`.
        - Saving and reopening keeps the SQL and binds.
        - A scoped cancel leaves no late rows.
      - Workbench journeys:
        - `:6550` one Run sends exactly one `?/run`. It shows typed headers and
          the CSV export, and only this tenant's rows. Chart, Details and
          Profile add no run. The Profile summary carries this run's request
          id. Graph nodes can be selected, and zoom, fit and pan work. A reload
          reopens the recorded profile with the run count still 1. An unknown
          request says "No profile is retained". A cancelled run keeps no rows.
          A role-less reader gets `WYRD_PERMISSION_403_DENIED_RBAC`.
        - `:6711` authored SQL and typed binds round-trip through the URL with
          zero runs.
        - `:6766` saves and reopens a query and a chart, and a stale save
          keeps the draft.
        - `:6879` cancel: the server drops the request from its running list,
          no late result lands, and the next Run answers.
        - `:6912` approved board at every width, in light and dark.
    - Component tests in `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.test.ts`:
      - `:2366` URL state, including the range from handed-off binds.
      - `:2494` reads: load never runs SQL, a Run is one profiled bounded
        query, and views read nothing.
      - `:2634` a partial profile is labelled "Metrics are partial", an
        operator with no metrics is unknown, and wall time and summed compute
        are shown separately.
      - `:2668` failure states for a denied run, a missing recording and an
        unprofiled failure.
    - Oracle profile owner, `crates/wyrd/wyrd-testing/tests/bifrost/oracle/profile.rs`:
      - `profiled_query_reports_and_records_its_own_execution`: one admitted
        attempt with no rerun; distinct `AggregateExec` nodes and stages;
        Actual and Estimated basis; a 3 s timeout gives partial coverage with
        a `NotCompleted` gap; a reopen runs nothing.
      - `profile_history_requires_reader_authority_and_current_source_rights`:
        creator, history authority, and source revocation each give
        `WYRD_VALA_403_QUERY_PROFILE_FORBIDDEN`.
      - `profile_history_never_retains_an_incomplete_source_set`.
      - `profile_history_hides_profiles_past_retention`.
      - `mcp.rs` `agent_profiles_a_query_and_reopens_it_through_mcp`: binds
        are redacted.
      - Units `vala-bifrost-redux oracle::profile::tests::*`: distinct nodes,
        no document when not requested, partial gaps, and complete source
        permissions only.
    - Commands, all run on this base after `mise run ts:install`, `ts:build`,
      `ts:build:testing` and `build:server`:
      - `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts -t '^(the Query workbench browses the schema, runs one profiled query per Run, and reopens its profile|the Query workbench keeps authored SQL, typed binds and chart settings across reload and views, reading nothing for them|the Query workbench saves its work as shared queries and charts, reopens them exactly, and keeps a stale draft|the Query workbench cancels an executing query: the server settles it, no late result lands, and the next Run answers|Query matches the approved board at every width in light and dark|authenticated traces and spans|Observe Overview investigates one population and opens each signal with its context|a platform administrator reads Performance and opens a platform trace)$'`
        → 8 passed, 45 skipped. This run also covers scenario 15's browser
        journey.
      - the same runner with `-t '^a Service Charts tab reads only its exact release, saves new charts to the family and registers a new version for a declared edit$'`
        → 1 passed.
      - `mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run src/lib/ui-pages.test.ts -t 'Query|Performance|platform trace'`
        → 14 passed. This also covers scenario 15's component tests.
      - `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test oracle -P journey --run-ignored=all -E 'test(/^profile::|agent_profiles_a_query/)'"`
        → 5 passed.
      - `mise exec -- cargo nextest run --locked -p wyrd-server -p vala-bifrost-redux --lib -E 'test(/components::platform::telemetry::/) | test(/oracle::profile::tests::/)'`
        → 20 passed (5 profile units, plus scenario 15's 15 telemetry units).
    - Limitations:
      - The Home "Open in Query" entry points and the rewritten Service Charts
        tab (scenarios 4–5) belong to the `home` stream and are not in this
        base. The integrated stream re-verifies the Home and Service Charts
        handoffs after home merges. The current family-mode Service Charts
        handoff (`ServiceCharts.svelte:95` always passes the exact
        `service_uid`) is scenario 5's "Open in Query reports actual scope"
        obligation and was not touched here.
      - Corrected on the integrated candidate (scenario 16): the Service
        Charts handoff now carries `service_name` with `family: true`, not
        `service_uid`, and the `:7261` journey cited above is replaced by
        scenario 5's "a Service Charts tab reads its Service name across
        versions…" journey (family population, Open in Query, cancel). Home's
        Services and starter-chart handoffs are asserted in the Home journey
        (scenario 16).
      - Open wording question: "Preserve actual SQL, population, chart and
        resolved range". Under REQ-006 (SQL, typed binds, range, population),
        every case is proven above. No handoff carries the source chart's
        visualization (type, axes, unit) into Query's Chart view, and no
        approved design asks for that. If "chart" means the visualization, it
        is unimplemented and needs a ruling.
      - No pre-fix failure applies, because no code changed.

15. **Investigate platform performance without tenant access.** Generate trusted
    server work and read Performance as PlatformCaller. Keep the metrics batch,
    at most one bounded diagnostic trace request and registered TRACE_SUBSYSTEM
    membership: Overview has no trace panel, Memory is unfiltered and verification/
    Bifrost/Gateway can match an HTTP-rooted trace through a registered child.
    Test same safe fleet population, counter/histogram meaning, metric outage with
    usable trace sections, stale/unknown/unconfigured distinctions and configured
    refresh/hidden-view cancellation. Cached reads reauthorize; permission removal
    reaches no backend. Trace links remain private, bounded and honestly partial,
    with no tenant joins, payloads, arbitrary SQL/PromQL or projection feedback.
    Reuse existing platform telemetry/producer/privacy journeys and browser owner;
    do not recreate an already-correct sampler/queue/cache. (REQ-020–024.)

    **Evidence (query-platform stream, same base as scenario 14).** No drift
    was found, and the sampler, outbox, cache and adapter are unchanged.
    Every assertion below is existing proof, rerun on this base.

    - Trace subsystem selection. The Performance layout
      (`src/routes/platform/ui/performance/+layout.server.ts`) reads
      `/telemetry/status`, then at most one streamed `/telemetry/traces/search`
      (`order: 'slowest', limit: 5`). `src/lib/performance.ts::TRACE_SUBSYSTEM`
      sets:
      - `overview: undefined`, so no search runs;
      - `memory: null`, so the search is unfiltered;
      - `verification`, `bifrost` and `gateway` to their registered subsystem.
    - The server search matches a trace when any span in the window belongs
      to a registered operation of that subsystem
      (`components/platform/telemetry/traces.rs`, around l.590).
    - Component tests in `crates/wyrd/wyrd-server/wyrd-ui/src/lib/ui-pages.test.ts`:
      - `:2949` for every section, with and without a replica: status first,
        then exactly one metrics batch, and a search everywhere except
        Overview. The search has no subsystem on Overview and Memory and the
        section's subsystem elsewhere. The concurrency peak is 1 on Overview
        and 2 elsewhere.
      - `:2977` a refusal, an unconfigured backend and a failed panel each
        show in their own place.
      - `:3006` stale samples are flagged ("missing data, not zero"). The
        15 s refresh runs only while the page is visible and stops when it
        closes.
      - `:3056` a refresh rereads metrics only, and an explicit action
        searches once.
      - `:3077` and `:3099` metrics are not blocked by a pending search, and
        a rejected search is shown safely.
      - `:3156` a platform trace reads one bounded page.
    - Browser journey `ui-pages.integration.test.ts:7664`. The server
      self-collects and reads a fake Prometheus. The journey covers:
      - replicas and managed memory against the plan;
      - replica scoping;
      - range steps;
      - the Memory pools and "Process metrics not collected";
      - a hidden page reading nothing for 20 s;
      - at most 5 slowest traces, which open as "platform spans only", with a
        404 for an unknown trace;
      - a Prometheus failure showing `WYRD_SERVER_503_PLATFORM_TELEMETRY_UNAVAILABLE`
        in its panels while the traces still render;
      - a withdrawn `platform_telemetry` permission showing
        `WYRD_PERMISSION_403_DENIED_RBAC` with zero backend queries.
    - Server journeys in `crates/wyrd/wyrd-testing/tests/bifrost/server/platform_telemetry.rs`:
      - `tenant_work_reads_back_as_a_safe_platform_trace`:
        - injected tenant secrets, traceparent, tracestate, baggage and a fake
          `x-service-name` are absent;
        - a missing parent is reported, not filled in;
        - the HTTP-rooted SQL request is found by a `Bifrost` subsystem search
          through its registered `bifrost.gate.query` child, and a `Gateway`
          search leaves it out;
        - a trace with two remote entries answers once.
      - `fleet_metrics_are_safe_and_reauthorized_on_every_read`: a withdrawn
        grant refuses even the cached answer, along with closed labels and
        bounds.
      - `a_server_that_does_not_self_collect_stores_no_diagnostics`.
      - `every_replica_delivers_its_own_diagnostics_through_the_scribe_peer`.
    - Metric meaning, units `wyrd-server components::platform::telemetry::*`
      (15):
      - counters are read through `rate`/`increase`, which absorb resets;
      - histogram quantiles are taken per replica and `le`;
      - `an_in_range_total_counts_the_whole_window_once`;
      - `the_overview_reads_each_source_family_once`, which keeps one fleet
        population;
      - `an_old_recent_sample_is_stale`;
      - `identical_queries_share_one_backend_call` (the cache);
      - `series_are_bounded`;
      - `backend_failures_are_unavailable_without_detail`;
      - `a_search_reads_the_span_window_once`, which checks the subsystem SQL
        shape for each subsystem.
    - Commands:
      - the browser selection and component command recorded under
        scenario 14 (8 passed; 14 passed);
      - `mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc "mise run db:migrate:inner && cargo nextest run --locked -p wyrd-testing --test server -P journey --run-ignored=all -E 'test(/platform_telemetry::/)'"`
        → 4 passed;
      - the lib command under scenario 14 → 20 passed.
    - Limitations:
      - A positive HTTP-rooted subsystem match is proven at journey level for
        Bifrost only. Verification and Gateway use the same predicate with a
        different registered-subsystem constant, covered by
        `a_search_reads_the_span_window_once`. No verification or Gateway
        work is generated in the self-collection journey.
      - Hidden-view cancellation is proven by the paused refresh. No
        in-flight abort timing is measured.

16. **Prove the connected candidate and visual/navigation behavior.** Record actual
    integrated predecessor revisions and retained/adapted/removed original-task
    outcomes in the relevant entries above. Reuse their existing end-to-end
    journeys on this candidate; old PASS records alone are not combined proof.
    Capture whole HTTP, PostgreSQL data/control/auth/transaction, Bifrost statement
    counts and sequential waves separately at two source/display sizes (normally
    1/50; use owners' 1/200 bounds where applicable). Read ceilings stay fixed with
    rows; no per-row detail/read/count. Show native PostgreSQL intended index plans
    on large fixtures and Bifrost live/published multi-day range/identity/dimension
    pruning. Current-object/hidden-reference aggregates retain their legitimate
    history/population work; LIMIT alone is not pruning proof. Test shared machinery
    once and each consumer's scope and batching rather than SQL spelling/packing.

    Walk every mock-backed owned page and integrated Observe/Verify/execution/PR
    and Repository flow in light/dark and narrow/wide layouts; compare the approved
    mock source/captures, accounting for later approved simplifications and already
    ruled predecessor differences. Record each remaining difference and obtain the
    maintainer's ruling. Use approved contracts/conventions where no mock exists
    (including RUM/Query/retention), preserving existing approved Query board proof.
    Exercise filters, Back/reload, paging, empty/denied/source failure, keyboard and
    local table/code/graph overflow. Verify a representative exact hover load starts
    before navigation, is reused on click and does not preload every rendered row.
    Changed selections cancel/discard obsolete reads and update applicable panels.
    Finish required architecture/contract/generated updates and the integrated
    checks below; record actual results/limitations here, not another ledger or
    verification task. (REQ-001/030; approved three-closeout integrated scope.)

    Integrated evidence (branch `close003/integrated`, from `e156328b9`):
    - Predecessors: CLOSE-001 PASSED at candidate `e3563a285`; CLOSE-002 output
      is `e1c339f74` by maintainer ruling. The CLOSE-003 home, cards, admin,
      gateway, analytics and query-platform streams are merged at `e156328b9`.
    - Authority documents reconciled in `feadabec7`: RUM read bounds and the
      HTTP/UI-only exploration surface, exact/family populations (`family` with
      `scope` refused), the Home pointer, Card listing order, family scans adding
      `service_name`, Oracle `YieldingJoins`, the `operator_access` InitPlan row
      policy and its readiness rule, and the bounded access-administration reads.
    - Open in Query: the Home journey now follows the Services summary and a
      starter chart into Query. It asserts the SQL, the binds over Home's window,
      one Run, and Back (`a981d71b5`). Service Charts' family handoff is asserted
      by scenario 5's journey.
    - Contract checks: `mise run codegen:check` and `mise run ts:napi:check` both
      pass, and the auto-merged `card-types.ts` and napi `index.d.ts`/`.d.cts`
      show no drift. Also passing: `mise run fmt` (no changes); `mise run ui:check`
      (svelte-check 0/0; 15 files, 204 tests); `mise run check:docs`;
      `mise run docs:check`; `mise run ts:format:check`; and
      `mise run ts:pack:check`, rerun after the fixes below.
    - Browser journeys, all run on this candidate with
      `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 WYRD_UI_CAPTURE_DIR=<dir> pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/<file>`:
      - `ui-pages.integration.test.ts`: 54/54.
      - `ui-library.integration.test.ts`: 36/36.
      - `ui-rum.integration.test.ts`: 7/7.
      - Usage UI via `cargo nextest run --locked -p wyrd-server --test identity_ui_e2e -E 'test(=identity_ui_e2e::usage_ui_journey)'`: 1/1.
    - Where each interaction is exercised (existing owners, all passing):
      - Filters, Back/reload and paging: the Verify dashboard, Observe Overview,
        card browsing, the Used by 51/1001 pages, Gateway paging and RUM errors.
      - Empty, denied and source failure: the Home Cards-only reader, the Observe
        support error, People's outage-versus-refusal check, and RUM, Usage and
        Performance denied/outage.
      - Keyboard: People and Service accounts, and the Query board.
      - Overflow: `checkLayout` from 320 to 1440, and `captureGateway`.
      - Hover preload reused on click: the PR journey.
      - Obsolete reads cancelled: Observe when superseded, Query cancel, the
        Service Charts family, and the Performance hidden refresh.
    - Statement counts, waves and EXPLAIN: each stream's StatementCapture and
      EXPLAIN owners were rerun inside `mise run gate`. This run added no new
      measurement.
    - Visual walkthrough:
      - Method: the mock was built with `node build.mjs; node selfcheck.mjs --shots`,
        which passed. Production was captured by the journeys above. They were
        compared side by side in light and dark, at 1440/1280 and 390.
      - Where the screenshots are: under `~/.cache/wyrd-close003-integrated/shots/`,
        in `pairs/`, `prod/`, `prod-admin/` and the mock directory.
      - Remaining differences are returned to the maintainer for ruling. They are
        not resolved here.
    - `mise run -c gate` (one run, `a981d71b5`, 5716 s) failed 11 tasks.
      Fixed on this branch:
      - `test:wyrd` `pg_analytics::service_charts_and_their_family_dashboard_run_in_one_request`:
        the fixture sent `family` together with an exact `scope`, which
        `e9d85f489` now refuses. It now sends the Card page's
        `selections.service` and reads no Card (`35c2e95fd`).
      - `test:wyrd` `github_journey::pg_tests::tenant_connects_github_through_the_cli`:
        it asserted `pull_request.delivery_id`, which the flat review history
        (`17b5ddf60`) moved to `bifrost.github.pull_request_reviews`. The
        assertion is removed, and the MCP guide, docs page, spec rustdoc and
        Python stubs are corrected (`838fd3482`).
      - `check:docs`: outer `pub mod` docs hid the inner links of `expiration`
        and `query_profile` (`812986f05`).
      - `ts:format:check` and `ts:pack:check`, which also failed
        `test:local-dev:journey`: `index.ts` formatting, and the pack inventory
        lacked the approved `./browser` entry (`5f58b18df`).
      - `docs:check` and `codegen:check`: the stale llms index was regenerated
        (`8be160164`).
      - Oracle fixture without `wyrd_row_id` (`af2bcfe8a`).
    - Second pass, from `af254b915`:
      - Fixed:
        - Scribe journeys treat `storage.objects` as engine-owned at the shared
          harness (`5eda80aee`).
        - The Forge promotion journeys are scoped to their fixture table
          (`8cce1d02c`).
        - Three verification-runtime journeys are brought up to current tables
          (`0a1623652`).
        - The Rust and TypeScript staging stories fill the three-judgment share
          and seed the neighbor before the small outbox (`1651f9b69`).
        - `test_usage` reads the other tenant through a fresh tenant
          (`7799fcf70`).
        - `pg-servers` is sized to its measured 28-connection peak
          (`8879c0f7e`).
      - Holding the recorder's outbox weakly (`92a438f4a`) was reverted
        (`f59015eca`). It released a permanent recorder → outbox → Scribe →
        catalog → storage cycle. Without it, storage stays alive 500 ms after
        shutdown; with it, nothing is. But the unit tier shares one
        `StorageHandle` across `AppState`s, and every `AppState::assembled`
        rebinds that handle. A dropped state left the binding dead, so
        `file_publications_decide_their_file_permission` got `InventoryFull`
        (503).
      - `mise run -c gate`, one run on `92a438f4a`, 5368 s: 15 failures.
        - Bifrost lane: 5 of 364 failed, down from 24.
        - `test:wyrd`: 2 failed.
        - Python: 4 failed.
        - TypeScript: all passed.
    - Third pass, from `b2d05a197`. Each fix was diagnosed first
      (symptom, evidence, cause, fix site):
      - Recorder lifetime: the owner releases the Bifrost object recorder at
        shutdown (`ca82c0594`), and the test server joins the verification
        submission writer when it settles (`9362b2a87`).
      - Startup leak: when `compose_bifrost` fails after binding the
        recorder, it releases it as shutdown does (`d49e75bdb`).
      - Small outboxes (maintainer ruling): config validation refuses
        `scribe.outbox_capacity` below 27 (`1877c81a8`). Boot stages 20
        object inventory facts (2 system-owner built-ins plus 18 built-in
        tables), and only the reserved three quarters may hold them, so the
        minimum is ceil(20 × 4 / 3) = 27. This replaces the intermittent
        8-item-outbox boot failure.
      - Oracle file counting: pruned files are counted per file on local and
        distributed scans (`b16f99ce4`).
      - Forge and Oracle hangs:
        - Symptom: six Forge journeys and several distributed Oracle journeys
          ran into the 910 s timeout. The log ends at "Bifrost did not drain
          within the teardown budget; awaiting abort".
        - Cause: cluster pods and `restart_bound` were composed on the
          test's current-thread runtime. `WyrdTestServer::drop` blocks that
          runtime while joining the submission writer, which lived there.
        - Fix: every start path composes through `on_shared_runtime`
          (`87d5f17b9`). The earlier `iceberg_filtering` "timeout" was this
          hang.
      - Staging journeys:
        - Symptom: Python's ninth judgment was refused at 19/20 admitted.
        - Cause: drift scheduling (`verification/scheduler.rs`), usage
          projection (`usage/projector.rs`) and the group poller reserve
          from the same share. `flush_bifrost` does not settle them.
        - Fix: the Rust, Python and TypeScript journeys fill until the first
          refusal and assert against the accepted count. Recovery proves a
          new submission is admitted once the held judgments release
          (`dadbf48ed`).
      - Fixture drift, each found by a read-only diagnosis:
        - `iceberg_filtering`: the 16-byte `wyrd_row_id` closed 768 KiB
          rewrite groups near 16,800 rows, one key page each. The target is
          now 1 MiB (`ae57b03c0`).
        - `capacity::lowest_rung`: 200,000 Interactive rows sealed two Scribe
          file candidates, so the query ran Analytical and the gauge stayed
          0. The tables are now 100,000 rows, one object (`c95cc40e9`).
        - `restart_recovers_hot_promotion_with_empty_schedule`: the new
          term also sweeps sealed `storage.objects` debt, and the check now
          counts it beside `audit_log` (`b08c1adb0`).
      - Maintainer rulings applied:
        - The seven language hooks are sanctioned in TESTING.md and in
          `public_controls_are_the_sanctioned_operations` (`ab742a104`).
        - The seven analytics MCP write tools are removed, and saving and
          sharing stay on HTTP, the SDKs, the CLI and the UI
          (`d8b371245`). The MCP journey saves through the Rust SDK.
      - Focused results:
        - `wyrd-testing` `--test forge --test scribe --test oracle`, with
          the hang fixed: 161/164. The three failures are fixed above and
          pass on rerun (3/3).
        - Rust SDK `verify_in_real_time`: 26/26.
        - Python staging and the three MCP reader journeys: 4/4.
        - TypeScript `verify-in-real-time.test.ts`: 25/25.
        - `wyrd-mcp` analytics, discovery and connectivity: 7/7.
        - `wyrd-server` MCP unit tests: 3/3.
        - `public_controls_are_the_sanctioned_operations`: passes.
        - `mise run fmt` and `mise run lints` pass.
      - Not reproduced:
        - The Python connection resets.
        - The `usage` extra lookup, which passed under the forge, scribe and
          oracle load. Its diagnosis is with the maintainer's diagnostician.
    - `mise run -c gate`, one run on `9a0c17436`, 5666 s: 2 failures.
      - Bifrost lane: 363 of 364 passed. The failure is
        `verification_runtime::exploration_filters_keep_exact_populations`:
        under the empty Bloom declaration, one writer-table file still
        carries a Bloom (`empty.filtered` is 1, expected 0). It also failed
        in the second pass and in a `--test scribe --test server` rerun.
        Not yet diagnosed.
      - Python `test_verification_staging_refuses_and_recovers`: after the
        fill was refused, the first refusal check (`verify`, line 1125) was
        admitted. A background holder released its transient slots between
        the fill's refusal and the check. This is the race the
        fill-until-refusal design leaves open.
      - All other lanes passed, including TypeScript, the Rust SDK and
        `test:wyrd`.
    - `usage` extra lookup, after the maintainer's diagnosis:
      - Hypothesis: the measured read lands before the catalog listener
        subscribes.
      - Test: the harness readiness waited for the listener. A probe showed
        `listening=true` both before the warm read and before the measured
        read.
      - Result: the test still failed under `--test scribe --test server`
        load. The measured Hour read issued 9 statements, not 3: two
        `vala.bifrost_tables WHERE fqn` lookups and two Iceberg
        `metadata_location` loads.
      - Conclusion: the hypothesis is not the cause in that run. The warm
        entries were dropped between the reads while the node was listening.
        That points to an invalidation or a listener reset and reconnect
        between the two samples.
      - The readiness change is not committed.

## Focused verification and handoff

Inspect/adapt existing owner tests before adding coverage. Existing UI journeys
below are starting points, including tests whose names/expectations encode the
old behavior; change their assertions to the approved scenarios rather than
retaining obsolete telemetry or exact-only Service Charts semantics. Their
current exact selections are:

```bash
mise run ts:build
mise run ts:build:testing
mise run build:server
mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 \
  pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test src/lib/ui-pages.integration.test.ts \
  -t '^(Home lists failed executions and observed Services over its range, runs two starter charts, and each viewer saves, empties and resets their own Home|a Service page binds one exact release and its own components, and each component shows only its own evidence|a Service Charts tab reads its Service name across versions, runs its starters until the family saves a layout, and registers a new version for a declared edit|Model and Data pages show their declaration and link to the records naming that exact version, reading no telemetry or results|an administrator manages direct and custom-role grants in People and Roles, sees group grants, and a refused grant saves nothing|an administrator reads Gateway calls, prices a model, saves limits and budgets, and follows its key to Secrets and back|the Query workbench browses the schema, runs one profiled query per Run, and reopens its profile|a platform administrator reads Performance and opens a platform trace)$'
```

The selection above carries the journey titles as renamed by this task's
streams (Home, Service Charts, Model and Data); the integrated run under
scenario 16 ran every journey in the file rather than this selection.
For added/renamed tests record actual focused commands in the relevant scenario;
do not reuse this selection after renaming or claim a zero-selection run as proof.
Use existing SQL integration owners for Cards, analytics, principal directories,
roles, source maps and Gateway views; server integration owners for Analytics,
principals, RUM and Usage; `wyrd-testing/tests/bifrost` for real query/profile/
platform boundaries. Shared-client/Rust/Python/TypeScript/CLI/MCP changes use
their existing capability journeys, including the approved Home projections and
changed collection continuations. Discover their exact existing test names and
environment-owning mise runners; added coverage needs real consumer assertions,
not builds or disconnected fixtures. RUM read proof is HTTP/server/UI; producer
capability proof retains its existing SDK/CLI/browser owners.

After focused proof, complete `mise run fmt`, `mise run lints`, `mise run ui:check`,
`mise run codegen:check` and the approved `mise run gate` once on the integrated
candidate. Read mise's current composition first: do not separately repeat lanes
already covered by the aggregate, and include any required shipped-surface proof
outside it. Run applicable tenant/dependency/authority-doc and language checks
through their existing owners where not covered. Cargo-backed commands sharing
a checkout/target run sequentially. No benchmark or synthetic host load.

Reconcile `architecture/wyrd-design.md`, `bifrost-design.md` and
`wyrd-security-posture.md` at their owning sections: Home selection, exact/family
Service populations and chart-time authority, RUM read surfaces/bounds, flat
Gateway view budgets and the delivered policy/accounting/profile/platform
boundaries. Carry forward approved authority amendments; do not create a parallel
contract or relax permissions to fit a query. Historical findings/read tables
remain evidence, not additional requirements.

Return the candidate, scenario evidence, actual integrated results and material
limitations to the maintainer. Do not launch task/change review, merge, commit,
push or claim completion from documentation alone. The maintainer initiates
reviews and Git actions; final change review consumes the three task verdicts
and this integrated evidence.

Completion: task-review PASS; all CLOSE-003 findings closed. See [final review verdict](../review/CLOSE-003-r5-738fed0e86-docs/verdict.md).
