---
id: UIPERF-UNOWNED
status: proposed
spec: SPEC-wyrd-ui-refresh
obligations: []
start_after: []
review_after: []
---

# UI performance remediation for unowned routes

## Outcome and scope

Repositories, Cards, the Verify/execution inspector, the Settings shell and
account access, and the GitHub integration load in a bounded number of requests.
The finding source is `review/ui-performance-audit/UNOWNED.md`. UIPERF-UNOWNED-10,
covering `ListCardsRequest` and the list indexes, was reassigned to uiperf-001
and is not touched here.

## UI performance remediation

### New read surfaces

- `cards.lookup`: `POST /v1/cards/lookup` with `{refs, uids, include_spec,
  include_inbound}` and at most 1000 refs plus uids. It returns
  `{items: [{card, spec?, inbound_refs?}]}`.
  - It runs one SELECT on the identity and primary-key indexes.
  - Hidden, deleted or unreadable Cards are omitted. More than 1000 is
    refused with `WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE`.
  - The audit op is `card.read.lookup`.
- `cards.repositories`: `POST /v1/cards/repositories`. It returns one
  cursor-paged Repository family projection: the selected version (or the
  newest when none is selected), the full name, the version count, the selected
  binding count and readiness.
  - Search and readiness filters apply in SQL before LIMIT, and the
    connection JSON is expanded once.
  - The audit op is `card.read.repositories`.
- Both surfaces ship on HTTP and on the Rust, Python and TypeScript SDKs. They
  are also read-only MCP tools gated on `cards:read`, mapped in the UI
  `mcp.ts`. The contract is in `architecture/wyrd-design.md` under
  "Card lookup" and "Repository listing".

Bifrost managed columns: none applicable. No Bifrost SQL changed. Verifier
labels come from one `cards.lookup` of the `verifier_card_uid` values already
present in the results.

### Findings

| Finding | Status | Fix | Pinning tests |
|---|---|---|---|
| UNOWNED-1 | closed | Index, Declare and GitHub integration read the connection plus one `cards.repositories` page. There are no per-family or per-version Card reads. Declare and GitHub read the connection first, so a refused connection reads no Card (2 waves). | wyrd-sql `queries::cards::lookup::pg_tests::repository_listing_joins_selection_access_and_bindings_in_one_statement` (one statement). Rust/Python/TS journeys "the repository listing joins selection, access and bindings". MCP `an_agent_reads_the_selected_repository_policy`. UI `ui-library.test.ts` Repositories index and GitHub integration request pins. |
| UNOWNED-2 | closed | UsedBy, RunsOn and Agent Prompts each issue one `cards.lookup` (`include_spec`, `include_inbound` for UsedBy). An omitted row renders as not found, and a refused lookup denies the panel. | `ui-library.test.ts` UsedBy and RunsOn request pins. wyrd-sql `lookup_reads_refs_and_uids_in_one_statement` and `lookup_probes_the_identity_and_primary_key_indexes` (EXPLAIN). Rust/Python/TS journeys "the card lookup returns only live readable cards" (over 1000 refused, hidden and deleted omitted). |
| UNOWNED-3 | reassigned | Needs a batched member-summary projection in the verification owner, outside this task's surfaces. Conventional fix per the audit. | none |
| UNOWNED-4 | reassigned | Needs one composed inspection response in the verification service. | none |
| UNOWNED-5 | reassigned | Needs a time-bounded review-history projection in the Bifrost/verification owner. | none |
| UNOWNED-6 | reassigned | Needs a server-ordered version page on the registry list. `ListCardsRequest` belongs to uiperf-001. | none |
| UNOWNED-7 | closed | Cards inventory issues one `cards.list` per load with an opaque `cursor`. "Next page" carries the cursor in the URL and does not replay earlier pages. | `ui-library.test.ts` inventory test (one list per page, cursor round-trip). |
| UNOWNED-8 | reassigned | Needs a principal-targeted access query in the principals owner. | none |
| UNOWNED-9 | reassigned | Needs a compact Settings counts read in the principals owner. | none |
| UNOWNED-10 | reassigned | Owned by uiperf-001. | n/a |
| UNOWNED-11 | closed | Verify, the PR page and Repository activity name Verifiers through one `cards.lookup` of the distinct UIDs present in the results. There is no 200-Card first page. | `ui-pages.test.ts` Verify dashboard, PR page and Verifier page pins. |
| UNOWNED-12 | reassigned | Needs a bounded drift-history server projection. | none |
| UNOWNED-13 | reassigned | Needs a platform aggregate and bounded directory pages in the platform owner. | none |
| UNOWNED-14 | reassigned | Needs server-filtered, cursor-paged list owners for roles, operator connections and issuers. | none |
| UNOWNED-15 | closed | `src/lib/server/profile.ts` memoizes `/principals/me` on `locals`. The tenant layout and Account Settings share one read. | `ui-pages.test.ts` "account settings and the tenant layout share one profile read in one request". |
| UNOWNED-16 | reassigned | Needs a composed list and discovery read in the Bifrost/observe owner. Labels are fixed under UNOWNED-11. | none |

Known limits:

- A Verify row whose Verifier UID is outside the facets and chart top stays
  unnamed.
- Repository activity labels add one wave after the activity read.

### Before and after

Seed: 50 Repository Card families (one minimal policy each), 100 reachable
GitHub repositories (`acme/r001..r100`). Latency is the median of 5 warm runs
after 1 warm-up, measured through the UI integration harness against
`WyrdTestServer` and repository Postgres. Before is commit `ea8f60ea1` and after
is this branch. HTTP counts are measured in the same runs. SQL counts are derived
from the audit's per-call statement costs (before) and pinned by the pg tests
(after). Transaction and SET overhead is excluded.

| Page / interaction | HTTP requests before -> after | SQL/Bifrost statements before -> after | Sequential waves before -> after | Measured load latency before -> after |
|---|---|---|---|---|
| Repositories index (50 families) | 52 -> 2 (measured) | 302 -> 2 SELECTs (before derived as `1 + P + 6F`, P=1, F=50; after: one connection, one listing, pinned) | 3 -> 1 (measured executor runs) | 89.7 ms -> 6.0 ms |
| GitHub integration (Settings) | 52 -> 2 (measured) | 302 -> 2 SELECTs | 3 -> 2 | 106.3 ms -> 12.2 ms |
| Repository Declare (one repository ID) | 52 -> 2 (measured) | 302 -> 2 SELECTs | 3 -> 2 | 87.4 ms -> 8.3 ms |
| Cards inventory, restore page 2 | 2 -> 1 (measured) | 2 -> 1 list SELECTs (+1 SET each) | 2 -> 1 | 12.7 ms -> 5.5 ms |
| Cards inventory, Nth "Show more" / "Next page" | N -> 1 (derived from loader; first 20 expansions 210 -> 20) | N -> 1 list SELECT | N -> 1 | not measured |
| Prompt UsedBy, N Agents | 1 + min(N,50) -> 2 (unit-pinned at N = 0, 1, 50, 51) | 6 + 6·min(N,50) -> 6 + 1 (derived; lookup pinned at one statement) | 2 -> 2 | not measured |
| Verifier RunsOn, N owners | 1 + min(N,50) -> 2 (unit-pinned at N = 1, 51) | 6 + 6·min(N,50) -> 6 + 1 | 2 -> 2 | not measured |
| Verify dashboard first load | 3 -> 3 (list, discovery, labels) | registry: 1 SELECT over the first 200 Verifiers -> 1 SELECT of only the shown UIDs; Bifrost unchanged | 1 -> 2 (labels now follow discovery) | not measured |
| PR review set, Repository activity labels | 1 labels call -> 1 lookup | 200-row Verifier page -> UID-set SELECT | unchanged | not measured |
| Account Settings first HTML | 2 `/principals/me` -> 1 | 4 -> 2 SELECTs (derived from the audit) | unchanged | not measured |

Latency before and after uses the same seed and harness. The pre-fix run was
built from `ea8f60ea1` (SDK, testing SDK, server and `wyrd-ai-ui` package).
Raw runs in ms:

- index: before 85, 88, 89.7, 95.8, 100.9; after 4.6, 5.8, 6.0, 7.4, 8.0.
- GitHub integration: before 93, 100.5, 106.3, 112.5, 125.4; after 10.2, 11.1, 12.2, 12.3, 13.2.
- Declare: before 81.3, 85.3, 87.4, 92.2, 93.9; after 7.5, 7.8, 8.3, 10.1, 11.1.
- Cards page 2: before 11.5, 11.6, 12.7, 12.7, 14.4; after 4.2, 4.8, 5.5, 6.5, 6.7.

The measurement test was a scratch file copied in for the run and removed
afterwards. No benchmark lane or file was added.

### Closure table

Selectors: `R` = `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked`,
`UI` = `pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run`,
`UIJ` = `WYRD_UI_INTEGRATION=1` UI integration run under test Postgres.

| Finding | Required proof (audit) | Test | Assertion | Selector | Result |
|---|---|---|---|---|---|
| UNOWNED-1 | Populated 1/50/500 families with non-newest selections | `queries::cards::lookup::pg_tests::five_hundred_families_page_with_their_selected_older_versions` | 500 families × 2 versions, older one selected: every 50-row page is exactly 1 captured statement; all 500 rows keep `selected_version` 1.0.0, versions 2, full name `acme/rNNN`, bindings 1, readiness ready | `R -p wyrd-sql --lib --run-ignored all -E 'test(/queries::cards::lookup::/)'` | pass (4/4) |
| UNOWNED-1 | Exactly one Repository SELECT; full name, selected binding count, undeclared existence, filters, continuation | `queries::cards::lookup::pg_tests::repository_listing_joins_selection_access_and_bindings_in_one_statement` | 1 statement; non-newest 1.1.0 selected over 2.0.0; bindings 1; undeclared rows; `repository_id`, search, readiness, reachable and scope filters; `limit+1` continuation; `total` is 5 on the first page, on the second page and on a cursor past the last row (empty page, still 1 statement) | same | pass |
| UNOWNED-1 | `total` independent of the cursor | `five_hundred_families_page_with_their_selected_older_versions` | `page.total == 500` on every one of the 10 pages | same | pass |
| UNOWNED-1 | ≤2 actual HTTP calls, zero per-ref reads (50 families) | scratch measurement (above) and `ui-library.test.ts` Repositories index / GitHub integration pins | measured 2 HTTP at 50 families (52 before); request list is exactly `github.get_connection` + `cards.repositories` | `UI src/lib/ui-library.test.ts` | pass (53/53) |
| UNOWNED-1 | Zero blob fetches | no counting seam exists: `WyrdTestServer` starts with the metrics recorder off (`crates/wyrd/wyrd-testing/src/server.rs`, "metrics off"), and `ObjectReadProbe` (`wyrd-testing/src/bifrost/object_reads.rs`) wraps only the Bifrost object store, not Card blob storage | code path: `components/cards/lookup.rs::list_repositories_for` and `lookup_cards_for` call only `wyrd_sql::queries::cards::{list_repositories, lookup_cards}`, which read `wyrd.cards.spec`; the file imports no `wyrd_storage` item, and Card blob hydration (`components/cards/service.rs`, `record_card_blob`) is not on either path | code reading | holds; not counted |
| UNOWNED-1 | Every surface | Rust `repository_declaration::pg_tests::the_repository_listing_joins_selection_access_and_bindings`; Python `test_the_repository_listing_joins_selection_access_and_bindings`; TS "the repository listing joins selection, access and bindings"; MCP `github::pg_tests::an_agent_reads_the_selected_repository_policy`; UI journey "Repository Cards join GitHub access", "connects GitHub from Settings" | SDK → `WyrdTestServer` listing shape and refusals | `R -p wyrd-ai --run-ignored all -E 'test(the_repository_listing_joins_selection_access_and_bindings)'`; `R -p wyrd-mcp --run-ignored all -E 'test(an_agent_reads_the_selected_repository_policy)'`; `UIJ -t '<names>'` | pass |
| UNOWNED-2 | 0, 1, 50, 51 and duplicate edges; HTTP constant; no cutoff errors | `ui-library.test.ts` "prompt definitions and comparisons preserve authored forms" (UsedBy loop) and "verifier definition and bindings stay truthful across hosts and states" (RunsOn 51) | ops are `[cards.get_by_ref, cards.lookup]` for N>0 and `[cards.get_by_ref]` for 0; every one of N+1 rows (duplicate included) populated; 51 RunsOn rows populated | `UI src/lib/ui-library.test.ts` | pass |
| UNOWNED-2 | SQL constant independent of N | `lookup_reads_refs_and_uids_in_one_statement`; `lookup_probes_the_identity_and_primary_key_indexes` | 1 captured statement; EXPLAIN over 20,000 Cards with 600 refs + 50 UIDs uses `cards_identity_unique` and the primary key, no Seq Scan on `cards` | `R -p wyrd-sql --lib --run-ignored all -E 'test(/queries::cards::lookup::/)'` | pass |
| UNOWNED-2 | Scoped readers, exact pins, denied rows | Rust `principal_roles::the_card_lookup_returns_only_live_readable_cards`; Python `test_the_card_lookup_returns_only_live_readable_cards`; TS "the card lookup returns only live readable cards"; UI journeys "card and prompt components…", "an exact Verifier definition…" | hidden, deleted and unreadable Cards omitted; 1001 refs refused `WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE`; omitted row renders not-found; refused lookup denies the panel | `R -p wyrd-ai --run-ignored all -E 'test(the_card_lookup_returns_only_live_readable_cards)'`; `UIJ` | pass |
| UNOWNED-7 | One continuation request per expansion | `ui-library.test.ts` "card inventory preserves filters cursors and exact references" | each page is exactly one `cards.list` with the prior `next_cursor`; no earlier page replayed | `UI src/lib/ui-library.test.ts` | pass; measured 2 → 1 HTTP for page 2 |
| UNOWNED-11 | One UID-set lookup covering only returned IDs, duplicates and denied | `ui-library.test.ts` "Verifier names come from one lookup of the distinct UIDs shown, and a refusal leaves them unnamed"; `ui-pages.test.ts` Verify dashboard and PR page pins | single `{op:'cards.lookup', uids:[policy, drift]}` from duplicated input; denied → no names; no `cards.list` | `UI src/lib/ui-library.test.ts src/lib/ui-pages.test.ts` | pass |
| UNOWNED-11 | Target Verifier after >200 unrelated versions | `ui-pages.integration.test.ts` "the Verify dashboard filters, groups, brushes, pages, opens an execution and returns to the same list" | with 201 unrelated Verifiers (`aaa-unrelated-001..201`, sorted ahead by name) registered, the first Verify load names `turn-check@1.0.0` and `answer-check@…` in the rail; the BFF sent exactly one `POST /v1/cards/lookup` and no `GET /v1/cards?` list; its `uids` are distinct, include `answer-check`'s UID and none of the 201 unrelated UIDs | `with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 vitest run src/lib/ui-pages.integration.test.ts -t 'Verify dashboard'` | pass |
| UNOWNED-11 | extra evidence | `lookup_probes_the_identity_and_primary_key_indexes` | UID lookup over 20,000 Cards probes the primary key, no Seq Scan | `R -p wyrd-sql --lib --run-ignored all -E 'test(/queries::cards::lookup::/)'` | pass |
| UNOWNED-15 | One request-local profile read | `ui-pages.test.ts` "account settings and the tenant layout share one profile read in one request" | exactly one `/principals/me` across layout and page | `UI src/lib/ui-pages.test.ts` | pass |
| UNOWNED-3, 4, 5, 6, 8, 9, 12, 13, 14, 16 | per audit | reassigned to other implementers by the coordinator | n/a | n/a | not in this task |
| UNOWNED-10 | n/a | reassigned to uiperf-001 | n/a | n/a | n/a |


### Commands

Cargo always ran with `CARGO_TARGET_DIR=<shared target> CARGO_BUILD_JOBS=4 CARGO_INCREMENTAL=0`.

| Command | Result |
|---|---|
| `mise run codegen:regen` | regenerated `card-types.ts`, SDK `index.d.ts`/`.d.cts` |
| `mise run docs:install && mise run docs:generate` | regenerated `docs/public/llms-full.txt` |
| `mise run fmt` | clean |
| `mise run lints` (workspace clippy `-D warnings`, server bin) | pass |
| `cargo clippy --locked -p wyrd-sql -p wyrd-mcp --all-features --all-targets -- -D warnings` (after the added tests) | pass |
| `mise run ts:format`, `mise run ts:lints`, `mise run ts:typecheck` | clean |
| `mise run ui:check` | pass, 0 svelte-check errors, 170 tests |
| `mise run codegen:check` | pass |
| `git diff --check` | clean |
| `R -p wyrd-sql --lib --run-ignored all -E 'test(/queries::cards::lookup::/)'` | 4 passed |
| `R -p wyrd-mcp --run-ignored all -E 'test(an_agent_reads_the_selected_repository_policy) \| test(/discovery/) \| test(/connectivity/)'` | 7 passed. The connectivity catalog pin was missing the analytics and gateway tools already on the branch and the two new Card tools; it now pins the full advertised list |
| `R -p wyrd-ai --run-ignored all -E 'test(the_card_lookup_returns_only_live_readable_cards) \| test(the_repository_listing_joins_selection_access_and_bindings)'` | 2 passed |
| Python journeys `test_the_card_lookup_returns_only_live_readable_cards`, `test_the_repository_listing_joins_selection_access_and_bindings` | 2 passed |
| TS journeys "the card lookup returns only live readable cards", "the repository listing joins selection, access and bindings" | 2 passed |
| `mise run ts:build ::: ts:build:testing ::: build:server`, then `with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 vitest run src/lib/ui-library.integration.test.ts src/lib/ui-pages.integration.test.ts -t 'Repository Cards join GitHub access\|card and prompt components\|exact Verifier definition\|Verify lists executions\|review set\|authenticated card browsing\|exact Verifier Card page\|Verify dashboard\|connects GitHub from Settings'` | 8 passed, 3 failed on stale host pins (AppBridge hosts not answering `cards.lookup`, Verify gate classifying the old Card list). Pins updated; the 3 reran green |
| Remediation round: `R -p wyrd-sql --lib --run-ignored all -E 'test(/queries::cards::lookup::/)'`, `R -p wyrd-ai … the_repository_listing… \| the_card_lookup…`, `R -p wyrd-mcp … an_agent_reads_the_selected_repository_policy` | 4, 2, 1 passed |
| Remediation round: rebuild, then UI journeys `-t 'Verify dashboard\|Repository Cards join GitHub access\|connects GitHub from Settings\|card and prompt components\|exact Verifier definition'` | 5 passed |
| Latency measurement, after (branch) and before (`git switch --detach ea8f60ea1`, rebuild of SDK, server and `wyrd-ai-ui`) | medians in the table above |


## Review r1 remediation

Requirement: `review/uiperf-unowned-r1/UIPERF-UNOWNED-R1-close-bounded-reads.md`.
Verifier labels (FIND-UIPERF-UNOWNED-2, UNOWNED-11 and the Verify label part of
UNOWNED-16) are reassigned to UIPERF-VERIFY per the 2026-11-26 ruling; this
branch keeps `cards.lookup` for its other callers and adds no label reads.

### Surface changes

- `cards.related`: `POST /v1/cards/related` with `{card_ref, direction:
  inbound|outbound, kinds, include_spec, include_inbound, cursor}`. It returns one
  page of 50 live, readable related Cards plus `next_cursor`, in one SELECT per
  page. A hidden or absent root yields an empty page. The route is shipped on
  HTTP, the Rust, Python and TypeScript SDKs, and a read-only MCP tool gated on
  `cards:read`.
- `include_inbound` on `cards.lookup` and `cards.related` returns at most 50
  readable sources with `more_inbound`; unreadable sources are never returned.
- UsedBy, RunsOn and Agent Prompts each read one `cards.related` page and carry
  its cursor in the `related` URL parameter.
- `status.repository.selected_bindings` is the binding count of the family's
  selected version. A non-selected Repository version page no longer reads the
  selected version.

### Before and after (FIND-4)

Fixture, identical on both commits: one Prompt with 50 Agents, one Verifier
bound by 50 Services, Agent `perf-agent-00` with its one Prompt, and the admin's
Account Settings. A scratch test, appended to `ui-pages.integration.test.ts` for
the run and removed afterwards, signed in through the production BFF in front of
`WyrdTestServer` and repository Postgres. Every HTTP call to the server went
through a counting proxy. For each page: 1 warm-up GET of the server-rendered
HTML, then 5 timed GETs. Latency is the median of the 5; HTTP counts and kinds
come from the same runs. A wave is a group of calls that started after every
earlier call finished. Before is `ea8f60ea1`, with the SDK, testing SDK, server
and `wyrd-ai-ui` rebuilt; after is this branch.

SQL statements are derived, not captured on the page:
- each `cards.get_by_ref` costs 6 statements (audit cost);
- `cards.related` costs 1 statement per page, as pinned by
  `related_cards_page_every_relation_in_one_statement_each`;
- the `GET /v1/cards` version list, the session and the profile calls are the
  same on both commits.

| Page | HTTP before -> after | Card statements before -> after | Waves before -> after | Median latency before -> after |
|---|---|---|---|---|
| Prompt detail, UsedBy (50 Agents) | 55 -> 6 (51 `by-ref` -> 1 `by-ref` + 1 `related`) | 306 -> 7 | 5 -> 5 | 198.8 ms -> 84.3 ms |
| Verifier detail, RunsOn (50 Services) | 55 -> 6 (51 `by-ref` -> 1 + 1 `related`) | 306 -> 7 | 5 -> 5 | 186.8 ms -> 78.4 ms |
| Agent detail, Prompts (1 Prompt) | 6 -> 6 (2 `by-ref` -> 1 + 1 `related`) | 12 -> 7 | 5 -> 5 | 82.8 ms -> 71.5 ms |
| Account Settings | 6 -> 5 (2 `/principals/me` -> 1) | n/a | 2 -> 2 | 22.6 ms -> 20.8 ms |
| Repository policy, non-selected version | 2 `cards.get_by_ref` -> 1 (unit-pinned) | 12 -> 6 | unchanged (the dropped read was concurrent) | not measured: needs the GitHub App mock, and the dropped read was concurrent |

Raw runs, in ms:
- UsedBy: before 198.8, 199.6, 205.9, 177.6, 182.8; after 89.5, 85.2, 83.6, 84.3, 81.9.
- RunsOn: before 200.7, 186.8, 176.6, 203.1, 186.5; after 78.4, 79.0, 77.7, 76.2, 79.1.
- Agent Prompts: before 82.6, 84.6, 80.1, 82.8, 83.3; after 72.2, 71.5, 68.0, 71.3, 72.1.
- Account Settings: before 21.3, 22.4, 22.6, 22.9, 24.2; after 17.8, 21.7, 22.2, 20.1, 20.8.

Each Card page above is measured on its own. The first 50 rows stand for every
N up to 50, and a larger N pages through `related` (see FIND-1).

### Closure table

`R` = `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked`.
`UIJ` = `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test`.

| Finding | Test | Assertion observes | Selector | Result |
|---|---|---|---|---|
| FIND-1 related paging | wyrd-sql `queries::cards::lookup::pg_tests::related_cards_page_every_relation_in_one_statement_each`, `related_cards_bound_pages_of_zero_one_fifty_and_fifty_one` | 1001 Agents over 21 pages: in order, no replay, one statement and at most 51 rows per page. A duplicate edge and a newer-version pin are excluded. A hub's 120 inbound Services are bounded to 50 plus `more_inbound`. Outbound and `kinds` work. An exact-scoped reader, a hidden root and a missing root are covered. 0/1/50/51 give the expected pages and cursors | `R -p wyrd-sql --lib -E 'test(/queries::cards::lookup::pg_tests::(lookup_reads_refs_and_uids_in_one_statement\|related_cards_)/)'` | pass (3) |
| FIND-1 related paging, UI | `ui-library.test.ts` UsedBy and RunsOn loops; UIJ "Used by pages a Prompt with 51 Agents: one bounded related read per page and every Agent reachable" | each page sends exactly one `cards.related` with the prior cursor. In the browser: 50 rows and one related read with a null cursor and no lookup; Next gives 1 row (`paged-agent-50`) from one related read carrying the URL cursor; Back gives 50 again | `mise run ui:check`; `UIJ src/lib/ui-pages.integration.test.ts -t 'Used by pages a Prompt with 51 Agents'` | pass |
| FIND-3 inbound visibility | `lookup_reads_refs_and_uids_in_one_statement`; Rust/Python/TS "the card lookup returns only live readable cards" | a scoped reader's inbound omits the hidden `spy` Agent. A Prompt-family reader gets empty `inbound_refs` and no related Agent, and the Agent's outbound is empty. An exact-Prompt plus Agent-family reader sees exactly `reply-agent@1.0.0`. A key without Card read is refused lookup and related with `WYRD_PERMISSION_403_DENIED_RBAC` | `R -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=principal_roles::the_card_lookup_returns_only_live_readable_cards)'`; `pytest -m integration tests/integration/test_principal_roles.py::test_the_card_lookup_returns_only_live_readable_cards`; `vitest run tests/integration/principal-roles.test.ts -t 'the card lookup returns only live readable cards'` | pass (1/1/1) |
| FIND-4 latency evidence | scratch harness above | measured HTTP calls, waves and medians on both commits | scratch run, removed | recorded above |
| FIND-5 MCP negatives | MCP `github::pg_tests::an_agent_reads_the_selected_repository_policy` | `cards.lookup` with 1001 refs is refused with `WYRD_REGISTRY_400_LIST_LIMIT_OUT_OF_RANGE`. `cards.related` outbound returns exactly the bound Verifier. A Repository-family role's UID lookup of [repo, verifier] returns only the repo, and its related returns `[]`. A principal with no role is refused both tools with `WYRD_PERMISSION_403_DENIED_RBAC` | `R -p wyrd-mcp --test mcp -P journey --run-ignored=all -E 'test(=github::pg_tests::an_agent_reads_the_selected_repository_policy)'` | pass |
| UNOWNED-6 Repository policy | `ui-library.test.ts` "a Repository Card shows the viewed version apart from the selected policy, its exact bindings and a read-only declaration"; Rust/Python/TS `toml_policy_is_selected_only_once_declared`; UIJ "Repository Cards join GitHub access by repository id through the Node and MCP hosts" | viewing 1.3.0 sends exactly one `cards.get_by_ref`, with readiness `ready` and `selectedBindings` 2 taken from status. The SDKs see `selected_bindings` 1, then 2, then 0, and 2 on the replaced version. Node and MCP hosts agree on the older version's `selectedBindings: 2` | `mise run ui:check`; `R -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(/^repository_declaration::.*toml_policy_is_selected_only_once_declared$/)'`; Python and TS repository-declaration selectors; `UIJ src/lib/ui-library.integration.test.ts -t 'Repository Cards join GitHub access'` | pass |
| FIND-2, UNOWNED-11, UNOWNED-16 Verify labels | n/a | n/a | n/a | reassigned to UIPERF-VERIFY per the 2026-11-26 ruling |

## Review r2 remediation

Requirement: `review/uiperf-unowned-r2/UIPERF-UNOWNED-R2-finish-bounded-detail-proof.md`.
FIND-3 and FIND-5 stay closed with their assertions intact. FIND-2, UNOWNED-11
and the Verify label part stay with UIPERF-VERIFY per the 2026-11-26 ruling.

### Surface changes

- `GET /v1/cards/by-ref` takes `omit_inbound=true`, and MCP `cards.get` takes
  `omit_inbound: true` beside `card_ref`. With it, the inbound edges are not
  read: `relationships.inbound` and `inbound_refs` come back empty. The Card,
  its status and its outbound edges are unchanged. Every other caller keeps the
  default full read. `by-ref` also takes an optional `uid`, which must be the
  UID at that identity, or the read is 404. The delete route accepts neither
  key. The SDK methods are unchanged; the Node host sends the option over a
  raw `/v1` GET.
- The UI root read sets `omit_inbound` for every kind except Model and Data,
  whose subject sections still read inbound Verifier baselines.
- Relationships now reads its inbound Cards as one `cards.related` page, 50
  rows per page, with UID-bearing refs. Its cursor is carried in the `inbound`
  URL parameter, and the panel has a Next page button.
- The detail host starts every overview panel as soon as the root read
  succeeds. They run beside the CardHeader version listing. A denied or absent
  root still starts nothing else.

### Before and after (FIND-1, FIND-4, FIND-6)

This uses the same scratch harness as r1, appended to the test file for the
run and then removed. Each page was measured as 1 warm-up then 5 timed GETs
through a counting proxy that also records response bytes.

The Repository fixture follows the existing GitHub mock journey setup:
- installation 101 with `acme/api`;
- GitHub connected through `connectGithub`;
- `answer-check`, then the `minimal` policy (0.1.0) and the `changed` policy
  (0.1.1, selected).

The three commits measured are:
- base `ea8f60ea1`;
- r1 `f6d660ef2`;
- r2 `259525da1`.

Each commit had the SDK, the testing SDK, the server and `wyrd-ai-ui` rebuilt.

Card statements are derived, not captured on the page:
- the full `by-ref` read costs 6 statements, including the one inbound SELECT;
- an `omit_inbound` `by-ref` costs 5;
- each `cards.related` page costs 1, as `related_cards_page_every_relation_in_one_statement_each` pins;
- the `GET /v1/cards` version list and the session calls are the same on every commit.

| Page | HTTP base / r1 / r2 | Card statements base / r1 / r2 | Waves base / r1 / r2 | Root `by-ref` bytes base / r1 / r2 | Median base / r1 / r2 |
|---|---|---|---|---|---|
| Prompt, UsedBy (50 Agents) | 55 / 6 / 7 | 306 / 7 / 7 | 5 / 5 / 4 | 9,386 / 9,386 / 558 | 200.8 / 87.1 / 73.5 ms |
| Prompt with 1001 Agents | 55 / 6 / 7 | 306 / 7 / 7 | 5 / 5 / 4 | 178,762 / 178,762 / 556 | 252.3 / 207.3 / 172.4 ms |
| Verifier, RunsOn (50 Services) | 55 / 6 / 7 | 306 / 7 / 7 | 5 / 5 / 4 | 9,875 / 9,875 / 647 | 186.9 / 98.0 / 78.6 ms |
| Agent, Prompts (1 Prompt) | 6 / 6 / 7 | 12 / 7 / 7 | 5 / 5 / 4 | 762 / 762 / 762 | 82.9 / 76.2 / 66.9 ms |
| Account Settings | 6 / 5 / 5 | n/a | 2 / 2 / 2 | n/a | 29.8 / 23.4 / 23.3 ms |
| Repository api@0.1.0, not selected | 9 / 7 / 7 (2 `by-ref` + 2 `/v1/cards` -> 1 + 1) | 12 / 6 / 6 | 5 / 5 / 5 | 1,000 + 1,370 / 1,022 / 1,022 | 191.3 / 143.8 / 146.8 ms |
| Repository api@0.1.1, selected | 8 / 7 / 7 | 6 / 6 / 6 | 5 / 5 / 5 | 1,370 / 1,392 / 1,392 | 162.8 / 143.1 / 152.9 ms |

In r2, a Card page's extra call is the Relationships `cards.related` page. It
replaces the inbound graph that was in the root, and it runs in the same wave
as UsedBy, RunsOn or Prompts. The version listing no longer adds a wave.

The Repository rows of r1 and r2 match the UNOWNED-6 fix. Their difference is
within run-to-run spread. The 1001-Agent row in r1 shows the pre-fix root,
which hydrated the full 178 KB reverse graph.

Raw runs, in ms:
- r2:
  - UsedBy: 87.9, 79.3, 73.5, 68.2, 68.4;
  - 1001: 173.7, 164.4, 173.7, 172.4, 74.3;
  - RunsOn: 80.3, 78.1, 79.9, 78.6, 71.7;
  - Prompts: 65.0, 64.1, 74.6, 66.9, 68.9;
  - Account: 21.8, 22.2, 23.4, 23.3, 25.1;
  - Repo 0.1.0: 159.3, 154.5, 145.7, 146.7, 146.8;
  - Repo 0.1.1: 153.7, 156.4, 142.7, 152.9, 148.4.
- r1:
  - UsedBy: 76.4, 87.2, 90.7, 84.5, 87.1;
  - 1001: 209.2, 217.4, 207.3, 107.0, 207.1;
  - RunsOn: 90.9, 100.9, 97.6, 98.0, 99.1;
  - Prompts: 76.2, 81.0, 77.1, 75.8, 70.2;
  - Account: 17.7, 22.4, 24.7, 23.4, 24.8;
  - Repo 0.1.0: 150.5, 137.7, 141.7, 149.1, 143.8;
  - Repo 0.1.1: 149.9, 143.8, 138.2, 136.7, 143.1.
- base:
  - UsedBy: 228.5, 200.4, 197.1, 218.5, 200.8;
  - 1001: 306.7, 260.9, 244.9, 252.3, 235.4;
  - RunsOn: 192.2, 181.0, 184.2, 186.9, 197.6;
  - Prompts: 85.5, 84.4, 73.6, 77.0, 82.9;
  - Account: 17.8, 18.8, 49.3, 33.6, 29.8;
  - Repo 0.1.0: 212.8, 191.3, 197.7, 183.1, 186.3;
  - Repo 0.1.1: 173.2, 169.8, 162.1, 162.8, 158.8.

### Closure table

`R` = `mise exec -- scripts/postgres/with-test-postgres.sh -- cargo nextest run --locked`.
`UIJ` = `mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 pnpm --dir crates/wyrd/wyrd-server/wyrd-ui test`.

| Finding | Test | What the assertion observes | Selector | Result |
|---|---|---|---|---|
| FIND-1 bounded root, UI | UIJ "Relationships pages a Prompt with 1001 referring Agents: a bounded root, one related read per page and every Agent reached once" | <ul><li>The full `by-ref` read carries 1001 `inbound_refs`; the `omit_inbound` read carries 0.</li><li>In the browser, every page issues exactly one `wide-prompt` root `by-ref`, with `omit_inbound=true`, and exactly one Relationships `cards.related` read whose cursor is the URL's `inbound` value.</li><li>There are 21 pages: 20 of 50 rows, then 1 row.</li><li>The per-page HTTP budget is the same on all 21 pages.</li><li>1001 rows are reached, every Agent exactly once, with no `WYRD_` error row.</li></ul> | `UIJ src/lib/ui-pages.integration.test.ts -t 'Relationships pages a Prompt with 1001 referring Agents'` | pass |
| FIND-1 server contract | `pg_card_declaration_route::by_ref_read_omits_inbound_edges_on_request` | <ul><li>The default read carries the Agent inbound edge.</li><li>`omit_inbound=true` leaves `inbound` and `inbound_refs` empty, with the same metadata, spec and status.</li><li>The Agent keeps its outbound edge.</li><li>`uid` of the Prompt gives 200; the Agent's UID gives `WYRD_REGISTRY_404_CARD_NOT_FOUND`.</li><li>`DELETE ...&omit_inbound=true` gives `WYRD_SPEC_400_VALIDATION`.</li></ul> | `R -p wyrd-server --test integration --run-ignored=all -E 'test(=pg_card_declaration_route::by_ref_read_omits_inbound_edges_on_request)'` | pass |
| FIND-1 MCP contract | MCP `github::pg_tests::an_agent_reads_the_selected_repository_policy`, now extended | <ul><li>`cards.get` of the bound Verifier carries 1 inbound ref, and 0 with `omit_inbound: true`, with the same spec.</li><li>`{kind, card_uid, omit_inbound}` is refused with `WYRD_SPEC_400_VALIDATION`.</li><li>The FIND-5 assertions are unchanged.</li></ul> | `R -p wyrd-mcp --test mcp -P journey --run-ignored=all -E 'test(=github::pg_tests::an_agent_reads_the_selected_repository_policy)'` | pass |
| FIND-1 loaders | `ui-library.test.ts` "exact card detail preserves relationships files and action outcomes" | <ul><li>Relationships sends `cards.get_by_ref` with `omit_inbound: true`, then one `cards.related` inbound read with the URL cursor.</li><li>At 50 rows there is no Next page; at 50 rows plus a cursor, Next emits `related.more` with that cursor, which the catalog validates.</li><li>Other loaders' root pins carry `omit_inbound: true`.</li></ul> | `mise run ui:check` | pass |
| FIND-1 retained SQL bounds | wyrd-sql `related_cards_page_every_relation_in_one_statement_each`, `related_cards_bound_pages_of_zero_one_fifty_and_fifty_one`, `lookup_reads_refs_and_uids_in_one_statement` | unchanged from r1 | `R -p wyrd-sql --lib -E 'test(/queries::cards::lookup::pg_tests::(lookup_reads_refs_and_uids_in_one_statement\|related_cards_)/)'` | pass (3) |
| FIND-6 overlap | `ui-pages.test.ts` "a Card page starts its overview reads once the Card is readable, while the header still lists versions" | <ul><li>With `cards.list` held by a deferred executor, both `cards.related` reads (UsedBy and Relationships) have started; the load then completes once the listing is released.</li><li>A denied root and an absent 9.9.9 root each start only `cards.get_by_ref`, list no versions, and return no panels.</li><li>No wall-clock threshold is used.</li></ul> | `mise run ui:check` | pass |
| FIND-6 pins kept | `ui-pages.test.ts` "a Card page reads its Card once and lists its versions once ..." and "an exact Verifier Card page ..."; UIJ "Used by pages a Prompt with 51 Agents", "an exact Verifier Card page draws its declared graph and where it runs", "authenticated card browsing and prompt comparison" | <ul><li>One root read and one version listing per page.</li><li>Denied gives one request.</li><li>UsedBy, RunsOn: one related read per page, carrying the cursor.</li></ul> | `mise run ui:check`; `UIJ src/lib/ui-pages.integration.test.ts -t '...'` | pass |
| FIND-4 Repository policy latency | scratch harness above, GitHub mock journey setup | the HTTP counts, waves, bytes and medians on base, r1 and r2, recorded above | scratch run, removed | recorded |
| FIND-7 Python gates | `mise run py:lints`, `mise run py:typecheck` on `259525da1`; the r2 tail changes no Python | the exit codes | as named | 0 / 0 |
| FIND-3, FIND-5 | the r1 selectors, unchanged | the r1 assertions, intact | the r1 rows; Rust, Python and TS principal-roles and repository-declaration journeys; UIJ ui-library "card and prompt components ...", "an exact Verifier definition ...", "Repository Cards join GitHub access ..." | pass |
| FIND-2, UNOWNED-11, Verify label | n/a | n/a | n/a | UIPERF-VERIFY, per the 2026-11-26 ruling |

Checks run on the final tree, each passing:
- `mise run fmt`;
- `mise run lints`;
- `mise run ts:format:check`;
- `mise run ts:lints`;
- `mise run ts:typecheck`;
- `mise run ui:check`;
- `mise run codegen:check`;
- `git diff --check`.

## Review r3 remediation

Requirement: `review/uiperf-unowned-r3/UIPERF-UNOWNED-R3-finish-shared-bounded-root.md`.
The maintainer approved the root-cause fix for FIND-1. FIND-4, FIND-6 and
FIND-7 are closed.

### Surface changes

- Every Card get (HTTP `by-ref`, `by-uid`, MCP `cards.get`, SDK `get`, the
  hosted evidence caller) returns the Card with outbound relationships only.
  `Relationships.inbound`, `inbound_refs`, `inbound_relationships` and
  `omit_inbound` are deleted, with the UI contract field, its Model/Data
  exception and the raw `/v1` branch in the Node host. Referencing Cards are
  paged by `cards.related` with `direction: inbound`. `cards.lookup` previews
  and the delete-time inbound check are unchanged.
- Data detail pages read their baseline Verifiers through every
  `cards.related` page (inbound, kinds `[Verifier]`). They run the drift read
  once per 50 UIDs and keep the newest 30 raw rows before decoding. Any refused
  page refuses the section. Model pages keep one drift read on the subject UID.
- Maintainer ruling (option A): `SELECT_BY_REF` filters
  `status NOT IN ('deleted', 'failed', 'expired')`. This is the
  `cards_identity_unique` predicate. It covers `get_card_by_ref` and
  `find_card_by_ref`, including the declaration's `resolve_existing`. A failed
  or expired Card reads as 404 by reference, stays readable by UID, and does
  not block a redeclare. `space` was dropped by `20261024000000`, so the index
  is `(data_tenant_id, kind, name, version)`.

### EXPLAIN facts (20,000 Data Cards, ANALYZE)

- `by-ref`: one Index Scan on `cards_identity_unique`, with 1 row and no Seq
  Scan. Before option A, the `status != 'deleted'` predicate could not use the
  partial index: it ran a Seq Scan, or `idx_cards_kind` when the kind was small.
- `by-uid`: `cards_pkey` or `cards_tenant_uid_unique`, with 1 row.
- Data related page and continuation (120 Verifiers among 1121 edges, limit
  50): `cards_identity_unique`, `card_relationships_target_idx` and
  `idx_cards_kind`, with 51 rows and no Seq Scan. The plan aggregates all of
  the root's edges and then takes the top 51 by sort. This is the approved
  `related` design: one statement per page. Its cost grows with the root's
  edge count, not with the page.

### Before and after

The same scratch harness as r2 was run on `a71d0e441`, after rebuilding the SDK,
the testing SDK, the server and `wyrd-ai-ui`. Each figure is a median of 5 runs.

Card statements, as the handler-span capture records them:
- `by-ref` and `by-UID` each capture 6 statements: 5 Card data SELECTs (the
  row, its manifest, its bindings, its drift baseline and its Repository
  status) and the transaction's `COMMIT`. The capture records no `BEGIN`.
  There is no inbound SELECT. The 5 data SELECTs match the r2 `omit_inbound`
  read.
- `pg_card_declaration_route::card_read_statements_do_not_grow_with_referencing_cards`
  pins (6 statements, 5 data SELECTs) for each route separately, at 1 and at
  1001 referencing Agents. It also pins equal statement lists across the two
  sizes (r4 remediation).

| Page | HTTP r2 / r3 | Waves r2 / r3 | Root `by-ref` bytes r2 / r3 | Median r2 / r3 |
|---|---|---|---|---|
| Prompt, UsedBy (50 Agents) | 7 / 7 | 4 / 4 | 558 / 558 | 73.5 / 61.3 ms |
| Prompt with 1001 Agents | 7 / 7 | 4 / 4 | 556 / 556 (base 178,762) | 172.4 / 156.0 ms |
| Verifier, RunsOn (50 Services) | 7 / 7 | 4 / 4 | 647 / 647 | 78.6 / 67.4 ms |
| Agent, Prompts (1 Prompt) | 7 / 7 | 4 / 4 | 762 / 762 | 66.9 / 52.5 ms |
| Account Settings | 5 / 5 | 2 / 2 | n/a | 23.3 / 16.3 ms |

The bytes and counts now hold for every caller, not only for the UI. A Data
page with N baseline Verifiers costs ceil(N/50) related reads and ceil(N/50)
drift reads. Both are paged, and neither is a per-row read.

### Closure table

`R`, `UIJ` as in r2.

| Finding | Test | What the assertion observes | Selector | Result |
|---|---|---|---|---|
| FIND-1 server statements | `pg_card_declaration_route::card_read_statements_do_not_grow_with_referencing_cards` | <ul><li>Each route, kept apart, captures exactly 6 statements, 5 of them Card data SELECTs, at 1 and at 1001 referencing Agents. An empty capture or an extra read fails.</li><li>The captured statement lists for the `by-ref` and `by-uid` reads are equal at 1 and 1001 referencing Agents.</li><li>No statement reads `card_relationships` by `target_uid`.</li><li>The Card is equal at both sizes, with no `inbound` or `inbound_refs` key.</li></ul> | `R -p wyrd-server --test integration --run-ignored=all -E 'test(=pg_card_declaration_route::card_read_statements_do_not_grow_with_referencing_cards)'` | pass |
| FIND-1 EXPLAIN | wyrd-sql `card_read_and_verifier_pages_probe_their_indexes` | the index facts above, with the row counts and no Seq Scan on `cards` or `card_relationships` | `R -p wyrd-sql --lib -E 'test(=queries::cards::lookup::pg_tests::card_read_and_verifier_pages_probe_their_indexes)'` | pass |
| Option A live row | wyrd-sql `card_read_by_reference_resolves_only_the_live_row` | <ul><li>A failed row and a live row at one identity resolve to the live UID.</li><li>An expired row is 404 by reference and readable by UID.</li></ul> | `R -p wyrd-sql --lib -E 'test(=queries::cards::lookup::pg_tests::card_read_by_reference_resolves_only_the_live_row)'` | pass |
| Option A redeclare | the `pg_card_declaration_route::` suite and the Rust `authoring::multi_component_service_verifies_each_subject` and `authoring::declarations_match_files_and_keep_refusals` journeys, through `resolve_existing` | the declaration outcomes and replays | `R -p wyrd-server --test integration --run-ignored=all -E 'test(/^pg_card_declaration_route::/)'`; `R -p wyrd-ai --test integration -P journey --run-ignored=all -E 'test(=authoring::...)'` | 46 of 47 pass; 2 of 2 pass (see the note on the reconciler) |
| FIND-1 Data loader | `ui-pages.test.ts` "a Data page reads drift from every baseline Verifier page and keeps the newest results before decoding" | <ul><li>For 1020 Verifiers there are 21 related pages, in the cursor order.</li><li>There are 21 drift reads, with 50 or 20 binds each, and no other request.</li><li>The 30 newest rows decode to 60 windows, the first 40 from the last page.</li><li>A refused page 3 gives `denied` after 4 related reads.</li></ul> | `mise run ui:check` | pass |
| FIND-1 UI journey | UIJ "Relationships pages a Prompt with 1001 referring Agents" | <ul><li>The plain `by-ref` read has no `inbound*` key and is under 4096 bytes.</li><li>The one root has no query flag, and the per-page budget is 4 card reads on all 21 pages.</li></ul> | `UIJ src/lib/ui-pages.integration.test.ts -t 'Relationships pages a Prompt with 1001 referring Agents'` | pass |
| FIND-1 SDK journeys | Rust, Python and TS principal-roles "the card lookup returns only live readable cards" | the Prompt get lists no relationships; the Agent get's `outbound_refs` names `support-reply` | the three principal-roles selectors | pass |
| FIND-1 MCP journeys | `github::pg_tests::an_agent_reads_the_selected_repository_policy`, `verification::pg_tests::agent_discovers_service_and_component_cards` | `cards.get` has no `inbound*` keys; `cards.related` inbound returns exactly the referencing root | `R -p wyrd-mcp --test mcp -P journey --run-ignored=all -E '...'` | pass |
| FIND-4, FIND-6, FIND-7 | n/a | closed | n/a | closed |

`card_reconciler_recovers_after_storage_retry` fails on this tree, and on
every run of it in this task, with `WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE`
on the late upload completion. The trace shows why. The reconciler's
activation already wrote the inventory row. The late completion then stages
the same logical batch id, Scribe refuses it as a held id ("Scribe refused a
batch whose id another batch already holds"), and the outbox treats that
refusal as terminal. The failing path is in the storage inventory and Scribe
outbox owners, and this diff touches neither.

Checks on the final tree, each passing:
- `mise run fmt` and `mise run lints`;
- `mise run ts:format:check`, `mise run ts:lints` and `mise run ts:typecheck`;
- `mise run ui:check`;
- `mise run codegen:check`;
- `mise run py:lints` and `mise run py:typecheck`;
- `git diff --check`.

## Review r3 follow-up: keyset related pages and intake attribution

Maintainer rulings of 2026-11-26 ("inbound related pages" and "storage intake
attribution" in `implementation-plan.md`). The rulings supersede the r3
related-plan note and the r3 reconciler note above.

### Surface changes

- Migration `20261126070000_card_relationship_source_identity.sql` adds
  `source_kind`, `source_name` and `source_version` to
  `wyrd.card_relationships`, backfills them from `wyrd.cards`, and sets them
  NOT NULL.
  - It adds `card_relationships_inbound_page` on (tenant, target, source kind,
    name, version, UID).
  - It drops `card_relationships_target_idx`, because the new index has the
    same leading columns and serves every read the old one served, including
    the delete-time inbound check.
- `persist_outbound_relationships` reads the source identity from the source
  row in its one INSERT. A missing source fails NOT NULL instead of writing an
  edge silently.
- `related_cards` reads edges in the related Card's stored (kind, name,
  version, UID) order, one keyset range with LIMIT 51, with `kinds` and the
  cursor inside the range.
  - Inbound pages use `card_relationships_inbound_page`; outbound pages use
    `card_relationships_identity_unique`.
  - DISTINCT is removed, because an edge names one source and target pair at
    most once. The `cards.lookup` inbound previews read the same index in the
    same order.
  - The `related_cards_page_every_relation_in_one_statement_each` seed no
    longer inserts a duplicate edge with a fabricated `target_kind`, a state
    the writer cannot produce.
- Both completion paths record a Card file's intake row under the Card's
  creation attribution: the declaring user who started its uploads. These are
  `verify_card_manifests` (activation and reconciler) and the completion route
  (`card_upload_creator`, one Card read by UID). The two writes are then the
  same row, and Scribe absorbs the second as a replay. Scribe's conflict rules
  are unchanged.
  - File uploads have one completion path and keep the caller's attribution.
- `wyrd-design.md` (Related Cards) and `bifrost-design.md` (storage objects)
  record both rulings.

### Before and after

| Read | r3 | Now |
|---|---|---|
| Data Verifier page, 1,121 edges | Hash Join over an Aggregate of all 1,121 edges, top-N sort to 51 | one `card_relationships_inbound_page` range, 51 edges read, no Sort |
| Data Verifier page, 10,000 edges | every edge, by the same plan shape (derived, not run) | 51 edges read, no Sort |
| Continuation page (after `-0049`), both sizes | as above | 51 edges read, no Sort |
| Statements per related page | 1 | 1 (`related_cards_bound_pages_of_zero_one_fifty_and_fifty_one`) |
| Late upload completion after activation | 503 `WYRD_VALA_503_BIFROST_WRITER_UNAVAILABLE` | 200; one intake row, attributed to the declarer |

Page timings on `da1b9fd9e`, measured with the same harness. The figures are
the median of 5 runs, given as r3 / now:

| Page | HTTP | Waves | Median |
|---|---|---|---|
| Prompt, UsedBy (50 Agents) | 7 / 7 | 4 / 4 | 61.3 / 61.2 ms |
| Prompt with 1001 Agents | 7 / 7 | 4 / 4 | 156.0 / 158.2 ms |
| Verifier, RunsOn (50 Services) | 7 / 7 | 4 / 4 | 67.4 / 67.2 ms |
| Agent, Prompts (1 Prompt) | 7 / 7 | 4 / 4 | 52.5 / 55.0 ms |
| Account Settings | 5 / 5 | 2 / 2 | 16.3 / 16.5 ms |

The page medians are flat within run noise. At these fan-ins, a related page
was not the slow part of the page. The change bounds each page's cost as the
fan-in grows, as the EXPLAIN rows show.

### Closure table

| Item | Test | What the assertion observes | Selector | Result |
|---|---|---|---|---|
| Keyset related page, EXPLAIN | wyrd-sql `card_read_and_verifier_pages_probe_their_indexes` | <ul><li>Data `orders` has 1,121 edges and `events` has 10,000.</li><li>On the first and continuation Verifier pages of each, the `card_relationships` node is one `card_relationships_inbound_page` scan with 51 Actual Rows.</li><li>No Sort or Incremental Sort node, no Seq Scan, and 51 plan rows.</li><li>The by-ref and by-UID assertions are unchanged.</li></ul> | `R -p wyrd-sql --lib -E 'test(=queries::cards::lookup::pg_tests::card_read_and_verifier_pages_probe_their_indexes)'` | pass |
| Related page statements and order | `related_cards_page_every_relation_in_one_statement_each`, `related_cards_bound_pages_of_zero_one_fifty_and_fifty_one` | one statement per page, at page sizes of 0, 1, 50, 51 and 1,001 rows; every source once in order | `R -p wyrd-sql --lib -E 'test(/queries::cards::lookup::pg_tests::related_cards_/)'` | pass |
| Writer and backfill | wyrd-sql `pg_cards_declare::` integration | the edges the writer persists, with relationship locks and isolation | `R -p wyrd-sql --test integration -E 'test(/^pg_cards_declare::/)'` | pass (14) |
| Intake attribution | `pg_card_declaration_route::card_reconciler_recovers_after_storage_retry`, extended | <ul><li>The late completion after activation returns 200.</li><li>`bifrost.storage.objects` holds exactly one row for the intake, with `sub_principal_id` and `act_principal_id` equal to the declaring user.</li></ul> | `R -p wyrd-server --test integration --run-ignored=all -E 'test(=pg_card_declaration_route::card_reconciler_recovers_after_storage_retry)'` | pass |
| Card routes, unchanged behavior | the `pg_card_declaration_route::` suite | as before | `R -p wyrd-server --test integration --run-ignored=all -E 'test(/^pg_card_declaration_route::/)'` | pass (47 of 47) |
| Journeys over related | Rust principal-roles and authoring; MCP github and verification; UIJ card browsing, Used by 51, Relationships 1001, Verifier page, Model and Data pages | as in r3 | the r3 selectors | pass |

Checks run on the final tree, each exiting 0:
- `mise run fmt` and `mise run lints`;
- `mise run codegen:check`;
- `mise run check:tenant-isolation`;
- `git diff --check`.
