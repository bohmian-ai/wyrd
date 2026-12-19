# TASK-001-R2 — Independent remediation candidate review

**Verdict: `PASS`**

All three outstanding findings are closed. The nine previously closed findings retain their disposition. No validated blocking finding remains.

TASK-001 satisfies its assigned acceptance requirements under approved SPEC-platform-console revision 4. TASK-002 may proceed.

## 1. Immutable subject

| Field | Identity |
|---|---|
| Repository | `/Users/stevenforrester/Documents/GitHub/wyrd` |
| Branch | `spike/platform-console` |
| Specification | `SPEC-platform-console`, revision 4, approved |
| Original task | `changes/active/platform-console/tasks/TASK-001-transport-host.md` |
| Prior verdict | `changes/active/platform-console/review/task-001-02/verdict.md` |
| Remediation task | `changes/active/platform-console/review/task-001-02/TASK-001-R2-credential-and-verification-closure.md` |
| Pre-cutover inventory | `72a548213f7b9a7476c654f0959038dda77a04fe` |
| Original base | `8b9714377d452a0429e68c11a2522d76be153441` |
| Original candidate | `4c3a7b885eedbb900c90d784e05ee2c71451c944` |
| First remediation candidate | `13fb3fb7563c12a897eab501f069a965aba0e079` |
| Prior review record | `7514a6e5da54bfd4301339b4301e28017d9215e0` |
| Current remediation candidate | `556ba5b376182bd5df6057ae2e51d360461c0a7b` |
| Review | `task-001-03` |
| Verdict path | `changes/active/platform-console/review/task-001-03/verdict.md` |
| Further remediation | None |

All supplied identities resolve to the expected commits and are ancestors of the current candidate. HEAD remained pinned and the working tree remained clean.

| Review range | Files | Insertions | Deletions |
|---|---:|---:|---:|
| `13fb3fb75..556ba5b37` | 8 | 917 | 48 |
| `7514a6e5d..556ba5b37` | 6 | 323 | 48 |
| `8b9714377..556ba5b37` | 276 | 11,157 | 2,699 |

The intervening review commit contains the prior verdict and R2 task. The governing specification and architecture authorities remain unchanged.

## 2. Governing authority and scope

The review applied the following sources.

- Root `AGENTS.md` and applicable directory instructions.
- `changes/active/platform-console/spec.md`, approved revision 4, particularly RT-1–3, READ-1–3, DATA-1, PERF-1–2, STORE-2, AC-1, AC-I and AC-P.
- `changes/active/platform-console/acceptance.md:351–358`.
- `changes/active/platform-console/design/ui-architecture.md`.
- Original TASK-001, TASK-001-R1, TASK-001-R2 and both prior verdicts.
- `architecture/wyrd-design.md:1014–1017`.
- `architecture/wyrd-security-posture.md`.
- `architecture/operations/deployment-and-release.md`.
- `changes/spec-driven-development.md:502–563`.
- `changes/implementation-execution.md:195–203,228–232`.
- `agent_docs/maintainer-style.md`.
- `TESTING.md`, particularly family lanes and gated journeys.

The review covers closure of FIND-001-4, FIND-001-11 and FIND-001-12, the complete remediation delta, affected callers and consumers, and the continued applicability of previous acceptance evidence.

No nested repository instructions apply specifically to the six R2 implementation and evidence files.

Browser application replacement, final image replacement, later permission redesign and other future task assignments remain outside this decision.

## 3. Independent review assignments

| Reviewer | Assigned boundary | Report |
|---|---|---|
| `ponytail-rev` | Fresh independent remediation validation covering all three outstanding findings, affected credential and transport paths, verification dependencies, regression registration, carried evidence and wait accounting | `findings-validation.md`, returned in memory |

The independent validator inspected the pinned source, actual remediation diff, original requirements, prior closure evidence, affected consumers and available execution records.

The credential correction changes the restoration predicate within the existing owner. The exchange, persistence, discovery and concurrency mechanisms remain in place. The verification corrections reuse existing native builds, gateway fixtures and PostgreSQL lifecycle management.

The prior review supplied specialist coverage of credential lifecycle and repository verification boundaries. R2 introduces no new credential authority, concurrency mechanism, durable store, server lifecycle, SQL boundary or ingress implementation requiring additional specialist discovery.

The selected validator returned a complete report. No new blocking proposal required separate focused validation.

## 4. Reconciled coverage matrix

### R2 closure

| Requirement and finding | Implementation and verification evidence | Result |
|---|---|---|
| RT-2, AC-1, R2 §1 — FIND-001-4 | `credentials_file.rs:154–170` requires the configured key, matching issuing-key digest and matching origin before restoring a machine bearer. `auth.rs:878–887,1132–1139,1336–1345,1442–1452` exchanges the resolved credential on a miss. `credentials_file.rs:188–226` rechecks the key under lock and atomically replaces the grant. Four legacy-profile regressions distinguish the previous reader. Recorded 37/37 focused client tests. | PASS |
| RT-2, R2 §1 — FIND-001-4 recovery | `auth.rs:1180–1249,2664–2790,3090–3144` retains coordinated reactive exchange, refusal propagation, discovery-outage behavior, bare-bearer refusal and shared failed discovery with retry. `wyrd-runtime/src/flights.rs:53–58` shares the complete result. | PASS |
| Acceptance line 358, R2 §2 — FIND-001-11 | `mise.toml:1721–1731,1761–1765` requires both native builds and all four compiler checks. `testing/index.d.ts:18` consumes the generated testing declaration. Complete `mise run ts:typecheck` recorded exit 0 in 536 seconds with regenerated `testing/native.d.cts`. | PASS |
| RT-2, RT-3, AC-1, R2 §§1–2 — Rebuilt SDK consumers | Rebuilt Python and TypeScript bindings. `scripts/server/test-sdk-transport.py` recorded 9/9 local transport cases across Rust, Python and TypeScript, including derived, overridden and refused endpoints. | PASS |
| RT-3, AC-1, R2 §3 — FIND-001-12 | `mise.toml:893–910` checks Caddy availability, rebuilds dependencies, establishes PostgreSQL, migrates and executes the gateway application and streaming checks. `TESTING.md:267–274` documents the command. Recorded successful execution and visible missing-Caddy failure. | PASS |
| RT-3, AC-1, R2 §3 — Gateway application and cancellation | `scripts/server/test-sdk-transport.py:71–211,216–273,363–377` exercises HTTP/2, trusted and untrusted upstreams, terminal gRPC trailers and authenticated SDK traffic. `pg_router_smoke.rs:2754–2780,2910–2967` exercises progressive delivery, cancellation, admitted-query release and memory release against a drained control. Recorded all three SDKs and 2/2 streaming tests. | PASS |
| DATA-1, PERF-2, R2 §4 — Preserved boundaries | The production change is confined to the shared client's machine cache reader. Existing server authorization, routing, recording, append and persistence boundaries remain unchanged. | PASS |

### Carried-forward acceptance evidence

The following rows retain the source-backed evidence from `task-001-02` and its incorporated original review. R2 changes neither their governing requirements nor the implementation dependencies underlying those observations, except where refreshed SDK evidence is expressly identified above.

| Requirement and finding | Retained implementation and evidence | Result |
|---|---|---|
| RT-2, STORE-2, AC-1 — FIND-001-1 | Rust SDK integration support and raw product callers. Tenant-scoped requests, cross-tenant refusal, trace attribution, fresh-token success and expired-token refusal. Recorded 12/12 Rust journeys and 1/1 identity journey. | PASS |
| RT-1, READ-2 — FIND-001-2 | `http/router.rs:413–417`, `http/middleware/authenticate.rs:275`, `pg_router_smoke.rs:2980`. Private response policy covers protected operations, refusals and early failures while preserving public policies. | PASS |
| RT-2, AC-1 — FIND-001-3 | Client Bifrost gRPC selection, server `grpc/mod.rs:389–493` and `write_read.rs:2173+`. Conflicting selections rejected before admission. Recorded Scribe 11/11. | PASS |
| PERF-2, DATA-1, AC-P — FIND-001-5 | `authority.rs:786,895`, storage `routes.rs:888+` and URL consumers. Lazy route binding, shared cold lookup and zero unnecessary directory statements on unselected paths. | PASS |
| RT-2, AC-1 — FIND-001-6 | Corrected onboarding commands, generated documentation and `identity_e2e.rs:2673+`. CLI-issued credentials, former-header refusal, provider sign-in and activation. | PASS |
| RT-3, AC-1 — FIND-001-7 | Existing gateway application and streaming evidence refreshed through the registered R2 ingress lane. | PASS |
| PERF-2, DATA-1, AC-P — FIND-001-8 | `pg_verification_routes.rs:1988+`. Useful verification and Oracle results during delayed recording, pending-work observations and eventual correlated audit retention. | PASS |
| RT-1, RT-2, READ-2 — FIND-001-9 | `pg_verification_routes.rs:3167–3318`. Successful scoped publication downloads, exact bytes, nested URLs and refusal controls. | PASS |
| RT-2 — FIND-001-10 | `pg_principal_roles.rs:3171+`. Restricted delegated bearer, one private discovery, correct tenant, permitted reads and refused unauthorized operation. | PASS |
| RT-2 — Grants and renewal | Typed tenant grants, platform omission, device redemption, rollback, saved human login and renewal controls. | PASS |
| RT-2 — Endpoint selection and discovery | Constructor, saved, environment and derived precedence. Human and Service discovery, coalescing, failure discard and identity replacement. | PASS |
| RT-2, STORE-2 — Route cutover | Fixed 286-operation inventory, served OpenAPI, matching and conflicting route controls, retired-route refusal and protocol exclusions. | PASS |
| RT-2 — Shipped consumers | CLI lifecycle, MCP discovery and execution, shared uploads, browser-session callers and supported SDK transport journeys. | PASS |
| RT-1 — HTTP serving | Protected misses, API isolation, downloads and private response controls. | PASS |
| RT-3 — Deployment | Configured public origin, spoofed-forwarding controls, native TLS rotation and restart, peer isolation and graceful shutdown. | PASS |
| READ-1–3, AC-P — Discovery budgets | StatementCapture at one and fifty records, independent submission observations and indexed EXPLAIN against 5,000 rows. | PASS |
| PERF-2 — Warm direct verification | Useful verdict, zero warm execution SQL and cold-target control. | PASS |
| PERF-2 — Warm Oracle | Useful result, separate authorization accounting, one submission and zero warm catalog statements. | PASS |
| PERF-1, AC-I — Transport interactions | Shared pending discovery and stream cancellation. | PASS |
| DATA-1, STORE-2 — Ownership | Operator-only directory access, existing storage ownership and absence of new migrations, compatibility mounts or analytical PostgreSQL fallback. | PASS |

## 5. Validated finding closure

### FIND-001-4 — INCORRECT — Closed

**Authority** — RT-2, original TASK-001 §1, TASK-001-R1 §4, TASK-001-R2 §1 and `architecture/wyrd-design.md:1014–1017`.

**Previous defect**

A locally fresh legacy machine bearer could survive a credential or origin replacement when both issuing attributes were absent. Successful discovery could authorize a product request under the previous identity.

**Corrected owner**

`crates/shared/wyrd-client/src/credentials_file.rs:154–170` now requires all three comparisons to succeed before restoration.

- The stored API key matches the resolved credential.
- The stored issuing-key digest matches the resolved credential's digest.
- The stored issuing origin matches the configured origin.

Missing either attribution causes a cache miss. The existing authentication owner exchanges the current credential. The existing writer records the resulting token, expiry, tenant, digest and origin together.

An attributed entry missing only its tenant remains eligible for discovery and coordinated reactive recovery.

**Closure observations**

| R2 §1 case | Executable evidence | Result |
|---|---|---|
| Unchanged attributed grant | `disk_cache_writes_token_beside_its_api_key` | PASS |
| Legacy profile with replaced key | `legacy_profile_with_replaced_key_never_sends_the_previous_bearer` | PASS |
| Legacy profile with replaced origin | `legacy_profile_never_sends_its_bearer_to_the_configured_origin` | PASS |
| Legacy profile with unchanged credential | `legacy_profile_is_rewritten_with_complete_attribution` | PASS |
| Failed legacy replacement | `legacy_profile_failed_replacement_never_falls_back` | PASS |
| Concurrent attributed route recovery | `refused_restored_token_reexchanges_once` | PASS |
| Refused reactive replacement | `refused_replacement_issues_no_product_request` and shared failure controls | PASS |
| Discovery outage | `discovery_outage_does_not_reexchange` | PASS |
| Bare bearer refusal | `refused_bare_bearer_does_not_exchange` | PASS |

The retained replacement-key, partial-attribution and concurrent failed-discovery tests complement these cases.

`Discovery::AcceptsRestored` makes the historical bearer usable for discovery and product requests. The bare-bearer control establishes that acceptance before the test isolates the replacement operation. The resulting request observations distinguish the correction from a server that simply refuses obsolete tokens.

The routing fixture records request method, route and bearer. It does not inspect the exchange body directly. The replacement test supplies only the replacement credential, independently verifies its persisted digest and observes the exchange followed by the expected scoped product request. The unchanged exchange owner places that resolved credential in `subject_token`. The real SDK journeys exercise successful credential exchange.

The refused reactive replacement test exercises one caller. Concurrent successful recovery establishes joining of the same machine branch. Concurrent failed discovery establishes error delivery and retry through the shared owner. The replacement error returns within that shared result before product dispatch. Together these observations cover waiting callers without claiming a separate concurrent refused-replacement execution.

The implementation record reports all four new legacy-profile tests failing against the previous reader and 37/37 passing against the corrected reader.

**Disposition** — Closed. No additional credential mechanism or server operation is required.

### FIND-001-11 — EVIDENCE_GAP — Closed

**Authority** — `acceptance.md:358`, TASK-001-R1 §11, TASK-001-R2 §2 and `changes/implementation-execution.md:195–203`.

**Previous gap**

The private TypeScript testing addon failed to build. Subsequent compiler checks consumed existing declarations, leaving the native dependency and declaration generation unverified.

**Closure evidence**

The complete owning command ran successfully.

```bash
mise run ts:typecheck
```

| Dependency or check | Recorded outcome |
|---|---|
| `ts:install` | Completed |
| `ts:build` | Passed, 1m 02s |
| `ts:build:testing` | Passed, 7m 31s |
| `testing/native.d.cts` | Regenerated |
| SDK TypeScript compiler | Passed |
| Browser TypeScript compiler | Passed |
| Support-desk application compiler | Passed |
| Examples compiler | Passed |
| Complete owning command | Exit 0, 536s |

`mise.toml:1727–1731,1761–1765` confirms that the testing build generates the declaration and that both native builds precede the compiler checks.

The rebuilt local three-SDK transport journey also passed 9/9.

**Disposition** — Closed. The required native build and compiler dependency chain has credible execution evidence.

### FIND-001-12 — VIOLATION — Closed

**Authority** — RT-3, AC-1, TASK-001-R1 §7, TASK-001-R2 §3, repository test integrity rules and `TESTING.md:249–274`.

**Previous defect**

The Caddy streaming regression and application gateway probe lacked an explicit repository-managed execution lane.

**Corrected owner**

`mise.toml:893–910` registers the following command.

```bash
mise run test:ingress:journey
```

The lane checks Caddy availability before setup, rebuilds the required bindings and server, establishes the repository-managed PostgreSQL lifecycle, runs migrations, invokes the existing gateway application probe and selects both streaming cases.

The gateway test's ignore reason points to the registered lane. Ordinary family execution remains independent of Caddy.

**Closure observations**

| Required observation | Recorded outcome |
|---|---|
| Documented repository command | Exit 0 |
| Missing Caddy | Exit 1 with `test:ingress:journey requires caddy on PATH` |
| Public gateway HTTP/2 | Successful |
| Trusted loopback upstream | HTTP 200 |
| Authenticated encrypted upstream | HTTP 200 |
| Untrusted encrypted upstream | HTTP 502 with certificate rejection |
| Native gRPC completion | Terminal `grpc-status: 0` |
| Rust, Python and TypeScript application traffic | Successful append and query through Caddy |
| Direct streaming control | Passed |
| Gateway streaming regression | Passed |
| Progressive delivery, disconnect and resource release | Existing shared assertions executed |

The dedicated lane uses the existing gateway and streaming implementations. Its failure path prevents an unavailable Caddy installation from producing a successful result.

**Documentation qualification**

`TESTING.md:271–273` and the mise task description describe both streaming tests as ignored. `pg_router_smoke.rs:2753–2754` shows that the direct control remains an ordinary test. Only the Caddy journey carries `#[ignore]`.

The documented command selects both correctly. The wording does not suppress a required observation, obscure the owning command or introduce an external dependency into ordinary family execution. It does not warrant another remediation round.

**Disposition** — Closed.

## 6. Verification reconciliation

### Current remediation evidence

| Verification | Decision |
|---|---|
| `mise run fmt:check` | Credit recorded pass. |
| `cargo clippy --locked -p wyrd-client --all-targets -- -D warnings` | Credit recorded pass. |
| Focused `wyrd-client` credential and authentication tests | Credit 37/37. |
| Previous-reader legacy regression controls | Credit four reported failures against the superseded reader. |
| `mise run py:setup` | Credit recorded exit 0. |
| `mise run ts:typecheck` | Credit complete exit 0, including both native bindings and all four compiler checks. |
| Local SDK transport | Credit 9/9 after rebuilding bindings. |
| `mise run test:ingress:journey` | Credit exit 0, three SDKs, gateway trust controls and 2/2 streaming tests. |
| Missing-Caddy execution | Credit visible exit 1 before dependency setup. |
| `git diff --check 13fb3fb75 556ba5b37` | Independently clean. |
| `git diff --check 7514a6e5d 556ba5b37` | Independently clean. |

The focused client selection was recorded as follows.

```bash
mise exec -- cargo nextest run --locked -p wyrd-client --lib \
  -E 'test(/credentials_file::/) | test(/auth::tests::/)'
```

The rebuilt local SDK transport selection was recorded as follows.

```bash
mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
  mise run db:migrate:all:inner &&
  sdks/wyrd-sdk-python/.venv/bin/python scripts/server/test-sdk-transport.py
'
```

The registered ingress lane includes this streaming selection under its PostgreSQL lifecycle.

```bash
cargo nextest run --locked -p wyrd-server --test integration \
  --run-ignored=all \
  -E 'test(=pg_router_smoke::public_stream_disconnect_releases_its_query) | test(=pg_router_smoke::gateway_stream_disconnect_releases_its_query)'
```

### Prior verification retained

The prior verdict's applicable workspace lint, dependency, tenancy, Python, TypeScript formatting and linting, public N-API, UI, documentation, generation and example checks retain their original scope and tested revisions.

The prior UI result remains 306/306 across 49 files. The previously accepted equivalent example execution remains credited for its seven binaries and ten cases.

The prior broad server selection remains **120/129**. The configured-origin case passes with its required environment. The previously documented permission, overview, SPA, publication-definition and MCP catalog exclusions remain assigned as recorded in the prior verdict.

The separate passing publication transport journey continues to establish the TASK-001 download requirements.

No aggregate server or integrated change-review pass is claimed.

## 7. Hot-path wait audit

R2 introduces no server-side production change.

| Added, moved or preserved work | Governing basis | Assessment |
|---|---|---|
| Legacy machine credential cache miss | RT-2, TASK-001-R2 §1 | Existing client token exchange occurs when attribution is missing. |
| PostgreSQL | DATA-1, PERF-2 | No added or moved server wait. |
| Scribe | DATA-1, PERF-2 | Existing asynchronous staging and append acknowledgement preserved. |
| Object storage | DATA-1, PERF-2 | No added or moved wait. |
| Vault | PERF-2 | No added or moved wait. |
| Cold scoped route binding | RT-2, original TASK-001 §1 | Prior shared indexed lookup retained. |
| Explicit native tenant selection | RT-2, TASK-001-R1 §3 | Prior verified-authority comparison retained. |
| Local URL issuance | RT-2, TASK-001-R1 §5 | Prior lazy resolution retained. |
| Grant and renewal | Original TASK-001 §1 | Existing precommit resolution retained. |
| Authenticated bare-token discovery | RT-2 | Prior single directory statement beyond authentication retained. |
| Warm route comparison | PERF-2 | Process-memory comparison retained. |
| Warm direct verification | PERF-2 | Prior zero execution SQL evidence retained. |
| Warm Oracle | DATA-1, PERF-2 | Prior zero catalog SQL evidence retained. |
| Result and audit delivery | DATA-1, PERF-2, AC-P | Prior delayed-recording proof retained. |
| Bifrost append | PERF-2 | Existing acknowledgement and durability boundaries retained. |

The additional client exchange for an unattributed legacy profile is the required recovery operation. It reuses the existing authentication path.

No unsanctioned server-side wait was identified.

No benchmark was requested. Root repository instructions, `acceptance.md:356` and TASK-001-R2 §4 exclude adding a benchmark requirement to this review.

## 8. Verification limits

This review inspected immutable source, actual diffs, test assertions, selectors, dependency chains, execution records and supplied supporting evidence.

The read-only environment prevented fresh builds, PostgreSQL execution and Caddy journeys. Runtime results are credited as recorded implementation evidence where the inspected source and execution boundaries support them.

The committed implementation record describes the working tree over `7514a6e5d`. The supplied handoff associates those results with candidate `556ba5b376182bd5df6057ae2e51d360461c0a7b`.

The review independently established source identity, ancestry, changed-file scope and whitespace checks. It did not independently reproduce the reported execution timings or test counts.

No repository file, migration, commit or branch was modified.

## 9. Prior closure and convergence

| Finding | Final disposition |
|---|---|
| FIND-001-1 | Closed in R1, retained |
| FIND-001-2 | Closed in R1, retained |
| FIND-001-3 | Closed in R1, retained |
| FIND-001-4 | Closed in R2 |
| FIND-001-5 | Closed in R1, retained |
| FIND-001-6 | Closed in R1, retained |
| FIND-001-7 | Closed in R1, refreshed in R2 |
| FIND-001-8 | Closed in R1, retained |
| FIND-001-9 | Closed in R1, retained |
| FIND-001-10 | Closed in R1, retained |
| FIND-001-11 | Closed in R2 |
| FIND-001-12 | Closed in R2 |

The second remediation resolves each remaining cause from `task-001-02`.

- The incomplete credential correction now rejects unattributed machine bearers.
- The incomplete verification dependency now has successful native-addon generation and compiler evidence.
- The gateway regression introduced during remediation now has an executable repository-managed lane.

No fix-induced regression, newly validated original-task defect or expanded product expectation remains open.

The remediation has converged within the approved contract.

## 10. Decision

**`PASS`**

All twelve findings are closed. The assigned TASK-001 implementation and acceptance evidence satisfy SPEC-platform-console revision 4.

- **Verdict path** — `changes/active/platform-console/review/task-001-03/verdict.md`
- **Blocking findings** — None
- **Remediation task** — None
- **Specification revision** — None required
- **Next task** — TASK-002 is eligible to begin under the approved delivery sequence.

No `TASK-001-R3-*.md` is required.
hook: Stop
hook: Stop
hook: Stop Completed
