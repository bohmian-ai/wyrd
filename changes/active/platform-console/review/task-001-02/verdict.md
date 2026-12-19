# TASK-001-R1 — Independent remediation candidate review

**Verdict: `FIX_REQUIRED`**

Nine of the eleven prior findings are closed. `FIND-001-4` remains incomplete, `FIND-001-11` retains an evidence gap, and `FIND-001-12` identifies missing regression coverage in the repository test lanes.

TASK-002 remains gated on a passing TASK-001 review.

## 1. Immutable subject

| Field | Identity |
|---|---|
| Repository | `/Users/stevenforrester/Documents/GitHub/wyrd` |
| Branch | `spike/platform-console` |
| Specification | `SPEC-platform-console`, revision 4, approved |
| Original task | `changes/active/platform-console/tasks/TASK-001-transport-host.md` |
| Prior verdict | `changes/active/platform-console/review/task-001-01/verdict.md` |
| Remediation task | `changes/active/platform-console/review/task-001-01/TASK-001-R1-transport-closure.md` |
| Pre-cutover inventory | `72a548213f7b9a7476c654f0959038dda77a04fe` |
| Original base | `8b9714377d452a0429e68c11a2522d76be153441` |
| Prior candidate | `4c3a7b885eedbb900c90d784e05ee2c71451c944` |
| Prior review record | `5da130af2ed2188f053e095b78fb0202b6ecf1de` |
| Remediation candidate | `13fb3fb7563c12a897eab501f069a965aba0e079` |
| Review | `task-001-02` |
| Next remediation | `TASK-001-R2-credential-and-verification-closure.md` |

The supplied identities resolve to the expected commits. The original base and prior candidate are ancestors of the remediation candidate. HEAD remained pinned and the working tree remained clean.

| Review range | Files | Insertions | Deletions |
|---|---:|---:|---:|
| `4c3a7b885..13fb3fb75` | 33 | 3,014 | 252 |
| `5da130af2..13fb3fb75` | 31 | 2,255 | 252 |
| `8b9714377..13fb3fb75` | 273 | 10,287 | 2,698 |

The governing specification, acceptance handoff and architecture authorities remain unchanged across the remediation range.

## 2. Governing authority and scope

The review applied the following sources.

- Root `AGENTS.md` and applicable directory instructions.
- `changes/active/platform-console/spec.md`, approved revision 4.
- `changes/active/platform-console/acceptance.md`, including lines 351–358.
- `changes/active/platform-console/design/ui-architecture.md`.
- Original TASK-001, prior verdict and TASK-001-R1.
- `architecture/wyrd-design.md`, particularly the client credential guarantees at lines 1014–1017.
- `architecture/wyrd-security-posture.md`.
- `architecture/operations/deployment-and-release.md`.
- `changes/spec-driven-development.md`.
- `changes/implementation-execution.md`, particularly equivalent verification and test integrity.
- `agent_docs/maintainer-style.md`.
- `TESTING.md`, particularly family lanes and gated journeys.

The review covers all eleven prior findings, the remediation delta, affected consumers, relevant lifecycle guarantees and continued applicability of prior acceptance evidence.

Browser application replacement, final image replacement, later permission redesign and other future task assignments remain outside this decision.

## 3. Independent review assignments

| Reviewer | Assigned boundary | Report |
|---|---|---|
| `ponytail-rev` | Fresh remediation validation of all eleven findings, affected paths, proof strength, carried evidence and wait accounting | `findings-validation.md` |
| `invariant-rev` | Focused independent discovery covering machine credential persistence, legacy recovery, replacement and origin changes | `task-review-invariant.md` |
| `repo-rev` | Focused independent discovery covering verification equivalence and registration of gateway regression journeys | `task-review-repo.md` |

The credential lifecycle changes and the proposed verification substitutes warranted focused specialists. The fresh validator independently traced both specialist proposals and confirmed the retained findings.

The gateway registration issue received separate independent source review. No reviewer was the sole source of validation for a new blocking finding.

The remaining boundaries were covered by the remediation validator using the prior validated evidence and changed production and test paths. No further specialist assignment was required.

All selected reviewers returned their reports in memory. Their reconciled conclusions are incorporated below because the review environment is read-only.

## 4. Reconciled coverage matrix

`PASS` credits the identified implementation and proof. `FAIL` identifies a validated implementation or repository-rule defect. `UNRESOLVED` identifies insufficient execution evidence.

| Requirement and finding | Implementation and verification evidence | Result |
|---|---|---|
| RT-2, STORE-2, AC-1 — FIND-001-1 | Rust SDK `tests/integration/support/mod.rs:109`, raw product callers and `signed_in_development.rs`. Tenant-scoped requests, cross-tenant refusal, trace attribution, fresh-token success and expired-token refusal. Recorded 12/12 Rust journeys and 1/1 identity journey. | PASS |
| RT-1, READ-2 — FIND-001-2 | `http/router.rs:413–417`, `http/middleware/authenticate.rs:275`, `pg_router_smoke.rs:2980`. Protected outer response policy covers operator administration, refusal, early 413 and existing private resources. Public and explicit handler policies preserved. | PASS |
| RT-2, AC-1 — FIND-001-3 | `wyrd-client/src/bifrost/grpc.rs:301`, server `grpc/mod.rs:389–493`, `write_read.rs:2173+`. Explicit selection checked against verified authority before Gate. Matching and absent selections succeed. Conflict returns 404 with zero HTTP contacts and no conflicting rows. Recorded Scribe 11/11. | PASS |
| RT-2, AC-1 — FIND-001-4 | `credentials_file.rs:160–177`, `auth.rs:878–887,1132–1139,1180–1249`. Attributed cache entries and reactive refusal recovery are credited. An accepted unattributed legacy bearer remains reusable after credential replacement. | FAIL |
| PERF-2, DATA-1, AC-P — FIND-001-5 | `authority.rs:786,895`, storage `routes.rs:888+`, Cards and verification URL consumers. Cold gateway, native ingest and nonminting MCP avoid directory SQL. Concurrent first scoped access shares binding. Warm, grant and renewal controls retained. | PASS |
| RT-2, AC-1 — FIND-001-6 | Four corrected commands in `operate/add-people.mdx` and regenerated `llms-full.txt`. `identity_e2e.rs:2673+` exercises CLI-issued credentials, refusal of the former header, actual provider sign-in and activation. Recorded 1/1 with documentation and generation checks. | PASS |
| RT-3, AC-1 — FIND-001-7 | Gateway transport script exercises h2, trusted and untrusted upstreams, terminal gRPC trailers, per-SDK application RPCs and independently expected rows. `pg_router_smoke.rs:2780,2910` exercises progressive delivery, disconnect and drained controls through Caddy. Recorded gateway success and 2/2 streaming tests. Regression registration is assessed separately. | PASS |
| PERF-2, DATA-1, AC-P — FIND-001-8 | `pg_verification_routes.rs:1988+`. Positive recording hold, useful verification verdict and Oracle result during the hold, pending-work observations and eventual request-correlated audit retention. Prior warm SQL controls retained. | PASS |
| RT-1, RT-2, READ-2 — FIND-001-9 | `pg_verification_routes.rs:3167–3318`. Separate successful journey shares the publication path, proves scoped plan and nested URLs, independently expected bytes and refusal controls. Original definition-reader failure is isolated to TASK-002. | PASS |
| RT-2 — FIND-001-10 | `pg_principal_roles.rs:3171+`. Fresh restricted delegated bearer, exactly one private discovery, correct tenant, repeated permitted count, refused Cards operation and no unnecessary exchange. | PASS |
| Applicable completion gates — FIND-001-11 | Recorded Rust, Python, UI, documentation, dependency, tenancy, generation and example results credited. TypeScript compiler checks used existing testing declarations after the required native testing build failed. | UNRESOLVED |
| Repository test integrity — FIND-001-12 | Required gateway cancellation journey is ignored by the normal family runner and has no explicit external-service lane. The manual execution establishes behavior. | FAIL |

### Carried-forward acceptance evidence

| Requirement | Source and retained evidence | Result |
|---|---|---|
| RT-2 — Tenant grants and platform omission | Typed token response, issuance and response-shape checks from the prior verdict. | PASS |
| RT-2 — Device redemption and renewal ordering | Existing precommit route resolution, rollback and identity-provider journeys. | PASS |
| RT-2 — Saved human login | Existing renewal controls plus successful fresh and expired access-token observations. | PASS |
| RT-2 — Endpoint precedence | Shared configuration, C1 derivation cases and local three-SDK listener controls. | PASS |
| RT-2 — Bare human and Service discovery | Existing authenticated discovery, concurrent reuse, failure discard and identity replacement evidence. Machine disk restoration remains separately open. | PASS |
| RT-2 — Explicit HTTP conflict | Existing scoped inventory and mismatched tenant controls. | PASS |
| RT-2, STORE-2 — Route inventory | Fixed 286-operation inventory, served OpenAPI and matched-route controls. | PASS |
| RT-2 — Protocol exclusions | Separate authentication, platform, OTLP, provider, MCP and fixed callback ownership. | PASS |
| RT-2 — Existing shipped consumers | CLI lifecycle, MCP discovery and execution, shared uploads, browser-session callers and Python/TypeScript transport journeys. | PASS |
| RT-1 — Resource and API isolation | Protected misses, input downloads and private response controls. | PASS |
| RT-3 — Public origin | Configured-origin recovery and spoofed-forwarding controls. | PASS |
| RT-3 — Native TLS and restart | Prior certificate rotation and three-SDK before/after journeys. | PASS |
| RT-3 — Peer separation and shutdown | Existing peer mTLS, plaintext restrictions, stalled connections and graceful shutdown controls. | PASS |
| READ-1–3, AC-P — Discovery budgets | Existing one-row and fifty-row StatementCapture controls, independent submission observations and indexed 5,000-row EXPLAIN. | PASS |
| PERF-2 — Warm direct verification | Useful verdict and zero warm execution SQL with cold target control. | PASS |
| PERF-2 — Warm Oracle | Useful result, separate authorization accounting, one submission and zero warm catalog statements. | PASS |
| PERF-1, AC-I — Assigned transport interactions | Pending discovery reuse and stream cancellation. Browser navigation remains assigned elsewhere. | PASS |
| DATA-1, STORE-2 — Ownership | Operator-only directory access retained. No migration, compatibility mount, analytical PostgreSQL fallback or additional durable client authority introduced. | PASS |

## 5. Validated findings

### FIND-001-4 — INCORRECT — Legacy machine credentials can retain the previous identity

**Disposition:** `CONFIRMED` — incomplete remediation.

**Authority:** RT-2, TASK-001 implementation path §1, TASK-001-R1 §4 observations 2–3, `architecture/wyrd-design.md:1014–1017`.

**Locations**

- `crates/shared/wyrd-client/src/credentials_file.rs:160–177`
- `crates/shared/wyrd-client/src/config.rs:149–180,222–245`
- `crates/shared/wyrd-client/src/auth.rs:878–887,1132–1139,1180–1249`
- `crates/shared/wyrd-client/src/transport/http.rs:1076,1174–1178`
- `crates/shared/wyrd-client/src/auth.rs:2187–2199,2440–2534`

**Starting conditions and trigger**

A pre-cutover disk profile contains API key A, a locally fresh access token issued for A and its expiry. The earlier writer stored neither issuing origin nor key digest.

The operator replaces the profile’s API key with B. A's token remains accepted by the server. A fresh disk-mode client starts without an explicit workspace.

**Expected behavior**

The client discards the unattributable cached grant and uses the current credential to establish its identity and route. Changing the configured origin must also discard an unattributable bearer.

**Observed behavior**

The reader checks the current API key against the current profile and returns the earlier bearer when both origin and digest are absent. It clears the known route but retains the token.

The authentication owner accepts the locally fresh token. Successful discovery resolves A's workspace and the subsequent product request authenticates as A. B never exchanges.

Changing only the origin can likewise send the unattributed bearer to the replacement origin.

**Evidence and consequence**

The supplied 33/33 focused results establish the covered attributed-cache and refusal branches. The replacement-key test begins with an attributed grant. The legacy recovery fixtures exercise refused discovery or an outage.

An accepted legacy bearer therefore escapes those controls. A caller who changed credentials can continue operating in the previous workspace.

**Smallest correction**

Require matching issuing origin and credential digest before restoring a cached machine bearer. Treat wholly unattributed legacy entries as cache misses and recover through the current key's existing exchange path.

Preserve shared discovery recovery for entries whose origin and digest match but whose route is absent. Exercise successful acceptance of the superseded token as a negative control, current-key exchange, origin replacement and failed replacement without a product request.

### FIND-001-11 — EVIDENCE_GAP — TypeScript verification omitted a required native build

**Disposition:** `CONFIRMED` — incomplete verification.

**Authority:** `acceptance.md:358`, TASK-001-R1 §11, `changes/implementation-execution.md:195–203`.

**Locations**

- `mise.toml:1708–1712,1742–1746`
- `sdks/wyrd-sdk-ts/testing/index.d.ts:18`
- `sdks/wyrd-sdk-ts/wyrd/tests/support/server.ts:23`
- `changes/active/platform-console/tasks/TASK-001-transport-host.md:459`

**Starting conditions and trigger**

The corrected shared client and server dependencies are present. `mise run ts:typecheck` attempts to build the public SDK and private testing addon.

**Expected evidence**

The testing addon is built and its declaration generated before the four TypeScript compiler checks consume the candidate's outputs.

**Observed evidence**

The testing build failed because the host exhausted disk space. Four compiler invocations subsequently passed against the existing generated declaration.

The testing crate depends on changed `wyrd-client`, `wyrd-spec` and `wyrd-testing` code. The public `ts:napi:check` task does not cover the testing addon.

**Consequence**

The recorded TypeScript results establish static compatibility with the existing declarations. They leave the required testing-addon build and declaration regeneration unverified.

No TypeScript production defect is asserted.

**Smallest correction**

Run `mise run ts:typecheck` successfully on the corrected candidate, or provide equivalent execution of both fresh binding builds followed by all four compiler checks against those outputs.

### FIND-001-12 — VIOLATION — Required gateway regression lacks an executable repository lane

**Disposition:** `CONFIRMED` — new remediation finding.

**Authority:** RT-3, AC-1, TASK-001-R1 §7, `AGENTS.md:202–203`, `TESTING.md:249–265`, `changes/implementation-execution.md:228–232`.

**Locations**

- `crates/wyrd/wyrd-server/tests/integration/pg_router_smoke.rs:2779–2780`
- `scripts/server/test-sdk-transport.py`
- `scripts/run-family-tests.sh:44`
- `mise.toml:77–86,513,651`
- `changes/active/platform-console/tasks/TASK-001-transport-host.md:468`

**Starting conditions and trigger**

A maintainer runs the repository's normal server family checks or its existing external-service journey lanes following a change to the ingress or streaming implementation.

**Expected behavior**

The required gateway regression has a repository-managed execution path that provisions its external dependency and exercises the real gateway boundary.

**Observed behavior**

The new gateway disconnect journey carries `#[ignore]`. The normal family selection omits it. No explicit external-service lane selects it or the application gateway probe.

TASK-001 records this limitation directly.

**Evidence and consequence**

The manual gateway run and the two successful streaming journeys establish the current behavior. Those results close FIND-001-7.

The absence of a registered lane leaves future gateway transport and cancellation regressions outside repeatable repository verification.

**Smallest correction**

Provide an explicit repository-managed external-service journey using the existing gateway application and streaming checks, with Caddy, real server and PostgreSQL setup.

Preserve normal family-lane isolation. Demonstrate that the dedicated selection executes the required assertions and reports a missing external dependency visibly.

## 6. Verification reconciliation

| Verification | Decision |
|---|---|
| `fmt:check`, workspace `lints` | Credit recorded passes. |
| `check:deps`, `check:tenant-isolation` | Credit recorded passes. |
| Python formatting, linting and typing | Credit recorded passes. |
| TypeScript formatting, linting and public N-API check | Credit recorded passes. |
| `ts:typecheck` | Incomplete dependency coverage. FIND-001-11 remains open. |
| `ui:check` | Credit 306/306 across 49 files. |
| `codegen:check`, `docs:check`, `check:examples` | Credit recorded passes. |
| `test:examples` | Accept equivalent execution of all seven binaries and ten cases with the server build, PostgreSQL lifecycle, journey profile and ignored-test selection preserved. |
| Focused final client tests | Credit 33/33 against `13fb3fb75` for the exercised branches. |
| Gateway application and disconnect | Credit recorded runtime evidence. Registration remains covered by FIND-001-12. |
| Implementation `git diff --check` | Independently clean for `5da130af2..13fb3fb75`. |

The cumulative whitespace check reports eleven Markdown hard breaks in the immutable prior remediation document. The cumulative range excluding prior review output is clean. These prior review formatting markers produce no remediation finding.

The reported server selection remains 120/129. The configured-origin case passes with its required environment. The prior catalog, permission, overview, SPA and MCP exclusions remain assigned as recorded. The publication transport assertions now have separate successful evidence.

No aggregate server pass is claimed.

## 7. Hot-path wait audit

| Added, moved or removed work | Governing allowance | Assessment |
|---|---|---|
| Unconditional directory read after cold authority loading | PERF-2, DATA-1 | Removed. |
| Cold unselected provider gateway authorization | Existing permission checks | Zero route-directory statements demonstrated. |
| Cold native ingest without selection | Existing authorization and append coordination | Zero route-directory statements demonstrated. |
| Cold MCP operation without local URL minting | PERF-2 | Zero unnecessary directory statements demonstrated. |
| First scoped HTTP route binding | RT-2, TASK-001 §1 | One shared indexed operator-directory lookup on a miss. |
| Explicit native selection | RT-2, TASK-001-R1 §3 | Route binding required to compare the selection against verified authority before admission. |
| Local URL issuance | RT-2, TASK-001-R1 §5 | Lazy route resolution retained at the actual URL consumer. |
| Grant and renewal | TASK-001 §1 | Precommit resolution retained. |
| Authenticated bare-token discovery | RT-2 | One directory statement beyond authentication. |
| Warm route comparison | PERF-2 | Existing process memory. No additional routing SQL. |
| Warm direct verification | PERF-2 | Zero execution SQL demonstrated. |
| Warm Oracle | DATA-1, PERF-2 | Zero catalog SQL demonstrated. |
| Scribe result and audit delivery | DATA-1, PERF-2, AC-P | Caller completion during delayed recording demonstrated. |
| Bifrost append | PERF-2 | Existing acknowledgement and durability boundaries preserved. |
| Object storage and Vault | DATA-1, PERF-2 | No additional wait identified. |


No unsanctioned server-side wait remains from the reviewed remediation.

No benchmark was requested. Root repository instructions and `acceptance.md:356` exclude adding a benchmark requirement to this review.

## 8. Verification limits

This was an independent static review of pinned source, assertions, execution records and supplied supporting evidence.

The read-only environment prevented fresh builds, PostgreSQL journeys, identity-provider execution and gateway execution. Recorded results were credited where their source, selectors, dependencies and assertions supported the claim.

The final single-line cache guard received focused Rust verification. Earlier SDK journeys remain credible for the paths they exercised. They do not establish the missing legacy credential replacement behavior identified in FIND-001-4.

No implementation, review file, migration, commit or branch was modified.

## 9. Prior closure and convergence

| Disposition | Findings |
|---|---|
| Closed | FIND-001-1, FIND-001-2, FIND-001-3, FIND-001-5, FIND-001-6, FIND-001-7, FIND-001-8, FIND-001-9, FIND-001-10 |
| Incomplete implementation | FIND-001-4 |
| Incomplete verification | FIND-001-11 |
| New repository-rule violation introduced by remediation | FIND-001-12 |

This is the first remediation review. The two-round convergence assessment is not due.

The remaining work is bounded to machine credential attribution, completion of the TypeScript verification dependency and repeatable gateway regression execution. The approved product contract requires no revision.

## 10. Decision

**`FIX_REQUIRED`**

Retain `FIND-001-4`, `FIND-001-11` and `FIND-001-12`.

Issue `TASK-001-R2-credential-and-verification-closure.md` against `13fb3fb7563c12a897eab501f069a965aba0e079`.

Preserve the nine closed findings and their applicable evidence. Require independent review of the corrected candidate before advancing to TASK-002.
