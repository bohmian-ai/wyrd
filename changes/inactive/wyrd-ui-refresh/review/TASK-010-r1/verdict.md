# TASK-010 r1 verdict

FIX_REQUIRED

## Immutable subject and authority

- Change: `wyrd-ui-refresh`; task: Gateway cache fills and coordination metadata.
- Base: `212871fffa739e37c2d70fe909179bd67b7dd455`.
- Candidate: `6acec0c9ed76049adc415657a27489d3699e95a1`; detached HEAD remained
  unchanged throughout review.
- Reviewed range: `git diff 212871fff 6acec0c9e` (48 files).
- Approved spec: revision 5, read through
  `git show change/wyrd-ui-refresh:changes/active/wyrd-ui-refresh/spec.md`.
  Authority branch resolved to `9f1b73b4db76ca91441de614f39bd0ab2b8d0b59`.
  The candidate's revision 4 spec copy was not substituted for revision 5.
- Original requirement packet:
  `git show change/wyrd-ui-refresh:changes/active/wyrd-ui-refresh/tasks/TASK-010-gateway-cache-remediation.md`;
  candidate closure table and wait audit were assessed as implementation claims.
- Accepted diagnosis:
  `changes/active/wyrd-ui-refresh/review/gateway-diagnosis/r2-report.md`, scoped
  to N3, N4, N5, F4, F2, N1a/b/c, N2, F5, F7. F6 remains TASK-005.
- Governing references: current maintainer instructions; 2026-11-26 Gateway
  cache/storage/testing rulings in implementation-plan.md; root AGENTS.md and
  wyrd-sql/AGENTS.md; changes/spec-driven-development.md; TESTING.md;
  agent_docs/index.md and maintainer-style.md; applicable Gateway quota,
  pricing/credentials, Postgres tenant-binding and nonblocking-audit authority
  in architecture/wyrd-design.md and architecture/wyrd-security-posture.md.
  No benchmark gate was imposed.

## Independent coverage and navigation

The primary behavior review covered assigned requirements, callers, assertions,
deadlines, credential preparation, user journeys and remaining repository rules.
A separate invariant review covered Flights, authority, root/API-key and
metadata-cache concurrency. A separate domain review covered SQL capability
types, tenancy, spend cutover/publication, notifications and batch projection.
A separate maintainer review covered proportionality and candidate/base failure
classification. A fresh validator independently reconciled every proposal and
coverage. Discovery reports were returned in-session rather than written as
extra files, honoring the requested record restriction.

These assignments cover the materially affected shared lifecycle, security,
persistent data, maintainability and recovery boundaries. Separate repo/system
reviewers were omitted because those boundaries were explicitly assigned above;
the primary retained unassigned repository-rule coverage. No selected review or
validation was missing. This is the first review of this candidate, not a
remediation closure round.

Navigation map: ingress/auth extractors → API-key exchange and AuthorityCache
root/current grants → GatewaySnapshots configuration/metadata → selected-secret
completion and pinned catalog → in-memory usage admission/settlement → provider
dispatch and Bifrost recording. Background owners persist absolute usage totals
and receive listener invalidations. SQL migrations/queries own spend cutover,
forced RLS, notifications and batch projection. Inline owner tests, PostgreSQL
seam tests, Rust SDK ingress journeys and HTTP provider journeys supply distinct
proof tiers; old broad gateway tests were also inspected.

## Reconciled acceptance matrix

PASS below means the stated row's supported behavior/evidence passes, not that
unexercised variants were inferred from a test name. Retained findings qualify
the affected rows. Detailed findings appear only in findings-validation.md.

| Requirement / task scenario | Implementation and actual assertion / execution evidence | Result |
|---|---|---|
| N3: first-use usage read-through, admission deadline, warm path | invocation/ingress deadline and usage.ready; SDK first calls succeed, quota exhaustion refuses with no extra dispatch; component coalescing observes one read and isolated warm readiness zero SQL. Request-wide warm proof is absent (FIND-TASK-010-4). | FAIL |
| N4: remote preparation, shared current snapshot | credential completion and snapshots/open paths; HTTP remote-preparation journey passes four cold requests, one decrypt and exact upstream key; real KMS failure/recovery retains genuine refusal. Superseded cold snapshot and competing reload paths remain (FIND-TASK-010-1/-2). | FAIL |
| N5: superseded authority recovery | AuthorityCache acquisition/predates/confirmation use shared revision reload; PG superseded-authority and SDK current-authority tests pass. Journey verifies unrelated change still permits and real grant removal refuses. | PASS |
| F4: aggregate spend, admission/settlement, cutover/drain | usage/ledger + gateway_admission SQL; real pre-migration fixture preserves settled lower/higher, open, ended-period and other-tenant spend, removes old ledger/functions; absolute two-server totals/retry/read-only/isolation tests pass. Restart journey checks 0.038 spend and two Bifrost 0.019 costs. Cancellation can make normal drain skip spend (FIND-TASK-010-3). | FAIL |
| F2: root/attribution caching and recovery | AuthorityCache root slots and GatewaySnapshots Card-kind slots; SDK cold/warm calls attribute to Agent and refuse outside-root Card; existing owner tests retain graph bounds/foreign-root denials. Superseded absence and delayed fill remain (FIND-TASK-010-1/-2), full SQL proof absent (-4). | FAIL |
| N1a: key/root exchange coalescing | API-key cache uses Flights; four concurrent ingress calls succeed and retain four separately attributed call rows. Missing inner recheck/publication ordering permits duplicate exchanges (FIND-TASK-010-2). | FAIL |
| N1b: authority fill coalescing | AuthorityCache PG test observes one load for eight cold authorizations, zero warm loads and a current acquire after notification. Generic failure/cancellation tests execute once at Flights owner. Empty auth inline selector is not missing generic proof. | PASS |
| N1c: stored catalog revision sharing | Catalog revision Flights; PG distinct cold tenants share one revision SELECT, held pin hits without SQL, immutable revision stays pinned. Recorded focused catalog test passes. | PASS |
| N2: exchange invalidation, expiry, tenant/root separation | API-key epochs/listener; revocation journey observes 401 within propagation; inline fixed-expiry/isolation coverage retained. Completed-entry eviction test does not race an in-flight exchange (FIND-TASK-010-4). Native retired-key 401 expectation is required. | FAIL |
| F5: catalog/shared usage notifications | Existing listener extended, identifier payloads and commit-only triggers; catalog/usage PG tests reach committed state before idle polling, read-only refresh writes no aggregate, SDK two replicas consume 2 then refuse next with upstream count 2. Source shows background reload, distinct-change notification and no read/write loop. Failed in-flight cold/reload lifecycle is covered by FIND-TASK-010-1/-2; normal background usage semantics are preserved. | FAIL |
| F7: metadata-only batch persistence and cached lookups | Pure projection retains id plus five allowed members; actual pre-projection SQL fixture backfills exactly, keeps pending NULL, rejects fuller UPDATE; live journey relays request_counts and lists projection. Batch-row PG test observes concurrent single SELECT, warm zero SQL, committed status update. Generic file/page/negative slot lifecycle shares the defective owner (FIND-TASK-010-1/-2). | FAIL |
| SQL/RLS and storage boundaries | New spend table ENABLE/FORCE RLS with tenant and migrator-only operator policies; production uses TenantConn, caller commits, absolute UNNEST upserts keyed by tenant/subject/period/server. Tenant-prefix indexes and live period/window bounds constrain scans; PostgreSQL derives coordination times. No added per-call SQL ledger or full provider object persistence found. | PASS |
| Repository rules and proportionality | Reviewed changes retain owning structs and existing Wyrd errors; no concrete additional rustdoc/error/struct-centered blocker found. Flights centralizes lifecycle, typed metadata slots extend existing snapshots; migration, projection and journey tests protect distinct tiers. Concrete duplicate load path is FIND-TASK-010-2, not a separate size/style finding. | PASS |

The wait audit is only partly accepted: source supports memory hits in the
inspected individual cache branches, in-memory admission/settlement, remote
preparation outside a transaction and per-server aggregate persistence. It does
not establish the required whole-request zero-SQL assertion, correct successor
handling, universal coalescing or cancellation-safe publication. No operational
99% hit-rate measurement is claimed. No copied single-flight implementation was
found; incomplete use of the shared owner is nevertheless a defect.

## Execution evidence and limits

Recorded evidence root:
`/tmp/claude-1000/-home-thorrester-Documents-GitHub-wyrd-worktrees-wyrd-ui-refresh/962c14f9-149f-4ef2-a27f-dd4a8e50721f/scratchpad/`.

The final2 logs report passing focused selections: 5 server inline, 5 server PG,
3 auth PG, 3 SQL integration, 7 SDK ingress and 2 HTTP gateway tests. Additional
recorded lanes pass 61 server PG, 111 auth PG, 24 SDK gateway and 5 SQL gateway
tests. Passing existing tests does not close the missing assertions or races.

Direct candidate verification during review:

```text
mise exec -- cargo nextest run --locked -p wyrd-runtime --lib -E 'test(/^flights::tests::/)'
3 passed, 72 skipped; run d7d7406f-bf63-46c4-ba3a-e38df24f6b59
mise exec -- cargo nextest run --locked -p wyrd-runtime --lib -E 'test(/flights::tests/)'
3 passed; run f1474204-790b-4313-a4ea-eae9f88648a8
mise exec -- cargo fmt --all -- --check
exit 0
git diff --check 212871fff 6acec0c9e
exit 0
```

The executed Flights tests assert concurrent coalescing, failure sharing/retry,
initializer cancellation with peer takeover and last-participant cleanup. They
justify omitting duplicated generic lifecycle tests from wyrd-auth, not omitting
cache-specific epoch/recheck assertions. A duplicate root Flights command was
cancelled while waiting for the build lock; it was not counted as evidence.

The supplied review-TASK-010-r1-checks.log starts with workspace Clippy and ends
`exit 0`; it was inspected rather than rerun. Recorded dependency and tenant
checks pass. final2/summary contains `fmt-clean exit=1`; the direct candidate
format check above establishes current formatting without rewriting source.
PostgreSQL and Vault journeys were not rerun during review; conclusions use
recorded execution plus independently traced source/assertions. There was no
sandbox tool denial requiring an inferred pass. No benchmark ran.

## Reported broad failures and owning fixes

The separate `scratchpad/base-run.log`, nextest run
`3460b14c-114f-443c-ab8d-30310fe8adb0`, shows the same four failures from its
base source tree. Candidate comparison is final2/broad-testing-gateway.log.
Base behavior was checked in source; pre-existence is not accepted merely from
the implementer's statement.

| Failure | Classification and evidence | Owning correction |
|---|---|---|
| compatible::configured_gateway_headers_are_authorized_and_captured | Pre-existing, not worsened: base lines 352–355 / candidate 54–57 show the same five answered rows plus three refusal rows. Base record_refusal already stages refused metadata. | TASK-005 / REQ-017 capture proof: compatible.rs:488–517 and shared settled-call projection should select answered rows where that population is intended, and assert refusal metadata separately. Preserve recording. |
| resilience::gateway_capacity_paces_streams_isolates_tenants_and_recovers | Pre-existing, not worsened: base 2621–2624 / candidate 2660–2663 both show 12 rows versus 9. Three refusal rows contradict an unchanged answered-only assertion. | Same metadata proof owner; resilience.rs:1394 should distinguish nine answered and three refused calls and verify both. |
| native::gateway_api_key_exchange_is_scoped_cached_and_revocable | Pre-existing capture assertion, with a necessary TASK-010 expectation change: base 2534–2537 gives 8 versus 6, candidate 2234–2237 gives 7 versus 6. N2 removes one successful post-retirement call; candidate output has five usage arrays plus two null refusal entries. This does not indicate a production regression, but the changed journey's answered count also needs reconciliation. | harness.rs:530–565 settled_calls/settled_usage and native.rs:977: separate answered/refused populations and update answered count for N2; assert refusal metadata independently. |
| peer::oracle_only_gateway_captures_through_the_peer_scribe | Pre-existing, not worsened: base line 93 / candidate 2344–2345 decode timing null before the intended partial-model semantic check. peer.rs is unchanged. | Peer fixture submit_partial_resolved_model, peer.rs:114–144: supply required timing structure before intentionally invalid resolved_model.model; preserve semantic refusal assertion. |
| vault::vault_credentials_rotate_and_fail_closed_when_the_latest_version_goes_away | Environment limit, no demonstrated TASK-010 cause: candidate 2571–2574 reports missing VAULT_TOKEN. | Existing managed Vault lifecycle; run mise run test:gateway:vault with its dev root token. |
| vault::vault_refuses_bad_references_and_fails_closed_on_denied_or_unreachable_reads | Environment limit, no demonstrated TASK-010 cause: candidate 4527 onward reports unhealthy dev Vault for 30 seconds at vault.rs:128. | Same managed Vault lifecycle with healthy service. |

These six failures are not passing proof and remain to be corrected/executed by
their stated owners. They are not relabeled as new TASK-010 production defects.
The native 401 change strengthens conformity to N2; the old 60-second
post-retirement expectation contradicted delivered invalidation.

## Required disposition

Validated blockers: FIND-TASK-010-1, FIND-TASK-010-2, FIND-TASK-010-3 and
FIND-TASK-010-4, recorded once in findings-validation.md.

Remediation: TASK-010-R1-cache-fill-and-spend-publication.md. It repairs existing
owners and bounded proof; it does not redesign the capability, add a benchmark,
require a strict cross-replica ceiling, or pull F6 into TASK-010.

Source and tests were not edited, committed or pushed. Only the three requested
review records were written. Task completion is not granted.
