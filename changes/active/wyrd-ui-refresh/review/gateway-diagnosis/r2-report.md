| Finding | Disposition | Rule | Severity | Provenance | Remediation |
|---|---|---|---|---|---|
| F1: snapshot/pinned-catalog read-through | WITHDRAW | 1 | None for read-through | Snapshot: local main; catalog: branch | Preserve read-through and fill; address separate N1/N4 defects. |
| F2: ingress authentication/root/attribution SQL | REVISE | 1 | P2 | Local main | Retain cached key exchange; cache root graphs and Card attribution with notifications. |
| F3: authority reload inside ingress | WITHDRAW | 1 | None for read-through | Branch | Preserve listener-backed read-through; address N1/N5 separately. |
| F4: SQL call-linked monetary/usage ledger | KEEP, revised wording | 2 | P1 | Local main | Record usage/reservations/settlements in Bifrost; derive shared usage there. |
| F5: usage/catalog propagation | REVISE | 1; usage also 2 | P2 | Usage: local main; catalog: branch | Add change-driven propagation; retain background reconciliation; move usage source to Bifrost. |
| F6: existing price-version JSON rewrite | KEEP, narrowed | 3 | P2 | Local main | Insert immutable version payload once; update separate active metadata only. |
| F7: batch/file uncached SQL and provider response storage | REVISE | 1, 2 | P2 | Local main | Cache mapping/list reads, project metadata, store response data in Bifrost; resolve uncached mutation boundary explicitly. |
| N1a: concurrent key misses independently exchange | NEW | 1 | P2 | Local main | Single-flight by key hash plus selected root; recheck after joining. |
| N1b: concurrent authority misses independently load | NEW | 1 | P2 | Branch | Single-flight by tenant with revision/generation fencing. |
| N1c: concurrent tenants load same catalog revision independently | NEW | 1 | P2 | Branch | Single-flight immutable revision loads across tenants. |
| N2: exchanged-token cache has no invalidation listener | NEW | 1 | P2 | Cache: local main; separate current-authority protection: branch | Invalidate affected token/root entries on committed credential/scope changes. |
| N3: missing/stale shared usage returns 503 | NEW; reverses old non-violation 1 | 1 | P1 | Local main | Await a shared read-through usage load, fill, then retry admission. |
| N4: cold snapshot with remote managed secret returns 503 | NEW | 1 | P1 | Local main | Await shared credential preparation and complete the miss before serving. |
| N5: authority load superseded by notification returns unavailable | NEW | 1 | P2 | Branch | Retry/join a current load within the request deadline; preserve revision fences. |

# Wyrd Gateway PostgreSQL diagnosis — corrected review

## Scope and controlling rules

Read-only static reassessment at HEAD `281c695ba3c84c983592a6c7ea15face0aed42af`, branch `change/wyrd-ui-refresh`. Local main is `5436d19a20de8a9c8421453ae7faead46fcc2dbf`. Implementation bodies, SQL, callers and history were re-read; the rejected report was an inventory to challenge, not evidence to accept. Only this report was written. No tests, benchmarks, builds, migrations, network fetches or database operations were performed.

The maintainer's current rules override the earlier implementation-plan statements and any older authority suggesting cache-only refusal:

1. Warm calls use memory. Misses read through and populate the cache; committed changes propagate through a LISTEN/NOTIFY listener. Uncached per-call SQL, missing fills and missing listeners violate this rule. Concurrent identical misses should share work. A valid request must not fail merely because its cache entry is absent, stale or being prepared.
2. PostgreSQL stores metadata. Calls, attempts, costs, spend and usage belong in Bifrost, including data written by background workers.
3. Price versions are immutable append-only history. Historical valuation retains the price used for the actual execution.

A real storage/KMS failure, an invalid credential, an exhausted quota or a deadline expiry remains different from a healthy cold cache. Read-through cannot guarantee availability when the authoritative dependency fails. No remediation below proposes a cache-miss 503 or bypasses authorization or quota enforcement.

P1 means a clear valid-request failure or prohibited durable call-data destination. P2 means a narrower caching, propagation or immutable-storage defect. These are source-confirmed mechanisms, not measured production incidents or a measured failure to reach a 99% hit rate. Background polling is not itself per-call SQL; missing notification-driven cache currency is a separate issue.

Paths in citations are repository-relative. Prefixes:

| Prefix | Directory |
|---|---|
| G | `crates/wyrd/wyrd-server/src/components/gateway/` |
| H | `crates/wyrd/wyrd-server/src/components/auth/` |
| A | `crates/wyrd/wyrd-auth/src/` |
| Q | `crates/wyrd/wyrd-sql/src/queries/` |
| M | `crates/wyrd/wyrd-sql/migrations/` |
| E | `crates/wyrd/wyrd-gateway/src/` |
| U | `crates/wyrd/wyrd-server/wyrd-ui/` |

## Reassessment of F1–F7

### F1 — WITHDRAW: awaiting a snapshot or pinned revision on a miss is allowed

`G/snapshots.rs:263-281` returns a hit immediately and otherwise loads through. `G/snapshots.rs:301-311` joins a tenant's OnceCell load and installs the result; `:469-473` fills while the listener generation remains current. `G/snapshots.rs:479-511,529-537` handles notifications and listener resets. The transactional snapshot SELECT and pinned revision lookup at `G/service.rs:1189-1197` are allowed miss-time work. `G/catalog.rs:126-153` checks memory, reads a missing revision and fills its weak cache. Retained immutable revisions do not need invalidation for changing economic content; eviction when all strong holders disappear is legitimate cache eviction.

The old recommendation to return retryable unavailable instead of doing these reads is withdrawn in full. A read-through dependency's actual failure does not prove that read-through itself is defective. Snapshot loads are already coalesced per tenant. Concurrent cross-tenant catalog loads and remote-secret cold failures are separate N1c/N4 findings.

**Provenance:** snapshot read-through is on main (`f6fac677cd`, ancestry exit 0); catalog resolution is branch work (`1855c7b92f`, exit 1). No remediation is needed for ordinary successful read-through. Verify cold start, eviction and listener reconnect by allowing the miss lookup, asserting success and subsequent memory hits; do not assert zero SQL on the first call.

### F2 — REVISE: retain only uncached root and unrestricted attribution lookups

**Rule 1; P2; local main.** A bearer request selecting a root that needs resolution takes a tenant connection and calls the registry every time: `H/principal_extractor.rs:91-105`. The resolver reads the root and expanded descendants at `A/card_scope.rs:61-107`. An unrestricted caller supplying a subject UID also performs a registry lookup on each matching call: `G/invocation.rs:1138-1151,1168-1178`. Neither path checks or fills a process cache. Signed scope membership and already resolved internal attribution avoid this SQL and are not implicated.

**Withdrawn portion:** API-key token reuse is a genuine read-through cache: `G/api_keys.rs:148-158,182-208`. SQL issuance on its miss, including last-use and scheduling metadata, is not automatically a violation. `A/exchange_api_key.rs:169-175` and `A/issuance.rs:910-934` run inside that miss, not each warm call. Invalid keys may legitimately fail validation; repeated invalid credentials are not valid-client miss failures. Listener/coalescing shortcomings are N1a/N2.

**Cause and conventional remediation:** the root/attribution helpers access the registry directly instead of a shared cached metadata owner. Cache tenant-scoped Card existence/kind and resolved workload graphs; single-flight loads and fill before continuing. Invalidate on relevant Card status/relationship changes and retain principal-specific restrictions and signed ceilings outside any improperly shared authorization result. Reuse an existing registry notification owner where its coverage is sufficient.

**Verification:** SDK inference with the same root and unrestricted subject succeeds cold, then performs no registry SQL when warm. Change/delete the root or a descendant on a second connection and verify notification-driven refresh, tenant isolation, bounded traversal and correct denials. Main ancestry: `c826b252c4`, `c8febbd49c`, `98f091b4b4` all exit 0; main still contains the uncached helpers.

### F3 — WITHDRAW: listener-backed current-authority read-through is allowed

`A/authority.rs:576-611` checks memory, loads when absent/unusable and installs. `:630-645` reloads when a newly issued token names state newer than the cached snapshot. `:656-678` fills under generation/revision fencing. `H/state.rs:135-152` wires the authorization listener and background confirmation. This meets the cache-aside shape; replacing it with a memory-only authorization refusal would recreate the rejected behavior.

The two-second confirmation loop (`A/authority.rs:719-763`, interval at `:45`) runs independently of requests, not inside every call. It is supplementary reconciliation for an existing listener, not an uncached per-call query. No finding is retained merely because this worker reads SQL on a timer. N1b/N5 cover concrete remaining problems.

**Provenance:** introduced on branch: `8e33913edb`, `2936d9e4ca`, `cc40c8271b`, `48788a3fcf`, all ancestry exit 1. Verify successful cold authorization and notification-driven revocation while warm authorization remains memory-only.

### F4 — KEEP with revised wording: PostgreSQL persists call-derived usage and money

**Rule 2; P1; local main.** The worker writes request/token totals to `gateway_usage_windows`, running-call counts to `gateway_usage_concurrency`, and call-linked reservation/settlement JSON to `gateway_accounting_entries`: `Q/gateway_admission.rs:104-148`. The live worker passes these values and commits at `G/usage.rs:650-684`. Reservations explicitly contain call identity and reserved money; settlements contain actual/released cost: `G/ledger.rs:734-754,771-789`. SQL computes current spend from those entries at `Q/gateway_admission.rs:189-206`.

These are actual production writes, not an inference from dormant schemas. Background batching avoids a synchronous write per inference, but does not make analytical quantities metadata. A concurrency coordination fence can be metadata; the current stored running-call aggregate remains usage under the requested rule. This finding does not claim a separate SQL attempt/call accounting row is written for every attempt/call: current batch construction includes reservation entries (`G/usage.rs:555-562`), while call/attempt facts go to Bifrost.

**Cause and remediation:** shared enforcement's durable source is the SQL usage ledger. Stage usage, reservation and settlement events through Bifrost's recording boundary with stable identities; build shared usage/spend projections from that source and merge local unacknowledged contributions without double counting. Keep genuine control fences/metadata in PostgreSQL. Do not replace local admission with a synchronous analytical query on every call.

**Verification:** two-replica admissions, refresh, retry after uncertain commit, stream completion, unknown billed cost and shutdown drain. Assert usage/cost events land in Bifrost and Gateway SQL writes contain no request/token totals or call-linked monetary JSON. Main commits `c20c0eb6ae` and `36a3e8c665` have ancestry exit 0; both SQL query modules are byte-identical to main.

### F5 — REVISE: missing change-driven propagation, not a ban on background refresh

**Rule 1; P2. Usage also violates rule 2 through F4.** Shared usage is refreshed solely through due-time synchronization and a local wake: `G/usage.rs:262-273,722-730`. There is no remote-change listener in this owner. The active catalog adopts stored state at startup, refreshes on an interval and adopts another replica's revision after a fetch failure: `G/catalog.rs:158-186,234-257`. Successful fetches activate their own result. No catalog listener is wired in `G/owner.rs:185-202`; the snapshot listener at `G/snapshots.rs:529-537` only handles tenant configuration, not the platform catalog. Tenant pricing notifications do exist (`M/20261023000000_gateway_snapshot_notify.sql:31-37`).

**Cause and remediation:** replicas learn other replicas' changes through polling/fallback rather than committed-change invalidation. Add platform catalog commit notifications and a coalesced listener-driven reload of the mutable active revision/status. Keep scheduled external-source refresh: fetching updated source metadata in the background is legitimate. Immutable pinned revisions need no economic invalidation. After F4 moves usage to Bifrost, propagate publication/change signals to its shared usage cache; PostgreSQL may carry notification/control metadata, never the usage values. Reconciliation can remain a recovery supplement.

**Verification:** two replicas; publish a new catalog while the second replica's fetch interval is held, and verify activation without a source fetch or waiting for its timer. Verify reconnect catches missed changes. For usage, publish another replica's contribution and observe convergence without waiting for the polling interval. Usage is on main (`c20c0eb6ae`, exit 0); catalog is branch (`1855c7b92f`, exit 1). These are one propagation finding with two owners, not evidence that every background SQL read violates rule 1.

### F6 — KEEP, narrowly: old version JSON is mutable despite immutable economic content

**Rule 3; P2; local main.** Governance replacement checks immutable version content, retains omitted versions inactive, serializes all retained entries and upserts them: `G/service.rs:1323-1365`. `Q/gateway.rs:173-179` updates both `active` and `entry` on an existing version. Retirement therefore rewrites an existing serialized version's `active` field. Identical resends also execute an UPDATE. The immutable-content comparison protects model/version/currency/effective time/rates (`crates/wyrd-spec/src/gateway/policy.rs:357-362`), so this is not evidence of reachable public rate replacement or corrupted historical costs.

**Cause and remediation:** mutable eligibility is serialized into the immutable document and rewritten with it. Insert version content once, compare conflicts for equality, and update only the separate active metadata. Existing read projection already overwrites serialized eligibility with the authoritative active column (`G/service.rs:1396-1401`; snapshot projection `Q/gateway.rs:204-208`). Enforce content immutability at the storage owner too.

**Verification:** save, identical resend, retirement/reactivation, changed-rate/time rejection and append of a distinct version. Assert the existing payload remains byte-for-byte unchanged and a call spanning replacement keeps its recorded price/cost. Main introduction `a45b0e543d`, exit 0; query module unchanged from main. Price economics and historical cost pinning remain confirmed non-violations below.

### F7 — REVISE and split: uncached batch metadata operations; unprojected response data

**Rules 1/2; P2; local main.** Batch/file row reads always open SQL transactions (`G/batches.rs:905-931`); list also reads SQL per request (`:649-660`). Upload, create claim, delete and each successful batch retrieve/cancel perform writes (`:378-382,513-525,793-797,834-836,947-951`). These are not cache misses. Successful create and refresh hand the complete provider object to storage (`:571-578,834-836`), and SQL assigns it to `gateway_batches.batch` (`Q/gateway.rs:609-614`). Output/error-file routing later extracts fields from that stored object (`G/batches.rs:734-745`).

Identifiers, routing mappings and idempotency fences are legitimate metadata under rule 2. Storing the complete provider JSON without projection also persists any returned analytical fields or arbitrary content; the code has no metadata-only filter. This proves unrestricted persistence, not that every provider response contains cost/usage fields. Distinguish this lower-volume batch surface from ordinary inference; the old blanket P1 serving-latency classification was overstated.

**Conventional remediation:** cache row and list metadata reads with tenant-scoped keys, read-through fill, single-flight and committed invalidations. Project only routing/identity/control fields into PostgreSQL; place response/status analytics in Bifrost. Remove the full-object write from every successful retrieve/cancel. Creation/deletion and durable idempotency claims are real mutations, not read-cache misses: caching cannot eliminate their SQL. To satisfy rule 1 literally across this surface, move mutation processing behind a durable command/worker boundary, with the serving operation joining its result and metadata projection; preserve at-most-once claims and ambiguous-dispatch recovery. This is a required control-flow design decision, not a recommendation to silently fire-and-forget the existing claim or return cache-miss errors. If synchronous metadata mutations are intentionally retained, the maintainer must explicitly narrow the rule for that boundary; this report grants no such exception.

**Verification:** cold/warm mapping reads and list pagination, cross-replica create/delete invalidations, provider responses containing request-count/usage fields, duplicate creates, pending claims, cancellation and ambiguous provider 5xx. Assert one provider creation, no unprojected response JSON in PostgreSQL and no uncached SQL in the serving path after the chosen mutation design. Main introduction `a45b0e543d`, ancestry exit 0; main has the same insert/claim/record paths.

## New findings exposed by the corrected framing

### N1 — Duplicate concurrent cache loads

**Rule 1; P2 each.** These are amplification defects in otherwise valid cache-aside paths, not proof that all miss-time SQL is wrong.

- **N1a — local main:** `G/api_keys.rs:148-158` reads under a short lock, drops it, exchanges independently, then inserts. Simultaneous requests for the same key/root each execute transactional issuance and its metadata writes. Main has the same sequence at lines 150-157; `c7df0f4efc` and `7f64a7138a` are ancestors of main (exit 0).
- **N1b — branch:** `A/authority.rs:581-610` has no in-flight load map/OnceCell; every concurrent cold/invalidated tenant request loads the full authority. Predates reloads at `:637-638` likewise bypass coalescing. `8e33913edb` and subsequent fencing commits are not ancestors of main (exit 1).
- **N1c — branch:** `G/catalog.rs:126-152` drops the state lock before SQL and only inserts after parsing. The tenant snapshot's single-flight key is tenant, not revision, so different cold tenants pinning the same non-active revision load it independently. `1855c7b92f` has ancestry exit 1.

**Cause and remediation:** no shared in-flight future at the actual cache key. Add bounded single-flight at key/root, tenant and immutable revision respectively, with a second cache check after joining. Share successful loaded data, then perform each request's own authorization/audit. Retain cancellation cleanup and authority generation fencing. `G/snapshots.rs:301-311` already demonstrates a working per-tenant shared-load mechanism; do not replace it.

**Verification:** hold the first database read/exchange open, send concurrent identical misses, release it, and assert one logical load and successful responses. For N1c use distinct tenants with the same pin. Include leader cancellation, failure followed by recovery, and notification during load. A tenant async mutex alone serializes requests but must recheck cache state to avoid sequential duplicate loads.

### N2 — Exchanged-token cache is TTL-only, not listener-invalidated

**Rule 1; P2. Cache behavior is on local main.** `GatewayApiKeys` holds only its token LRU (`G/api_keys.rs:53-71`). `get` removes entries only at expiry; `insert` replaces them (`:182-208`). No invalidation method or listener is connected to this owner (`G/owner.rs:157-159,185-202`). The 60-second lifetime is a bound, not change propagation. A slow successful exchange whose entire reuse window elapsed is deliberately not cached (`G/api_keys.rs:153-158`), also allowing repeated expensive loads when exchanges consistently exceed that window.

**Qualification:** branch current-authority authorization runs even after a token-cache hit (`G/api_keys.rs:123-126`). The separate authority listener (`H/state.rs:135-146`) can deny revoked keys/accounts promptly. Therefore this is not an established 60-second revocation bypass. It remains a cache with no notification-driven eviction/reissuance, including stale minted scope/ceiling/root context that may need refreshing after a change. Do not remove or weaken current-authority checking.

**Remediation:** connect committed credential and relevant selected-root/scope changes to eviction or generation invalidation of affected token entries. In-flight exchange results must be fenced against those changes; subsequent callers read through, coalesce, then fill. Preserve token expiry and original reuse deadline as backstops. An actually expired minted token must be reissued, not installed as usable to force a fill.

**Verification:** warm key/root entry, commit a relevant credential/ceiling/root change, wait for listener delivery, then confirm a fresh exchange occurs and later requests hit memory. Race change delivery with exchange completion. Verify revocation denial and no cross-tenant/key/root reuse. Provenance: `c7df0f4efc`, `7f64a7138a` exit 0; separate branch authority comes from `8e33913edb`, exit 1.

### N3 — First quota-covered call fails solely because shared usage is absent

**Rule 1; P1; local main.** `G/ledger.rs:527-534` skips shared usage for uncovered work but calls `GatewayUsage::admit` for covered work. `G/usage.rs:363-370` finds missing or stale shared state, wakes the worker and immediately returns `ServiceUnavailable`. PostgreSQL/Bifrost need not be down, and the quota need not be exhausted. The worker subsequently synchronizes and fills (`:650-690,722-730`), but the valid first caller already failed. This directly reverses previous non-violation 1.

**Cause and remediation:** the admission API is synchronous and has no read-through preparation step. Before local atomic admission, asynchronously ensure a usable shared view through one tenant-scoped load that concurrent callers join; fill it and retry the memory admission. After F4, that source is Bifrost's usage projection. Preserve local reservations, quota limits and pending-capacity safety. Real capacity exhaustion is distinct from a cache miss; do not relabel it as permitted unlimited work.

**Verification:** empty cache plus permissive configured quota and healthy dependencies: first SDK inference succeeds without client retry; next call is memory-only. Repeat for stale state, eviction and simultaneous cold callers; prove exhausted quotas still deny and provider dispatch starts only after valid admission. Main `G/usage.rs:348` has the same refusal; `c20c0eb6ae`, ancestry exit 0.

### N4 — Cold snapshot rejects valid work while remote managed secrets are prepared

**Rule 1; P1; local main.** `G/snapshots.rs:266-276` deliberately passes no KMS to foreground snapshot loading for a remote backend, detects an unprepared managed credential, queues background work and returns 503. `G/service.rs:1254-1275` leaves the secret absent without KMS; `E/snapshot.rs:65-71` tests every managed credential for that absence. Background reload supplies the actual facade (`G/snapshots.rs:371-385`). This can refuse a valid cold request even while the remote backend is healthy, and the whole snapshot preparation refusal can affect a request using a different available credential in that tenant.

**Cause and remediation:** cache fill and remote preparation have separate completion boundaries; the miss refuses instead of awaiting complete preparation. Have the request join the shared background preparation/load and continue once a usable snapshot is installed, bounded by its deadline. Preserve the chosen background owner for remote IO and share the work. A genuinely unavailable/corrupt secret can still produce its correct dependency/configuration error; absent preparation alone must not.

**Verification:** cold/evicted tenant snapshot, healthy remote KMS, valid configured credential: first inference waits and succeeds; concurrent callers share preparation; unrelated usable credentials are not blocked by another credential's preparation-only state. Verify real KMS failure separately. Main snapshot lines 261-264 contain this refusal; KMS owner migration `4cba5f06b` is an ancestor of main (exit 0).

### N5 — A successful authority read can be discarded as a client-visible unavailable

**Rule 1; P2; branch.** A notification can advance observed revision/generation while a cold or invalidated authority load runs. `A/authority.rs:599-611` loads successfully, but maps an unsuccessful install directly to `AuthorizationUnavailable("reload_superseded")`. `:669-678` correctly refuses an older install, and notifications advance fences at `:698-710`. There is no retry/join of a newer load before returning. A valid request can therefore fail solely because normal cache invalidation raced its fill, without a database failure or an actual permission loss.

**Cause and remediation:** the stale-install fence is correct; treating an expected race as terminal is the defect. Acquire/join a load for the current revision/generation, recheck the token against it and only then continue or deny for an actual authority change. Keep an overall request deadline/cancellation bound; never install obsolete grants to avoid an error.

**Verification:** block the first authority SELECT, commit a change irrelevant to the caller's effective grant, deliver notification, finish the older read, and verify automatic current reload plus request success. A real revocation must deny. Include cold first-load and malformed-notification generation races. `48788a3fcf` introduces the relevant fence behavior and is not an ancestor of main (exit 1); `cc40c8271b` is also branch-only.

## Reassessment of every previous explicit non-violation

Disposition here applies to the earlier non-violation judgment, not to the existence of a new defect.

| Previous item | Disposition | Re-read implementation evidence and reason |
|---|---|---|
| 1. Quota admit/settle themselves | REVISE | No direct SQL in local charge/settle remains true (`G/ledger.rs:527-534,583-589`; `G/usage.rs:511-545`). The missing-usage refusal at `G/usage.rs:363-370` violates the corrected miss rule: N3. Background analytical persistence is F4. |
| 2. Permission decisions/audit | KEEP, revised wording | Model/fallback checks use resolved principal/snapshot; audit is staged, not awaited (`G/invocation.rs:1075-1116`, fallback decision at `:900-909`). Authority read-through is permitted; its coalescing/race issues are separate. |
| 3. Prices/configuration in PostgreSQL | KEEP, revised wording | Snapshot SQL reads deployment/credential/price/policy metadata (`Q/gateway.rs:184-212`); storage there is appropriate and a miss lookup is allowed. F6 concerns rewriting existing version payloads, not keeping definitions in PostgreSQL. |
| 4. Active-only retirement | KEEP, qualified | Separate active eligibility may change; immutable economic content is compared at `G/service.rs:1323-1334`, omitted versions are retained at `:1336-1349`. Current SQL also rewrites serialized entry (`Q/gateway.rs:177-179`), so actual retirement is not yet active-column-only: F6. |
| 5. Catalog duplicate fetch | KEEP | SHA-256 identifies fetched document (`G/catalog.rs:217-224`); duplicate upsert changes only `fetched_at`, not source/document/rates (`Q/platform/gateway_prices.rs:39-49`). Freshness metadata is mutable. This does not excuse missing active-catalog notifications (F5). |
| 6. Admission-time price pinning | KEEP | Call owns snapshot, catalog Arc and admission time (`G/invocation.rs:798-812`); attempt valuation uses those held books and actual attempted model (`G/ledger.rs:251-258,340-345`). Refresh cannot replace a held Arc. |
| 7. Different analytics/enforcement cost | KEEP | Separate books (`G/ledger.rs:78-98`); differing budget valuation is recorded separately (`:340-355`; `G/capture.rs:367-372`). No historical repricing follows from intentionally different enforcement policy. |
| 8. Unknown historical cost | KEEP | Unknown billable cost remains null (`G/ledger.rs:287-310,328-335`); unknown budget charge conservatively retains reservation (`:361-365`). UI aggregates recorded Bifrost cost (`U/src/lib/gateway.ts:69-87,97-104`; `U/packages/ui/src/lib/observe.ts:222-224`). |
| 9. Bifrost attempt/call capture | KEEP, qualified | Nested attempts retain cost/version (`G/capture.rs:305-335`) and call facts retain cost/version set (`:276-294,355-372`). Actual outbox stage is `G/invocation.rs:1329-1348`. SQL usage batch contains reservations (`G/usage.rs:555-562`), so schema allowance for attempt/call kinds is not an extra live SQL write path. F4 still applies to monetary reservation history. |
| 10. Object persistence/Scribe backpressure | KEEP | Payload capture-slot wait (`G/invocation.rs:787-795`) is not SQL cache access. Buffered answer is sent before capture (`:1690-1700`); capture stages object inventory and records (`:1332-1348`). Genuine Bifrost catalog/fence metadata is not Gateway analytical rows in PostgreSQL. No blanket exemption for arbitrary worker data. |
| 11. Auth last-use/activity/schedule and batch mappings/fences are metadata | REVISE | Metadata classification stands (`A/exchange_api_key.rs:169-175`; `A/issuance.rs:931-934`; `Q/verification.rs:69-104,439-470`; `Q/gateway.rs:547-577`). Earlier assertion that all auth miss-time writes violate rule 1 is withdrawn: they are behind the exchanged-token cache. Uncached batch operations and full response storage remain F7. |
| 12. SQL merely concurrent with a call | KEEP, revised wording | Workers run independently (`G/owner.rs:185-202`; `G/usage.rs:722-730`; `G/catalog.rs:158-186`). Temporal overlap is not per-call SQL. Metadata reconciliation with a listener is allowed; prohibited analytical destination and absent listener-driven currency are separate F4/F5 issues. |

Other non-violation claims in the prior narrative were also rechecked. The provider attempt itself resolves credentials and dispatches without PostgreSQL (`E/engine.rs:898-946`). Pricing selection uses held tenant/catalog books (`E/pricing.rs:126-136,304-313`), and actual normalized usage is multiplied by those rates (`:186-230`); historical UI reads aggregate stored costs, not today's prices. Retained SQL `gateway_admit`/`gateway_settle` routines are not invoked by the production Rust Gateway path; their named Rust calls are confined to integration tests. Their legacy tables are still read by current aggregation (`Q/gateway_admission.rs:154-182`), but dormant function definitions alone are not additional current-call findings. Connection begin/tenant binding/commit surrounding an allowed miss lookup does not turn it into uncached per-call SQL.

## Provenance verification and limits

For each abbreviated commit below, `git rev-parse` resolved it and `git merge-base --is-ancestor <resolved-commit> main` was actually executed. Exit 0 means present in local main history; exit 1 means not in that history. Relevant main source was inspected as well: ancestry alone does not establish that a behavior survived later changes.

| Commit | Main ancestry exit | Supports |
|---|---|---|
| `f6fac677cd71208871fa5c21e4035085026a99c4` | 0 | F1 allowed read-through |
| `0b297ec6db0c5f1dcde7cecb663fd9779c7c7984` | 0 | Existing snapshot shared-load cancellation ownership |
| `4cba5f06b45ccc8f45620eace01a64be85a14ec3` | 0 | N4 remote-preparation owner |
| `c7df0f4efc953ef99bcaf53d9f4a891784f76d1c` | 0 | F2 withdrawn key portion; N1a/N2 |
| `7f64a7138a2e4fd53758afbb6e3851ce31ee6e44` | 0 | Existing bounded token reuse |
| `c826b252c415931b1907a00ca9afb807d8fa88ce` | 0 | F2 root selection |
| `c8febbd49c790a06f6f02916632773ac17d3d12d` | 0 | F2 attribution |
| `98f091b4b4d702f6168494496212f43baa84e4a2` | 0 | F2 attribution |
| `c20c0eb6aec21227f81a95166acf5565eacfedd0` | 0 | F4/F5 usage; N3 |
| `36a3e8c665adbb359d48435360d10c4118345cd0` | 0 | Existing usage drain |
| `a45b0e543d9fb4cf1f5a366c7f014dc993395b08` | 0 | F6/F7 |
| `1855c7b92f3d6983bf7e58cc94b2675d7d7fad95` | 1 | Catalog part of F1/F5; N1c |
| `8e33913edbf761b6d3f3a394df82f838dea0d536` | 1 | F3 authority; N1b |
| `2936d9e4ca374ef928965b86516546a10cea04b2` | 1 | Authority predates reload |
| `cc40c8271bce2bed3b101e102c76e23a6ac1e0f5` | 1 | Authority observed revisions |
| `48788a3fcfbcf225d02b854ed4dc6dfe553727c4` | 1 | N5 load-install fence |

All verification scenarios above are proposed, not executed. Static source proves the lookup, fill, listener wiring, SQL destination and refusal mechanisms; it does not measure hit rate, concurrent load volume or production latency. No remote-main claim is made. The pre-existing untracked workspace directory was left untouched.
