# Card inbound reads

## Findings

At `bc8c0d1a9`, an exact Card read hydrates reverse relationships without a limit. No production consumer requires that collection embedded in the Card. The r1/r2 records are present; the named r3 directory is absent from this checkout.

| Consumer | Current use | Required read |
|---|---|---|
| SQL `queries/cards/relationships.rs::inbound_relationships`; server `components/cards/service.rs` | UID, exact-ref and latest reads fetch all incoming edges; `hydrate_card` fills both envelope fields | Nothing embedded. Remove all three hydration calls. |
| HTTP by-ref/by-UID, MCP `GetCardArgs.read`, hosted `CardsGet` | Return the shared Card representation | Nothing embedded; reverse navigation uses `cards.related`. |
| Hosted `verification/hosted/evidence.rs` | Loads Cards for UID and files | Nothing inbound. |
| `wyrd-client` get/get_response; Rust SDK; Python `src/state/mod.rs` relationships getter; TypeScript `wyrd/src/index.ts` get | Return, serialize or project the envelope | Nothing embedded. Remove the envelope fields from their shared contract. |
| Client `cards/pull/graph.rs` and `bundle.rs` | Graph traversal follows outbound refs; bundle serializes relationships | Nothing inbound; graph closure does not depend on it. |
| CLI `card.rs` get/read_envelope/dispatch_get | Prints the Card as text, JSON or YAML | Nothing embedded. |
| UI `src/lib/subject-host.ts`, Model | Seeds Verifier names; drift already filters by Model subject UID | Nothing inbound; existing batched `nameVerifiers` resolves missing names. |
| Same file, Data | Scans inbound Verifier refs to find baseline readers and names | Every reader, obtained through bounded pages; never just the first page. |
| UI `packages/ui/src/lib/cards.ts::loadRelationshipList`; `RelationshipList.svelte` | Already renders inbound related pages and their next cursor | One bounded page. |
| UI `verifier.ts::loadRunsOn` | Already pages inbound Agent/Service Cards with specs | One bounded page. |
| UI `cards.ts::loadUsedBy` | Pages Agents; displays each lookup item's bounded Service preview and `moreServices` | Preserve lookup-item `inbound_refs` and `more_inbound`. |
| `cards.lookup` and `cards.related`, all SDK projections | Separate `registry/lookup.rs::CardLookupItem`, not envelope `Relationships` | Keep `include_inbound`, `MAX_LOOKUP_INBOUND=50`, `more_inbound`. SQL selects at most 51 distinct visible sources, response retains 50. Related pages already carry cursors. |
| MCP journeys, Python bundle/UI fixtures, generated TS types | Assert or describe the old envelope | Update assertions/fixtures/types; these are not functional dependencies. Preserve principal-role tests of lookup previews. |
| Service declaration docs, MCP reference/guide | Describe embedded reverse navigation or omission | Document related paging instead. |
| SQL `queries/cards/delete.rs` | Counts incoming edges to prevent invalid deletion | Keep unchanged: integrity enforcement, not Card hydration. |

## Proposal

Return the Card's own representation, including outbound relationships, from every get. Remove `Relationships.inbound` and `Relationships.inbound_refs`; do not retain empty fields or add an omission switch. Reverse references belong to the existing paged collection. No new table, count, cache, field or migration is needed; nothing has shipped.

This follows established API practice: GitHub REST separates “Get a repository” (`GET /repos/{owner}/{repo}`) from “List forks” (`GET /repos/{owner}/{repo}/forks`, `per_page`/`page`). Stripe separates “Retrieve a customer” (`GET /v1/customers/{id}`) from “List subscriptions” (`GET /v1/subscriptions?customer={id}`, `limit`/`starting_after`/`has_more`). These are textual API citations, not a claim that all APIs prohibit embedded expansions.

For Model, retain `readDrift(context, range, {column:'subject_card_uid', uids:[modelUid]})` and batched naming. For Data, replace the envelope scan with:

```text
POST /v1/cards/related
{card_ref:{kind:"Data",name:<name>,version:<version>,uid:<uid>},
 direction:"inbound",kinds:["Verifier"],include_spec:false,
 include_inbound:false,cursor:null}
```

Follow every `next_cursor`, without the UI's 1000-item lookup ceiling. Each page supplies at most 50 Verifier UIDs and their names. For each page, reuse `overview.ts::readDrift` with `column:'verifier_card_uid'` and that page's UIDs. Its bounded read is:

```sql
SELECT r.result_id, r.verifier_card_uid, r.workload_card_uid,
       r.binding_id, r.ended_at, r.window_start, r.window_end,
       to_json(o.output) AS output
FROM bifrost.verification.results r
JOIN bifrost.verification.execution_outputs o ON o.result_id = r.result_id
WHERE r.ended_at >= $1::timestamptz AND r.ended_at < $2::timestamptz
  AND o.ended_at >= $1::timestamptz AND o.ended_at < $2::timestamptz
  AND r.verifier_card_uid IN (<at most 50 bound UIDs>)
  AND to_json(o.output) LIKE '%"drift":%'
ORDER BY r.ended_at DESC
LIMIT 30
```

Merge the newest 30 raw output rows across all pages, then decode reports. A row can produce several reports: merging 30 decoded reports would change behavior. Equal timestamps retain the existing unspecified tie ordering. Page-local top 30 contains every candidate needed for the global top 30. Hold one relationship page and 30 winning rows; perform no per-Verifier gets or naming reads. Verifiers 51 and 1001 remain eligible. Any failed page/query refuses the section rather than presenting partial evidence.

Model/Data reads therefore remain bounded per request, although discovering every Data baseline reader requires work proportional to the number of pages. Bifrost results carry subject and Verifier UIDs, but neither results, execution outputs nor DriftReport carries a baseline Data UID. `cards.list` cannot filter arbitrary `spec.baseline_ref`. Existing related paging is sufficient and preserves today's selection of all inbound Verifiers; adding a baseline column is unnecessary.

## Delete and update

- Delete `omit_inbound` from HTTP `CardRefQuery`/OpenAPI parameters, MCP `GetCardArgs`/validation/tool prose, service boolean arguments, and the hosted evidence caller's argument. Delete the unbounded SQL helper and its re-export, hydration parameter/assignments, and canonical envelope constructor fields.
- Delete UI `packages/ui/src/lib/contract.ts` omission field/comment and `cards.ts::readCard` Model/Data exception/conditional flag. Replace `node.ts`'s raw by-ref HTTP omission branch/manual JSON unwrap with `(await cards()).get(request.card_ref)`. Keep its GET/refusal helpers: other operations still use them.
- Replace omission/default-full assertions in UI library/pages/integration tests and MCP `verification.rs::navigate`/`github.rs` with the common get contract and related navigation. Update bundle fixtures and the inbound-specific content-hash test. Keep lookup preview assertions.
- Change owners `wyrd-spec/src/envelope.rs::Relationships` and `architecture/wyrd-design.md` relationship envelope/“Related Cards” sections, including the current full-inbound/omit contract. Update `docs/src/content/docs/reference/mcp-tools.md`, `build-and-verify/declare/define-a-service.md`, and `mcp/guide.rs`. Regenerate TS `card-types.ts`, OpenAPI/MCP schema outputs and `docs/public/llms-full.txt` through their generators; check SDK projections and authored Python stubs. Do not remove lookup-item fields or its `include_inbound` option.

## Tests

- At the shared server/Postgres owner, capture production Card-read statements for the same Prompt with 1 and 1001 incoming Agents. Assert equal statement counts and no inbound-edge SELECT; the current source predicts five Card data statements after deletion, excluding tenant setup/auth/audit. Assert identical Card payloads when own spec/status are fixed. These are proposed assertions, not executed measurements.
- Reuse the SQL lookup capture seam for tenant-bound `EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)` of the retained Card identity read and Data's related read, first and continuation pages with the Verifier filter. Check target-index access and bounded page output. Explain the actual Bifrost batch query for 1 and 50 UIDs through its query engine, checking time predicates, join and limit; PostgreSQL cannot explain Bifrost SQL.
- At the UI loader tier, cover more than 1000 baseline readers, newest results on late pages, multiple reports per raw row, batched request counts and a later-page refusal. Assert the global newest 30 raw rows survive before decoding. Keep existing Model subject filtering and batched naming coverage.
- Amend existing real-server Rust/Python/TypeScript/MCP/HTTP journeys for the changed get contract and cursor navigation, including visibility/tenant negatives. Exercise shared paging mechanics once at their SQL owner; do not duplicate statement-count tests per SDK. Run focused owning lanes and `codegen:check`; no benchmarks or broad gate are needed for this proposal.
