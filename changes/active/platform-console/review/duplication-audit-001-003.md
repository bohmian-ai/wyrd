# duplication-audit-001-003.md

**Verdict — FIX_REQUIRED**

The cumulative implementation introduces avoidable duplication across authentication, browser contracts, entry workflows, UI components, and test fixtures. TASK-003 accounts for most of it. The SPA isolation requirement is legitimate, but several duplicated implementations have no dependency on either router or server runtime.

## 1. Executive summary

| Classification | Count |
|---|---:|
| P1 — Contract and consequential logic duplication | 8 |
| P2 — Component, helper and harness duplication | 10 |
| INTENTIONAL_ISOLATION — Inspected and cleared | 10 |
| **Total verified duplications** | **18** |

| Introduced | P1 | P2 |
|---|---:|---:|
| TASK-001 | 2 | 1 |
| TASK-002 | 1 | 3 |
| TASK-003 | 5 | 6 |
| **Total** | **8** | **10** |

**Recommendation:** Consolidate the eight P1 findings before TASK-004 expands the SPA. Establish the shared browser-safe components and test helpers before subsequent page migrations reproduce them.

### Audit provenance

- Branch `spike/platform-console`
- Baseline `8b9714377d452a0429e68c11a2522d76be153441`
- HEAD `c35cc2d71ef885e3572eda317ee82f56a176cfce`
- Verified baseline is the merge base.
- Reviewed the cumulative diff and existing owners, excluding the specified review directory and Rust build-cycle plan.
- Applied `AGENTS.md`, `agent_docs/maintainer-style.md`, and TASK-003's host isolation requirements.

This is a static ownership audit. No files were modified, and no tests or benchmarks were executed. The requested Markdown report is provided inline because the audit explicitly requires read-only operation.

### Location abbreviations

All line numbers refer to the immutable HEAD.

| Prefix | Repository-relative path |
|---|---|
| `SPEC` | `crates/wyrd-spec/src` |
| `CLIENT` | `crates/shared/wyrd-client/src` |
| `AUTH` | `crates/wyrd/wyrd-auth/src` |
| `SERVER` | `crates/wyrd/wyrd-server` |
| `UI` | `crates/wyrd/wyrd-server/wyrd-ui` |
| `TEST` | `crates/wyrd/wyrd-testing/src` |
| `ORACLE` | `crates/vala/vala-bifrost-redux/src/oracle` |
| `TS` | `sdks/wyrd-sdk-ts/wyrd/src` |

---

## 2. Verified duplications

### Prioritized findings

| ID | Severity | Category | Introduced | Duplicated responsibility |
|---|---|---|---|---|
| DUP-01 | P1 | Contract/Type | TASK-003 | Browser session and login-method DTOs |
| DUP-02 | P1 | Contract/Type | TASK-003 | Account profile and credential DTOs |
| DUP-03 | P1 | Contract/Type | TASK-003 | Problem contracts, fallback codes and retry guidance |
| DUP-04 | P1 | Logic | TASK-001 | Tenant-key validation and extraction, expanded in TASK-003 |
| DUP-05 | P1 | Logic | TASK-001 | Verified tenant-route assertion, expanded in TASK-002 |
| DUP-06 | P1 | Logic | TASK-002 | Permission-catalog tenant query validation |
| DUP-07 | P1 | Logic | TASK-003 | Post-login return-target validation |
| DUP-08 | P1 | Logic | TASK-003 | Signup, discovery and proof workflows |
| DUP-09 | P2 | Logic | TASK-001 | Bare browser-origin validation |
| DUP-10 | P2 | Test Harness | TASK-002 | Password login and session-cookie extraction |
| DUP-11 | P2 | Test Harness | TASK-002 | UI human-user provisioning |
| DUP-12 | P2 | Test Harness | TASK-002 | Playwright password sign-in |
| DUP-13 | P2 | UI Component | TASK-003 | Browser-safe React primitives |
| DUP-14 | P2 | UI Component | TASK-003 | Password, provider and credential controls |
| DUP-15 | P2 | UI Component | TASK-003 | Entry layout and proof components |
| DUP-16 | P2 | UI Component | TASK-003 | Recovery email workflow |
| DUP-17 | P2 | Logic | TASK-003 | Account key lifecycle and presentation |
| DUP-18 | P2 | Logic | TASK-003 | Theme initialization and persistence |

---

## 3. P1 findings and root-cause remediation

### DUP-01 — Browser authentication DTOs

**TASK-003 · Contract/Type**

| Location | Responsibility |
|---|---|
| `SPEC/auth/social.rs:347` | Canonical `LoginMethodsResponse` |
| `SPEC/auth/browser.rs:375,404` | Canonical `BrowserSessionView` and `BrowserSessionsResponse` |
| `UI/app/lib/server/auth/browser-sessions.ts:8,11,29` | `SocialProvider`, `LoginMethods`, `View` |
| `UI/spa/lib/session.ts:13,15,28` | Independent definitions of the same browser projections |
| `UI/spa/lib/queries.ts:31,83` | Repeated inline session-list response shape |

The SPA and SSR host independently declare the same login-method flags, social providers and session metadata. Both browser session projections omit canonical fields such as `principal_kind` and `credential`.

**Risk:** Adding a login method or changing session metadata requires coordinated manual edits in the two hosts. Either host can continue compiling against outdated assumptions.

**Root-cause remediation:** Keep `wyrd-spec` authoritative. Produce one browser-safe TypeScript contract projection for these types, owned by `UI/app/lib/browser-contracts.ts` or its generated equivalent. Both hosts import that projection directly. Define the session-list envelope once.

Keep the SSR `BrowserSession` class and SPA `SessionController` separate.

### DUP-02 — Account wire types

**TASK-003 · Contract/Type**

| Location | Responsibility |
|---|---|
| `SPEC/auth/tenant_principals.rs:48,63,94,196` | Canonical credential and profile types |
| `TS/card-types.ts:2597,2616,2702,6407` | Generated `CredentialListResponse`, `CredentialMetadata`, `CurrentUserProfile`, `IssuedCredential` |
| `UI/app/lib/server/profile.ts:6,12` | Existing profile contract consumer |
| `UI/app/routes/tenant-settings-account.tsx:4,72,91` | Existing credential consumer and inline issuance response |
| `UI/spa/lib/session.ts:38,48,59` | `ProfileView`, `CredentialSummary`, `CredentialListResponse` |
| `UI/spa/routes/tenant/AccountPage.tsx:76,177` | Inline issuance response |

**Verified drift already exists.**

| Field | Generated contract | SPA declaration |
|---|---|---|
| `next_cursor` | Optional string | Required nullable string |
| `name` | Optional string | Required nullable string |
| `permission_ceiling` | Optional readonly array | Required nullable mutable array |
| `principal_kind`, `tenant_id` | Present on profile | Omitted |
| `permissions` | Readonly array | Mutable array |

**Risk:** Account can compile against a response shape that the server never promises. Future pagination and credential changes will require manual synchronization.

**Root-cause remediation:** Retain the existing Rust schema and TypeScript generation owner. Make its emitted declarations available through the same browser-safe contract projection proposed in DUP-01. Replace the SPA declarations and inline issuance response with the generated types.

Do not import the `wyrd-ai` package into the SPA, including through a convenience barrel.

### DUP-03 — Problem contracts and fallback catalog

**TASK-003 · Contract/Type**

| Location | Responsibility |
|---|---|
| `SPEC/error.rs:318,416,430,1392` | Canonical error definitions |
| `crates/wyrd-spec/schemas/ui_problem_examples.json:56–63` | Generated permission-denial example |
| `TS/card-types.ts:15319` | Generated `WyrdProblem` |
| `UI/packages/ui/src/lib/contract.ts:44,58` | Portable problem projection and generated examples |
| `UI/app/lib/server/problem.ts:5,16,58,65,89` | Problem type, catalog lookup, retry extraction and status mapping |
| `UI/app/server/session.ts:61` | `ShownProblem` |
| `UI/app/components/observe/Console.tsx:76` | Retry guidance |
| `UI/spa/lib/problems.ts:6,17,50,118,152,160` | Parallel problem types, fallback catalog, parser and retry guidance |

Two SPA fallback codes have no corresponding canonical definition in the inspected Rust catalog.

- `WYRD_AUTH_403_DENIED` at `UI/spa/lib/problems.ts:77`
- `WYRD_SPEC_503_SERVICE_UNAVAILABLE` at `UI/spa/lib/problems.ts:109`

The canonical permission-denied example uses `WYRD_PERMISSION_403_DENIED_RBAC`.

Retry presentation has also diverged. The existing console preserves seconds for short waits, while the SPA rounds every positive wait up to minutes.

**Risk:** Users and automated consumers receive different error identifiers and remediation depending on which host renders the failure.

**Root-cause remediation:** Extract `UI/app/lib/problems.ts` as the browser-safe owner of the generated fallback lookup, shared problem projection, retry extraction and guidance. Consume the existing generated catalog. Keep SSR redaction and upstream handling in `app/lib/server/problem.ts`. Keep `SpaHttpError`, cancellation and query retry classification in `spa/lib/problems.ts`.

Remove manually invented stable error codes.

### DUP-04 — Tenant-key grammar and extraction

**TASK-001, expanded in TASK-003 · Logic**

| Location | Responsibility |
|---|---|
| `SPEC/ids.rs:541` | Canonical `validate_tenant_slug` |
| `UI/packages/ui/src/lib/node.ts:54,64` | Independent tenant-key regex |
| `UI/app/lib/server/auth/browser-sessions.ts:26,201` | Independent tenant-key regex |
| `UI/app/routes/index.tsx:16,22` | Regex and pasted-workspace extraction |
| `UI/spa/lib/session.ts:9,76,81` | Regex and pasted-workspace extraction |

Four TypeScript definitions own the same route-key grammar. The two entry implementations also repeat workspace URL extraction.

**Risk:** A valid tenant may be accepted at entry and then rejected by another host or SDK executor after a grammar change.

**Root-cause remediation:** Own the browser-safe predicate and extraction function in `UI/packages/ui/src/lib/tenant.ts`. Have the Node executor import the internal module directly. Expose the pure implementation through a browser-safe package entry for both application hosts.

Keep Rust `TenantSlug` authoritative and verify the TypeScript projection against shared acceptance and rejection cases.

Leave `UI/app/lib/onboarding.ts:154` separate. Workspace creation deliberately imposes the narrower signup slug policy.

### DUP-05 — Verified tenant-route assertion

**TASK-001, expanded in TASK-002 · Logic**

| Location | Responsibility |
|---|---|
| `AUTH/authority.rs:674,891,906` | Existing `AuthorityCache` and route resolution |
| `SERVER/src/http/middleware/authenticate.rs:300–334` | Compare verified tenant route and construct mismatch |
| `SERVER/src/grpc/mod.rs:391–425` | Repeat comparison and mismatch construction |
| `SERVER/src/components/principals/access.rs:105–116` | Repeat comparison for browser catalog |

All three paths resolve the verified tenant's route, compare the presented selector, and construct the same `tenant_mismatch` refusal.

**Risk:** The transports can diverge on mismatch semantics, error disclosure or cache usage.

**Root-cause remediation:** Add one `AuthorityCache::require_route` method beside `AUTH/authority.rs:906`. It should reuse `route`, compare the supplied route key and return the canonical mismatch error.

HTTP, gRPC and catalog consumers retain their own selector extraction and protocol error conversion. Preserve optional selection for native gRPC and the existing warm-cache behavior.

### DUP-06 — Catalog tenant selector validation

**TASK-002 · Logic**

| Location | Responsibility |
|---|---|
| `SPEC/auth/browser.rs:339` | Existing typed `BrowserSessionQuery` |
| `SERVER/src/http/middleware/authenticate.rs:103–133` | Manual query parsing and tenant-required validation |
| `SERVER/src/components/principals/access.rs:89–105` | Typed query decoding and repeated tenant-required validation |
| `SERVER/src/auth/browser.rs:52` | Existing `BrowserAuthenticated` request marker |

The middleware parses the query into a vector, checks duplicate selectors and enforces `tenant_required`. The handler then decodes the query again and repeats the missing-selector rule.

**Risk:** The two parsers can disagree on malformed, repeated or unknown parameters. They also maintain separate error paths for one requirement.

**Root-cause remediation:** Make catalog selector extraction an authentication-layer responsibility. Decode once, preserve the established duplicate-selector error, and carry the validated selector through request extensions. The handler consumes that selector and uses DUP-05's verified-route assertion.

Preserve the bearer-first path. Do not introduce another authority lookup.

### DUP-07 — Post-login return-target validation

**TASK-003 · Logic**

| Location | Responsibility |
|---|---|
| `UI/app/routes/tenant-login.tsx:22–26` | SSR `nextPath` |
| `UI/spa/lib/session.ts:91–104` | SPA `safeNextPath` |
| `UI/spa/routes/tenant/LoginPage.tsx:21` | SPA consumer |

Both implement same-origin and same-tenant return navigation.

Their behavior differs. The SPA accepts the exact `/t/acme` root. The SSR implementation requires `/t/acme/…`. Relative targets also resolve against different base URLs.

**Risk:** A user following the same sign-in URL can return to a different destination depending on the host.

**Root-cause remediation:** Extract one pure `safeNextPath` into `UI/app/lib/tenant-navigation.ts`. Give it the request URL, tenant key and raw target. Settle the exact-root and relative-path behavior against the approved navigation contract. Both route implementations call it.

### DUP-08 — Signup, workspace discovery and proof workflows

**TASK-003 · Logic**

| Existing owner | SPA duplicate |
|---|---|
| `UI/app/routes/signup.tsx:50,61` | `UI/spa/routes/entry/SignupPage.tsx:29,40` |
| `UI/app/routes/signup-workspace.tsx:69,82,104,122,152,160` | `UI/spa/routes/entry/SignupWorkspacePage.tsx:49,68,94,111,146,154` |
| `UI/app/routes/workspaces.tsx:36` | `UI/spa/routes/entry/WorkspacesPage.tsx:24` |
| `UI/app/routes/workspaces-verify.tsx:7,23,28,35` | `UI/spa/routes/entry/WorkspacesVerifyPage.tsx:8,16,21,28` |
| `UI/app/routes/tenant-contact-verify.tsx:19` | `UI/spa/routes/tenant/ContactVerifyPage.tsx:13` |
| `UI/app/routes/signup-verify.tsx:7` | `UI/spa/routes/entry/SignupVerifyPage.tsx:5` |

Additional canonical owners:

- `UI/app/lib/onboarding.ts:24,48,72,113` already provides shared browser-side onboarding functionality.
- `SPEC/auth/browser.rs:229,243` owns the discovery workspace and page contracts.

The duplicated code includes request construction, provider handling, challenge lifecycle, completion refusals, interrupted workspace creation, proof handling, cursor advancement and contact-verification outcomes.

The workspace verification pages are particularly clear examples. Their state and request logic are effectively identical.

**Risk:** A correction to one-use proofs, signup recovery, challenge reset or discovery expiry must be discovered and implemented independently in both hosts.

**Root-cause remediation:** Extend `UI/app/lib/onboarding.ts` with shared request and outcome functions. Extract shared browser-only workflow components where the state and rendering coincide. Pass loader-provided or query-provided data as props.

Keep React Router loaders, TanStack Query ownership and host-specific navigation in their respective route files.

---

## 4. P2 findings and root-cause remediation

| ID | Category / Task | Verified locations | Risk and single-owner remediation |
|---|---|---|---|
| **DUP-09** | Logic · TASK-001 | `CLIENT/transport/credential.rs:108–117` · `SERVER/src/config.rs:2972–2989` | Both validate an HTTP(S) origin with host, empty credentials, root path and no query or fragment. Extract one pure browser-origin predicate into `SPEC/auth/browser.rs`. Each caller retains its own configuration error. Preserve the separate HTTPS transport policy. |
| **DUP-10** | Test Harness · TASK-002 | `TEST/server.rs:3617–3652,3708` · `TEST/human_login.rs:269–308` · `TEST/github.rs:1749–1792` · `SERVER/tests/integration/pg_principal_roles.rs:1955–1987,2252–2281,2797–2826` | Password login and session-cookie extraction recur throughout fixtures. Some select the first `Set-Cookie`, others search by prefix. Own successful password-session setup and exact tenant cookie extraction in `TEST/human_login.rs`. Reuse it from `WyrdTestServer` and GitHub setup, retaining their transport adapters and GitHub cookie jar. Keep raw negative tests independent. |
| **DUP-11** | Test Harness · TASK-002 | `UI/app/lib/experiment.integration.test.ts:208–260` · `UI/app/lib/server/production-host.integration.test.ts:97–143` · `UI/app/lib/board.integration.test.ts:60–75` | The experiment and production-host fixtures repeat token exchange, User creation, temporary viewer assignment and removal of grants for denied users. Extract `createHumanUser` into `UI/app/lib/board-test-support.ts`. Pass explicit role assignments and credentials. Keep per-suite caching and browser assertions with their callers. |
| **DUP-12** | Test Harness · TASK-002 | `UI/app/lib/board.integration.test.ts:88–92,558–566,1560–1566,3185,3471` · `UI/app/lib/experiment.integration.test.ts:277–281` · `UI/app/lib/spike.integration.test.ts:204–208` · `UI/app/lib/account.integration.test.ts:9–15,35–40` | The same username, password and submit interaction is repeated across Chromium journeys. Own `submitPasswordLogin` in `UI/app/lib/board-test-support.ts`. Keep navigation, response observation and landing assertions in each journey. |
| **DUP-13** | UI Component · TASK-003 | `UI/app/components/ui/primitives.tsx:11,47,72,85,111,204,244,297,344,358,491` · `UI/spa/components/primitives.tsx:13,24,36,63,100,119,154,226,238,285,294` | Parallel implementations of class merging, buttons, logo, fields, inputs, checkbox, notices, sections, modal and empty states. Extract browser-safe primitives to `UI/app/components/ui/core.tsx`. Retain router-dependent `LinkTabs` and navigation components in the existing SSR module. Both hosts consume the core directly. |
| **DUP-14** | UI Component · TASK-003 | `UI/app/components/settings/parts.tsx:37,55,83` · `UI/app/components/settings/Outcome.tsx:39` · `UI/spa/components/primitives.tsx:79,209,356,375` | `PasswordInput`, `Pill`, provider marks and one-time credential presentation have separate implementations. Own them in a browser-safe settings controls module beside the existing settings components. Preserve accessible toggles, label association and explicit secret dismissal. Keep URL-driven modals outside that module. |
| **DUP-15** | UI Component · TASK-003 | `UI/app/components/onboarding.tsx:19,28,37,49,62,93,159` · `UI/spa/components/EntryLayout.tsx:15,23,31,42,50,86,152` | Both hosts implement `Links`, `EntryLink`, `Done`, `Or`, `Entry`, `CheckEmail` and `Proof`. The proof components independently consume and remove URL fragments and prevent repeated submissions. Make `UI/app/components/onboarding.tsx` browser-safe through DUP-03 and DUP-13. Consume it directly from both routes. |
| **DUP-16** | UI Component · TASK-003 | `UI/app/components/settings/RecoveryEmail.tsx:13,59,69` · `UI/spa/components/RecoveryEmail.tsx:11,28` · `UI/spa/components/EntryLayout.tsx:86` | Both perform recovery-email validation, submission and refusal mapping. The SPA adds unauthenticated-session teardown. Retain one browser-safe `RecoveryEmail` in the existing settings location with an optional `onUnauthenticated` callback. Reuse the shared email-proof component. |
| **DUP-17** | Logic · TASK-003 | `SPEC/auth/tenant_principals.rs:108,147` · `UI/app/routes/tenant-settings-account.tsx:21,24,86–90,114–119` · `UI/app/components/settings/parts.tsx:32` · `UI/spa/routes/tenant/AccountPage.tsx:50–57,154–184` · `UI/spa/components/primitives.tsx:398,404` · `UI/spa/lib/queries.ts:65–75` | Key lifetime validation, days-to-seconds conversion, credential state, timestamps, provider wording and pagination repeat. Extract `UI/app/lib/account.ts` for these pure rules and request construction. Keep server limits authoritative, and retain host-specific read and mutation orchestration. |
| **DUP-18** | Logic · TASK-003 | `UI/app/root.tsx:32` · `UI/app/routes/tenant-layout.tsx:263` · `UI/app/routes/platform-layout.tsx:45` · `UI/spa/index.html:8–15` · `UI/spa/lib/theme.ts:6,14–33` | All consumers maintain the same theme storage key and dark-class policy. Own the preference and application functions in `UI/app/lib/theme.ts`. Source both pre-paint initialization scripts from one browser-safe implementation while preserving synchronous startup. Leave SPA-only sidebar geometry in the SPA. |

---

## 5. Verified single-owner / intentional isolation

These areas were inspected and cleared. Consolidating them further would either conflate distinct responsibilities or introduce unnecessary coupling.

| ID | Area | Evidence and conclusion |
|---|---|---|
| ISO-01 | Rust permission catalog | `SPEC/auth/access.rs:464,474,492,571,914,943` and `SPEC/auth/permission.rs:485`. The catalog, custom-role eligibility, scope validation and binding compiler converge on the same operation definitions. `SERVER/src/components/principals/access.rs:117` consumes the catalog. |
| ISO-02 | Oracle parent permission selection | `ORACLE/mod.rs:4698,4744`, `ORACLE/planner.rs:105`, `ORACLE/profile.rs:296`. All three use `is_parent_scoped_table`. No parallel verification-table inventory was found in these changed paths. |
| ISO-03 | Rust session-cookie selection | `SERVER/src/auth/browser.rs:91,111,130,481,575,745` and `SERVER/src/http/middleware/authenticate.rs:141`. Tenant-specific cookie selection has one Rust owner. Session enumeration and unselected-route cardinality checks have different semantics. |
| ISO-04 | Origin enforcement | `SERVER/src/auth/browser.rs:146`, `SERVER/src/http/middleware/authenticate.rs:181`, `SERVER/src/components/auth/platform_extractor.rs:265`, `UI/app/server/session.ts:77,91`. Rust owns the deployment-origin check. The SSR host independently protects its own incoming actions. Both enforcement boundaries remain necessary. DUP-09 concerns configuration parsing. |
| ISO-05 | OAuth and tenant discovery | `SPEC/auth/token.rs:113,147,158`, `CLIENT/auth.rs:134,506,612,1180`. `WyrdTokenFields` adapts the OAuth library's extension mechanism. `TokenResponse` and `TenantRoute` remain canonical. The token cache and transport own distinct responsibilities. |
| ISO-06 | SDK bindings and GitHub fixture | `TEST/server.rs:3580,3617`, `TEST/github.rs:1729,1749`, `sdks/wyrd-sdk-python/src/testing.rs:507,543,1320`, `sdks/wyrd-sdk-ts/native-testing/src/lib.rs:588,625`, `sdks/wyrd-sdk-ts/native-testing/src/github.rs:284`, `sdks/wyrd-sdk-rust/tests/integration/support/mod.rs:187,212,251`. Language-specific adapters delegate to Rust fixture behavior. Their public return shapes and runtime handling justify the bindings. |
| ISO-07 | SPA and SSR session lifecycles | `UI/spa/lib/session.ts:110,167`, `UI/app/server/cookies.ts:19,32`, `UI/app/server/session.ts:11,90`, `UI/app/lib/server/auth/browser-sessions.ts:123,289`. Browser fetch, cross-tab invalidation and QueryClient teardown differ from request-scoped cookie forwarding and SSR request memoization. Share DTOs and pure rules only. |
| ISO-08 | Workspace shell | `UI/spa/components/WorkspaceShell.tsx:50,66,84`, `UI/app/components/Shell.tsx:27,45,80`. The TanStack shell owns new navigation, Recent and sidebar behavior. The legacy shell depends on React Router context and existing observation workflows. Keeping both shells is justified through migration. |
| ISO-09 | Browser recorder and recording proxy | `UI/app/lib/board-test-support.ts:44,135`, `UI/app/lib/spa-recorder.ts:26,124`. The proxy captures BFF-to-Rust traffic and supports upstream gating and rewrites. The SPA recorder captures Chromium request timing, cancellation and sequential waves. These measure different boundaries. |
| ISO-10 | Rust asset hosting and build machinery | `SERVER/build.rs:63,181,218,380,437`, `SERVER/src/http/spa.rs:42,55,95,117,224`, `SERVER/wyrd-ui/vite.spa.config.ts`. Build-time artifact validation, runtime HTTP caching and Vite asset production have separate owners. The deployment probes in `scripts/server/` exercise real process boundaries. No second equivalent embedded-asset implementation was identified. |

The existing CLI password-reset path also correctly delegates through the client from `crates/wyrd/wyrd-cli/src/principal/user.rs:140–150`. It does not warrant a separate implementation finding.

### Additional observation — Route inventory

`SERVER/src/http/spa.rs:55–86` registers document paths that `UI/spa/router.tsx:196–218` does not currently register, including `/repositories`, `/gateway`, `/bifrost` and `/rum` beneath the tenant.

This is a cross-host parity concern. I excluded it from the duplication totals because the Rust document allowlist and TanStack route tree have distinct execution responsibilities. Verify which paths are intentionally reserved against the approved route inventory.

---

## 6. Recommended remediation order

| Priority | Remediation | Findings |
|---|---|---|
| 1 | Consolidate wire types, generated problems and tenant-key validation | DUP-01–04 |
| 2 | Consolidate verified-route assertions and catalog selector handling | DUP-05–06 |
| 3 | Consolidate navigation, entry workflow and proof behavior | DUP-07–08, DUP-15–16 |
| 4 | Establish shared browser-safe primitives and Account helpers | DUP-13–14, DUP-17–18 |
| 5 | Remove repeated fixture setup and origin parsing | DUP-09–12 |

### Verification requirements

- Both the SPA and SSR production builds must continue to work.
- The SPA dependency graph must exclude `react-router`, `app/server/*`, `app/lib/server/*`, `wyrd-ai` and `wyrd-ai-ui/node`.
- Shared browser modules must be included in `SERVER/build.rs:455–462` freshness inputs.
- Preserve existing tenant mismatch, cookie ambiguity, bearer precedence, origin and permission-catalog assertions.
- Exercise both hosts' entry, signup, discovery, recovery, password and Account journeys against shared behavior.
- Preserve existing Account request budgets and authority-cache behavior.
- Retain independent journey assertions while sharing fixture setup.

**Maintainer conclusion:** The most consequential duplication is the parallel browser contract and onboarding implementation. Establishing those shared owners before TASK-004 will prevent subsequent page migrations from turning temporary host coexistence into a permanent second implementation of Wyrd's browser behavior.