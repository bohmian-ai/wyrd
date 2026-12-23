# TASK-003B remediation review · task-003b-02

**Verdict — `FIX_REQUIRED`**

R1 materially improves the cutover, but 19 of the 22 prior findings remain partially open. Three findings are closed. Independent validation identified no requirement for a specification revision.

**Do not advance to TASK-004 yet.**

The repository is mounted read-only. I could not populate the existing empty `verdict.md` or create the companion reports. The complete verdict, validation record and R2 remediation task follow inline.

---

# verdict.md

## 1. Immutable review record

| Item | Reviewed identity |
|---|---|
| Repository | `/home/thorrester/orca/workspaces/wyrd/platform-con` |
| Branch | `spike/platform-console` |
| Specification | Platform Console revision 5, approved |
| Original task | `TASK-003B-single-owner-contracts-and-spa-cutover.md` |
| Pre-003B base | `2c090fced6a6d25ff7a3da063a720df83ddef85a` |
| Prior candidate | `5fc1dc9db36bd0bd5c3ecd588168296069c76f73` |
| R1 candidate | `ec66c47eff79ddb7cee9c2bc8954754a41145a95` |
| Candidate tree | `5c66beaf9f2874a354aae8e8d5b136c7fe053ff8` |
| Remediation diff | 53 files, 4,869 insertions, 847 deletions |
| Cumulative diff | 491 files, 19,857 insertions, 91,165 deletions |
| Remediation round | R1 |
| Review round | 02 |

Both earlier commits are ancestors of the reviewed candidate. The reviewed HEAD remained unchanged.

The six unrelated architecture edits, untracked verification-engine packet and untracked review output were excluded. Architecture references were evaluated from committed source.

### Maintainer approvals honored

- Rocky Linux 9 runtime execution remains deferred to CI. Local Rocky execution is **not** an acceptance blocker.
- The official Debian development-profile image verification is credited, including immutable image ID `sha256:31734df2fbcf84f8d66eb787697ae19959dcf41861dd1efd474eaf9d63ee2808`.

The remaining Rocky findings concern whether CI can execute and enforce the approved deferred verification.

## 2. Review authority and independence

The review used revision 5, the original task, `acceptance.md`, the prior verdict and its inline R1 task, repository instructions, applicable architecture, testing guidance and the spec-driven development workflow.

### Independent assignments

| Reviewer | Boundary |
|---|---|
| `maintainer-rev` | Schema generation, browser ownership, decoding, AST controls and pure renderer transfers |
| `invariant-rev` | Launcher selection, session transitions, pagination and Chromium continuity |
| `domain-rev` | Tenant isolation, displaced server assertions, Experiment, SDK and MCP |
| `system-rev` | Development, installation, embedded validation and Kind deployment |
| `repo-rev` | Release, image verification, CI selection and dependency provisioning |
| `ponytail-rev` | Independent source validation of all findings, closure reconciliation and remaining coverage |

All six returned reports. The remediation scope justified specialist review because R1 changed multiple production boundaries alongside substantial replacement test machinery.

The validator reconciled conflicting conclusions. In particular, it retained the remaining local fabricated problem under 04 and rejected a proposal to restore the retired incompatible-Node test shim under 16.

## 3. Prior finding closure

| FIND-003B | R1 disposition | Remaining classification |
|---|---|---|
| 01 | Partial | INCORRECT |
| 02 | Partial | EVIDENCE_GAP |
| 03 | Partial | INCORRECT |
| 04 | Partial | VIOLATION |
| 05 | **Closed** | — |
| 06 | Partial | DRIFT |
| 07 | Partial | VIOLATION |
| 08 | Partial | INCORRECT |
| 09 | Partial | EVIDENCE_GAP |
| 10 | Partial | EVIDENCE_GAP |
| 11 | Partial | EVIDENCE_GAP |
| 12 | Partial | EVIDENCE_GAP |
| 13 | Partial | EVIDENCE_GAP |
| 14 | Partial | EVIDENCE_GAP |
| 15 | Partial | INCORRECT / EVIDENCE_GAP |
| 16 | Partial | EVIDENCE_GAP |
| 17 | Partial | INCORRECT |
| 18 | Partial | EVIDENCE_GAP |
| 19 | **Closed** | — |
| 20 | Partial | INCORRECT / EVIDENCE_GAP |
| 21 | Partial | INCORRECT |
| 22 | **Closed** | — |

**Closed:** 05, 19, 22.  
**Open:** 01–04, 06–18, 20–21.  
**New finding IDs:** None. The validated defects fall within the existing correction boundaries.

An open evidence gap does not establish a production failure. It means the required observation remains unproven.

## 4. Reconciled acceptance coverage matrix

`PASS` applies to the stated observation. `FAIL` includes a demonstrated defect or inadequate assertions. `UNRESOLVED` identifies missing execution evidence.

| Requirement or scenario | Implementation and evidence | Result | Findings |
|---|---|---|---|
| RT-2 registration and audience ownership | Rust schema registration, shared lowering, SDK projection | PASS | |
| Unsupported tuple handling | `gen_ts_types.py`, both generator audiences | PASS | |
| Generated-name collision handling | Typed Card specialization reachability | FAIL | 01 |
| Live Rust serialization into TypeScript | `sample-fixtures`, strict TypeScript assignments | PASS | |
| Nested change through rebuilt embedding | `verify-spa-rebuild.sh` restores original projection | FAIL | 02 |
| Ordinary regeneration stability | Generator byte and nanosecond timestamp comparisons | PASS | |
| RT-4 stream cancellation and disconnect | `http.ts`, `contracts.test.ts` | PASS | |
| Required consumed-field narrowing | Signup provider and credential permission collections | FAIL | 03 |
| Server problem preservation | Onboarding status, unfamiliar code and expiration controls | PASS | |
| Local validation classification | `TenantLayout.tsx` | FAIL | 04 |
| RT-1 single application | Retired application, Node host and production proxy removal | PASS | |
| Reusable renderer behavior | Restored Experiment formatting and Verifier layout tests | PASS | 05 closed |
| Shared browser ownership | Credential paths and provisioning consolidated, reset parser duplicated | FAIL | 06 |
| Mechanical boundary enforcement | Original three bypasses closed, two additional bypasses reproduced | FAIL | 07 |
| Chromium launcher | Case inventory and machine-readable outcomes, family filter interference | FAIL | 08 |
| RT-4/5 session and shell | Existing cancellation, Back, keyboard, layout, theme and overlap evidence | PASS | |
| RT-6 onboarding | Retained entered journeys and supplied Chromium executions | PASS | |
| Workspace replacement and logout | One lookup and both controls exercised, transient disclosure unobserved | FAIL | 09 |
| Account pagination | Independent 50+1 identities and cursor, incomplete newest-return measurement | FAIL | 10 |
| Provider transitions | Real Chromium replicas, incorrect secret and switch observation sources | FAIL | 11 |
| Browser transfer inventory | Original 75 cases across ten suites remain mapped | PASS | |
| Card, cancellation and membership transfers | `pg_browser_sessions.rs`, `pg_github_pull_requests.rs` | FAIL | 12 |
| Gateway, telemetry, invocation and OTLP transfers | Supplied migrated PostgreSQL Wave 1 selections | PASS | |
| Headless SDK/MCP | Real clients and rows, incomplete terminal, cancellation and denial evidence | FAIL | 13 |
| Experiment | Disjoint identifiers and bytes, incomplete values and refusal matrix | FAIL | 14 |
| Usage server transfer | Existing report, refusal, isolation and recovery proof | PASS | |
| Embedded routing | Deep links, reserved routes, ETags and API separation | PASS | |
| Development public origin | Runtime propagation corrected, setup instructions inconsistent | FAIL | 15 |
| Clean development entry matrix | Three commands at both origins | UNRESOLVED | 15 |
| Signed installer and activation | Real embedded/unembedded binaries, fresh and cached rejection | PASS | |
| Node-free installed Chromium | Supplied real installed login, reload and logout | PASS | |
| Changed local-development lifecycle | Complete revised local-development lane | UNRESOLVED | 16 |
| Embedded executable validation | Duplicate parsers and false script reference acceptance | FAIL | 17 |
| Native HTTPS and gRPC | Approved Debian startup and container runs | PASS | |
| Kind deployment | Corrected TLS configuration, runtime roles and SDK traffic unverified | UNRESOLVED | 18 |
| Release archive exclusion | Explicit exit and supplied negative archive control | PASS | 19 closed |
| Debian image selection and ownership | Exact image, empty control and induced failure evidence | PASS | |
| Official image inventory | Duplicate processes and incomplete filesystem detection | FAIL | 20 |
| Rocky CI execution and aggregation | Missing runner setup and required build result | FAIL | 20 |
| Original CI selection failures | CLI packaging, identity separation and family intersection | PASS | |
| Clean standalone codegen shard | Compiler prerequisite absent | FAIL | 21 |
| Repository test conventions | Top-level generator tests and removed task reference | PASS | 22 closed |
| Benchmark feature graph | Prior dependency analysis and six reported feature-enabled modules | PASS | |
| Hot-path waits | Cumulative production changes and R1 affected paths | PASS | |

### Browser transfer reconciliation

| Original suite | Reconciled disposition |
|---|---|
| Board | Preserve downstream assignments. Complete current cancellation, Card and membership proof. |
| Account | Retain real Chromium replacement. Strengthen revoked-target and newest-return observations. |
| Experiment | Complete server evidence now. Browser restoration remains with 006. |
| Onboarding | Retain human journeys. Finish shared parser ownership and launcher isolation. |
| Production auth | Real replica journey established. Repair the observed cookie and switch boundaries. |
| Production host | Recover exact Card preview, download and refusal assertions. |
| Usage | Existing server transfer accepted. Browser restoration remains with 009. |
| Platform performance | Configured telemetry execution credited. Browser work remains with 008. |
| Spike | Preserve actual server membership ordering and continuation. Browser navigation remains with 007. |
| MCP | Interactive application retirement accepted. Complete headless terminal, cancellation and refusal evidence. |

The affected `acceptance.md` PASS entries require correction until their observations are established.

## 5. Single-owner audit

The prior DUP-01 through DUP-18 inventory remains the ownership baseline.

| DUP | Canonical owner | R1 result |
|---|---|---|
| 01 | Generated browser authentication contracts | PASS |
| 02 | Generated Account and credential contracts | PASS |
| 03 | Rust error catalog and `problems.ts` | FAIL — 04 |
| 04 | Generated tenant grammar and `tenant.ts` | PASS |
| 05 | `AuthorityCache::require_route` | PASS |
| 06 | Browser authentication and `CatalogTenantSelector` | PASS |
| 07 | `tenant-navigation.ts` | PASS |
| 08 | `onboarding.ts` through `http.ts` | FAIL — 03 |
| 09 | `is_bare_http_origin` | PASS |
| 10 | `wyrd-testing/src/human_login.rs` | PASS |
| 11 | `tests/support/browser.ts::createHumanUser` | PASS |
| 12 | `tests/support/browser.ts::submitPasswordLogin` | PASS |
| 13 | `components/ui/core.tsx` | PASS |
| 14 | `components/settings/controls.tsx` | PASS |
| 15 | `components/onboarding.tsx` | PASS |
| 16 | `RecoveryEmail.tsx` | PASS |
| 17 | `account.ts` and `queries.ts` | PASS |
| 18 | `theme.ts`, palette and theme generator | PASS |

Three remaining shared-owner corrections are material.

- Session and discovery response narrowing belongs in the shared HTTP decoder owner.
- Mailpit reset-code extraction belongs beside `extractProofLink` in `tests/support/browser.ts`.
- Embedded script discovery and fallback detection require one Rust implementation shared by the build script, runtime and Rust journey consumers.

No additional validated duplicate tie-breaker or formatter finding was established. The restored pure formatting and layout implementations are appropriate SPA owners.

## 6. Lost or weakened assertions

| Boundary | Prior guarantee | R1 assessment |
|---|---|---|
| Provider secret isolation | Rendered content excludes the authenticated browser's own credential | R1 compares against an unrelated direct client's session. |
| Provider switching | Each switch produces its own authenticated destination observation | Earlier Account visits can satisfy the recorded request checks. |
| Revoked workspace | No protected destination content during replacement | Only the final login page is inspected. |
| Account newest return | Zero additional reads | Selected-session requests escape the counters used. |
| Browser cancellation | Same authenticated browser session, Origin enforcement and dispatch | Forged cookie for negative and bearer authorization for positive change the tested boundary. |
| Card download | Exact contents and tenant/permission refusals | Preview-only refusal coverage cannot establish download behavior. |
| Membership continuation | Ordered retained membership with generation scope | Execution-ID-only continuation loses the original ordering observation. |
| Experiment | Exact values and complete denial boundaries | Counts and generic errors admit incorrect results. |
| Installed Node independence | Startup unaffected by system Node | The old incompatible-Node shim was intentionally retired under task line 408. Do not restore that fixture. Preserve the outcome through the revised lane. |

Prior pure Experiment formatting assertions and Verifier layout coverage were preserved.

## 7. Hot-path and benchmark assessment

| Added or moved wait | Result |
|---|---|
| PostgreSQL | None identified |
| Scribe | None identified |
| Object storage | None identified |
| Vault | None identified |

The R1 production changes do not introduce a validated hot-path wait. Test data setup and deployment verification are outside the defined hot paths.

The six reported feature-enabled library modules close the prior benchmark-feature execution uncertainty. No benchmark was requested or required by TASK-003B.

---

# findings-validation.md

The following records each retained finding once. Stable IDs are preserved.

## Contracts and browser ownership

### FIND-003B-01 · INCORRECT · CONFIRMED

**Authority:** TASK-003B lines 262–275, 318–327 and 598–602.

**Location:** `scripts/gen_ts_types.py:540–581`, `Lowering.require` and its definition-draining logic.

R1 rejects `prefixItems` and direct `RegisteredCard` collisions. It still computes collision reachability before adding the typed Card specifications.

Independent execution of the actual lowering implementation reproduced the failure for both audiences with a registered Card specializing `Data`, where `DataSpec.count` references an integer definition named `RegisteredCard`.

The integer resolves to the synthesized Card union. Generation silently publishes the wrong wire type.

**Correction:** Include typed specification dependencies in the canonical reachability computation or enforce synthesized-name ownership when definitions enter `Lowering.require`. Exercise indirect collisions in both audiences and require a diagnostic naming the conflicting definition.

### FIND-003B-02 · EVIDENCE_GAP · CONFIRMED

**Authority:** TASK-003B lines 318–330 and 687–696.

**Location:** `scripts/checks/verify-spa-rebuild.sh:34–40,89–113`; `scripts/test_gen_ts_types.py:243–288,376–391`.

The real Rust-to-TypeScript fixture check is credible. The reachable nested mutation also establishes stale embed rejection.

However, the script restores the original generated projection before rebuilding. Its independent bundle marker can account for the observed script and ETag changes. The reported passing run therefore permits a rebuild that cannot consume the changed projection.

**Correction:** Keep the mutation active through the successful rebuild and served-asset observation. Regenerate that same changed projection and verify byte and nanosecond timestamp stability. Preserve the existing marker control as an independent observation.

### FIND-003B-03 · INCORRECT · CONFIRMED

**Authority:** RT-4 and TASK-003B lines 170 and 620.

**Location:** `spa/lib/http.ts:150,161–199,281–306,349`; `SignupPage.tsx:26–27`; `AccountPage.tsx:458–459`.

Body cancellation, disconnect and null-session cases are corrected. Required collection narrowing remains incomplete.

Examples accepted by the HTTP boundary include a string-valued `signup_providers` and a credential with string-valued `permission_ceiling`. Their consumers invoke `.map()` and can throw instead of receiving the established malformed-response classification.

Discovery and session guards also repeat the same decoding responsibility.

**Correction:** Narrow the consumed collections and their elements at `http.ts`. Reuse one decoder for each shared response shape. Exercise both malformed collections through the actual HTTP operations and verify that Query receives the correct nonretryable failure.

### FIND-003B-04 · VIOLATION · CONFIRMED

**Authority:** TASK-003B lines 281–300.

**Location:** `spa/routes/tenant/TenantLayout.tsx:228–231`; `router.tsx:194–203`.

The onboarding metadata fixes are accepted. A locally invalid tenant key still generates `WYRD_SPEC_404_NOT_FOUND` without a server response.

The router skips the lookup, so that code cannot represent a received server problem.

**Correction:** Use the existing code-free presentation state for this branch. Preserve actual server-provided 404 codes and test both entry paths independently.

### FIND-003B-05 · CLOSED

The restored `experiment.ts` and `verifier-layout.ts` preserve the required reusable behavior. Their tests retain false, zero, absent and JSON values, exact Card labels, geometry, edges and target observations.

No retired executor or deferred browser page is required.

### FIND-003B-06 · DRIFT · CONFIRMED

**Authority:** TASK-003B lines 158–166 and 669–681.

**Location:** `tests/account.integration.test.ts:1927`; `tests/onboarding.integration.test.ts:344`.

Provisioning, login submission, credential URLs, mailbox polling and proof links are materially improved.

Both suites still parse the same reset-code sentence with the same regular expression. A change in the producer's email format can leave these consumers inconsistent.

**Correction:** Put reset-code extraction in `tests/support/browser.ts` beside `extractProofLink`. Both suites should consume that parser and preserve their scenario-specific observations.

### FIND-003B-07 · VIOLATION · CONFIRMED

**Authority:** TASK-003B lines 607–620.

**Location:** `tests/boundaries.test.ts:306–331,390–411`.

The three original prohibited controls now fail as required. Independent in-memory execution of the real analyzer accepted two additional violations.

- An unrestricted generic transport function exported through a separate `export { raw }` declaration.
- A feature route decoding `JSON.parse(await response.text())`.

Both return no violations because the analyzer relies on declaration export modifiers and particular decoding syntax.

**Correction:** Inspect resolved module exports and callable signatures. Detect independent decoding of response text while retaining legitimate local JSON parsing. Add failing controls for both cases.

## Browser journeys

### FIND-003B-08 · INCORRECT · CONFIRMED

**Authority:** TASK-003B lines 496–502.

**Location:** `identity_ui_e2e.rs:1398–1406,1849–1861`; `mise.toml:1296–1297`.

The provider Account invocation can select `WYRD_UI_BOARD_FILTER` ahead of the identity filter.

A concrete conflicting configuration is:

```bash
WYRD_UI_FILTER='^Provider login' \
WYRD_UI_BOARD_FILTER='Google proof' \
mise run test:identity:ui
```

The identity siblings can skip because only a provider case matches the identity filter. The provider invocation can then skip because it uses the Board filter. The command can succeed without executing the selected case.

**Correction:** Resolve the filter from the invoking family at the shared selection owner. Prove that simultaneous environment variables cannot suppress the selected cases. Retain the missing-provider, unmatched, skipped and absent-case controls.

### FIND-003B-09 · EVIDENCE_GAP · CONFIRMED

**Authority:** RT-4, acceptance lines 398 and 400.

**Location:** `AccountPage.tsx:246–259`; `LoginPage.tsx:45–49`; `account.integration.test.ts:2393–2454`.

The duplicate session lookup is corrected. Both logout controls, cookie removal and surviving peer sessions receive credible coverage.

The revoked-destination check only inspects the final login page after navigation. It cannot detect protected content rendered briefly before the redirect.

**Correction:** Reuse the document-start observation pattern at `account.integration.test.ts:1040–1078` across the revoked switch. Detect prohibited protected content throughout replacement while retaining the single-lookup assertion.

Populated Recent journeys remain assigned to 004.

### FIND-003B-10 · EVIDENCE_GAP · CONFIRMED

**Authority:** TASK-003B line 536 and acceptance line 395.

**Location:** `account.integration.test.ts:2275–2286`; `tests/support/recorder.ts:90–91`.

The independently minted ID/name oracle, ordering, actual cursor and disjoint 50+1 observations are credible.

The newest-return assertion still omits selected-session lookups, which the recorder classifies separately from session enumeration. A redundant selected-session request can pass.

**Correction:** Wait for the recorder to settle and assert zero selected-session, enumeration and product reads on newest return. Preserve the separate 55-row journey.

### FIND-003B-11 · EVIDENCE_GAP · CONFIRMED

**Authority:** TASK-003B lines 498–509 and acceptance lines 456–460.

**Location:** `production-auth.integration.test.ts:427,446–466,619–660`.

Real Chromium and the stable forwarding origin now establish a meaningful multi-replica journey.

Two assertions remain insensitive.

1. The DOM secret check uses the session obtained by a separate direct client. Leaking the Chromium session would still pass.
2. Provider switching checks aggregate recorded requests containing earlier Account visits. A missing switch lookup can therefore pass.

**Correction:** Capture the actual Chromium cookie before logout and compare its value with the rendered surface. Delimit observations at each provider switch, verify the intended destination renders and identify the replica handling that transition.

Retain the existing protocol negatives and restart proof.

## Displaced server assertions

### FIND-003B-12 · EVIDENCE_GAP · CONFIRMED

**Authority:** TASK-003B lines 352, 525–542 and 729; acceptance server-transfer ledger.

**Locations:** `pg_browser_sessions.rs:3765–3788,3836–3875,3913–3974`; `pg_github_pull_requests.rs:3485–3586`.

The R1 transfer sweep establishes substantial new coverage. Credit the real OTLP reads, Gateway usage, invocation continuation, configured telemetry and provider protocol selections.

Four material gaps remain.

| Boundary | Missing observation |
|---|---|
| Card preview | Missing JSON fields or an unrelated error can satisfy the binary assertion. Text matching is insufficiently exact. |
| Card download | Preview refusals do not establish equivalent attachment refusals. The wrong-workspace cookie is fabricated. |
| Browser cancellation | The negative case uses a fabricated cookie and the successful case uses bearer authorization. Neither establishes the same real browser session across both Origins or exactly one authorized dispatch. |
| Membership continuation | Execution-ID-only paging does not preserve the retained joined membership ordering, scope and generation continuation. |

The original Board cancellation case at lines 525–544 and production-host cases at lines 206–242 provide the displaced observations.

**Correction:** Use existing authenticated browser fixtures and the real server owners. Assert exact preview outcomes, correct attachment refusals, the same valid browser session for both Origins, resolution and dispatch counts, and ordered generation-scoped membership across the actual page boundary.

Keep browser URL and navigation behavior assigned to 007.

### FIND-003B-13 · EVIDENCE_GAP · CONFIRMED

**Authority:** TASK-003B lines 532 and 542; acceptance line 502.

**Location:** `wyrd-testing/tests/bifrost/oracle/mcp.rs:727–762,871–881,907–911`; `wyrd-client/src/bifrost/query.rs:96,321,860–866`.

The two real clients establish Card UID, table discovery and ordered rows. The SDK already checks row count during stream consumption.

A degraded terminal can also drain successfully. The test does not establish the required successful terminal outcome. The SDK refusal check accepts broad permission text or an unrelated 403.

Existing MCP cancellation is credible. The corresponding SDK cancellation execution is absent from the supplied record.

**Correction:** Assert the SDK terminal outcome explicitly and require the exact permission refusal through both clients. Execute and record the existing `prepared_scalar_in_flight_cancellation_retains_charge_and_settles` SDK case alongside MCP cancellation.

Do not restore interactive MCP execution.

### FIND-003B-14 · EVIDENCE_GAP · CONFIRMED

**Authority:** TASK-003B lines 525 and 542; acceptance lines 429–432.

**Location:** `pg_experiment_ui_e2e.rs:815–916,979–982,1011–1020,1038–1243`.

R1 establishes disjoint Run and file identities, continuation and real binary bytes.

The populated native-table assertion checks count rather than expected values. Generic `.is_err()` assertions admit unrelated failures. The refusal matrix omits denied Run search, A→B byte access, B→A table access and relevant response-body disclosure checks.

**Correction:** Compare exact seeded text and native values, including empty results. Complete the existing denied and bidirectional resource matrix using the real SDK and HTTP owners. Require the intended failure classification and absence of sensitive contents.

No production disclosure was demonstrated by this finding.

## Development, installation and distribution

### FIND-003B-15 · INCORRECT / EVIDENCE_GAP · CONFIRMED

**Authority:** RT-3 and TASK-003B line 423.

**Location:** `dev_github.rs:311–324`; `CONTRIBUTING.md:108–109,126–139`; `github/app.rs:375,397,443`.

Runtime origin propagation is corrected.

The contributor setup still registers GitHub URLs under `127.0.0.1` while the later startup instructions use `localhost`. Redirect URIs derive from the configured public URL.

Wave 5 establishes two-origin browser behavior. It does not identify the six required clean command/origin executions, including fixture startup and cleanup.

**Correction:** Align setup and callback instructions with the selected public origin. Record clean `dev:backend`, `dev:both` and `dev:full` startup at both supported origins, including entry, asset, login, reload, logout, opposite-Origin refusal and cleanup.

### FIND-003B-16 · EVIDENCE_GAP · REVISED

**Authority:** TASK-003B lines 408, 417–421, 707–715 and 802.

**Location:** `wyrd-cli/tests/pg_tests.rs:74,878–902,989–995`; `server_install.rs`.

The actual signed binaries, fresh and cached rejection, surviving installation, Node-free execution and interactive Chromium evidence are accepted.

The shared `LocalDev` fixture changed for other journeys. Wave 3 records only selected cases. The complete revised `test:local-dev:journey` remains unverified.

The prior incompatible-Node shim was removed. Task line 408 explicitly directs removal of that fixture, so restoring it is rejected as a remediation requirement.

**Correction:** Run and record the complete changed local-development lane. Preserve the real installer, Node-independent startup, interruption, restart, saved configuration and shutdown observations.

### FIND-003B-17 · INCORRECT · CONFIRMED

**Authority:** TASK-003B lines 419–421 and 669–681.

**Location:** `wyrd-server/build.rs:275–340`; `src/http/spa.rs:287–367`; `wyrd-cli/tests/pg_tests.rs:310–321`.

Build-time and runtime implementations independently parse script references, validate hash shapes and detect HTML fallback.

Both accept markup such as:

```html
<script data-src="/assets/app-1234.js"></script>
```

With matching JavaScript bytes present, the validators accept the document even though Chromium does not load a script from `data-src`. Build-time handling also differs from runtime handling of tag boundaries. The CLI journey maintains another raw `src` parser.

**Correction:** Share one dependency-free Rust implementation between the build script and server runtime. Preserve the runtime export for the launcher and import it through the CLI's existing server development dependency.

Require a real script `src` attribute and valid hashed asset. Exercise misleading attributes, invalid tags, replaced HTML, missing assets and ordinary valid embedding through the actual build and router boundaries.

### FIND-003B-18 · EVIDENCE_GAP · CONFIRMED

**Authority:** RT-3, deployment authority and prior R1 closure requirements.

**Location:** `deploy/kubernetes/kind/{wyrd,load}.yaml`; `scripts/server/test-kind-autoscale.sh`.

The distinct server and peer TLS configuration, HTTPS readiness and trusted client setup are credible at source.

No supplied result exercises both changed Kind roles and the real SDK load path. Debian container startup does not establish those deployment-specific consumers.

**Correction:** Execute the existing Kind verification through `mise run test:server:kind` using the documented local task configuration. Record both roles, trusted HTTPS, derived gRPC, actual SDK requests and plaintext refusal.

This is an execution gap. No additional TLS design change is prescribed.

### FIND-003B-19 · CLOSED

`.github/workflows/release.yml:577–590` explicitly exits before checksum and publication when the retired UI payload is present.

The supplied negative archive result is accepted. Independent review also checked the workflow's actual shell behavior using a large in-memory archive listing.

### FIND-003B-20 · INCORRECT / EVIDENCE_GAP · CONFIRMED

**Authority:** RT-1/3 and TASK-003B lines 440, 461, 717–725 and 818–821.

**Locations:** `.github/workflows/lints-test.yml:319,373–422`; `.github/scripts/verify-required-jobs.sh:10–15`; `scripts/server/startup-common.sh:86–87,204–224`.

Empty-selector refusal, Debian immutable selection and caller ownership controls are credited.

Three material failures remain.

**Rocky runner provisioning.** The Rocky verification job starts on a separate runner without the established tool setup required by its `cargo nextest` consumers.

**Required-job propagation.** A failed `build-rocky-bundle` can cause `image-rocky` to skip. The aggregate omits the build result, and the required-job verifier accepts skipped jobs. The selector tests currently preserve that omission. Independent execution of the aggregate verifier confirmed that the corresponding success/skipped result combination returns success.

**Inventory sensitivity.** Process names are deduplicated before checking. Two `wyrd-server` processes can appear as one. The filesystem scan limits roots and depth and suppresses scanner errors, allowing prohibited nested artifacts or a failed inspection to pass.

**Correction:**

- Provision the Rocky verification runner through the existing CI setup owner.
- Include the Rocky bundle job directly in required-result aggregation.
- Exercise selected-build failure and legitimate unselected skips.
- Count actual process IDs.
- Inspect the complete delivered image filesystem with fail-closed error handling and negative controls.

Rocky execution remains deferred to CI as approved.

### FIND-003B-21 · INCORRECT · REVISED

**Authority:** TASK-003B lines 452–462 and 327.

**Location:** `scripts/test_gen_ts_types.py:243–288`; `mise.toml:19–30,2090–2105`; `.github/workflows/lints-test.yml:103–141`; `.github/scripts/tests/test-detect-changes.sh:278–281`.

The three original selector defects are corrected. CLI packaging, identity separation and nonempty package intersection receive credit.

R1 introduces a new execution dependency into the same CI boundary. `codegen:check` invokes the UI's TypeScript compiler through `pnpm`, but the isolated checks job does not install that compiler or guarantee it through the pinned tool setup.

The selector can therefore choose the correct job while a clean execution depends on an ambient installation.

**Correction:** Provision the pinned compiler at its existing dependency owner. Keep the standalone checks path reproducible without attaching a UI build or browser journey to SDK-only changes. Demonstrate the actual clean selected command.

### FIND-003B-22 · CLOSED

`scripts/test_gen_ts_types.py:394–408` executes top-level test functions. The supplied eight-case result is consistent with the runner. The obsolete task reference was removed from `gen_schemas.rs`.

---

# TASK-003B-R2-close-cutover-evidence-and-ownership.md

## Outcome

Establish that the existing Rust-hosted console, its generated browser projection and its delivered artifacts satisfy revision 5 through observable, independent proof. Close remaining gaps without expanding the cutover into downstream feature work.

## Governing inputs

| Item | Identity |
|---|---|
| Specification | Platform Console revision 5 |
| Original task | TASK-003B |
| Original base | `2c090fced6a6d25ff7a3da063a720df83ddef85a` |
| Previous candidate | `5fc1dc9db36bd0bd5c3ecd588168296069c76f73` |
| Reviewed R1 candidate | `ec66c47eff79ddb7cee9c2bc8954754a41145a95` |
| Findings | 01–04, 06–18, 20–21 |

The validation record above supplies the diagnosed scenarios and binding correction boundaries.

## Correction sequence

| Step | Findings | Required result |
|---|---|---|
| 1. Generated projection | 01–02 | Reject indirect synthesized collisions and prove the changed projection survives embedding and repeated generation. |
| 2. Shared browser owners | 03–04, 06–07 | Narrow consumed collections, remove local fabricated code, consolidate reset parsing and close demonstrated analyzer bypasses. |
| 3. Chromium measurement | 08–11 | Isolate family filters and observe revoked-content, newest-return, secret and switch behavior at the actual trigger. |
| 4. Retained server behavior | 12–14 | Restore exact Card, browser cancellation, membership, SDK terminal, cancellation and Experiment assertions. |
| 5. Development and installation | 15–18 | Align origin documentation, execute changed lifecycle lanes and share embedded script validation. |
| 6. Delivery enforcement | 20–21 | Make Rocky failure propagation, image inventory and standalone compiler provisioning executable and falsifiable. |
| 7. Evidence reconciliation | All open IDs | Update only those acceptance entries established by the corrected observations. |

## Required closure observations

### Contracts and browser

- Both generator audiences reject indirect synthesized-name conflicts.
- The same changed nested projection is regenerated, embedded, served and regenerated unchanged.
- Malformed consumed arrays cannot reach rendering or cause retryable `TypeError` failures.
- Local invalid tenant input carries no fabricated server code.
- Both reset workflows consume one parser.
- The demonstrated export-list generic and response-text decoding controls fail.
- Identity and Board filters remain independent when supplied simultaneously.
- The revoked switch cannot display protected content during replacement.
- Newest return produces zero reads across all relevant recorder categories.
- Provider checks observe the authenticated Chromium credential and each actual switch.

### Server transfers

- Card text, binary limitation, download contents and refusal variants have precise assertions.
- The same authenticated cookie exercises both cancellation Origins with resolution and dispatch observations.
- Membership continuation preserves actual ordering and generation scope.
- SDK and MCP establish successful termination, exact row count and precise denial.
- Existing SDK and MCP cancellation cases execute.
- Experiment text, populated values, empty outputs and denied/foreign boundaries have independently expected results.

### Installation and delivery

- All six development command/origin combinations exercise the approved entry flow.
- The complete revised local-development lane passes.
- Build and runtime reject false script references through one parser.
- The Kind deployment exercises both roles and actual trusted SDK traffic.
- A failed selected Rocky bundle fails the aggregate. An unselected Rocky path remains skippable.
- Duplicate server processes, deeply nested prohibited artifacts and failed inventory commands fail verification.
- The clean standalone checks job obtains its declared compiler prerequisite.

## Verification

Use the existing focused commands and changed owner selections.

```bash
mise run fmt:check
mise run codegen:check
mise run codegen:regen
mise run codegen:regen
mise run verify:spa-rebuild
mise run ui:check
mise run ui:build:spa
mise run docs:test
mise run ts:typecheck
mise run ts:test:unit
mise run check:ci-selection
mise run test:board:ui
mise run test:identity:ui
mise run test:local-dev:journey
```

Record exact nextest selections and nonzero executed counts for the affected owners.

- `http::spa::tests`
- `identity_ui_e2e::launcher_tests`
- `pg_browser_sessions::displaced_console_server_transfers_preserve_reads_previews_and_refusals`
- `pg_github_pull_requests::retained_reads_resolve_current_and_history_membership`
- `pg_experiment_ui_e2e::experiment_ui_journey`
- `sdk_and_mcp_agree_on_card_tables_parameterized_query_and_refusal`
- `prepared_scalar_in_flight_cancellation_retains_charge_and_settles`
- Existing MCP cancellation and affected installed-server cases.

Use the documented Kind lane for the changed Kubernetes consumers. Run the corrected image inventory against the approved Debian image or a newly identified equivalent candidate image.

```bash
WYRD_STARTUP_IMAGE_ID="$image_id" mise run test:server:startup
WYRD_STARTUP_IMAGE_ID="$image_id" mise run test:identity:ui:container
```

Retain Rocky execution in CI.

## Preserved behavior and exclusions

- Preserve the shared Rust production host and server-only build support.
- Preserve signature, digest, extraction, staging and activation ordering.
- Preserve tenant authorization, Origin enforcement, session isolation and peer mTLS.
- Do not restore retired UI packages, Node dispatch, NGINX, compatibility routes or the interactive MCP executor.
- Do not restore retired Node shims.
- Do not pull browser work assigned to 004–011 into R2.
- Do not introduce new durable storage, hot-path waits or benchmark requirements.
- Do not reopen closed findings without a demonstrated regression.

---

## 8. Verification limits and final disposition

This review independently assessed committed source, both diff ranges, assertion fidelity and recorded execution evidence. Reviewers also performed focused in-memory lowering, analyzer, archive and CI aggregation controls.

The read-only environment prevented independent build, PostgreSQL, Chromium, container and Kind suite reruns. The supplied R1 executions are credited where their assertions establish the claimed behavior.

One additional evidence discrepancy was confirmed. `git diff --check 5fc1dc9d ec66c47e` reports trailing whitespace in the prior committed verdict at lines 365–367. The check passes with review outputs excluded. This has no independent product finding.

R1 is the first remediation round. Meaningful progress is established, particularly in real installation, Chromium topology, server transfers and release exclusion. The remaining work is concentrated in shared ownership, observation sensitivity and deployment enforcement. No broader redesign or specification amendment is justified.

**Final verdict — `FIX_REQUIRED`**

| Deliverable | Intended path |
|---|---|
| Verdict | `changes/active/platform-console/review/task-003b-02/verdict.md` |
| Validation | `changes/active/platform-console/review/task-003b-02/findings-validation.md` |
| Remediation | `changes/active/platform-console/review/task-003b-02/TASK-003B-R2-close-cutover-evidence-and-ownership.md` |

All three are supplied inline because the filesystem is read-only. No reviewed source, repository file or prior review artifact was modified.
