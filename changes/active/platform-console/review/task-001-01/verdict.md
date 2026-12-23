# TASK-001 — Independent candidate review

**Verdict: `FIX_REQUIRED`**

Six implementation findings and five evidence gaps remain under the approved revision 4 contract. TASK-002 must wait for a passing remediation review.

## 1. Immutable subject

| Field | Identity |
|---|---|
| Repository | `/Users/stevenforrester/Documents/GitHub/wyrd` |
| Branch | `spike/platform-console` |
| Specification | `SPEC-platform-console`, revision 4 |
| Task | `changes/active/platform-console/tasks/TASK-001-transport-host.md` |
| Pre-cutover inventory | `72a548213f7b9a7476c654f0959038dda77a04fe` |
| Base | `8b9714377d452a0429e68c11a2522d76be153441` |
| Candidate | `4c3a7b885eedbb900c90d784e05ee2c71451c944` |
| Review | `task-001-01` |
| Remediation | `TASK-001-R1-transport-closure.md` |

The base is the merge base. The branch and HEAD resolve to the supplied candidate. The working tree was clean. The cumulative change contains eight commits, 259 changed files, 7,336 insertions and 2,509 deletions.

The governing specification, acceptance handoff and supplied architecture authorities remained unchanged across the reviewed range.

### Commit inventory

| Commit | Subject |
|---|---|
| `4c3a7b885` | SSL_CERT_FILE support and final verification evidence |
| `458a53d3d` | Native TLS deadlines, drain, plaintext policy and readiness |
| `65d3d7d45` | Public origin, native TLS and streaming |
| `469572541` | HTTPS documentation and Node discovery |
| `28bbf0b25` | Callers, SDKs, generated projections and documentation |
| `98f485366` | GitHub scoping, refresh rollback and performance accounting |
| `f2fb60011` | OAuth, discovery, routing and inventory corrections |
| `cd3228154` | Initial tenant binding, discovery and HTTP mount |

## 2. Governing authority and scope

Review applied the following sources.

- `AGENTS.md` and the applicable directory instructions for `wyrd-sql`, documentation, Python and TypeScript.
- `changes/active/platform-console/spec.md`, revision 4.
- `changes/active/platform-console/acceptance.md`.
- `changes/active/platform-console/design/ui-architecture.md`.
- `changes/active/platform-console/tasks/TASK-001-transport-host.md`.
- `architecture/operations/deployment-and-release.md`.
- `architecture/wyrd-security-posture.md`.
- Applicable authentication and client guarantees in `architecture/wyrd-design.md`.
- `changes/spec-driven-development.md`, `changes/implementation-execution.md`, `agent_docs/maintainer-style.md` and `TESTING.md`.

The review covers transport, verified route selection, existing callers, ingress, serving, applicable read budgets and the evidence assigned to TASK-001.

Browser application boot, final image replacement, later permission redesign and other future task deliverables remain outside this acceptance decision.

## 3. Independent review assignments

Six independent discovery reviewers inspected the candidate. A seventh, fresh reviewer independently validated the proposed findings and reconciled coverage.

| Reviewer | Assigned boundary | Report |
|---|---|---|
| `behavior-rev` | Primary acceptance coverage, route inventory, protected misses, assertions and residual repository rules | `task-review-behavior.md` |
| `invariant-rev` | Credential lifecycle, discovery sharing, identity replacement, persistence and native client selection | `task-review-invariant.md` |
| `repo-rev` | Cross-tier callers, SDK journeys, UI callers, documentation, generated projections and gates | `task-review-repo.md` |
| `maintainer-rev` | Shared transport ownership, endpoint derivation, root certificates, reuse and recovery | `task-review-maintainer.md` |
| `system-rev` | TLS topology, ingress, public origin, deadlines, shutdown, streaming and rotation | `task-review-system.md` |
| `domain-rev` | Tenant authority, grants, rollback, SQL capabilities, audience restrictions and wait accounting | `task-review-domain.md` |
| `ponytail-rev` | Independent finding validation, correction burden, proof strength and reconciled coverage | `findings-validation.md` |

All selected reviewers returned reports. Every proposed blocking finding received independent source validation. Overlapping proposals were consolidated. No additional specialist boundary remained uncovered.

The reports were returned in memory because the review environment is read-only. Their validated conclusions are incorporated below.

## 4. Reconciled coverage matrix

`PASS` credits the identified behavior and evidence. `FAIL` identifies a source-confirmed implementation defect. `UNRESOLVED` identifies an evidence gap without asserting that production behavior is incorrect.

| Requirement and scenario | Implementation and verification evidence | Result |
|---|---|---|
| RT-2 — Tenant grants and platform omission | `wyrd-spec/src/auth/token.rs`, `wyrd-auth/src/issuance.rs:91–125` and the token response shape test | PASS |
| RT-2 — Device redemption and refresh rollback | `cli_logins.rs:413–445`, `components/auth/routes.rs:153–238,514–522`, device and refresh rollback journeys | PASS |
| RT-2 — Human saved login and renewal | `saved_login.rs:83–89,342–384`, identity-provider journeys and typed tenant validation | PASS |
| RT-2 — Machine disk credentials | Restored machine credentials lose their verified route. Discovery refusal bypasses reactive re-exchange. | FAIL · FIND-001-4 |
| RT-2 — Endpoint precedence and derivation | `wyrd-client/src/config.rs:149–164,317–417`, `transport/config.rs:25–39`, C1 and local SDK listener observations | PASS |
| RT-2 — Bare human and Service discovery | `pg_principal_roles.rs:2437–2494`, shared in-flight discovery, concurrent inventory reads, exact tenant and failure controls | PASS |
| RT-2 — Identity and origin replacement | `auth.rs:897–903,949–955,1016–1022,1164–1215`, client tests and changed-workspace journeys | PASS |
| RT-2 — Restricted Bifrost bearer discovery | Ordinary audiences are exercised. The restricted bare-token path lacks equivalent execution proof. | UNRESOLVED · FIND-001-10 |
| RT-2 — Explicit tenant conflicts on HTTP | Scoped inventory and conflicting tenant route controls | PASS |
| RT-2 — Explicit tenant conflicts on native append | A previously resolved table permits native ingest without checking the explicit selection. | FAIL · FIND-001-3 |
| RT-2, STORE-2 — Complete HTTP mount | `http/router.rs:81–155`, `http/openapi.rs:66–120`, `pg_openapi_contract.rs:338–425,3414–3525`, fixed 286-operation inventory and live route controls | PASS |
| RT-2 — Protocol and fixed callback exclusions | Separate platform, authentication, OTLP, provider and MCP ownership. Fixed GitHub App setup and callback remain distinct from scoped connection management. | PASS |
| RT-2 — Rust SDK callers | Active raw HTTP journeys still construct retired product URLs. | FAIL · FIND-001-1 |
| RT-2 — Python and TypeScript transport | Shared client ownership, reported SDK round trips, Python and TS unit results | PASS |
| RT-2 — CLI, MCP and existing UI callers | Card lifecycle, three MCP journeys, browser-session tests and supplied UI checks | PASS |
| RT-2 — Documentation and projections | Generated contract checks passed. The published administrator OIDC workflow uses an unsupported authentication header. | FAIL · FIND-001-6 |
| RT-1 — Resource misses and API isolation | Resource-miss, protected-route, inventory, query and input-download controls | PASS |
| RT-1 — Private response caching | Protected platform responses and early edge responses bypass the existing private-response policy. | FAIL · FIND-001-2 |
| RT-1/2 — Publication downloads | The changed publication URL owner is exercised by a recorded failing journey. Current successful redemption assertions cannot be established from the supplied output. | UNRESOLVED · FIND-001-9 |
| RT-3 — Public origin | `config.rs`, `boot/mod.rs`, authentication owner, configured-origin and spoofed-forwarding journeys | PASS |
| RT-3 — Native TLS and restart | `app/server.rs:306–345,762–793`, `app/tls.rs`, `native_tls.rs:128–258,285–349`, before/after three-SDK results | PASS |
| RT-3 — Plaintext restrictions and peer separation | Listener configuration, loopback refusal tests, separate peer credentials and reported peer checks | PASS |
| RT-3 — Gateway trust controls | Reported trusted upstream 200 and untrusted upstream 502, with h2 negotiation | PASS |
| RT-3, AC-1 — Native gRPC through gateway | The available gateway test does not exercise an authenticated SDK RPC through that gateway. | UNRESOLVED · FIND-001-7 |
| RT-3 — Direct streaming and shutdown | `pg_router_smoke.rs:2755–2817`, stalled connection and shared shutdown checks, active query and memory release | PASS |
| READ-1–3, AC-P — Directory budgets | `pg_principal_roles.rs:2167–2272,2437–2698`, one and fifty records, positive controls, indexed 5,000-row plan | PASS |
| PERF-2 — Warm direct verification | `pg_verification_routes.rs:1890–1965`, useful verdicts, cold target control and zero warm execution SQL | PASS |
| PERF-2 — Warm Oracle | `pg_principal_roles.rs:2714–2798`, returned result, separate authorization accounting, one submission and zero warm catalog statements | PASS |
| PERF-2 — Cold protocol work | Shared authority loading adds an unnecessary directory wait for unscoped gateway and native ingest calls. | FAIL · FIND-001-5 |
| DATA-1, PERF-2, AC-P — Recording independence | Existing failure and eventual-readback controls do not establish caller completion while recording remains delayed. | UNRESOLVED · FIND-001-8 |
| PERF-1, AC-I — Assigned transport interactions | Pending discovery reuse and direct stream cancellation are demonstrated. Browser navigation and rendering remain assigned to later tasks. | PASS |
| STORE-2, DATA-1 — Storage and SQL ownership | Existing operator directory capability retained. No migration, compatibility mount, analytical PostgreSQL fallback or new durable client behavior identified. | PASS |
| Completion gates | Supplied scoped and generated checks are credited. Required remaining checks lack candidate evidence. | UNRESOLVED · FIND-001-11 |

## 5. Validated findings

### FIND-001-1 — REGRESSION — Active Rust SDK journeys retain retired routes

**Authority.** RT-2, TASK-001 §2 and `acceptance.md:356–358`.

**Locations.**

- `sdks/wyrd-sdk-rust/tests/integration/action_timeline.rs:470–498`
- `sdks/wyrd-sdk-rust/tests/integration/verify_in_real_time.rs:309–338,632,1470`
- `sdks/wyrd-sdk-rust/tests/integration/support/mod.rs:350–371`
- `sdks/wyrd-sdk-rust/tests/integration/rum.rs:86–112`
- `sdks/wyrd-sdk-rust/tests/integration/signed_in_development.rs:79`

**Observed behavior.** These journeys construct raw HTTP requests from the bare `WyrdTestServer::base_url()`. Product requests such as `/v1/bifrost/tables` and `/v1/verification/execute` bypass shared transport scoping. Valid credentials consequently reach the retired-route miss before the intended operation.

The signed-in development case also uses the unsupported `Authorization` header. Its refusal cannot independently establish expired-token behavior.

**Consequence.** Supported Rust SDK journeys lose their successful product controls. Subsequent assertions about tenant isolation, attribution and execution cannot establish their intended behavior.

**Correction.** Scope raw product requests using the fixture’s resolved tenant. Preserve protocol routes and deliberate retired-route controls. Exercise the affected journeys with valid credentials and the supported header.

**Validation.** R1 confirmed.

### FIND-001-2 — INCORRECT — Private responses escape the no-store policy

**Authority.** RT-1 and `design/ui-architecture.md:264–271`.

**Locations.** `wyrd-server/src/http/router.rs:69,147–156,181–209,372–413` and `src/components/platform/routes.rs:321–356`.

**Observed behavior.** The private-response middleware covers inner authentication and versioned HTTP groups. An authenticated platform operator reading `GET /platform/tenants` receives private directory JSON outside that policy. Early protected edge replies can also bypass it.

**Consequence.** Private responses can leave the server without the required cache restriction.

**Correction.** Apply the existing private-response policy at the protected response boundary. Preserve explicit stronger policies and public resource behavior. Verify platform success, denial and an early protected refusal.

**Validation.** B1 confirmed.

### FIND-001-3 — INCORRECT — Native ingest ignores conflicting explicit tenant selection

**Authority.** RT-2 and TASK-001 §1.

**Locations.**

- `wyrd-client/src/config.rs:249–273`
- `wyrd-client/src/client.rs:132–138`
- `wyrd-client/src/bifrost/facade.rs:153–169,385–430`
- `wyrd-client/src/bifrost/table.rs:371–382`
- `wyrd-client/src/bifrost/grpc.rs:164–181,272–333`
- `wyrd-server/src/grpc/mod.rs:352–371`

**Observed behavior.** A caller possessing a bearer for tenant A can explicitly select tenant B and reuse an already resolved table configuration for A. The append bypasses HTTP describe. Native gRPC receives the bearer without the selected tenant and can accept the write in A.

**Consequence.** The caller can write to a different workspace from the one explicitly selected. The verified credential continues to determine authority, but the required conflict rejection is absent.

**Correction.** Enforce the explicit selection against verified tenant authority before ingest accepts the batch. Preserve the existing service names, credential-derived authorization and zero discovery for known selectors.

**Validation.** INV-1 confirmed.

### FIND-001-4 — REGRESSION — Restored machine credentials lose routing and recovery

**Authority.** RT-2, agreed SDK tenant discovery and `architecture/wyrd-design.md:1014–1017`.

**Locations.** `wyrd-client/src/auth.rs:506–523,878–886,1199–1206,1276–1283,1498–1507`, `credentials_file.rs:116–128,143–167` and `transport/http.rs:497–503,1209–1215`.

**Observed behavior.** Disk caching saves a machine bearer and expiry without the verified tenant returned by its grant. Another client restores `tenant: None`, requiring discovery again.

If the server refuses this locally fresh token, discovery returns its 401 before the existing product-request recovery path can re-exchange the valid API key.

**Consequence.** A saved grant incurs unnecessary discovery. A recoverable authentication refusal can prevent all subsequent product requests until local expiry.

**Correction.** Preserve the verified route with the reusable token under the existing credential owner. Bind reuse to the issuing origin and credential. Retain one coordinated reactive re-exchange for renewable credentials, including incomplete existing cache entries.

**Validation.** M1 confirmed. INV-2 revised and consolidated into this lifecycle finding.

### FIND-001-5 — VIOLATION — Cold authorization adds an unneeded directory wait

**Authority.** PERF-2, DATA-1 and AC-P.

**Locations.** `wyrd-auth/src/authority.rs:779–800,932–952`, `wyrd-server/src/components/auth/token_extract.rs:182–192`, `components/gateway/ingress.rs:163` and `grpc/mod.rs:365`.

**Observed behavior.** The shared cold authorization path awaits a separate operator directory lookup before returning the authority snapshot. This includes provider gateway calls and native ingest calls with no tenant URL or explicit route selection to resolve.

Ignoring a lookup failure still leaves the caller waiting for the additional statement.

**Consequence.** A fresh replica introduces an additional synchronous PostgreSQL dependency for requests that do not need route resolution.

**Correction.** Keep the binding and coalescing in the existing authority owner. Resolve it for consumers requiring the route. Preserve verified route checks, precommit resolution, local URL minting and warm cache behavior.

**Validation.** D1 revised. Cold binding remains authorized where the approved route contract requires it.

### FIND-001-6 — INCORRECT — Published OIDC administration commands use the wrong header

**Authority.** RT-2, TASK-001 acceptance correction review 04 and `docs/AGENTS.md`.

**Locations.**

- `docs/src/content/docs/operate/add-people.mdx:30,102,111,126`
- `docs/public/llms-full.txt:6553,6615,6624,6639`
- `wyrd-cli/src/auth/access_token.rs:28–32`
- `wyrd-server/src/http/middleware/authenticate.rs:88–93`
- `wyrd-server/src/components/auth/token_extract.rs:19–20,49–56`

**Observed behavior.** The guide supplies `Authorization: Bearer $TOKEN` to cookie-free tenant product operations. The server requires `X-Wyrd-Access-Token: Bearer $TOKEN`.

**Consequence.** An administrator following the published guide cannot retrieve the callback URL or complete staging, testing and activation.

**Correction.** Correct the four source commands, regenerate the documentation projection and verify the documented credential path. Preserve the server’s authentication contract.

**Validation.** R3 confirmed.

### FIND-001-7 — EVIDENCE_GAP — Gateway verification stops before application gRPC

**Authority.** RT-3, AC-1, TASK-001 §3 and `design/ui-architecture.md:126–132,186–189`.

**Locations.** `scripts/server/test-sdk-transport.py:93–159,263–264` and TASK-001 final verification.

**Missing proof.** The gateway fixture negotiates h2, closes that connection and exercises separate health requests. Its proxy upstream targets the HTTP fixture. The native SDK rotation and direct cancellation tests exercise different listeners.

The existing controls could pass with a gateway that fails to forward native RPCs or buffers streaming responses.

**Correction.** Exercise authenticated SDK append and query through the public gateway, observe native completion and trailers, prove progressive delivery and cancellation through the proxy, and retain trusted and untrusted upstream controls.

**Validation.** SYS-1, B2 and M2 confirmed and consolidated.

### FIND-001-8 — EVIDENCE_GAP — Caller completion during delayed recording is unproved

**Authority.** PERF-2, AC-P hot-path evidence and `acceptance.md:356`.

**Locations.** `pg_verification_routes.rs:1890–1965,3376–3453` and `pg_principal_roles.rs:2714–2798`.

**Missing proof.** The warm SQL observations and useful results are credible. The WAL-breaker journey also establishes a failure response from recording and eventual retention. These checks cannot distinguish immediate staging from waiting on the first recording attempt.

**Correction.** Hold recording delivery pending, positively observe the delay, establish useful caller completion before releasing it, then verify settlement. Equivalent existing proof is acceptable where it covers the affected boundary.

**Validation.** D2 revised to credit existing failure and recovery evidence.

### FIND-001-9 — EVIDENCE_GAP — Current publication download success is unresolved

**Authority.** RT-1, RT-2 and TASK-001 §3.

**Locations.** `components/verification/service/inspection.rs:978–990,1250–1276`, `pg_verification_routes.rs:3104–3185` and `acceptance.md:323`.

**Missing proof.** The final candidate records `local_publication_downloads_redeem_under_verifier_read` as failing. The test exercises the changed publication URL generator, authorized report and nested file redemption, and separate refusal assertions.

The historical record identifies a permission issue, but the current run does not establish which assertion failed. The passing input-file journey uses a different owner path.

**Correction.** Provide focused candidate output establishing the authorized scoped URLs and exact bytes, or independent passing proof of those assertions. Preserve the existing permission assertions and their later-task ownership.

**Validation.** D3 revised. No publication routing defect is inferred solely from the recorded failure.

### FIND-001-10 — EVIDENCE_GAP — Restricted Bifrost bearer discovery lacks a journey

**Authority.** RT-2 and TASK-001 implementation path §2.

**Locations.** `components/auth/routes.rs:267–303`, `pg_principal_roles.rs:2437–2494` and `wyrd-testing/tests/bifrost/server/query.rs:1373–1433`.

**Missing proof.** The discovery journey uses ordinary human and Service credentials. The existing restricted Bifrost journey retains exchanged client state and uses explicit scoped URLs.

**Correction.** Reopen a restricted bearer without a known slug. Observe one authenticated no-store discovery response, successful permitted Bifrost work and continued refusal of a non-Bifrost operation.

**Validation.** D4 confirmed.

### FIND-001-11 — EVIDENCE_GAP — Applicable completion gates lack results

**Authority.** `acceptance.md:358`, applicable SDK instructions, `TESTING.md` and equivalent verification rules.

**Locations.** TASK-001 implementation and final evidence, `mise.toml:57–62,1337–1348` and `sdks/wyrd-sdk-ts/AGENTS.md:94–100`.

**Missing proof.** Selected-crate Clippy does not establish the workspace feature and shipped-binary checks. `check:examples` establishes compilation without exercising the example workflows. The supplied record also lacks the applicable dependency, isolation, Python and TypeScript checks identified in the remediation task.

**Correction.** Execute the missing applicable gates or provide documented equivalent results covering their actual boundaries. Retain credit for the supplied successful checks.

**Validation.** R2 confirmed. No unexecuted check is classified as a failed check.

## 6. Hot-path wait audit

| Added or moved work | Basis | Assessment |
|---|---|---|
| Cold `tenant_directory_entry` lookup for required route binding | TASK-001 implementation path §1, RT-2 | Authorized for route consumers |
| Explicit directory lookup through `GET /auth/tenant` | RT-2, one statement beyond authentication | Authorized |
| Grant and renewal route resolution before single-use commitment | TASK-001 implementation path §1 | Authorized |
| Directory lookup during unrelated cold gateway authorization | PERF-2 | Unsanctioned · FIND-001-5 |
| Directory lookup during unselected native ingest authorization | PERF-2 | Unsanctioned · FIND-001-5 |
| Warm route comparison and local URL construction | Existing authority memory | No additional SQL observed |
| Warm direct verification | PERF-2 | Zero execution SQL demonstrated |
| Warm Oracle query | DATA-1, PERF-2 | Zero catalog SQL demonstrated |
| Scribe, object storage and Vault | Existing ownership retained | No additional wait identified |
| Delayed result and audit delivery | AC-P | Execution evidence incomplete · FIND-001-8 |

No benchmark was requested. The repository instructions and `acceptance.md:356` expressly exclude adding one to this task. No benchmark result is claimed.

## 7. Verification limits

This was an independent static candidate review against source, assertions and supplied execution results.

The review independently confirmed commit identities, ancestry, commit inventory, cumulative diff, clean working tree and `git diff --check`.

The read-only environment prevented fresh build, database, identity-provider, gateway and SDK execution. Recorded passing results were credited where their assertions and execution boundaries supported the claim.

The final evidence describes `458a53d3d` plus the certificate-root correction. The supplied candidate identifies the resulting committed tree as `4c3a7b885`. The review inspected that final delta.

The remaining reported failures were not collectively waived. The publication download failure remains explicitly open. Later permission catalog, overview and unrelated MCP catalog work are excluded from this remediation unless focused investigation establishes a TASK-001 regression.

## 8. Prior closure and convergence

This is the first independent candidate review. The earlier acceptance reviews and implementation-time corrections are supporting evidence. No prior independent remediation findings exist.

No convergence assessment is due.

## 9. Decision

**`FIX_REQUIRED`**

Retain `FIND-001-1` through `FIND-001-11`.

The approved specification settles the required behavior. No specification revision is required by these findings.

Remediation belongs in `TASK-001-R1-transport-closure.md`. Keep the reviewed candidate immutable and review the correction and its evidence together before advancing to TASK-002.
