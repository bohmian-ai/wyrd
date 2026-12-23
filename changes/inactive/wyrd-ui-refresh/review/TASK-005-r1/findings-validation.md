# TASK-005 independent validation

Verdict: FIX_REQUIRED.

Subject: direct cumulative diff from 48fe50d431d1e78d5e7087601c461951716e9538 to detached candidate 6799e991c91c12fe5e509debd7c5b9ce0f671e55. Specification: SPEC-wyrd-ui-refresh revision 4. Original task: changes/active/wyrd-ui-refresh/tasks/TASK-005-gateway.md. No prior review or finding closure applies. Candidate HEAD and tracked source remained unchanged.

## Inputs and independent checks

Validated task-review-behavior.md, task-review-domain.md and task-review-ui.md against the approved requirements, plan rulings and actual source/assertions. Applied the revised task-review skill and TESTING.md, changes/implementation-execution.md and changes/spec-driven-development.md from the maintainer-specified wyrd-ui-refresh worktree, root and nested AGENTS.md, maintainer/rust guidance, owning Gateway architecture and local wyrd-ui skill. CodeGraph preceded source tracing; direct reads covered source the exploration omitted.

Independent traces included GatewayInvocation::govern, admission through GatewayLedger and GatewayUsage, record_refusal, capture/outbox/recorder health, catalog persistence and its SQL test; Gateway page load and actions, Overview, Controls, Deployments, Pricing and Secrets; nodeExecutor batching; query construction/shaping and its regression assertions; Rust status journey and cross-surface status projections. Reports cover the remaining producer/consumer paths and their assertions. The separate behavior reviewer retains general repository and SDK coverage, the domain reviewer covers pricing, persistence, tenancy and lifecycle/hot-path recovery, and the UI reviewer covers exact mock fidelity and query accounting. This allocation covers the materially affected boundaries; another reviewer merely repeating a boundary would add no missing expertise.

The b7a41d7be-to-candidate diff changes only plan/task records, so its production/test execution evidence remains applicable. This does not supply assertions or exact execution records absent from that evidence. Historical RED order is not required. Current AGENTS.md and the approved spec require no benchmark.

## Proposal disposition

| Proposal | Result | Retained finding or reason |
|---|---|---|
| DOMAIN-1 | CONFIRMED | FIND-TASK-005-1 |
| UI-1 | CONFIRMED | FIND-TASK-005-2 |
| UI-2 | CONFIRMED | FIND-TASK-005-3; the Limits-only ruling does not waive budget fields |
| UI-3 | REVISED | FIND-TASK-005-4; preserve the existing cooldown owner and distinguish unknown/credential/cooldown presentation, without adding an admission health judgment |
| B-1 and DOMAIN-3 | CONFIRMED, consolidated | FIND-TASK-005-5; one connected proof gap, not two defects |
| DOMAIN-2 | CONFIRMED | FIND-TASK-005-6 |
| B-2 | CONFIRMED | FIND-TASK-005-7; retain batch passes as useful evidence, require only missing exact/check records |
| B-3 | CONFIRMED | FIND-TASK-005-8; explicit per-item documentation gate |

No new blocking finding was introduced by validation.

## Retained findings

### FIND-TASK-005-1 — INCORRECT: warm unhealthy-policy refusals are not recorded

Authority: REQ-017 authenticated policy refusals; REQ-018 unhealthy-state refusal; architecture/wyrd-design.md Gateway quota enforcement.

Location: crates/wyrd/wyrd-server/src/components/gateway/invocation.rs:1355-1360. Supporting path: govern:561-580, GatewayLedger::admit at ledger.rs:427 and :536-539, GatewayUsage::admit at usage.rs:346-382 and refused at :766-770.

An authenticated caller invokes a quota/budget-covered call with a warm tenant snapshot while the usage view is missing, stale, or its pending accounting is full. Enforcement correctly returns retryable WYRD_SERVER_503_SERVICE_UNAVAILABLE before dispatch. govern calls record_refusal, but its blanket ServiceUnavailable exclusion returns before the cached snapshot or metadata stage is considered. The exception documented for drain/cold-snapshot unavailability also suppresses this genuine policy refusal. No call row or recording attempt is made, concealing refused traffic during unhealthy enforcement.

Correction boundary: distinguish this enforcement refusal at the invocation/refusal owner while preserving the 503, zero dispatch, no quota charge and nonblocking metadata attempt. Do not record unauthenticated traffic or change quota semantics. Closure: a focused connected Gateway journey drives the warm-snapshot unhealthy refusal, reads its Bifrost row and verifies refused=true, the exact stable code, zero attempts and no payload; existing recovery behavior remains intact. Reuse existing invocation/usage fixtures and status/Bifrost clients, without a new recording API.

### FIND-TASK-005-2 — MISSING: investigation UI exposes no recording freshness or loss health

Authority: REQ-018 recording freshness and REQ-017 visible recording loss/health; S01c, S04a and S05b.

Location: crates/wyrd/wyrd-server/wyrd-ui/src/routes/t/[tenantKey]/settings/(admin)/gateway/+page.server.ts:67-72 and gateway/Overview.svelte:31-138.

An administrator opens Overview after metadata loss or stale recording. The load obtains deployments and analytical rows only. Neither Overview nor another Gateway tab renders the existing status recording fields. Consequently the administrator cannot distinguish low usage from missing records using the investigation UI, although GatewayStatusView supplies staged/dropped counts and last stage/drop facts.

Correction boundary: consume that existing public status owner in the investigation UI, preserving replica scope and explicit unknown/unavailable states. These are recording facts, not a new completeness guarantee for Bifrost. The mock cannot waive explicit required behavior. Closure: a focused production-BFF browser journey verifies actual status-owner recording facts and unavailable/unknown presentation. Reuse the status contract and existing Gateway page; no queue, store or persistence wait is needed.

### FIND-TASK-005-3 — MISSING: budget remaining allowance, reset and refusal are discarded

Authority: REQ-018; S04b. The midpoint ruling exempts the mock Limits card's consumption/remaining/reset columns only.

Location: gateway/Controls.svelte:121-130 and :204-240 in the production UI tree. The load already supplies status quotas at gateway/+page.server.ts:105.

A configured day/month budget has enforcement-owned consumed, remaining, resets_at and refusal_code values. Opening Controls retains only consumed/currency/refreshed_at through spent and renders editable amount plus known cost so far. Remaining, reset and refusal are absent despite available server fields. A user investigating budget refusal cannot inspect when it resets or its refusal reason here.

Correction boundary: project the omitted budget enforcement facts through existing Controls presentation, keeping stored enforcement state distinct from unsaved draft amount, showing unknown values honestly, and retaining approximation/freshness. Preserve the accepted Limits card. Closure: a focused real browser journey checks known and missing budget fields against the public status response. No policy or cluster-ceiling changes are required.

### FIND-TASK-005-4 — INCORRECT: deployment UI invents admission and credential remediation

Authority: REQ-001 unavailable/denied presentation; REQ-018 honest state and replica-local cooldown. The accepted cooldown-pill difference authorizes the fact, not a fabricated key failure.

Location: gateway/Deployments.svelte:21-29 and :65-74 in the production UI tree.

First, when deployment listing succeeds but credentials or status fails, credentialState is unknown, cooling defaults false, and state falls through to green Admitting calls. Both independent problems are discarded. The UI thus represents unavailable inputs as healthy admission, potentially even for a revoked key.

Second, when an active-key deployment is cooling down after provider failure, its detail uses the cooldown reason but appends the credential-only statement that calls are refused until it uses an active key. The valid key is already active; replacing it is not the recovery action. Cooldown is replica-local and must remain described as such.

Correction boundary: preserve unknown/unavailable inputs and distinguish credential refusal from the existing replica-local cooldown state in row/detail copy. Do not build a new health/admission algorithm. Keep Secrets identity/lifecycle intact. Closure: focused component assertions cover partial read failures and active-key cooldown; a bounded real browser path proves the delivered status projection. Existing successful/revoked-key behavior remains preserved.

### FIND-TASK-005-5 — EVIDENCE_GAP: saturation proof does not connect call, stage failure and public loss health

Authority: REQ-017 and its acceptance observations; S01c; AGENTS.md journey proof rule.

Locations: TASK-005 S01c; outbox.rs::large_items_shed_on_bytes_before_items; gateway/recorder.rs::recording_counts_are_per_tenant; gateway/pg_invocation_tests.rs:3853 and :3958; gateway_inference/status.rs:156.

Required scenario: successful metadata-only calls encounter actual recording saturation/failure; calls finish without recording-capacity waits, and the owning tenant observes loss/health without affecting another tenant.

Available assertions separately prove generic stage rejection, manually updated recorder counters, and successful invocation with an unavailable Scribe. The public status journey asserts only staged=2/dropped=0. The payload-slot test still accepts metadata. None drives a rejected metadata row from a real Gateway call into public loss status while asserting successful completion. All supplied tests could pass if this integration seam stopped reporting loss. Source supports intended wiring but is not executable proof of this runtime promise.

Correction boundary: provide existing credible connected evidence or add/extend one focused Gateway server/SDK journey using current outbox/Scribe fixtures. Assert unchanged success/no capacity wait plus tenant-scoped dropped reason/time through status. A deterministic lower-tier capacity-injection seam may supplement the journey. No production change is required unless proof exposes a defect; no new queue/API, synthetic host load or benchmark is requested.

### FIND-TASK-005-6 — VIOLATION: catalog SQL proof silently succeeds without its environment

Authority: crates/wyrd/wyrd-sql/AGENTS.md Tests explicitly prohibits silent environment-variable skips; root AGENTS.md gate integrity.

Location: crates/wyrd/wyrd-sql/tests/integration/pg_gateway_prices.rs:11-28.

Selecting catalog_revisions_are_deduplicated_pinned_and_operator_only without WYRD_DATABASE_URL returns success before starting PgFixture. The selection can be green without any persistence or isolation assertion. This is a new explicit false-success path, independent of this review's Docker limit. Correctly configured prior execution remains usable evidence.

Correction boundary: remove the success guard and use existing PgFixture setup/failure behavior. Closure: execute the exact selected integration test through repository-managed Postgres; missing required setup must fail rather than report success. No fixture replacement, production change or alternative skip is justified.

### FIND-TASK-005-7 — EVIDENCE_GAP: required exact-focused and projection/boundary check records are missing

Authority: revised TESTING.md Named tests; revised changes/spec-driven-development.md Test command precision; TASK-005 verification/handoff and REQ-030.

Location: TASK-005 evidence commands beneath S01a-S03d, S04b and verification/handoff.

The task names Rust status/pricing, server, spec, adapter and outbox tests but records module/package selections rather than the required exact test selections. Named Python/TypeScript proof likewise selects files rather than exact tests. Browser, MCP and CLI evidence already has focused selectors and need not be repeated merely for this finding. codegen:check and check:tenant-isolation are required owning checks, but their final successful candidate-equivalent executions are not recorded; a diagnosed/fixed red boundary check does not itself record green.

Correction boundary: attach available exact-focused results and required successful projection/boundary check records from candidate-equivalent source, or execute only the missing selections/checks. Batch exact nextest expressions and reuse native artifacts; preserve existing batch passes. This requests no historical RED, broad integrated journey rerun or production churn. The absence of records is not a claim that these checks fail.

### FIND-TASK-005-8 — VIOLATION: two new Rust methods lack mandatory rustdoc

Authority: root AGENTS.md Code and agent_docs/rust.md Rustdoc explicitly cover every new item regardless of visibility and block missing documentation.

Locations: crates/wyrd/wyrd-server/src/components/gateway/recorder.rs:27, GatewayRecorder::default; crates/wyrd/wyrd-server/src/config.rs:3097, GatewayPriceCatalogConfig::default.

Both newly introduced methods lack rustdoc. The documented enclosing types do not satisfy the explicit per-item rule. Correction is bounded documentation of the empty recorder state and default catalog configuration/invariants, with no behavior/test changes. Closure is source inspection plus applicable format/lint verification, not a new runtime test.

## Reconciled coverage matrix

PASS below describes the cited behavior/proof, not task acceptance while other rows fail. FIND-TASK-005-7 separately qualifies required execution records; it does not erase credible reported batch results.

| Requirements / existing scenarios | Implementation and meaningful proof | Result |
|---|---|---|
| REQ-017 / S01a | Invocation/capture/outbox metadata-only path; Rust status journey reads actual capture-disabled call and 429 refusal rows, usage and attempts; server capture-slot test proves metadata does not reserve payload capacity | PASS |
| REQ-017 / S01b | Adapter first-content test; server payload/storage/deadline/stream/cancellation assertions; TS fully consumed stream status; warm unhealthy 503 policy refusal excluded at record_refusal | FAIL: FIND-TASK-005-1 |
| REQ-017 / S01c | Outbox rejection and recorder counters individually tested; no connected producer-to-public-loss proof; UI lacks recording facts | FAIL: FIND-TASK-005-2, FIND-TASK-005-5 |
| REQ-017 / S02a-S02b | CallFacts/CallCapture bounded attempts; real retry/fallback produces one logical call; adapter normalization and pricing subset/tier assertions prevent overlapping charge | PASS |
| REQ-019 / S03a-S03c | Background catalog, PriceBook, snapshots/ledger dual valuation; real pricing journey compares prospective activation, pinned budgets, immutable earlier costs/provenance, policy update, override and last-good behavior | PASS for behavior; SQL gate qualified by FIND-TASK-005-6 |
| REQ-019 / S03d | Real pricing journey executes unbudgeted unpriced work and rejects budget-covered unpriceable work with stable outcome/code | PASS |
| REQ-018 / S04a | Production BFF browser flow reads real calls, sets/removes overrides, saves section-preserving limits/budgets, denies reader mutation; recording investigation absent | FAIL: FIND-TASK-005-2 |
| REQ-018 / S04b | Enforcement-owned status and Rust/Python/TS/HTTP/MCP/CLI projections; Rust/Python quota assertions include consumption/remaining/reset/refusal; UI Budgets drops required fields and Deployments misrepresents unavailable/cooling state | FAIL: FIND-TASK-005-3, FIND-TASK-005-4 |
| REQ-001, REQ-018 / S05a | Secrets owns existing lifecycle; browser credential-context round trip; no duplicate store or secret readback | PASS |
| REQ-001 / S05b | Mock source comparison and accepted rulings; recorded production/mock light/dark 1440/390 captures and overflow assertion; deployment unavailable/cooldown presentation incorrect | FAIL: FIND-TASK-005-4 |
| REQ-030 / connected public contracts, SQL and authority | Shared typed status and first-class projections inspected; architecture updated; operator-only persisted catalog; required execution records, SQL skip integrity and item docs remain incomplete | FAIL: FIND-TASK-005-6, FIND-TASK-005-7, FIND-TASK-005-8 |
| Plan mandatory Bifrost query audit / S04a | Actual page loads, interactions, query builders, nodeExecutor and server query context independently traced; query-count regression assertions present | PASS |

## Query reconciliation

Actual initial-load Bifrost counts: Overview 2, Controls 1, Deployments 0, Pricing 0, Secrets 0. Corresponding Gateway REST reads are 1, 7, 4 and 3. Overview range/deployment navigation repeats its two queries. Successful Controls saves reload its one query; successful Pricing saves add none. Draft edits/validation refusal add none. Opening/closing deployment/model details within an already loaded tab adds no read: the load tracks tab and Overview filters, while detail selections use client URL state; document reload uses the normal tab counts. Actions contain no hidden Bifrost reads. The detailed final interaction table is in task-review-ui.md.

Verified bound base-scan started_at intervals, tenant catalog context derived from the authenticated session, bound deployment selection, concurrent independent queries and SQL-side grouped counts/cost/token sums/exact percentile_cont. Two Overview scans operate on different cardinalities (logical call versus unnested usage); no concrete safe duplicate/combinable-read defect was established. Shape code assembles grouped outputs and presentation ratios rather than aggregating raw calls. No N+1, missing required regression test or additional query blocker remains. The accepted count FILTER workaround and select-width ruling are preserved. No additional unjustified mock-only deviation was established.

## Focused closure runners and limits

- FIND-TASK-005-1 and FIND-TASK-005-5: existing real Gateway SDK/server journey owners, repository Postgres wrapper, exact test selection after the implementer confirms actual test names. Server seam runner is cargo nextest run --locked -p wyrd-server --lib; public Rust journey runner is cargo nextest run --locked -p wyrd-ai --test integration -P journey --run-ignored=all. Run through mise and scripts/postgres/with-test-postgres.sh with required migrations. Reuse lower-tier fixtures only for deterministic fault injection, not as a replacement for public observable proof.
- FIND-TASK-005-2 through FIND-TASK-005-4: focused Gateway production-BFF case in src/lib/ui-pages.integration.test.ts under WYRD_UI_INTEGRATION=1 and repository Postgres; narrow gateway.test.ts component assertions supplement negative projections. Use the existing pnpm test/vitest runner through mise, then applicable UI check after UI changes.
- FIND-TASK-005-6: exact existing SQL selection test(=pg_gateway_prices::pg_tests::catalog_revisions_are_deduplicated_pinned_and_operator_only), package wyrd-sql, target integration, under mise and the Postgres wrapper with migrations. No broad SQL suite is necessary for this guard deletion.
- FIND-TASK-005-7: only missing exact named selections and candidate-equivalent successful required projection/boundary records, including codegen:check and check:tenant-isolation. New test names/selectors are implementation evidence, not invented by review. Reuse existing valid results and native builds.
- FIND-TASK-005-8: local rustdoc and affected format/lint checks; no runtime test.

Docker socket access is denied; the UI specialist's focused pnpm execution failed during dependency setup with ERR_SQLITE_ERROR before tests ran. These are execution limits, not product findings. No independent Postgres/browser/Cargo execution was claimed. Supplied behavioral results and actual assertion/source inspection establish the passing portions above. No unavailable external input prevents the settled in-scope corrections, so FIX_REQUIRED, rather than BLOCKED or SPEC_REVISION_REQUIRED, is appropriate.
