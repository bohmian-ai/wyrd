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

