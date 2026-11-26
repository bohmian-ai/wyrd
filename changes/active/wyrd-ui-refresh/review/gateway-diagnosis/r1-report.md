# Wyrd Gateway: PostgreSQL and price-history diagnosis

## Review boundary and source notation

Static, read-only review at HEAD `281c695ba3c84c983592a6c7ea15face0aed42af` on `change/wyrd-ui-refresh`. Local `main` and `git merge-base HEAD main` both resolve to `5436d19a20de8a9c8421453ae7faead46fcc2dbf`. No fetch, tests, build, migrations, server, or database operations were run. Only this requested report was written. “Pre-existing” below means present on this local main, not an unverified remote tip.

Every source citation is repository-relative, with these path-prefix abbreviations:

| Prefix | Exact directory |
|---|---|
| `G/` | `crates/wyrd/wyrd-server/src/components/gateway/` |
| `H/` | `crates/wyrd/wyrd-server/src/components/auth/` |
| `A/` | `crates/wyrd/wyrd-auth/src/` |
| `Q/` | `crates/wyrd/wyrd-sql/src/queries/` |
| `M/` | `crates/wyrd/wyrd-sql/migrations/` |
| `E/` | `crates/wyrd/wyrd-gateway/src/` |
| `U/` | `crates/wyrd/wyrd-server/wyrd-ui/` |

For example, `G/invocation.rs:708` is `crates/wyrd/wyrd-server/src/components/gateway/invocation.rs:708`. `main:` citations use main's own line numbers. Citations refer to inspected implementation bodies and SQL, not merely module documentation.

The user's three rules are the review standard. Existing architecture exempts authentication/token exchanges from its narrower quota no-await guarantee and permits background usage persistence; that does not exempt them from the stricter rules requested here. The newest recorded ruling also requires notification-driven background reloads. Evidence: `architecture/wyrd-design.md:1185-1208`; `changes/active/wyrd-ui-refresh/implementation-plan.md:531-532`. Bifrost owns terminal calls and their usage/valuations, with asynchronous staging as the recording boundary: `architecture/bifrost-design.md:731-739,2425-2430`.

## Findings overview

| Finding | Rule | Severity | Provenance and evidence |
|---|---|---|---|
| F1. Snapshot misses await tenant SQL; pinned-catalog misses add operator SQL | 1 | High / P1 | Tenant load-through pre-existing; catalog lookup introduced on branch. `G/snapshots.rs:257-281`; `G/service.rs:1189-1197`; `G/catalog.rs:121-153`. |
| F2. Ingress API-key exchanges, root selection and unrestricted Card attribution await SQL | 1 | High / P1 | Pre-existing. `G/api_keys.rs:102-126`; `H/principal_extractor.rs:86-105`; `G/invocation.rs:1133-1178`. |
| F3. New current-authority cache reloads execute inside ingress | 1 | High / P1 | Introduced on branch. `H/token_extract.rs:177-186`; `A/authority.rs:576-610,630-639`. |
| F4. PostgreSQL stores call-linked budget history and request/token/concurrency usage | 2 | High / P1 | Pre-existing. `Q/gateway_admission.rs:104-148,189-206`; `G/usage.rs:650-684`. |
| F5. Shared usage and catalog changes are polled rather than propagated by notifications | 1 | Medium / P2 | Usage polling pre-existing; catalog polling introduced. `G/usage.rs:262-273,722-730`; `G/catalog.rs:158-186`. |
| F6. Existing price versions' JSON entry is rewritten on governance replacement | 3 | Medium / P2 | Pre-existing. Public validation protects economic content; the storage write is nevertheless broader than active-only retirement. `Q/gateway.rs:173-179`; `G/service.rs:1323-1365`. |
| F7. Batch/file Gateway routes await SQL and store whole provider batch responses | 1; 2 for response contents | High / P1 for direct waits; Medium / P2 for generic response storage | Pre-existing. `G/batches.rs:378-382,513-525,813-836,940-951`; `Q/gateway.rs:547-618`. |

Severity is relative to the requested contract. P1 means a reachable serving-availability or durable-data-boundary violation; P2 means a narrower propagation/storage-invariant defect. This is not a claim of an observed production incident.

## A. End-to-end call and PostgreSQL inventory

### A1. Ordinary inference call

1. **Ingress auth:** classify the credential. A bearer is verified, then current authority is resolved, then an optional root selected. A Wyrd API key uses the exchange-token cache and then current-authority resolution. These awaits complete before the handler. Evidence: `G/ingress.rs:132-177`; `G/api_keys.rs:102-126`.
2. **Snapshot:** invocation awaits `GatewayAdministration::snapshot`; load-through returns a cached tenant snapshot or awaits a shared load. Its single snapshot SELECT combines deployments, credentials, price versions and policies; after commit, an optional pinned catalog is resolved. Evidence: `G/invocation.rs:705-710`; `G/service.rs:758-766,1189-1197`; `G/snapshots.rs:257-281,301-308`; `Q/gateway.rs:184-212`.
3. **Authorization/attribution:** requested-model permission checks use the resolved principal and snapshot and stage an audit event. A requested subject UID from an unrestricted `AnyRegistered` principal causes a registry lookup. Signed scopes check membership; trusted resolved internal context avoids that lookup. Each fallback model gets its own permission decision/audit. Evidence: `G/invocation.rs:713-739,900-909,1064-1116,1133-1178`.
4. **Admission:** resource pressure and ordinary payload-capture outbox capacity may be awaited. The call then holds its snapshot, active catalog Arc and admission timestamp. The synchronous ledger bounds exposure and checks cached shared usage plus pending local reservations. Missing/stale usage wakes background work and refuses instead of querying PostgreSQL. Evidence: `G/invocation.rs:761-825`; `G/ledger.rs:429-534`; `G/usage.rs:348-444`.
5. **Provider execution:** the tracked call task executes with its retained snapshot. The engine walks candidates, resolves credentials and awaits provider dispatch; the concrete attempt implementation has no PostgreSQL access. Evidence: `G/invocation.rs:1581-1599`; `E/engine.rs:746-780,898-946`.
6. **Cost/settlement:** actual attempted models and normalized usage are priced after execution against admission-time retained books. Buffered calls settle local usage before sending the answer; streams settle after ending. This calculation and settlement are in memory. Evidence: `G/ledger.rs:78-98,239-258,290-345,583-589`; `G/invocation.rs:1648-1700,1797-1824`.
7. **Recording:** after the buffered answer is sent, capture prepares selected payloads/objects, stages inventory and call capture, and updates local health. Attempt costs/versions become nested attempts and linked spans. Independently, the quota worker persists counters and budget entries in PostgreSQL. Evidence: `G/invocation.rs:1291-1359,1690-1700`; `G/capture.rs:295-335,724-733`; `G/usage.rs:650-684,722-730`.

### A2. Every reachable PostgreSQL operation for ordinary inference

Each tenant transaction below additionally acquires a connection and opens with the bound message `SELECT set_config(...); BEGIN`; explicit commits are separate awaited work. Root selection and attribution helpers have no explicit commit before the transaction goes out of scope. A combined SELECT therefore is not the entire transaction cost. Evidence: `crates/wyrd/wyrd-sql/src/tenant_conn.rs:51-53,71-72,103-106`; `H/principal_extractor.rs:98-105`; `G/invocation.rs:1168-1178`.

| Read/write | Trigger and frequency | Caller awaits? | Source |
|---|---|---|---|
| Full authority SELECT: `wyrd.auth_authorization_revisions`, role bindings joined to roles, group memberships, active users/service accounts, API keys | Bearer **and cached key-token** authentication when process authority is cold, invalidated/known older, or past the 300-second freshness bound. Also a reload when the snapshot predates a token naming unknown account/actor/key. Warm usable authority is memory-only. Acquire and the subsequent predates check can each reach reload. | Yes: begin, SELECT and commit; commit's error is discarded, but the await remains. | `H/token_extract.rs:177-186`; `G/api_keys.rs:123-126`; `A/authority.rs:41,576-610,630-639,698-710`; `Q/auth/authority.rs:18-49`. |
| API-key lookup: `auth_api_keys` joined to service accounts/users | Parseable key/root token-cache miss, expiry, eviction, or cached-token verification failure. Reuse is at most 60 seconds from exchange start, or token lifetime if shorter; capacity 4096. Concurrent misses are not single-flighted. Invalid keys can reach SQL on every retry. | Yes. | `G/api_keys.rs:36-40,148-158,165-171,182-190`; `H/routes.rs:233-251,295-307`; `A/exchange_api_key.rs:229-243`; `Q/auth/service_accounts.rs:515-545`. |
| UPDATE `auth_api_keys.last_used_at` | Every successfully verified key exchange, once per exchange, before issuance. Not each warm cached-key call. | Yes, including enclosing commit. | `A/exchange_api_key.rs:169-175`; `Q/auth/service_accounts.rs:584-599`; `H/routes.rs:251`. |
| Read key owner/ceiling (`auth_api_keys`); tenant gate (`platform.tenants` via function); one principal row (`auth_users` or `auth_service_accounts`); full authority SELECT | Every verified-key exchange progressing through issuance. Separate sequential reads; issuance loads authority directly rather than reusing the process authority cache. | Yes, in exchange transaction. | `A/issuance.rs:910-934,953-986`; `Q/auth/service_accounts.rs:488-496,270-286`; `Q/auth/users.rs:68-82`; `Q/platform/tenant_resolver.rs:57-64`; `M/20260601000024_tenant_admission_gate.sql:29-37`. |
| Root and descendant `wyrd.cards` reads | Selected root during key issuance; alternatively **each bearer call** whose request root needs resolution. No root or an identical already signed root avoids it. One root SELECT, then one per distinct expanded descendant; graph is bounded/cycle-checked. | Yes. | `H/principal_extractor.rs:91-105`; `A/issuance.rs:390-400,427-445,931-934`; `A/card_scope.rs:61-107`; `Q/cards/get.rs:13-26,85-92`. |
| Upsert `workload_activity`, internally reading `cards`/service accounts; SELECT unarmed `verification_bindings FOR UPDATE`; update each valid unarmed schedule's `next_run_at` | Key exchange with selected root and matching active family account. At most one activity identity per tenant/root/principal. If none returns, stop; otherwise one schedule SELECT and zero-to-N cursor updates. | Yes, before exchange commit. | `A/issuance.rs:931-934`; `Q/verification.rs:69-104,439-470`. |
| Extra API-key lifecycle-status SELECT | Lookup produces `NotFound`; error mapping reads revoked/expired/missing state to shape a log reason. Malformed keys rejected before transaction avoid this. | Yes, even though it is only for logging. | `A/exchange_api_key.rs:528-550`; `Q/auth/service_accounts.rs:556-573`; `H/routes.rs:299-307`. |
| Snapshot SELECT over deployments, credentials, model prices and policies | Cold tenant, LRU eviction, listener-reset-cleared cache, or failed/racing fill. Same-tenant concurrent callers share one participating load. Normal config notification queues a background reload while the old snapshot keeps serving. | Yes: begin, one SELECT, commit. | `G/snapshots.rs:228-233,257-281,301-308,479-511`; `G/service.rs:1189-1194`; `Q/gateway.rs:184-212`. |
| Operator SELECT `platform.gateway_price_catalogs` by revision | Snapshot has a policy pin absent from active memory and upgradeable weak pinned entries. Nested under snapshot miss; can recur when all strong holders disappear. | Yes, transitively from inference. | `G/service.rs:1195-1197`; `G/catalog.rs:121-153`; `Q/platform/gateway_prices.rs:75-87`. |
| Registry `wyrd.cards` SELECT by subject UID | Requested subject UID with `AnyRegistered`: **every such call**, not cache misses. No UID, signed scope, or already resolved trusted context avoids it. | Yes: begin and SELECT; no explicit commit in helper. | `G/invocation.rs:717-729,1138-1178`; `Q/cards/get.rs:60-72,85-92`. |

There is **no PostgreSQL operation inside local quota admission, actual-cost calculation, local settlement or the engine's provider attempt**. Shared usage freshness can still make serving depend on PostgreSQL availability, but the caller does not await the quota synchronization transaction. Evidence: `G/ledger.rs:429-534,239-345,583-589`; `G/usage.rs:348-444,511-545`; `E/engine.rs:898-946`.

### A3. SQL overlapping calls on independent workers

- Owner runs snapshot listener/reloads, quota synchronization and catalog refresh concurrently. Background snapshot loads run the same snapshot/pinned reads above. Evidence: `G/owner.rs:182-203`; `G/snapshots.rs:529-537`; `G/service.rs:1189-1197`.
- Usage sync conditionally upserts windows, always prunes old windows/concurrency, conditionally renews concurrency and appends entries, reads other-server windows/concurrency and committed spend, then commits. Due intervals are one second for dirty/recent/active tenants and ten seconds otherwise; a first view wakes the worker. These are scheduling intervals, not latency guarantees. Evidence: `G/usage.rs:56-63,262-273,650-684,722-730`; `Q/gateway_admission.rs:215-300`.
- Catalog startup reads latest stored revision. Each refresh fetches/validates HTTP data then inserts/refreshes catalog metadata. Failure tries latest stored revision. Default interval is 3600 seconds. Evidence: `G/catalog.rs:158-186,196-257`; `crates/wyrd/wyrd-server/src/config.rs:3164-3165`; `Q/platform/gateway_prices.rs:33-68`.
- Auth worker listens and confirms retained tenants every two seconds: current-revision SELECT, full authority load if changed, commit. Notification invalidates authority; a request can reload before the worker. Evidence: `H/state.rs:135-146`; `A/authority.rs:45,698-710,719-755`.
- Administrative `warm()` reloads a snapshot up to three times and runs the same usage sync. Shutdown drains calls and retries unpersisted usage. These are not inference awaits, but can flush its queued analytical entries. Evidence: `G/service.rs:855-874`; `G/owner.rs:219-225`; `G/usage.rs:747-751`.

### A4. Additional public batch/file paths

These routes share ingress and execute provider operations through `GatewayInvocation::run`; they must not be mistaken for SQL-free inference. Evidence: `G/ingress.rs:234-240`; `G/batches.rs:847-855`.

| Operation | Additional SQL, all awaited before response | Evidence |
|---|---|---|
| Successful upload | INSERT one `gateway_batch_files` row and commit after provider upload. | `G/batches.rs:349-382`; `Q/gateway.rs:547-553`. |
| Create | Read file metadata; load snapshot; INSERT digest-fenced `gateway_batches` claim and commit before provider call. Duplicate claim reads existing batch and commits. | `G/batches.rs:428-442,513-525`; `Q/gateway.rs:572-584`. |
| Successful create/retrieve/cancel | Record provider ID and entire latest provider batch JSON; commit. Retrieve/cancel first SELECT existing batch. | `G/batches.rs:576-598,813-836,927-951`; `Q/gateway.rs:587-592,609-614`. |
| Create fails before dispatch or provider status below 500 | DELETE pending claim and commit. Possible-dispatch failures and provider 5xx retain it. | `G/batches.rs:554-569,963-968`; `Q/gateway.rs:616-618`. |
| List | Filtered SELECT of batches and commit on every list. | `G/batches.rs:637-660`; `Q/gateway.rs:597-604`. |
| File metadata/content | Read file mapping; output/error-file content instead reads batch JSON for provider file ID. Every operation, no process mapping cache. | `G/batches.rs:699-707,721-745,910-931`. |
| Delete file | SELECT mapping; after successful provider delete, DELETE metadata and commit. | `G/batches.rs:774-797`. |

Separate historical payload-object retrieval awaits Bifrost calls-table UID resolution before object storage. This is a historical read, not provider execution/cost computation; this review does not assert that the catalog API necessarily misses its own cache or issues SQL on every retrieval. Evidence: `G/routes.rs:191-217`.

## B. PostgreSQL writes recording calls or analytical data

Let **L** be covering limit keys, **C** covering concurrency keys and **B** applicable budgets with nonzero reserve. Cardinality is row identity, not statement count: sync batches multiple calls. Charge/batch evidence: `G/ledger.rs:491-554,719-755`; `G/usage.rs:549-585`.

| Table and write | Cardinality per call | Writer and readers |
|---|---|---|
| `wyrd.gateway_accounting_entries`: INSERT `budget_reservation_created` | **B** call-linked rows; zero for zero reserve. Includes subject, currency, reserved cost, period and `call_id`. | Admission queues memory entries; background sync/admin warm/shutdown drain flush them with conflict fences. `G/ledger.rs:725-755`; `G/usage.rs:427-438,555-562,670-684`; `Q/gateway_admission.rs:143-148`. Spend SQL joins these to settlements; cache feeds budget admission/status. `Q/gateway_admission.rs:189-206`; `G/usage.rs:399-412,611-614`; `G/ledger.rs:683-699`. |
| Same: INSERT `budget_reservation_settled` | Normally another **B** rows; absent if never settled. Contains reservation/call IDs and actual/released monetary values. | Settlement queues; same sync flushes. `G/ledger.rs:357-367,764-790`; `G/usage.rs:536-542,555-562`; `Q/gateway_admission.rs:274-288`. Same spend join replaces reserve with actual cost. `Q/gateway_admission.rs:193-205`. |
| `wyrd.gateway_usage_windows`: UPSERT absolute requests/tokens, DELETE expired windows | Up to **L aggregate identities** per tenant/limit/minute/server, shared by calls. Not L new rows per call. Settlement corrects held tokens. | Local charges become batched absolute totals. `G/usage.rs:416-425,523-525,565-586`; `Q/gateway_admission.rs:104-118,221-247`. Reads sum other servers plus old shared windows, feeding admission/status. `Q/gateway_admission.rs:154-166`; `G/usage.rs:381-391`; `G/ledger.rs:650-679`. |
| `wyrd.gateway_usage_concurrency`: UPSERT active count/expiration, DELETE released/lapsed rows | Up to **C aggregate identities** per tenant/limit/server, no call ID. A call starting/ending between flushes may produce no SQL row. | Sync renews active rows, using 30-second leases; removes inactive/lapsed ones. `G/usage.rs:69-70,423-425,528-533`; `Q/gateway_admission.rs:123-139,248-272`. Other-server totals plus old leases feed concurrency admission/status. `Q/gateway_admission.rs:171-182`; `G/usage.rs:387-391`. |
| `wyrd.gateway_batches.batch`: UPDATE complete provider response | Zero for ordinary inference. One claim row populated on create; each successful retrieve/cancel overwrites it again. No response history. | Awaited handler: `G/batches.rs:571-578,813-836,940-951`; `Q/gateway.rs:609-614`. Stored object feeds list and output/error-file routing: `Q/gateway.rs:598-604`; `G/batches.rs:162-174,728-745`. Whole-object persistence has no metadata-only projection, so analytical fields are persisted if a provider returns them. Source does not prove every provider returns cost/request-count fields. |

The monetary entries are unambiguously per-call spend records. Request/token windows are analytical quantities even though used for quotas. Concurrency is closer to a control-plane lease, but the stored quantity is still a running-call count; under the requested “all call and analytical data” rule it belongs with usage. Batched/background execution does not cure rule 2. Evidence: `G/ledger.rs:734-745,771-779`; `Q/gateway_admission.rs:104-148`.

### Request-triggered control metadata, distinguished from analytics

- `auth_api_keys.last_used_at`: one existing credential updated per exchange; key metadata listings read it. It is credential lifecycle metadata, not a call/cost history. Rule-1 violation remains. Evidence: `Q/auth/service_accounts.rs:584-599`; `Q/auth/api_keys.rs:78-83,105-110`.
- `workload_activity`: at most one root/account identity updated, read by binding-activity gating; and `verification_bindings.next_run_at`: zero-to-N cursor updates for unarmed schedules. These are scheduling/authentication control metadata, not provider-call analytics, but synchronous ingress writes remain rule-1 violations. Evidence: `Q/verification.rs:69-104,114-132,439-470`.
- `gateway_batch_files` mappings and `gateway_batches` digest/provider-ID fences: one metadata mapping per upload and one fenced claim per canonical create. These identifiers/fences alone do not violate rule 2. Copying the whole provider response is broader and listed above. Evidence: `Q/gateway.rs:547-577,609-618`.

### Dormant SQL and schema are not current writes

The accounting schema admits `attempt_accounted` and `call_accounted` kinds and has indexes for them. Current production Rust sync receives reservation entries; actual attempt/call accounting values travel with Bifrost capture. There is **not** an extra PostgreSQL attempt row per attempt or call-cost row per ordinary call in this implementation. Evidence: `M/20260924000000_gateway_administration.sql:141-162`; `M/20260924000001_gateway_admission.sql:69-77`; `G/ledger.rs:290-338,748-755,785-790`; `G/usage.rs:555-562`; `Q/gateway_admission.rs:143-148`.

Retained database functions can still write if invoked by an old server/direct SQL client: `gateway_admit` increments `gateway_limit_windows`, inserts one `gateway_call_leases` identity per call/concurrency limit and appends budget creations; `gateway_settle` corrects token windows, appends settlements and deletes leases/old windows. The overlap migration changes the former's reads, preserving these older writes. They are not an additional current Rust path: the active Rust query is `sync_gateway_usage`, which only reads legacy counters/leases. Evidence: `M/20261111000001_gateway_usage_overlap.sql:19-35,114-134`; `M/20261023000001_gateway_admission_statements.sql:164-189`; `Q/gateway_admission.rs:154-182,215-300`.

## C. Pricing storage, propagation, cost and historical reads

### Tenant history and catalog history

Tenant versions live in `wyrd.gateway_model_pricing`, keyed by tenant/deployment/model/version, with unique effective time per tenant/model and a separate authoritative `active` column plus serialized entry. Governance replacement locks policies, loads history, rejects changed version content, retains omitted versions inactive and upserts every retained version. Evidence: `M/20260924000000_gateway_administration.sql:117-127`; `G/service.rs:1315-1365`; `crates/wyrd-spec/src/gateway/policy.rs:357-362`.

Tenant table changes notify `wyrd_gateway_snapshot`. Each server queues a background reload; an existing call retains its prior snapshot Arc. Normal notifications leave the old snapshot serving until replacement; listener reset clears entries. Evidence: `M/20261023000000_gateway_snapshot_notify.sql:9-37`; `G/snapshots.rs:479-511,529-537`; `G/owner.rs:185-202`; `G/invocation.rs:799-812`.

Deployment-wide catalogs live in `platform.gateway_price_catalogs` under SHA-256 of exact fetched bytes. Every process fetches/validates/stores/activates on its own interval. Startup and failed refresh try the newest stored catalog by fetch timestamp. A successful fetch activates its own fetched revision; it does not subsequently call `adopt_latest`. This is polling/fallback propagation, not notification delivery. Evidence: `M/20261125005000_gateway_price_catalogs.sql:11-24`; `G/catalog.rs:158-186,217-257`; `Q/platform/gateway_prices.rs:57-68`.

Governance PUT with budgets or `unknown_cost: reject` pins the active catalog; other policies pin none. The submitted revision is replaced by the server-derived pin. Snapshot loading resolves it from memory or PostgreSQL. Evidence: `G/service.rs:610-628,1193-1197`; `G/catalog.rs:126-153`.

### Actual cost and recorded price identity

Admission retains one tenant snapshot, analytics catalog Arc and timestamp. A tenant version is selected by latest active effective time no later than admission, overriding catalog lookup for the deployment adapter/model. Analytics uses the admission-active catalog; budgets use the policy pin. Evidence: `G/invocation.rs:798-812`; `G/ledger.rs:78-98`; `E/pricing.rs:126-136,304-313`.

After execution each actual attempt is priced against its model using that fixed timestamp. Cost multiplies normalized amounts by scaled decimal rates, including tiers/subsets. Unknown billable usage/rates produce null; a call total requires all billable attempt costs known in one currency. Attempts record exact version labels; call totals record the contributing set. Evidence: `E/pricing.rs:186-230`; `G/ledger.rs:251-335`.

Capture stores call cost/currency/versions, nested attempt cost/usage/version and linked spans. If budget valuation differs, its cost/currency/version set is stored separately. Unknown billed budget cost conservatively settles the reservation in full; no billed attempt settles zero. Evidence: `G/capture.rs:276-335,355-372`; `G/ledger.rs:340-367`.

“Executed against” here means the book held at admission, used to value the actual attempted models and usage. It is not a provider-confirmed invoice rate: dispatch does not transmit a pricing-version identifier. A catalog refresh during execution does not replace the retained Arc. This terminology difference does not establish a historical-cost defect. Evidence: `G/invocation.rs:799-812`; `E/engine.rs:927-946`; `G/ledger.rs:251-258`.

### Historical reads versus current budget spend

Gateway Overview aggregates recorded Bifrost cost by currency/time/model and sums recorded usage; the unpriced-month query counts stored unpriced calls. It does not join today's PostgreSQL prices or recompute old usage. Other observation cost reads also sum recorded cost. Evidence: `U/src/lib/gateway.ts:61-87,97-104`; `U/packages/ui/src/lib/observe.ts:222-224`.

Current-period budget spend instead joins PostgreSQL reservation creation/settlement monetary values, then feeds memory/status. It does not reprice usage either, but its durable source violates rule 2. Evidence: `Q/gateway_admission.rs:189-206`; `G/usage.rs:611-614`; `G/ledger.rs:683-699`.

### Does any write rewrite an existing price version?

**Yes: tenant upsert updates `entry = EXCLUDED.entry` on existing identity.** Governance serializes all retained versions, so retirement writes `active: false` into the JSON as well as the separate active column. Identical resends also execute UPDATE. The public guard checks model/version/currency/effective-time/rates, so no reachable public overwrite of those economic fields was found. This is the narrower violation of the ruling that retirement updates only the separate active column; the SQL primitive also does not itself enforce immutable payload equality. Evidence: `Q/gateway.rs:173-179`; `G/service.rs:1323-1365`; `crates/wyrd-spec/src/gateway/policy.rs:357-362`; `changes/active/wyrd-ui-refresh/implementation-plan.md:531`.

Catalog upsert updates **only `fetched_at`** on a duplicate hash. It does not rewrite source/document/revision or existing rates. This is freshness metadata, not economic-content mutation. If whole-row immutability is desired, place freshness separately; current code does not prove catalog historical repricing. Evidence: `G/catalog.rs:217-224`; `Q/platform/gateway_prices.rs:39-49`.

## D. Violations: causes, provenance and conventional fixes

### F1 — Awaited snapshot/pinned-price loads — High/P1, rule 1

**Cause/impact:** cache misses run SQL in the caller's shared initialization future, so a database outage/slow read delays or fails inference even though the worker/listener exists. The catalog miss adds another read. Evidence: `G/invocation.rs:708-710`; `G/snapshots.rs:257-281`; `G/service.rs:1189-1197`; `G/catalog.rs:135-153`.

**History:** load-through exists at `main:G/snapshots.rs:253-270`; main history includes `d4bc8d8d0` (managed-secret pending handling). Branch commit `1855c7b92f` adds catalog and pinned-revision resolution; main loader at `main:G/snapshots.rs:260` has no catalog argument.

**Fix:** invocation uses a memory-only accessor. A miss queues tenant reload and returns retryable unavailable; the background loader prepares configuration and pinned catalog atomically before publishing. Preserve notification-generation fences and fail closed, rather than invent unrestricted policy. Existing queue/reloader to extend: `G/snapshots.rs:479-511`; `G/owner.rs:185-202`. Verify cold start, eviction, listener reset and nonresident pin with zero request SQL, including database outage.

### F2 — Authentication, root graph and attribution SQL — High/P1, rule 1

**Cause/impact:** key-token caching amortizes, but still invokes transactional issuance from ingress. Request-root and unrestricted subject-UID resolution have no process cache. Issuance may also update use/activity/schedule metadata. Evidence: A2; `G/api_keys.rs:148-158`; `H/principal_extractor.rs:98-105`; `G/invocation.rs:1148-1178`; `A/issuance.rs:931-934`.

**History:** pre-existing at `main:G/api_keys.rs:102-124`, `main:H/principal_extractor.rs:86-105`, `main:G/invocation.rs:1139-1154`; main issuance also invokes `record_machine_authentication`. Main introducing commits include `c7df0f4efc` (key ingress), `7f64a7138a` (reuse bound), `c826b252c4` (root selection), `c8febbd49c`/`98f091b4b4` (Card correlation).

**Fix:** cache tenant credential validation/current lifecycle, root graphs and subject membership at their existing owners, refreshed by committed-change notifications. Gateway authentication reads memory and refuses cold/stale state while background reloads. Keep explicit issuance endpoints transactional, but stop invoking their SQL workflow from inference. Queue/coalesce credential-use/activity effects at their owners while preserving scheduling semantics. Preserve tenant isolation, secret hashing, delegation ceilings and revocation fencing; a longer TTL is not a fix. Existing invariants: `G/api_keys.rs:165-171`; `A/card_scope.rs:61-107`; `A/issuance.rs:914-934`. Verify cold/revoked keys, new roots, scope mismatch, subject deletion and simultaneous misses with no serving SQL.

### F3 — Live-authority reload inside ingress — High/P1, rule 1

**Cause/impact:** acquire and token-predates handling reload authority in the request future. Notifications invalidate serving snapshots; a call can perform the replacement before the two-second worker. Evidence: `A/authority.rs:576-610,630-639,698-710`; `H/state.rs:135-146`.

**History:** introduced on branch. Main key authenticate returns `.reuse_or_exchange(...).await` at `main:G/api_keys.rs:123-124`; branch adds `.authorize(state).await` at `G/api_keys.rs:125-126`. Main's `H/token_extract.rs:170` begins synchronous token verification. Branch history: `8e33913edb` creates compiled scoped authority; `2936d9e4ca`, `cc40c8271b`, `48788a3fcf` add miss/fencing behavior.

**Fix:** retain current-grant authorization, but make serving acquire memory-only and trigger background reloads on notifications/misses. Preserve highest observed revision, freshness and signed ceilings. Existing mechanisms: `A/authority.rs:594-611,630-645,684-710`. Verify revoked actor/account, newer-key race, malformed notification and database outage without request SQL; do not revert to trusting stale signed permissions.

### F4 — PostgreSQL monetary/usage ledger — High/P1, rule 2

**Cause/impact:** shared spend/usage refresh is built on SQL numerical/event rows. Moving writes into a worker removed the latency wait but retained PostgreSQL as the durable call-derived data store. Evidence: `Q/gateway_admission.rs:104-148,154-206`; `G/usage.rs:670-684`.

**History:** pre-existing. Query files `Q/gateway.rs` and `Q/gateway_admission.rs` are identical to main (checked with read-only `git diff --quiet main -- <file>`). Main usage sends entries to `sync_gateway_usage` at `main:G/usage.rs:591-599`. Main commit `c20c0eb6ae` introduces in-memory admission/background persistence; `36a3e8c665` hardens drain synchronization.

**Fix:** deliver reservation/settlement, spend and usage evidence through Bifrost's asynchronous outbox. Build shared usage snapshots from that durable source, merging local pending reservations/deltas without duplication. Keep PostgreSQL policy/version pointers and actual control fences, not monetary history/request-token aggregates. Do not substitute per-call synchronous Bifrost queries. Reuse recording owner `G/invocation.rs:1329-1348` and local-plus-shared charging `G/usage.rs:399-438`. Verify retry/uncertain delivery deduplication, two-replica convergence, unknown billed cost, reservations and shutdown loss bounds.

### F5 — Poll-only usage/catalog propagation — Medium/P2, rule 1

**Cause/impact:** another replica's committed changes reach local usage by due sync and local catalog by fetch/startup/failure adoption, not listener-driven reload. Approximate quotas do not satisfy the explicit notification requirement by themselves. Evidence: `G/usage.rs:262-273,722-730`; `G/catalog.rs:158-186,234-257`.

**History:** usage polling pre-existing (`main:G/usage.rs:640-650`); catalog introduced by `1855c7b92f`, query module relocated by `6f3e1ff33e`. Tenant pricing notifications already exist and are not this defect: `M/20261023000000_gateway_snapshot_notify.sql:31-37`.

**Fix:** transactional metadata notifications enqueue bounded/coalesced catalog refresh. Usage/spend follows the Bifrost publication/control-metadata mechanism selected in F4; do not keep a prohibited SQL usage ledger just to notify. Periodic reconciliation may supplement notifications. Preserve existing queued-reload owner: `G/owner.rs:185-202`. Verify two replicas, external price-source outage, and listener reconnect/recovery.

### F6 — Price JSON rewrite — Medium/P2, rule 3

**Cause/impact:** immutable payload and mutable eligibility are coupled in serialization/upsert. The public API guards economics, but retirement rewrites the old document. This is not proof of arbitrary historical-cost corruption. Evidence: `G/service.rs:1323-1365`; `Q/gateway.rs:173-179`; `crates/wyrd-spec/src/gateway/policy.rs:357-362`.

**History:** pre-existing at `main:G/service.rs:1218-1260` with identical SQL `main:Q/gateway.rs:173-179`. Main introduction: `a45b0e543d`. Branch `0d23d197c` records the stricter ruling in the plan, not the fix.

**Fix:** insert version content once; existing identity must validate equal content and update only the separate active column. Protect payload/effective-time immutability at storage owner, and use authoritative-active read projection already present: `G/service.rs:1396-1401`; `Q/gateway.rs:204-208`. Verify append, equal resend, changed rate/time rejection, retirement/reactivation and a call spanning the change; recorded historical costs must stay fixed.

### F7 — Batch/file request SQL and whole-response persistence — High/P1 and Medium/P2, rules 1/2

**Cause/impact:** upload/create/list/retrieve/cancel/delete/content resolution directly perform the SQL in A4, and successful batch responses are copied wholesale into a PostgreSQL JSON column. Metadata mappings are legitimate; unprojected provider response storage is broader. Evidence: `G/batches.rs:378-382,513-525,649-660,721-745,793-797,813-836`; `Q/gateway.rs:609-614`.

**History:** pre-existing; main insert/claim/record calls at `main:G/batches.rs:376,506,940`, introduced by `a45b0e543d`. SQL module unchanged from main. Branch transport/capture changes do not introduce these transactional boundaries.

**Fix:** cache mapping reads with notifications and store provider response/analytical contents in Bifrost. Durable identifiers/fences can remain control-plane metadata. However create/upload/delete also mutate that metadata: a read cache alone cannot make them SQL-free. Satisfying literal rule 1 requires an explicit separate management boundary or an asynchronous control handoff. Do not silently exempt these writes from the absolute rule. Preserve ambiguous-dispatch/idempotency behavior: `G/batches.rs:513-525,554-569`. Verify duplicate create, unknown/pending batches, 4xx/5xx, list visibility and output-file routing.

## E. Explicit non-violations

1. **Quota admit/settle themselves:** synchronous local memory operations, with missing usage refused and background reload awakened. No per-call SQL admission or settlement is currently executed. Evidence: `G/ledger.rs:527-534,583-589`; `G/usage.rs:363-370,511-545`.
2. **Permission decisions/audit:** once principal authority is resolved, model/fallback checks use memory and stage audit records without awaiting PostgreSQL/audit durability. Evidence: `G/invocation.rs:900-909,1078-1116`.
3. **Prices/configuration in PostgreSQL:** credential/deployment/policy metadata and versioned price definitions belong in the control plane. The defects are serving SQL misses or rewriting immutable content, not storing definitions there. Evidence: `Q/gateway.rs:184-212`; `M/20260924000000_gateway_administration.sql:117-127`; `architecture/bifrost-design.md:45-49`.
4. **Active-only retirement:** expressly allowed; the violation is also assigning JSON entry. Omitted versions are retained, and public rate/time mutations are already refused. Evidence: `changes/active/wyrd-ui-refresh/implementation-plan.md:531`; `G/service.rs:1323-1349`; `Q/gateway.rs:177-179`.
5. **Catalog duplicate fetch:** only freshness timestamp changes, while distinct content receives distinct hash identity. No old rates are overwritten by catalog upsert. Evidence: `G/catalog.rs:217-229`; `Q/platform/gateway_prices.rs:39-49`.
6. **Admission-time price pinning:** calls keep their book across refresh/stream/fallback; actual attempts are valued under that held book rather than today's newly fetched one. Evidence: `G/invocation.rs:798-812,1797-1802`; `G/ledger.rs:251-258,340-345`.
7. **Different analytics/enforcement cost:** deliberate separate valuations; budget policy pin is stable until saved again, and differing values/versions are recorded separately. Evidence: `G/ledger.rs:78-98,340-355`; `G/capture.rs:367-372`; `architecture/wyrd-design.md:1222-1231`.
8. **Unknown historical cost:** kept null rather than manufactured zero. Historical UI reads stored cost; budget settlement conservatively retains unknown billed exposure. Evidence: `G/ledger.rs:287-310,328-335,361-365`; `U/src/lib/gateway.ts:69-74,97-104`.
9. **Bifrost attempt/call capture:** correct destination with costs/versions; schema allowance for SQL attempt/call kinds does not establish active SQL writes of them. Evidence: `G/capture.rs:276-335,355-371`; `G/ledger.rs:290-338`; `G/usage.rs:555-562`.
10. **Object persistence/Scribe backpressure:** selected objects and records are handled after the buffered answer; payload admission may await an outbox slot, which is not a direct Gateway SQL query. Bifrost's own catalog/WAL fencing is not storing Gateway analytical row contents in PostgreSQL. Evidence: `G/invocation.rs:787-795,1313-1348,1690-1700`; `G/capture.rs:724-733`; `architecture/bifrost-design.md:735-739`.
11. **Auth last-use, activity, schedule cursor, batch mappings/fences:** control metadata rather than provider-call analytical history. Their synchronous ingress execution still violates rule 1; whole-response copying is a separate issue. Evidence: `Q/auth/service_accounts.rs:590-599`; `Q/verification.rs:69-104`; `Q/gateway.rs:547-577,609-614`.
12. **SQL merely concurrent with a call:** unrelated worker SQL is not an awaited request-path operation. Monetary/usage destination and polling defects remain independent. Evidence: `G/owner.rs:185-203`; `G/usage.rs:670-684`; `G/catalog.rs:158-186`.

## Verification and limits

History was inspected with read-only `git rev-parse`, `git merge-base`, path-scoped `git log`/`git log -S`, `git show main:<path>` and `git diff --quiet`. Main equals the merge base, so pre-existence was not inferred merely from file age. Each finding identifies implementation source and main/commit evidence.

No runtime performance, production replica count, external invoice reconciliation or live database contents were measured. Proposed verification above was not executed. Retained SQL function availability is distinguished from invocation by the checked-in current server. The repository's pre-existing untracked directory was left untouched.
