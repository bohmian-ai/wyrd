# task-review-behavior.md

**Recommended disposition — FIX_REQUIRED**

## 1. Immutable subject

| Field | Value |
|---|---|
| Reviewer | `behavior-rev` |
| Task | TASK-002 — Identity and authorization |
| Specification | SPEC-platform-console, approved revision 4 |
| Branch | `spike/platform-console` |
| Base | `ea2c9e59e543215bdd439eefbac02ab0ec836495` |
| Candidate | `17b3878242e137cf5628823d9818f59cf2b90eb0` |
| Diff | 70 files, 3,945 insertions, 755 deletions |
| Integrity | Clean working tree, confirmed merge base and candidate, `git diff --check` passed |

The review covers the permission compiler, Oracle authorization changes, browser sessions, CLI recovery, existing UI consumers, deployment scripts, documentation, SDK testing harnesses and recorded verification evidence.

The maintainer-authorized lint changes in `1817809c0` are excluded from scope findings.

## 2. Blocking findings

### BEH-01 — P1 · INCORRECT — Startup journeys use the wrong public origin

**Locations**

- `scripts/server/startup-common.sh:49–52,87–95`
- `crates/wyrd/wyrd-server/src/config.rs:2948`
- `crates/wyrd/wyrd-server/src/auth/browser.rs:146–154,671`
- `crates/wyrd/wyrd-server/wyrd-ui/app/lib/server/auth/browser-sessions.ts:48–52`

**Authority:** RT-4, RT-6, AC-1, TASK-002 line 88, security posture lines 706–715.

Both startup journeys publish nginx on an ephemeral `127.0.0.1` port. Neither configures `WYRD_PUBLIC_URL`. Rust consequently expects `http://localhost:8080`.

The new password submission carries the actual published origin. The UI forwards that origin to Rust, which requires exact equality. The password login therefore receives an Origin refusal instead of establishing the session required by the startup assertion.

The recorded Chromium journeys configure their own public origin and cannot establish that these container journeys work.

**Required correction:** Establish the public address before starting the container and configure Rust with that exact origin. Preserve the strict Origin check. Run both `mise run test:server:startup:dev` and `mise run test:server:startup:prod`, proving human login, authenticated navigation and browser-key refusal.

### BEH-02 — P1 · INCORRECT — The production-host fixture independently chooses an incompatible origin

**Locations**

- `crates/wyrd/wyrd-server/wyrd-ui/app/lib/server/production-host.integration.test.ts:44–50,102–110,156–160`
- `crates/wyrd/wyrd-testing/src/server.rs:6121–6127`

**Authority:** RT-4, RT-6, AC-1, TASK-002 lines 38–42 and 86, `acceptance.md:86–100`.

The production-host journey starts its Rust server before allocating a separate ephemeral UI port. It configures `ORIGIN` on the UI child without setting the corresponding public origin on Rust.

The converted password login therefore cannot satisfy Rust's configured-origin check. The journey stops before exercising its authenticated Card, query, preview, download and refusal assertions.

**Required correction:** Give the Rust test server and production UI host the same predetermined public origin using the existing test configuration mechanism. Execute the complete production-host journey and retain its downstream assertions.

### BEH-03 — P1 · INCORRECT — The current UI discards duplicate workspace cookies before Rust can reject them

**Locations**

- `crates/wyrd/wyrd-server/wyrd-ui/app/server/cookies.ts:30–48`
- `crates/wyrd/wyrd-server/wyrd-ui/app/lib/server/auth/browser-sessions.ts:315–323,341–348`
- `crates/wyrd/wyrd-server/wyrd-ui/app/routes/tenant-settings-account.tsx:103–104`
- `crates/wyrd/wyrd-server/src/auth/browser.rs:111–126`

**Authority:** RT-4, TASK-002 lines 43–52 and 80, security posture lines 701–710.

The Rust selector correctly rejects duplicate matching cookies. The existing production UI first parses incoming cookies into a `Map<string, string>`, overwriting earlier values with the same name. Its session lookup and logout then forward only the surviving value.

Consequently, an ambiguous browser request reaching the current UI can select a session or revoke it without Rust observing the ambiguity. The direct Rust tests cannot detect this consumer-side loss.

**Required correction:** Preserve matching cookie multiplicity through the current UI's session boundary so Rust can reject ambiguity before reading protected content or revoking a session. Add a production-host journey presenting duplicate matching cookies and verify refusal leaves both sessions live. Preserve unrelated-workspace selection.

### BEH-04 — P1 · EVIDENCE_GAP — Catalog measurement lacks positive controls at the measured boundary

**Locations**

- `crates/wyrd/wyrd-server/tests/integration/pg_principal_roles.rs:1924–1925,2075–2126,2128–2196,2254–2283`
- `crates/wyrd/wyrd-testing/src/statements.rs:38–55,89–104`

**Authority:** AC-P, READ-1, READ-3, `acceptance.md:355`.

The catalog journey measures bearer and cookie requests at one and fifty bindings and compares each with an authentication-only baseline. It never establishes that a known SQL statement and a known Oracle submission register under its selected capture spans.

The separate `console_transport_controls` test at `pg_principal_roles.rs:3592` uses different span selections. It establishes the underlying instrumentation's capability but cannot detect a disconnected catalog measurement.

Both an empty baseline and an empty catalog capture satisfy the current equality assertions. The cold handler assertion also accepts zero observations.

**Required correction:** Exercise known SQL and Oracle work through the catalog journey's selected request instrumentation, assert the observations, drain them, and retain the isolated zero-product-work measurements at both sizes.

### BEH-05 — P1 · EVIDENCE_GAP — Changed Oracle behavior lacks required warm-path verification

**Locations**

- `crates/vala/vala-bifrost-redux/src/oracle/planner.rs:102–108`
- `crates/vala/vala-bifrost-redux/src/oracle/profile.rs:295–300`
- `crates/wyrd/wyrd-server/tests/integration/pg_principal_roles.rs:3592–3681`
- `changes/active/platform-console/tasks/TASK-002-identity-authorization.md:112,149–168`

**Authority:** DATA-1, PERF-2, AC-P, `acceptance.md:356`.

The candidate changes Oracle's plan-cache scope classification and source recording for retained GitHub review data. The recorded authorization journeys demonstrate useful results and denied controls. They do not establish warm catalog cost with connected listeners or continued caller success while recording is delayed.

The existing transport control exercises `bifrost.verification.results`, and its execution is absent from the recorded TASK-002 results.

**Required correction:** Reuse the existing Oracle observation machinery to verify the affected retained-review path with a positive cold control and a populated warm result. Establish zero additional warm catalog statements and verify recording delay does not hold the caller. Record the focused execution results.

No benchmark is requested. The repository instructions and `acceptance.md:356` explicitly exclude adding one for this task.

### BEH-06 — P2 · EVIDENCE_GAP — Required identity and migrated caller journeys lack execution evidence

**Locations**

- `crates/wyrd/wyrd-server/tests/integration/pg_browser_sessions.rs:1597,1640–1685`
- `crates/wyrd/wyrd-server/tests/integration/identity_ui_e2e.rs:511`
- `sdks/wyrd-sdk-rust/tests/integration/support/mod.rs:186–260`
- `changes/active/platform-console/tasks/TASK-002-identity-authorization.md:152–168`

**Authority:** RT-6, AC-1, TASK-002 lines 74–86, `acceptance.md:16–20`, `TESTING.md:91–107`.

The candidate records password lifecycle, scoped invitations, contact and reset tests, selected Python and TypeScript GitHub tests, and Board and Usage journeys.

The record does not establish execution of the existing revoked/expired invitation test, the modified production SSO browser journey, or a Rust SDK GitHub journey using the replacement password fixture. Several newly named Rust tests also lack their actual focused commands.

The reported package compilation and narrower integration results cannot establish these separate consumer outcomes.

**Required correction:** Execute the missing focused journeys against the corrected candidate. Record exact selectors, tested revision, results and any limitations. Include the affected Rust SDK GitHub journey and the existing multi-replica production authentication journey.

## 3. Requirement coverage and proof strength

Statuses apply to TASK-002's assigned portion of each requirement. Later SPA, delivery and administration work remains with its designated task.

| Requirement | Status | Implementation and evidence assessment |
|---|---|---|
| RT-4 | **FAIL** | Rust selection, bearer precedence, persisted key refusal, expiration, suspension and logout have credible direct coverage. The active UI loses duplicate cookies. BEH-03. |
| RT-6 | **FAIL** | CLI issuance, no-mail redemption, replay refusal, password revision and renewal invalidation are supported. Startup and production-host fixtures fail the configured-origin contract. Additional identity execution evidence remains open. BEH-01, BEH-02, BEH-06. |
| ADM-1 | **PASS** | `wyrd-spec/src/auth/access.rs:366–478,567–957` defines typed catalog metadata and independent compilation. The authenticated catalog, custom-role refusals and four-grant enforcement matrix provide substantive coverage. Delivery vocabulary replacement belongs to 005. |
| STORE-2 | **PASS** | Explicit bindings are retained without synthesizing execution grants. Cold restart and already-issued download refusal are exercised at `pg_principal_roles.rs:2750–2847`. No migration or compatibility route was introduced. |
| AC-1 | **FAIL** | Clean CLI initialization and recovery are exercised. Actual container startup and preserved identity journeys remain incomplete. BEH-01, BEH-02, BEH-06. |
| AC-5 | **PASS** | Four grant combinations exercise HTTP, retained execution identity, publications, downloaded bytes, SQL identities and counts, followed by active revocation. GitHub history includes sibling-family and table-only controls. |
| DATA-1 | **UNRESOLVED** | Storage ownership remains intact. No synchronous audit write was added. Warm Oracle evidence remains open. BEH-05. |
| READ-1 | **UNRESOLVED** | Catalog request isolation and cardinalities are credible structurally. Positive measurement controls are missing. BEH-04. |
| READ-2 | **FAIL** | Direct authorization and revocation assertions are strong. Current UI request processing can discard conflicting session credentials. BEH-03. |
| READ-3 | **UNRESOLVED** | The catalog is metadata-only and separates authentication from handler work. The zero-submission observation needs a positive control. BEH-04. |
| PERF-1 | **PASS** | No new speculative navigation or per-row fetch mechanism was introduced in this task. SPA freshness and cancellation remain assigned to later owners. |
| PERF-2 | **UNRESOLVED** | Source inspection identifies no new Oracle external wait. Required warm-path execution evidence remains absent. BEH-05. |
| AC-P | **FAIL** | Catalog instrumentation and affected Oracle performance proof remain incomplete. BEH-04, BEH-05. |
| AC-I | **PASS** | Active grant removal is observed through existing credentials, direct reads, download redemption and SQL. Browser cache reconciliation belongs to the SPA and administration tasks. |

## 4. Additional boundary assessment

**CLI and errors.** `principal/user.rs:140–156` uses the existing principal client and ambient credential chain. The reset code is printed separately from its URL. The clean-init journey checks administrator discovery, refused non-administrator issuance, redemption, replay, old-session revocation, CLI renewal failure, surviving headless credentials and fresh login. `init.rs:925` correctly aligns the local server with the UI origin.

**SDK harnesses.** The Rust, Python and TypeScript changes route password-user creation through `WyrdTestServer`. Python stubs and TypeScript testing declarations move with their bindings. The reported Python and TypeScript GitHub results are useful evidence. BEH-06 identifies the remaining execution gap.

**Documentation.** The changed operator guides describe headless recovery and administrator-issued reset codes. The browser API-key fallback is removed from the login route and generated documentation projection. No separate documentation blocker identified.

**Hot-path wait audit.**

| Changed owner | Added or moved wait | Assessment |
|---|---|---|
| Oracle planner and query profile | None | Existing in-memory scope classification and permission inspection. |
| Permission compilation | None | Synchronous operation and scope matching. |
| Shared catalog | Tenant authority route lookup on selected-cookie requests | Existing authorization/cache resolution mechanism. Cold lookup is separated from product work. |
| Browser authentication | Existing session and authority resolution | Selection occurs before opaque-value resolution. No additional Scribe, object-storage or Vault dependency identified. |
| Audit and evidence recording | None | Existing staging ownership preserved. |

Source inspection supports the wait inventory. Runtime compliance remains subject to BEH-05.

## 5. Disposition

**FIX_REQUIRED** — Three implementation findings and three evidence gaps remain.

Prioritize the shared deployment-origin setup and duplicate-cookie handling. Then complete the measurement controls and missing focused journeys against the corrected candidate.

This is the independent primary behavior recommendation. Specialist reconciliation and independent finding validation remain with the calling orchestrator.

The audit was read-only. I inspected pinned source and recorded results, ran the diff integrity check, and did not rerun application suites or create a report file.