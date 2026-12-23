# TASK-002 — Independent findings validation

**Validator:** `ponytail-rev`  
**Disposition:** `FIX_REQUIRED`  
**Candidate:** `17b3878242e137cf5628823d9818f59cf2b90eb0`  
**Base:** `ea2c9e59e543215bdd439eefbac02ab0ec836495`

The six primary findings survive validation. DOMAIN-01 overlaps BEH-05 and receives no separate remediation assignment. BEH-02 also affects the Experiment browser journey.

## 1. Validation results

| Discovery ID | Decision | Stable ID | Classification | Severity |
|---|---|---|---|---|
| BEH-01 | REVISED | FIND-002-1 | INCORRECT | P1 |
| BEH-02 | REVISED | FIND-002-2 | INCORRECT | P1 |
| BEH-03 | CONFIRMED | FIND-002-3 | INCORRECT | P1 |
| BEH-04 | CONFIRMED | FIND-002-4 | EVIDENCE_GAP | P1 |
| BEH-05 | CONFIRMED | FIND-002-5 | EVIDENCE_GAP | P1 |
| BEH-06 | REVISED | FIND-002-6 | EVIDENCE_GAP | P2 |
| DOMAIN-01 | REVISED — merged | FIND-002-5 | EVIDENCE_GAP | P1 |

All locations below refer to the pinned candidate. Server-relative paths start at `crates/wyrd/wyrd-server/`. UI-relative paths start at its `wyrd-ui/` directory.

## 2. Retained findings

### FIND-002-1 — Startup journeys cannot establish the configured human session

**Authority:** RT-4, RT-6, AC-1, TASK-002:88, security posture:704–714.

**Validation:** REVISED from BEH-01.

The shared startup script publishes nginx through an ephemeral loopback port and discovers its address after starting the container.

| Source | Observation |
|---|---|
| `scripts/server/startup-common.sh:49–52` | Docker assigns the public HTTP port. The serving container receives no matching `WYRD_PUBLIC_URL`. |
| `scripts/server/startup-common.sh:87–95` | Password submission uses the published origin and expects a redirect followed by authenticated navigation. |
| `docker/official/extras/entrypoint.sh:36` | The UI receives the forwarded host and protocol configuration. |
| `wyrd-ui/app/lib/server/auth/browser-sessions.ts:48–53,247–255` | Password login forwards the public origin to Rust. |
| `src/config.rs:2946–2948,2972–2973` | An unset public URL defaults to `http://localhost:8080`. |
| `src/auth/browser.rs:146–154,670–677` | Password login requires exact equality with the configured origin. |

The published `127.0.0.1` origin cannot equal the default `localhost` origin. The expected successful login is inconsistent with the configuration.

The production lane also needs a qualification. `scripts/server/test-startup-prod.sh:93,133` performs its UI login during the development-profile phase. Lines 158–161 restart under the production profile and exercise the SDK verification phase. They do not repeat the human-login assertion under that profile.

**Platform constraint**

- `mise.toml:976–982` dispatches both startup shell scripts without an operating-system selector.
- `startup-common.sh:141–145` invokes the official Debian image build.
- `scripts/build.sh:71–82` explicitly exits when `uname -s` is not `Linux`. The image consumes the host-built Linux bundle.

The audit host reports `Darwin arm64`. Both startup journeys therefore require a Linux execution environment. Docker Desktop or Colima alone does not remove the host build restriction.

All four relevant shell files passed read-only `bash -n` checks. That establishes shell syntax only.

**Required correction:** Configure one known public origin before starting the serving container. Use that origin consistently for nginx, Rust and the browser requests. Preserve the exact Origin requirement and exercise the human session and key refusals in both startup lanes, including the production-profile phase.

### FIND-002-2 — Two migrated browser fixtures configure incompatible public origins

**Authority:** RT-4, RT-6, AC-1, TASK-002:38–43,86–88, `acceptance.md:86–100,170,251–255`.

**Validation:** REVISED from BEH-02. Independent follow-up confirmed the additional Experiment consumer.

#### Production-host journey

`wyrd-ui/app/lib/server/production-host.integration.test.ts:28,44–50,102–110,115–123,156–160` starts the Rust fixture through `serverTest()` and subsequently chooses an independent ephemeral BFF port.

The BFF child receives `ORIGIN`. The already-started Rust fixture receives no corresponding public URL.

`crates/wyrd/wyrd-testing/src/server.rs:5256–5259,6121–6127` establishes the available public URL configuration mechanism. The default remains the origin identified in FIND-002-1.

The password login consequently cannot establish the session required by the downstream Card, Bifrost, preview, download and tenant-refusal assertions.

#### Experiment journey

The same cause affects another migrated caller.

- `tests/integration/pg_experiment_ui_e2e.rs:775–804` generates a localhost origin and starts the default Rust builder without configuring that origin.
- `wyrd-ui/app/lib/experiment.integration.test.ts:166–182,204–262` configures the production BFF and Chromium with the generated origin and signs in through the password form.
- `src/auth/browser.rs:146–154,671` applies the same exact Origin requirement.

The existing identity fixture demonstrates the appropriate ownership pattern at `tests/integration/identity_ui_e2e.rs:511–522,1324–1335`.

**Required correction:** Allocate the public origin before starting each Rust fixture. Configure both sides with that value. Reuse `with_public_url_for_test` in Experiment and the existing public URL configuration mechanism in the TypeScript fixture lifecycle.

Run both complete journeys. Preserve their existing downstream assertions.

### FIND-002-3 — The current UI loses duplicate workspace cookies

**Authority:** RT-4, TASK-002:43–52,80, `architecture/wyrd-security-posture.md:704–710`.

**Validation:** CONFIRMED from BEH-03.

Rust already has the required selection behavior.

`src/auth/browser.rs:111–126,130–138` retains matching cookie multiplicity and rejects ambiguous selection. The selected metadata, logout and password-change paths use that owner at lines 480–493, 573–576 and 745.

The current UI loses information upstream.

| Consumer | Source | Behavior |
|---|---|---|
| Request cookie jar | `app/server/cookies.ts:30–48` | Stores incoming cookies in a single-value `Map`. Repeated names overwrite earlier values. |
| Session lookup | `app/server/session.ts:5–11` | Resolves the request through that jar. |
| Protected layout | `app/routes/tenant-layout.tsx:78–83` | Uses the resulting session to load identity and protected content. |
| Password change | `app/lib/server/auth/browser-sessions.ts:295–307` | Forwards a single selected value. |
| Session read | `app/lib/server/auth/browser-sessions.ts:315–333` | Reconstructs one cookie for Rust. |
| Logout and switching | `app/lib/server/auth/browser-sessions.ts:341–356` | Uses the same single-value representation. |
| Account actions | `app/routes/tenant-settings-account.tsx:101–107` | Invokes the affected operations. |

The active host can therefore lose the ambiguity before Rust makes its decision. Direct Rust tests do not exercise this consumer.

This is within TASK-002 because the task explicitly requires retaining and updating the current host before TASK-003 replaces it.

**Required correction:** Preserve incoming multiplicity at the request cookie boundary and through workspace-specific session forwarding. Keep Rust authoritative for selection. Preserve unrelated-workspace behavior, enumeration and response cookie handling.

Prove through the built host that ambiguous requests cannot establish protected access or complete session mutations, and that the original sessions remain usable independently.

### FIND-002-4 — Catalog cost measurements lack positive controls on their selected probes

**Authority:** READ-1, READ-3, AC-P, `spec.md:193–199`, `acceptance.md:355`, TASK-002:88–92.

**Validation:** CONFIRMED from BEH-04.

`tests/integration/pg_principal_roles.rs:1924–1925` installs capture for `catalog.request` and `list_access_permissions`.

The journey correctly measures several important properties.

- The measured principal has one and fifty bindings.
- Setup and grant reads are drained.
- Bearer and cookie catalog requests are compared with separate authentication baselines.
- Handler SQL and Bifrost submissions must be zero.
- Grant snapshots are compared afterward.
- Cold and warm route resolution are considered separately.

The relevant assertions are at lines 2058–2126, 2128–2200 and 2240–2300.

The missing proof is probe sensitivity.

`crates/wyrd/wyrd-testing/src/statements.rs:39–57,85–103,125–134` confirms that both SQL and Gate submissions depend on the configured span selection. The existing cold assertion at `pg_principal_roles.rs:2263–2269` accepts zero samples.

`console_transport_controls` at lines 3592–3600 uses a different span selection. Its successful execution cannot establish that the catalog-specific selection captures real work.

An empty measurement and an empty baseline satisfy the current equality checks.

**Required correction:** Exercise one known SQL lookup and one known Oracle submission through the selected request instrumentation. Assert both observations and drain them before measuring the catalog. Retain the current cardinalities, authenticated baselines, grant snapshots and useful response assertions.

No production change is established by this finding.

### FIND-002-5 — The changed Oracle path lacks candidate-specific performance evidence

**Authority:** DATA-1, PERF-2, AC-P, `spec.md:30,34,199–202`, `acceptance.md:355–356`.

**Validation:** CONFIRMED from BEH-05. DOMAIN-01 is merged here.

The candidate changes Oracle’s classification of retained GitHub review data.

| Source | Changed responsibility |
|---|---|
| `crates/vala/vala-bifrost-redux/src/oracle/mod.rs:4698,4741–4747` | Shared parent-scoped table classification. |
| `oracle/planner.rs:102–130` | Derives the execution visibility scope used by plan caching. |
| `oracle/profile.rs:288–308` | Records the relevant execution permissions for parent-scoped sources. |

The populated functional journey at `pg_github_pull_requests.rs:3323–3769` provides meaningful authorization evidence. It does not measure connected-listener warm catalog cost or caller completion while recording is delayed.

The existing `pg_principal_roles.rs:3592–3682` transport control exercises:

- A real SDK query.
- A positive cold catalog lookup.
- Cache warming.
- An authentication baseline.
- Exactly one warm submission.
- No additional warm catalog work.

Its query at line 3611 targets `bifrost.verification.results` and its expected count at line 3633 is zero. The recorded TASK-002 results do not establish execution of this control against the candidate.

**Reconciliation:** DOMAIN-01 correctly identifies missing execution evidence. Its proposed correction of running the existing transport test alone leaves the changed retained-review path and delayed-recording requirement unresolved.

**Required correction:** Run the existing control and reuse its measurement machinery on the populated retained-review journey. Observe a cold or invalidated lookup separately, connected warm execution, the actual authorized result, and caller completion while recording is delayed.

No benchmark is required. `AGENTS.md:196–201` and `acceptance.md:356` govern this task.

### FIND-002-6 — Required identity and migrated consumer executions remain unrecorded

**Authority:** RT-6, AC-1, TASK-002:74–86, `acceptance.md:14–20,170`, `TESTING.md:91–107`.

**Validation:** REVISED from BEH-06.

The implementation record contains substantive passing results, including clean CLI recovery, password lifecycle, scoped enrollment, contact/reset cases, Python and TypeScript GitHub integrations, Board and Usage journeys.

The following distinct proof remains absent.

| Required observation | Existing assertion owner | Missing evidence |
|---|---|---|
| Revoked and expired invitation refusal without creating a user | `pg_browser_sessions.rs:1597,1640–1690` | Execution of `local_signup_is_tenant_bound_and_rate_limited`. |
| Production authentication across replicas, provider behavior and password-based replacement callers | `identity_ui_e2e.rs:510–645`, `production-auth.integration.test.ts:331–383,543–545,607–665,911–1018` | Execution of the production identity journey against real providers. |
| Browser-bound onboarding and discovery | `identity_ui_e2e.rs:1318–1336` | Candidate-specific onboarding execution through the existing identity lane. |
| Rust SDK GitHub connection using a human browser session | `sdks/wyrd-sdk-rust/tests/integration/github_connection.rs:58–76,178–186` | Execution of the migrated Rust SDK journey. |
| Reproducible focused evidence | TASK-002:120–168 | Exact commands, tested revision and results for the affected Rust cases. |

The Rust SDK test is explicitly ignored outside the repository-managed PostgreSQL lifecycle. A selector that omits ignored tests cannot close that row.

The Board and Usage results do not establish the production SSO or onboarding outcomes. The Python and TypeScript executions do not establish the Rust SDK outcome.

**Required correction:** Execute the missing focused journeys, preserve existing assertions and record exact selectors, revision, discovered counts and outcomes. Recover existing valid run evidence where available.

## 3. Specialist boundary assessment

The original `domain-rev` report explicitly limits its conclusion. It identified functional evidence and reviewed the Oracle instrumentation but did not independently investigate security bypasses.

An independent focused follow-up reviewed the documented Rust functional contracts, their production wiring and corresponding assertions. It corroborated the following source assessment.

| Boundary | Source-backed assessment |
|---|---|
| Retired key sessions | `wyrd-auth/src/browser_sessions.rs:323–343` refuses persisted API-key browser authority. `pg_browser_sessions.rs:2997–3055` exercises refusal alongside continued headless exchange. |
| Workspace selection | `auth/browser.rs:111–138,480–493,527–537,573–576` distinguishes selected reads, enumeration and logout. |
| Bearer precedence | `http/middleware/authenticate.rs:96–145` selects explicit bearer authentication before cookie handling. |
| Origin and tenant binding | `authenticate.rs:174–205,320–333` applies mutation Origin checks and compares verified tenant routing. |
| Shared permission catalog | `http/router.rs:126–130`, `components/principals/access.rs:90–119` authenticate the request and compare selected cookie authority with the requested workspace. |
| CLI login | `auth/cli_login.rs:266–275,325–338` uses the common selector, propagates unavailable-store errors and requires a recent human anchor. `wyrd-auth/src/cli_logins.rs:245–250` owns the tenant comparison. |
| Oracle scoped reads | `oracle/mod.rs:3059,3583,3642,4698,4744–4747,4774–4787`, `planner.rs:102–130,974`, `profile.rs:285–313` connect classification, plan visibility, source recording and the existing row-restriction owner. |
| Retained review results | `pg_github_pull_requests.rs:3489–3503,3661–3667,3692–3725,3758–3769` checks populated generation and membership results alongside restricted controls. |

The functional review establishes no additional implementation finding in those Rust paths. FIND-002-3 remains open at the current UI boundary.

This assessment covers functional correctness and documented authorization invariants. I did not conduct vulnerability discovery or an independent bypass investigation, so this report provides no general security certification.

## 4. Hot-path wait inventory

| Changed path | Added or moved wait | Authority and disposition |
|---|---|---|
| Oracle parent classification and plan scope | None | In-memory table classification and effective-permission inspection. PERF-2. |
| Oracle profile source recording | None | In-memory permission construction. Existing recording ownership remains. DATA-1, PERF-2. |
| Permission compilation | None | Synchronous catalog and scope operations in `wyrd-spec`. |
| Shared catalog cookie request | Existing authority route resolution at `access.rs:105–109` | Authorization work with the existing route cache and possible cold tenant lookup. Account separately under READ-3. |
| Browser session selection | No additional external wait identified | Existing session resolution and permission checks remain. RT-4. |
| Scribe, object storage and Vault | None added or moved in the reviewed changes | Existing durability and recording ownership remains. DATA-1, PERF-2. |

Runtime confirmation remains open under FIND-002-5.

## 5. Subject integrity and verification limits

- Candidate HEAD and branch match the supplied identity.
- The merge base equals the supplied base.
- The direct cumulative diff contains 70 files, 3,945 insertions and 755 deletions.
- `git diff --check` passed.
- The working tree remained clean.
- The maintainer-directed `1817809c0` lint changes are excluded.
- The audit created or modified no files.
- Application suites were not rerun during this read-only audit. Recorded execution results are distinguished from independently inspected source and assertions.
