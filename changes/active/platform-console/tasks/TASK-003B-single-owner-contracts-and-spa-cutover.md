---
id: TASK-003B
kind: implementation
status: ready
spec: SPEC-platform-console
spec_revision: 5
requirements: [RT-1, RT-2, RT-3, RT-4, RT-5, RT-6, VIS-1, AC-1, DATA-1, READ-1, READ-2, READ-3, PERF-1, PERF-2, AC-P, AC-I]
depends_on: [TASK-003]
---

# Give the console one application, one contract projection and one production host

Start only after TASK-003 passes independent review. Revision 5 supersedes its temporary mixed-host requirement. Keep this one checkpoint and require independent PASS before 004.

Use 003’s Rust-served TanStack application, 002’s human authentication and authorization, and 001’s transport. Remove the unshipped React Router application before 004 introduces the next set of analytical reads. A developer adding a console capability must find one existing application, one source for its wire types, one way to load data and one browser harness.

Follow the [task handoff](../acceptance.md#before-starting-a-task), [approved requirements](../spec.md), [runtime and deployment](../design/ui-architecture.md#agreed-production-runtime), [delivery sequence](../design/delivery-sequence.md) and [duplication audit](../review/duplication-audit-001-003.md). Use the [deployment authority](../../../../architecture/operations/deployment-and-release.md) for the installed executable and official images.

## Problem and locked decisions

The cumulative audit of 001–003 identified eighteen duplicated responsibilities. Eleven originated in 003. Keeping the previous application alive for browser tests forced the new console to share some implementations across incompatible hosts and duplicate others.

The current consolidation work already brings several responsibilities together. Preserve that work where it establishes the intended owner. Finish the consolidation by removing the second host and the contracts, build machinery and test infrastructure it required.

The existing hand-written browser projections also demonstrate why structural compatibility assertions are insufficient. `wyrd-spec/src/auth/browser.rs::BrowserCredential` is a serialized enum and `BrowserSessionView::credential` is required. The working browser projection describes an optional object containing `id` and `kind`. Generate the actual wire type.

The following decisions are settled.

1. **Delete React Router and runtime SSR in 003B.** Delete the application, its server modules, loaders, actions, Node entry point, runtime dependencies and build output. There is no compatibility period, alternate startup mode, forwarding route or replacement BFF.
2. **Keep one SPA.** `wyrd-ui/spa/` is the application. React, Vite, TanStack Router and TanStack Query remain. Rust serves the compiled assets. TanStack Virtual enters with 004’s waterfall.
3. **Keep one production process.** The native installation and official images run `wyrd-server`. Node remains available for development tooling, code generation, Chromium tests and independent TypeScript SDK workloads.
4. **Generate browser contracts from Rust.** No hand-maintained wire DTOs, SDK runtime imports, native bindings, duplicate problem catalogs or locally invented Wyrd codes.
5. **Keep reusable UI implementation internal.** Remove the publishable `wyrd-ai-ui` package, its executors, interactive MCP App and distribution machinery. Retain useful browser-safe rendering and presentation logic under the SPA.
6. **Keep product scope with its assigned task.** Do not rebuild Verify, Observe, Home analytics, Registry, administration, Gateway, billing or quickstarts here. Preserve their existing Rust behavior and executable lower-tier coverage. Assign every displaced browser outcome to its first usable SPA task.
7. **Preserve the approved boundaries.** No new product endpoint, persistence mechanism, migration, permission, SDK method, synchronous hot-path wait or change to an approved read budget.

003B is an internal development checkpoint. The candidate is not ready for release until 011 completes the rebuilt journeys and integrated release verification.

## Canonical single-owner map

Paths below are relative to the repository root unless introduced by one of these abbreviations.

| Prefix | Directory |
| --- | --- |
| `SPEC` | `crates/wyrd-spec/src` |
| `AUTH` | `crates/wyrd/wyrd-auth/src` |
| `CLIENT` | `crates/shared/wyrd-client/src` |
| `SERVER` | `crates/wyrd/wyrd-server` |
| `TEST` | `crates/wyrd/wyrd-testing/src` |
| `CLI` | `crates/wyrd/wyrd-cli` |
| `UI` | `crates/wyrd/wyrd-server/wyrd-ui` |
| `SPA` | `crates/wyrd/wyrd-server/wyrd-ui/spa` |

### Rust and generated contracts

| Responsibility | Single owner | Consumers and constraints |
| --- | --- | --- |
| Tenant route syntax | `SPEC/ids.rs::TenantSlug` | Rust route admission, clients and server. Generate or derive browser validation inputs from this owner. Browser validation is advisory. |
| Bare HTTP(S) origin validation | `SPEC/auth/browser.rs::is_bare_http_origin` | `CLIENT/transport/credential.rs` and `SERVER/src/config.rs`. Each retains its own error and stricter transport policy. |
| Browser login, proof, discovery, session and password contracts | `SPEC/auth/browser.rs` | Rust handlers and generated browser contracts. |
| Social provider and advertised login methods | `SPEC/auth/social.rs` | Login, signup, invitations and Account. |
| Account and credential contracts | `SPEC/auth/tenant_principals.rs` | Profile, credential listing, issuance and revocation. |
| Permission vocabulary and effective access contracts | `SPEC/auth/access.rs` | Authorized catalog, roles, assignment previews and generated projections. |
| Card, execution, analytics and subsequent read contracts | Existing domain modules under `SPEC` | Add each new request, response and nested wire type beside its domain. Never define a second browser wire shape in a handler. |
| Stable codes and problem envelope | `SPEC/error.rs::WyrdError`, `WyrdProblem` and existing domain error modules | Rust problem responses, generated codes and safe fallback examples. |
| Verified tenant-route comparison | `AUTH/authority.rs::AuthorityCache::require_route` | HTTP authentication, gRPC and the browser permission catalog. Reuse the verified route and canonical mismatch error. |
| Browser selection and validated catalog selector | `SERVER/src/auth/browser.rs` and `SERVER/src/http/middleware/authenticate.rs` | Decode the selector once, reject missing or duplicate selection as required, carry `CatalogTenantSelector` through request extensions. |
| Permission catalog response | `SERVER/src/components/principals/access.rs` | Consume the validated selector and verified route. No second query decoder. |
| Durable reads and mutations | `SERVER/src/components/<domain>/{routes,service}.rs` and existing narrower owners | Authorization, filtering, aggregation, paging and budget accounting stay in Rust. |
| Document and static asset delivery | `SERVER/src/http/spa.rs` | Explicit registered routes, cache policy, asset lookup, ETags and missing-chunk behavior. |
| Router composition | `SERVER/src/http/router.rs` | Mount the SPA outside protected APIs and OpenAPI. Preserve API, callback, download, stream and protocol routing. |
| Asset embedding and freshness | `SERVER/build.rs` | Consume one Vite output and watch one application tree. |
| Human password-session fixtures | `TEST/human_login.rs` | Reuse `post_password_login`, `tenant_session_cookie` and `oneshot_password_cookie` from `TEST/server.rs`, `TEST/github.rs` and principal-role fixtures. Preserve raw negative cases. |
| Real-server browser fixture lifecycle | `SERVER/tests/integration/identity_ui_e2e.rs` | Bound server, public origin, tenant seeds, providers, Chromium invocation and shutdown. |
| Experiment domain seeds | `SERVER/tests/integration/pg_experiment_ui_e2e.rs` | Preserve real SDK-created Runs, artifacts, files, authorization and tenant fixtures for 006. |
| Schema root registration and safe problem examples | `crates/wyrd-spec/examples/gen_schemas.rs` | One transient schema bundle, derived error codes and canonical safe examples. |
| TypeScript lowering and emission | `scripts/gen_ts_types.py` | One lowering implementation for SDK and browser outputs. |
| Regeneration and drift detection | `mise.toml` tasks `codegen:regen`, `codegen:check` | Every committed generated projection participates in drift detection. |

Keep `SERVER/src/auth/browser.rs` responsible for session selection and `SERVER/src/http/middleware/authenticate.rs` responsible for authentication and route verification. The existing Rust consolidations for DUP-05, DUP-06, DUP-09 and DUP-10 should survive intact where they meet these responsibilities. Do not introduce another authentication abstraction to reorganize already-correct code.

### Target application structure

```text
crates/wyrd/wyrd-server/wyrd-ui/
├── brand/
│   ├── DESIGN.md
│   ├── palette.json
│   ├── gen-theme.mjs
│   ├── gen-theme.test.mjs
│   └── theme.css
├── spa/
│   ├── index.html
│   ├── main.tsx
│   ├── router.tsx
│   ├── app.css
│   ├── generated/
│   │   └── contracts.ts
│   ├── lib/
│   │   ├── http.ts
│   │   ├── tenant.ts
│   │   ├── tenant-navigation.ts
│   │   ├── session.ts
│   │   ├── query.ts
│   │   ├── queries.ts
│   │   ├── problems.ts
│   │   ├── onboarding.ts
│   │   ├── account.ts
│   │   └── theme.ts
│   ├── components/
│   │   ├── WorkspaceShell.tsx
│   │   ├── PreloadErrorBanner.tsx
│   │   ├── onboarding.tsx
│   │   ├── ui/
│   │   │   └── core.tsx
│   │   └── settings/
│   │       ├── controls.tsx
│   │       └── RecoveryEmail.tsx
│   ├── routes/
│   │   ├── entry/
│   │   └── tenant/
│   └── features/
├── tests/
│   ├── support/
│   │   ├── browser.ts
│   │   └── recorder.ts
│   ├── account.integration.test.ts
│   ├── onboarding.integration.test.ts
│   ├── production-auth.integration.test.ts
│   └── boundaries.test.ts
├── package.json
├── pnpm-lock.yaml
├── tsconfig.json
├── vite.config.ts
└── vitest.config.ts
```

Add `spa/routes/platform/` with 008. Keep existing brand sources and assets omitted from the abbreviated tree. Colocate unit and component tests with the code they exercise. Keep real-server Chromium tests under `tests/`. Create feature directories only when they have a consumer.

There is no `app/`, `packages/ui/`, second application configuration, package distribution or production Node entry point.

### Browser ownership

| Responsibility | Owner | Required behavior |
| --- | --- | --- |
| Application mount | `SPA/main.tsx` | Construct the session controller and Router once. Bind lifecycle listeners once. |
| Location, route admission and splitting | `SPA/router.tsx` | Validated locations, typed search parameters, lazy route imports and Query preloading. No independent remote-data cache. |
| Generated wire surface | `SPA/generated/contracts.ts` | Generated types, canonical error-code union, safe problem examples and generated tenant validation inputs. No executable SDK dependency. |
| Tenant syntax and extraction | `SPA/lib/tenant.ts` | Move the pure implementation from `packages/ui/src/lib/tenant.ts`. Consume generated syntax inputs and reuse it everywhere in the SPA. |
| Same-origin navigation | `SPA/lib/tenant-navigation.ts` | One `safeNextPath` and pasted-workspace URL interpretation. Preserve the requested tenant and approved return path. Reject foreign origins, cross-tenant paths, unsafe encodings and protocol-relative targets. |
| Session lifetime | `SPA/lib/session.ts::SessionController` | Selected identity, client replacement, cancellation, visibility, cross-tab reconciliation, restored history and tab-local Recent. |
| QueryClient construction and policy | `SPA/lib/query.ts` | One factory, RT-4 freshness and retention categories, cancellation and bounded retry policy. |
| Shared session and Account query options | `SPA/lib/queries.ts` | Selected session, advertised methods, profile, credential pages and authenticated session enumeration. Route and component call the same options factory. |
| Domain query options | `SPA/features/<domain>/queries.ts` | Tenant, viewer, operation and normalized input keys. Typed requests, shared options, cancellation and domain invalidation. |
| Same-origin JSON transport | `SPA/lib/http.ts` | Move transport out of session. Own credentials, AbortSignal forwarding, status, empty bodies and the sole reviewed JSON decode boundary. |
| Problem handling | `SPA/lib/problems.ts` | Consolidate the existing problem projection and SPA error handling. Own fallback lookup, narrowing, `SpaHttpError`, refusal classification, retry extraction and user-facing guidance. |
| Workspace creation and human entry | `SPA/lib/onboarding.ts` | Signup, challenge, verification, discovery, invitations, recovery and browser proof requests. Preserve browser-bound cookies and generic outcomes. |
| Entry presentation | `SPA/components/onboarding.tsx` | One entry layout, proof controls, notices, links and completion states. |
| Account lifecycle | `SPA/lib/account.ts` | Credential paths, scopes, validity bounds, issuance and revocation behavior, one-time secret presentation rules. |
| Shared visual primitives | `SPA/components/ui/core.tsx` | Existing buttons, input, fields, notices, sections, empty states, headers and accessible controls. |
| Settings and credential controls | `SPA/components/settings/controls.tsx` | Password visibility, provider marks, rows, status, credential display and settings controls. |
| Recovery email | `SPA/components/settings/RecoveryEmail.tsx` | One authenticated recovery-email workflow and its presentation. |
| Shell | `SPA/components/WorkspaceShell.tsx` | Rail, sidebar, keyboard navigation, shell dimensions, search and Recent presentation. |
| Theme and local preferences | `SPA/lib/theme.ts` | Initial theme script, application, persistence and sidebar preferences. Vite consumes the same initialization source. |
| Visual tokens | `UI/brand/palette.json` and `UI/brand/gen-theme.mjs` | Generate `brand/theme.css` and the existing documentation projection. Preserve documentation reading faces. |
| Browser test setup | `UI/tests/support/browser.ts` | `createHumanUser`, `submitPasswordLogin`, browser/context setup and common human setup. Callers own navigation and assertions. |
| Browser request measurement | `UI/tests/support/recorder.ts` | Move `app/lib/spa-recorder.ts`. Own capture, timing, wave calculation, cancellation, failures and request normalization. |
| Owner and import checks | `UI/tests/boundaries.test.ts` | Enforce browser dependency and generated-contract boundaries through the existing Vitest lane. |

Replace `session.ts::sameOriginJson<T>` and `app/lib/onboarding.ts::auth` together. Domain request functions bind method, path, generated query/body and allowed status-specific result at the transport boundary. Remove unrestricted caller-chosen response types, unknown bodies, inline wire assertions and the independent onboarding fetch. Decode untrusted JSON once, narrow problems through `problems.ts` and surface malformed replies, network failure and cancellation distinctly. Replace `AuthAnswer`, `DiscoveryWorkspace`, local `DiscoveryPage` and `worded` with generated payloads and local display state. Preserve flow cookies, proof fragments, one-use binding, redirects and generic anti-enumeration results.

`lib/queries.ts` owns identity and Account keys, page options and invalidation prefixes. Remove both literal credential prefixes in `AccountPage.tsx`. Issue and revoke through the same factories. With two viewers and warmed unrelated reads, show the changed viewer’s credential pages become stale and active data refreshes without refreshing profile, session enumeration or the other viewer. Prove shell and Account join one pending profile and reuse the fresh result. In 004 repeat across Home and Verify with one execution ID.

Keep browser-safe renderer implementations under `SPA/components/` when shared across domains. Place domain-specific rendering, parsing, layout and presentation under `SPA/features/<domain>/`. Preserve existing useful implementations and their behavioral tests. Do not preserve a package facade, executor interface or universal view-document abstraction to reach them.

Use `@spa/*` for application imports. Remove `~`, `$lib`, the package self-imports and every alias resolving into the deleted application.

### Subsequent feature ownership

| Task | SPA owner | Rust owner |
| --- | --- | --- |
| 004 | `features/{verify,execution,observe,trace,home,query,dashboards}/` | Existing verification, analytics, observation and Bifrost owners identified in 004 |
| 005 | Existing consumers of changed declarations and generated contracts | `wyrd-spec` Card, Verifier and binding owners, registration and delivery owners |
| 006 | `features/{cards,service,experiments}/` | Card, file and `components/experiments/` owners |
| 007 | `features/{repositories,review,delivery}/` | GitHub, delivery and verification owners |
| 008 | `features/{access,members,gateway,platform}/` | Principal, Gateway and platform administration owners |
| 009 | `features/{usage,capacity}/` | Usage, accounting, storage and tenant-policy owners |
| 010 | `features/usage/` | Existing tenant-policy and approved hosted-operation owners |
| 011 | `features/quickstarts/` | Existing example, installation, distribution and onboarding owners |

A route composes its feature and shared components. The originating feature’s `queries.ts` alone normalizes inputs and defines keys, options and invalidation for each operation. Routes, components and other domains import these factories, including Review’s use of execution reads. Keep mutation functions in `mutations.ts` when needed. Keep hooks local until a second consumer justifies sharing. Add no global hooks directory or speculative feature scaffolding. Add a feature-level `queries.ts` when the feature introduces remote reads. Keep presentation-only state and derived view models local. Do not introduce a generic repository, service, DTO or query abstraction between generated contracts and the domain options.

## Exact codegen design

### 1. Extend the existing generator

`mise run codegen:regen` currently runs `crates/wyrd-spec/examples/gen_schemas.rs` twice. The default invocation writes the safe UI examples and TypeScript error-code union. The `contracts` invocation writes a transient JSON Schema bundle to stdout. `scripts/gen_ts_types.py` consumes that bundle and emits the SDK’s `card-types.ts`.

The generator already shares one `SchemaGenerator` and `$defs` collection. The Python lowering already resolves reachable definitions, handles Card envelopes and fails on unsupported shapes. Extend these owners.

Keep these existing outputs.

```text
crates/wyrd-spec/schemas/ui_problem_examples.json
sdks/wyrd-sdk-ts/wyrd/src/error-codes.ts
sdks/wyrd-sdk-ts/wyrd/src/card-types.ts
```

Add exactly one browser output.

```text
crates/wyrd/wyrd-server/wyrd-ui/spa/generated/contracts.ts
```

The browser output must be self-contained. It must compile and build with the TypeScript SDK package, its generated JavaScript, `node_modules` and native addon absent.

Do not commit the transient schema bundle. Do not introduce a second schema parser, hand-written browser template containing DTO fields or a separate UI-only contract registry in Python.

### 2. Register public roots once in Rust

Extend the existing `roots!` registrations in `gen_schemas.rs::contracts()` with audience (SDK, SPA, both or schema-only) and wire direction (input, output or split input with shared output definitions). Retain the transient `roots` mapping and shared `$defs`. Derive all four Python selections from this metadata. Preserve `WIRE_ROOTS` exports, `REQUEST_ROOTS` input traversal, `SPLIT_REQUEST_ROOTS` mode-sensitive traversal and `SUPPORTED_KINDS` specialization. Register the existing typed Card kinds in Rust once, including Audit, Trigger and Operator until 005. Keep the untyped fallback and SDK public names. Compute each audience’s reachable graph separately. Shared mode-sensitive definitions keep required output fields and gain input variants through the existing lowering. Preserve SDK behavior even where the SPA has a different reachable subset.

This is the complete 003B SPA root set. Input includes query parameters. “Both” means SDK and SPA. A repeated response is registered once. Select nested types transitively, without making them independent roots.

| Rust root | Audience | Direction | First consumer |
| --- | --- | --- | --- |
| `LoginMethodsQuery` | SPA | Input | Entry and workspace login |
| `LoginMethodsResponse` | SPA | Output | Advertised methods and provider order |
| `BrowserLoginRequest` | SPA | Input | Company, social and invitation login |
| `BrowserLoginResponse` | SPA | Output | Login and social signup authorization URL, 200 |
| `SignupBeginRequest`, `SignupVerifyRequest`, `SignupCompleteRequest` | SPA | Input | Workspace creation and proof |
| `ProofStatusResponse` | SPA | Output | Email signup, contact, discovery and reset request 202, signup verification 200 |
| `SignupProofResponse`, `SignupCompleteResponse` | SPA | Output | Live proof and created workspace |
| `DiscoveryRequest`, `DiscoveryVerifyRequest`, `DiscoveryQuery` | SPA | Input | Discovery email, proof and continuation |
| `DiscoveryPage` | SPA | Output | First and subsequent workspace pages |
| `ContactRequest`, `ContactVerifyRequest` | SPA | Input | Recovery address request and verification |
| `PasswordSignupRequest`, `PasswordLoginRequest` | SPA | Input | Invitation enrollment and local login |
| `PasswordChangeRequest`, `PasswordResetCodeRequest`, `PasswordResetRequest` | SPA | Input | Account change, mailed code and reset |
| `BrowserSessionQuery`, `BrowserLogoutRequest` | SPA | Input | Tenant selection, permission catalog query and logout |
| `BrowserSessionView`, `BrowserSessionsResponse` | SPA | Output | Enrollment 201, login 200, selected and enumerated sessions |
| `CurrentUserProfile` | Both | Output | Shell and Account identity and permissions |
| `CredentialListQuery` | Both | Input | Account cursor |
| `CredentialListResponse`, `IssuedCredential` | Both | Output | Account metadata pages and one-time issuance |
| `CreateUserCredentialRequest` | SPA | Input | Personal key issuance |
| `PermissionCatalog` | SPA | Output | Retained access vocabulary checks, authorized picker in 008 |
| `WyrdProblem` | SPA | Output | Shared refusal handling and example validation |

Use nested `SocialProvider`, `LocalCredentials`, `DiscoveredWorkspace`, `BrowserCredential`, `AccountAuthentication`, `CredentialMetadata` and `PermissionCatalogEntry` from those roots. Account scopes use the authenticated profile. Add no catalog read to Account. Keep `CatalogTenantSelector` private. Contact verification, password change/reset, logout and credential DELETE succeed with empty 204. Do not generate `CredentialRevoked` as that DELETE’s body. Callbacks, bytes and redirects have no invented JSON wrapper.

The remaining roots are for retained, tested presentation logic only. They authorize no page loads.

| Rust root | Audience | Direction | First consumer |
| --- | --- | --- | --- |
| `Card` | Both | Output with existing Card specialization | Card and Verifier rendering, including referenced specs and relationships |
| `CardSummary`, `RelatedCardsResponse` | Both | Output | Version and relationship presentation |
| `VerificationExecutionState`, `VerificationDetails`, `InvocationPage` | Both | Output | Execution state, steps and progress |
| `Publication`, `PublicationPage`, `FindingFeedbackPage` | Both | Output | Evidence, producer and feedback presentation |
| `RunRecord`, `RunFile`, `RunArtifact`, `MetricPoint` | Both | Output | Run values, files, artifacts and metric rendering |

Keep layout and plot calculations on local presentation inputs. No legacy package executor, analytics request inventory or handler-local type moves in 003B. For 004–011 register the exact additional request, query and response roots for each first browser read **and mutation** in its delivery task. This includes 004’s analytical and saved asset operations, 006’s registry, file and Run operations and 008’s access writes. Reuse existing shared registrations. Move only an actually consumed public handler-local wire type to its narrow `wyrd-spec` domain before registration. Keep internal rows, secrets and server state private. No parallel Python list, browser DTO hierarchy, Rust UI service or production adapter.

### 3. Emit the actual serialized representation

Extend `scripts/gen_ts_types.py` to lower each selected audience through its existing lowering implementation and render the corresponding module.

Preserve:

- Serde property names, tagged unions and enum wire values.
- Required, optional and nullable distinctions.
- Nested definitions, identifiers, ranges and cursor fields.
- Existing specialized Card envelope handling.
- Explicit arbitrary JSON only where the Rust contract permits arbitrary JSON.
- Deterministic ordering and generated-file headers.

Fail generation on missing roots, unresolved references, incompatible duplicate names and unsupported schema constructs. Do not silently substitute `any`, `unknown`, `Record<string, unknown>` or a generic response envelope for a known wire type.

Derive the browser’s specialized Card inventory from the same Rust registrations and existing envelope logic. TASK-005 owns the approved declaration cutover. Regenerate both audiences there without maintaining an independent UI list of supported kinds.

`SPA/generated/contracts.ts` exports named types directly. Browser modules import them using `import type`. The only runtime data exports are generated, browser-safe constants required by the application.

### 4. Generate the browser problem catalog once

Keep `gen_schemas.rs::write_problem_examples` and `WyrdError::as_problem_json()` authoritative. Keep safe detail sanitization.

Obtain the browser catalog from the same generated example values. Emit them into `SPA/generated/contracts.ts` as a typed, immutable map. Emit the `WyrdErrorCode` union from the same sorted, deduplicated `WyrdError::codes()` collection used by the SDK.

Remove `packages/ui/src/lib/problems.json` and the copying operation in `packages/ui/scripts/catalog.ts`. There is no second checked-in JSON catalog.

`SPA/lib/problems.ts` consumes the generated map and `WyrdProblem` type. It owns:

- Lookup by generated example key and known code.
- Canonical fallback selection for missing or malformed problem bodies.
- Safe narrowing of untrusted response data.
- HTTP status, cancellation and authorization classification.
- Positive whole `details.retry_after_seconds` extraction.
- Existing seconds/minutes formatting and remediation fallback.

Preserve a valid server-provided code, including an unfamiliar code returned by a newer server. Treat it as received data. Do not add it to the local union or synthesize a Wyrd code for a browser-only failure.

A network failure, cancellation or chunk-loading failure may carry a local presentation state. It must never become a fabricated server problem.

### 5. Keep tenant syntax aligned

Generate route grammar from `SPEC/ids.rs::validate_tenant_slug` for `TenantSlug`. Factor shared declarative inputs there as needed. `SPA/lib/tenant.ts` alone validates and extracts route keys, 1–63 ASCII characters starting with lowercase alphanumeric, then lowercase alphanumeric, underscore or hyphen. Preserve short and underscore keys, reject malformed, encoded separator and cross-tenant targets, and keep pasted navigation on the current origin. Rust still verifies access.

Keep narrower creation guidance in onboarding. Only `SERVER/src/components/platform/provisioning.rs::RESERVED_SIGNUP_SLUGS` reserves names for self-service signup. Test public refusal for an unclaimed reserved name such as `admin` with the same unavailable response as a taken name. Provision it as an operator, then sign in and navigate there. Never filter it from discovery or routing.

### 6. Prove contract drift is visible

Extend `mise.toml`’s `GENERATED` list with the repository-relative browser output above and remove all deleted package outputs. Preserve the existing before/after digest comparison, theme generation tests and SDK checks.

Generate both TypeScript outputs from the same transient bundle in one Python invocation. Keep code generation independent of the SDK native build and any running server.

Replace the handwritten `app/lib/browser-contracts.ts` and its SDK compatibility test with generated-contract consumption and type-level regression cases.

At minimum prove:

1. `BrowserSessionView.credential` accepts the serialized Rust variants and rejects the former optional object.
2. `principal_kind`, session fields, optional username values and credential metadata match real serialized fixtures.
3. Credential issuance and listing use distinct generated response contracts.
4. A browser-only read becomes importable after a single Rust registration without appearing in the SDK public surface.
5. An added nested field is reflected after regeneration.
6. A missing or unsupported registered schema fails generation with the owning type identified.
7. Every generated fallback example conforms to `WyrdProblem` and uses a real catalog code.
8. A second regeneration produces no differences.

Add generator regression tests beside `scripts/gen_ts_types.py` and run them from `codegen:check` with strict TypeScript consumption tests in the owning UI and SDK lanes. Include a shared nested field defaulted on request and required on response (exercise `AlterTableRequest` and `BifrostTableDescription` through `FieldSpec`). Reject omitted required output while accepting omitted input, and distinguish null from omission. Check both audiences, SDK export parity, Card specialization, unresolved refs and conflicting names.

Replace unconditional `TS_OUT.write_text` with byte comparison for both outputs. Verify a second run preserves bytes and mtimes and an existing required embed stays fresh. Change a reachable input and prove regeneration invalidates the old embed until rebuilt. Run `mise run docs:test` against the transient bundle. Preserve `docs/src/lib/diagrams/diagrams.test.ts` lookups of `VerificationExecutionStatus`, `OperatorDispatchStatus` and `VerificationVerdict` under `$defs`. Do not add runtime schema parsing to production requests solely to prove generated type compatibility.

## Exact deletion inventory and impact matrix

The following dispositions cover entire subtrees. Extract the explicitly retained implementation and tests before deleting the old tree. Remaining files in a deleted subtree are removed, including obsolete tests, mocks, assets, route-generated types and configuration.

### Application and package

| Current location | Disposition in 003B |
| --- | --- |
| `UI/app/routes.ts` | Delete the React Router route manifest. |
| `UI/app/routes/**` | Delete all SSR routes, resource routes, loaders and actions. Preserve the already implemented human entry and Account behavior through `SPA/routes/`. Transfer later browser outcomes according to the journey matrix. |
| `UI/app/server/**` | Delete session forwarding, server request handling, entry modules and BFF-specific policy. |
| `UI/app/lib/server/**` | Delete server adapters, browser session classes, upstream request handling, redaction adapters and BFF-only tests after retaining assigned outcomes. |
| `UI/app/root.tsx`, application entries and remaining root application files | Delete. `SPA/index.html` and `SPA/main.tsx` own startup. |
| `UI/app/lib/browser-contracts.ts` and its compatibility tests | Delete. Replace with the generated projection and generator regression coverage. |
| `UI/app/lib/{account,onboarding,tenant-navigation,theme}.ts` | Move the browser-safe owner and its relevant unit tests to `SPA/lib/`. Remove host assumptions. |
| `UI/app/lib/problems.ts` | Consolidate with `SPA/lib/problems.ts` and consume generated problem data. |
| `UI/app/components/ui/core.tsx` | Move to `SPA/components/ui/core.tsx`. |
| `UI/app/components/settings/{controls,RecoveryEmail}.tsx` | Move to `SPA/components/settings/`. |
| `UI/app/components/onboarding.tsx` | Move to `SPA/components/onboarding.tsx`. |
| `UI/app/lib/spa-recorder.ts` | Move to `UI/tests/support/recorder.ts`. Update the existing recorder tests. |
| `UI/app/lib/board-test-support.ts` | Retain browser setup and human-login helpers under `tests/support/browser.ts`. Delete proxy startup, BFF startup and upstream SQL classification. |
| `UI/app/lib/*-host.ts`, server-facing domain orchestration and route-data helpers | Before deletion, transfer filter, ordering, scope, cursor, partial-result and cancellation assertions to executable Rust owner tests and pure presentation tests. Record selectors and corresponding feature handoffs in the ledger. Retire only host mechanics. |
| `UI/app/app.css` | Move to `spa/app.css`. Replace `~/app.css` in `spa/main.tsx` with the local import. Point Tailwind discovery at SPA routes, features, components and helpers only. Retain `../brand/theme.css` and verify both themes in the compiled application. |
| Remaining `UI/app/**` | Delete after preserving reusable browser presentation, domain logic and behavioral tests at the owners above. |
| `UI/react-router.config.ts` | Delete. |
| `UI/scripts/emit-entry.mjs` | Delete. |
| `UI/vite.config.ts` | Replace its contents with the current SPA Vite configuration. |
| `UI/vite.spa.config.ts` | Delete after consolidating into `vite.config.ts`. |
| `UI/tsconfig.json` | Replace with the strict SPA configuration, including the browser tests and separate tooling types where required. |
| `UI/tsconfig.spa.json` | Delete after consolidation. |
| `UI/vitest.config.ts` | Retain one configuration for SPA unit, component, ownership and explicit integration tests. Remove old package and application aliases. |
| `UI/.react-router/`, `build/`, generated route types and obsolete build caches | Remove generated outputs and obsolete ignore entries. Ensure a clean checkout cannot recreate them. |
| `UI/packages/ui/src/lib/tenant.ts` | Move to `SPA/lib/tenant.ts`. |
| `UI/packages/ui/src/lib/{node,mcp,loaders,view}.ts` and executor tests | Delete executor, external view and portable-loader boundaries. Preserve independently useful pure calculations at their domain owner. |
| `UI/packages/ui/src/app/**`, `vite.app.config.ts` | Delete the interactive MCP App, its entry and bundle tests. |
| `UI/packages/ui/src/lib/{WyrdView.tsx,WyrdView.css,schemas.ts,catalog.json,contract.ts,index.ts}` | Remove external view rendering, published catalog, package exports and hand-assembled contract surface. Extract useful browser components before deletion. |
| `UI/packages/ui/src/lib/components/**` | Retain reusable browser-safe display components under `SPA/components/` or their owning feature. Remove executor and external view-document dependencies. |
| `UI/packages/ui/src/lib/{cards,execution,experiment,format,highlight,layout,layout-edit,observe,plot,repositories,verifier,verifier-layout}.ts` | Preserve existing pure formatting, layout, graph, visualization and domain behavior with its tests. Delete host orchestration, SQL generation for built-in reads and SDK/executor coupling. |
| `UI/packages/ui/src/lib/{problems.json,theme.css}` | Delete duplicate generated projections. |
| `UI/packages/ui/scripts/{assets,catalog}.ts`, package manifests, build configurations and remaining `packages/ui/**` | Delete the package and its build/publish pipeline. |
| `UI/pnpm-workspace.yaml` | Remove the obsolete package workspace. Preserve any required pnpm build-policy settings in the root package configuration. |
| `UI/pnpm-lock.yaml` | Regenerate from the single private application manifest. No linked SDK, workspace UI package or retired host dependency. |

Remove redundant `SPA/components/{EntryLayout,RecoveryEmail,primitives}.tsx` implementations where the working consolidation has already replaced them. Retain one implementation of each behavior.

Do not preserve unused source solely because a future task may reference it. Preserve independently useful, tested browser logic. Record historical references in the packet where a future task needs to recover an assertion or design detail.

### Dependencies and scripts

Keep `UI/package.json` private.

| Dependency or script | Disposition |
| --- | --- |
| `react-router`, `@react-router/dev`, `@react-router/node`, other `@react-router/*` | Remove. |
| `isbot` | Remove with SSR. |
| `wyrd-ai`, `wyrd-ai-ui` and their local links | Remove from UI production and development dependencies. |
| `@modelcontextprotocol/ext-apps`, package-only MCP client/core dependencies | Remove with the interactive MCP App. |
| React, React DOM, Vite, React Vite plugin, TanStack Router and Query | Keep. |
| Fonts, Tailwind, Radix, graph, plotting, highlighting and existing browser libraries | Keep only dependencies directly consumed by retained browser code. Move required dependencies from the deleted package to the root manifest. |
| TypeScript, Vitest, jsdom, Playwright, Node tooling types | Keep as development dependencies. |
| `package`, `start`, React Router type generation and package export smoke tests | Delete. |
| `build` | Run `vite build` against the sole configuration. |
| `build:spa`, `check:spa` | Remove the package-level duplicate commands. Keep the repository’s `ui:build:spa` task as the build owner. |
| `check` | Strict TypeScript checking against the sole application configuration. |
| `test` | Run Vitest, excluding real-server journeys unless explicitly selected. |
| `tokens` | Keep the shared theme generator. |
| `dev` | Vite development tooling only. No server actions, SDK runtime or BFF. |

Keep `dist-spa/` as the single ignored output directory. Keep hashed asset filenames and the Vite manifest.

### Native installation and local development

| Consumer | Required change |
| --- | --- |
| `CLI/src/init.rs` | Remove `UI_ENTRY`, Node version requirements and preflight, `WYRD_UI_BIND`, UI socket reservation, `ui_command`, Node child ownership, separate UI readiness, port handling and dual-child settlement. Use the actual server origin for `WYRD_PUBLIC_URL`, login links and displayed UI location. Preserve existing output fields where they describe the same public origin. |
| `CLI/src/server/install.rs` | Remove `UI_MODULES`, client asset directory validation, `ui/package.json` parsing and installed Node dependency checks. Validate the authenticated server bundle and executable through the existing installer. Preserve signature, checksum, extraction, executable and atomic activation safeguards. |
| `CLI/tests/server_install.rs` | Replace the synthetic Node payload with the actual single-executable bundle layout. Retain tampering, missing executable, invalid archive, interrupted activation and previous-installation preservation coverage. |
| `CLI/tests/pg_tests.rs` | Remove `ui_build()`, UI symlinks, second listener, Node shims, incompatible Node and missing UI fixture cases. Prove initialization, authenticated browser entry, restart, interrupted setup, server-child failure and shutdown using the installed executable alone. |
| `sdks/wyrd-sdk-python/tests/integration/test_local_development.py` | Remove production UI build assertions, symlinks, `WYRD_UI_BIND` and UI-child termination. Exercise the installed Rust executable and its listener. Preserve Rust, Python, TypeScript and MCP saved-configuration journeys. |
| `scripts/dev/review_repository.py` | Build browser links from the configured server public origin. Remove the hard-coded `:3000` UI assumption. |
| `CONTRIBUTING.md`, `TESTING.md` | Update startup, login, review links, UI build prerequisites and verification instructions. |
| `SERVER/src/config.rs` | Remove BFF-specific deployment commentary. Preserve exact Origin validation, trusted ingress and separate transport policy. |
| `scripts/build.sh::bundle` | Install frozen UI dependencies, build the SPA, compile Rust with `WYRD_REQUIRE_SPA=1`, and stage `wyrd-server`. Delete the UI-only `ts:build`, SSR build, SDK packing, addon copying, production dependency installation and Node import smoke test. |
| `.dockerignore` | Remove exceptions admitting `release/ui/node_modules` and related obsolete payloads. |
| `.github/workflows/release.yml` | Remove the `./ui/build/index.js` archive requirement and server-bundle Node runtime assumptions. Require the executable and absence of the retired payload. Preserve independent SDK build and publication jobs. |

A missing or incompatible system Node must have no effect on an installed `wyrd init` or server startup. Node-dependent SDK and development commands retain their own prerequisites.

Use `CLI/src/server/install.rs::check_payload` on the authenticated staged executable after signature, digest and safe extraction checks, before rename or `activate`. Cover reuse of previously extracted versions too. Have the executable exercise `SpaAssets::embedded().router()` in-process through a bounded local verification mode without starting product services. Require successful HTML entry and resolve a referenced hashed script through that same router with successful JavaScript content type and nonempty bytes. Fail closed on 503, missing/replaced asset, HTML fallback, timeout or process failure. Keep ordinary server-only builds possible. No new network endpoint.

In `server_install.rs` present a correctly signed, checksum-valid executable built without assets and a valid embedded control. Verify failure cleans staging, leaves `current` and the prior runnable version unchanged and cannot activate a cached incomplete version. In `pg_tests.rs` prove the previous installation still starts and serves the console. Run the same executable check from `scripts/build.sh bundle` and on the extracted final archive for every target in `.github/workflows/release.yml` before publication. Run it inside each actual release image before publication too. Archive listings and version output alone prove neither.

For each clean `mise run dev:backend`, `mise run dev:both` and `mise run dev:full`, start without dist or cached embed. Build the SPA before compiling with `WYRD_REQUIRE_SPA=1`. Resolve one public origin from `WYRD_PUBLIC_URL` or the server default `http://localhost:8080` in mise and `scripts/postgres/dev-server.sh`. Use it for setup, callbacks, displayed links and review links. A loopback readiness probe may use the bind address. Open the displayed URL in Chromium, fetch its hashed asset, sign in, reload the selected workspace and log out. Repeat with a configured 127.0.0.1 origin and reject the other Origin. Preserve fixture startup and cleanup without waiting for a frontend port.

### Official images and deployment

| Consumer | Required change |
| --- | --- |
| `docker/official/debian/Dockerfile` | Remove the Node stage, Node executable, NGINX, UI payload, import smoke test, proxy templates, proxy directories and obsolete proxy environment. Keep required server libraries, certificates, storage ownership, non-root user and supported architecture. |
| `docker/official/rocky/Dockerfile` | Apply the same removal while preserving Rocky 9 build and runtime requirements. |
| `docker/official/extras/entrypoint.sh` | Preserve necessary storage preparation and existing server initialization responsibilities. End with `exec /usr/local/bin/wyrd-server`. Delete process arrays, BFF and NGINX startup, template substitution, internal port waits and child supervision. |
| `docker/official/extras/nginx/nginx.conf.template` | Delete. |
| Image listener defaults | Bind Rust to the existing public HTTP and gRPC ports, `8080` and `50051`. Remove the internal `8081`, `50053` and UI `3000` topology. Do not trust loopback forwarded headers by default merely because the former proxy did. |
| `scripts/server/startup-common.sh` | Exercise direct Rust readiness, SPA documents, hashed assets, device authorization, human login, browser-key refusal and API failures. Remove `.data` routes, SSR redirects, BFF child-kill assertions and process inspection through `/proc`. Support a supplied immutable image ID. |
| `scripts/server/test-startup-{dev,prod}.sh` | Exercise the actual Rust HTTP and gRPC endpoints. Preserve setup, restart, idempotence, negative authentication and storage checks. Replace the BFF-exit scenario with bounded server termination and restart. |
| `scripts/server/test-startup-identity.sh` | Stop executing Node from the product image. Keep provider forwarding in test-only infrastructure. Select the supplied image and direct public origin. |
| `crates/shared/wyrd-client/tests/integration/startup_image_journey.rs` | Retain real SDK write/read, replay and gRPC assertions. Remove NGINX-specific assumptions. |
| `docker-compose.yml`, `deploy/**`, local cluster deployment and startup consumers | Preserve public service ports, distinct peer mTLS, storage and gateway configuration. Remove any remaining BFF listener, proxy-only environment, UI payload mount or bundled proxy health assumption. Verify manifests already using the correct public ports without unnecessary edits. |

Define one optional `WYRD_STARTUP_IMAGE_ID` in `startup-common.sh` shared by dev, prod and identity, passed unchanged through all startup and container mise wrappers. When supplied, require a complete local immutable sha256 ID, verify by inspect and bypass all builds. Invalid or missing images fail without fallback. Only when unset build Debian via `scripts/build.sh image`. Track ownership and remove only lane-created tags and resources on all exits. Record image ID and revision, compare the running container’s image before and after restart and prove caller-owned images survive success and failure. Verify `scripts/server/test-kind-autoscale.sh` still consumes `scripts/build.sh image`.

In `test-startup-identity.sh` run the existing TCP forwarding logic in a dedicated test-only Node helper image, separate from the product. Attach the app to the provider network. Share its network stack for loopback 8180 → keycloak:8080 and 5556 → dex:5556. Check both discovery issuers match the browser’s URLs before login. Stop the helper before app restart, recreate it against the restarted container, recheck readiness and issuers, then test persisted session, fresh login, refusal and logout at the same public origin. Clean up the helper even on failure. Never pull Node from the server image.

Implement the document routing required by the deployment authority for `/platform`, `/platform/ui` and its registered page subtree without allowing platform APIs, authentication callbacks or protocol failures to fall through to HTML. TASK-008 owns the functional platform pages and their authenticated navigation.

Keep `/auth/device` with its existing Rust owner. Remove assumptions that a tenant login form POST is handled by an SSR action. Exercise the real browser authentication API with the correct Origin and cookie behavior.

003B proves the new bundle and both image definitions work. TASK-011 repeats the complete release matrix against the integrated candidate, including supported architectures, gateway deployment, certificate rotation and deployment continuity.

### Mise, CI and generated artifacts

Pin these isolated path selections in `.github/scripts/tests/test-detect-changes.sh`. Trace `.github/scripts/select-ci.py` outputs through required jobs and `ci-complete` in `.github/workflows/lints-test.yml`. Combine selections for mixed changes and full gates. B and I are the [real Chromium lanes](../acceptance.md#command-key). UI checks alone exclude them.

| Isolated change | Required selection and observation |
| --- | --- |
| SPA source, styles, brand, configuration or browser harness | `ui:check`, B and I, required embedded server build and server packaging for shipped inputs. Token changes also select drift checks. |
| Only `spa/generated/contracts.ts` | `codegen:check`, UI, B, I and embedded packaging. A manually altered field fails drift before regeneration can hide it. |
| Rust wire type, error catalog or schema registration | Owning Rust tests, codegen drift, docs diagrams, SDK checks, UI, B, I and embedded packaging |
| Python lowering or generator tests | Generator tests and drift, SDK checks, docs diagrams, UI, B, I and embedded packaging |
| Installer, init or bundle | CLI install suite, local development journey and actual bundle verification. Shared image inputs also select image lanes. |
| Dockerfiles, entrypoint, startup or provider forwarding | Server packaging, applicable image builds, both startup modes and container identity using the exact IDs |
| Independent TypeScript SDK/addon | Retain native build, N-API, type and journey prerequisites. No UI coupling from addon alone. |

Run drift comparison against checkout before overwriting tracked output. Order generation before SPA build before required Rust builds with `WYRD_REQUIRE_SPA=1`, including browser, development, local, packaging and release jobs. In `SERVER/build.rs` and `SERVER/src/http/spa.rs` update watched paths, isolated fixtures, rebuild diagnostic and assertion to the sole package command `pnpm --dir crates/wyrd/wyrd-server/wyrd-ui run build`. Remove obsolete package freshness exceptions. Verify `docs/PRODUCT.md` and deployment authoring sources, preserve independent docs tooling and historical benchmark SQL fixtures.


| Owner | Required change |
| --- | --- |
| `mise.toml::ui:build:spa` | Frozen install and the sole `pnpm run build`. |
| `mise.toml::ui:check` | Remove `ts:build`. Run frozen install, strict checking, unit/component tests and ownership checks. |
| `mise.toml::{build:server,test:wyrd:inner,test:bifrost:integration:server:inner}` | Preserve required embedding and ensure the SPA build precedes Rust compilation wherever the application is required. |
| `mise.toml::test:local-dev:journey` | Build the SPA before the installed server executable. Remove the second UI build. Preserve SDK prerequisites needed by the actual SDK examples. |
| `mise.toml::test:board:ui` | Remove native SDK and SSR build prerequisites. Build the SPA, install Chromium, run the bound Rust harness and select active suites explicitly. |
| `mise.toml::test:identity:ui{,:inner,:suite}` | Remove UI-only `ts:build` and SSR build. Run the embedded application with the real identity-provider fixtures. |
| `mise.toml::test:identity:journey{,:inner,:suite}` | Retain independent SDK, device-login and provider checks. Update browser selectors and descriptions. |
| `mise.toml::test:identity:ui:container` | Accept the actual image ID and invoke the direct Rust container identity journey. |
| `mise.toml::{dev:backend,dev:frontend,dev:both,dev:full}` | Use the embedded server origin for the supported console journey. Remove the separate BFF launch, UI-only authentication flags and port readiness dependencies. The frontend task may run Vite rebuild/watch tooling. Keep one served application origin. |
| `mise.toml::codegen:{regen,check}` | Generate and verify the browser projection. Remove the deleted package catalog invocation. Preserve SDK and theme checks. |
| `.github/scripts/select-ci.py` | Select UI checks for SPA, browser generation and relevant contract changes. Select the server packaging checks when embedding inputs or packaging change. Remove the premise that the UI is bundled beside the executable. |
| `.github/scripts/tests/test-detect-changes.sh` | Replace deleted application-path fixtures. Cover SPA, generator, Rust contract, build script and image changes. Remove UI-only dependence on native addon changes. |
| `.github/workflows/lints-test.yml` | Remove UI job assumptions about a built N-API addon and its cache. Retain the independent SDK and image jobs. |
| `UI/brand/gen-theme.mjs` and tests | Stop emitting `packages/ui/src/lib/theme.css`. Preserve `brand/theme.css`, documentation token output and their drift checks. |
| `UI/brand/gen-theme.test.mjs` | Remove package theme comparisons and the external export/catalog assertion reading `packages/ui/src/lib/{index.ts,catalog.json}`. Keep contrast, typography, both modes, scrollbar and native control styling, generated theme and `docs/src/styles/wyrd-tokens.css` checks. Reconcile `brand/components.json`, `brand/brand-skill.md` and `brand/DESIGN.md` with actual internal components and routes. |
| `UI/.gitignore`, repository `.gitignore` | Retain `dist-spa`, dependency and tooling output exclusions. Remove obsolete application/package build entries. |
| `docs/` | Preserve the independent documentation application, React Router dependencies and documentation build. Correct console deployment instructions and generated references through their authoring owners. |
| `.agents/skills/wyrd-ui/references/wyrd-working-map.md` and related UI guidance | Point contributors at the single SPA, generated contracts, internal components and Rust browser harness. Remove instructions to extend deleted hosts. |

Do not apply a repository-wide ban on React Router, Node, TypeScript SDK builds or independent documentation tooling. Enforce the deletion at the console application and production distribution boundaries.

## Browser journey disposition

The existing browser suite mixes product behavior, stale product assumptions and assertions about the old host. Separate those before deleting the harness.

A retained Rust HTTP or SDK test proves the server behavior it exercises. It cannot establish a browser outcome. Record displaced browser coverage as outstanding until its assigned SPA task passes.

### Shared launcher

Generalize `SERVER/tests/integration/identity_ui_e2e.rs::run_board_vitest` into the single crate-visible Vitest invocation owner. Replace every independent pnpm spawn in that file and `pg_experiment_ui_e2e.rs`. Domain fixtures keep seeds, provider lifecycle, journey data, orchestration and teardown. The launcher receives an explicit active suite, fixture environment, bound origin and optional name filter. Require successful embedded entry and its script at that origin, matching `WYRD_PUBLIC_URL`, before running `pnpm exec vitest run` in UI with `WYRD_UI_INTEGRATION=1` and the exact file under `tests/`.

B selects the eight provider-independent Account cases and active Board transfers. I supplies Mailpit, Keycloak and Dex for the remaining two Account cases through the same Account fixture, plus onboarding and production auth, adding platform performance in 008 and Usage in 009. Experiment in 006 uses the same owner. Keep `WYRD_UI_BOARD_FILTER`, `WYRD_UI_FILTER` and `WYRD_UI_EXPERIMENT_FILTER` scoped to their families. Apply a supplied pattern to case names across that family, launch only matching files with `-t`, and run the full active set without a filter. Reject unknown suites, missing prerequisites, invalid or unmatched filters, zero tests, skipped-only runs, missing required cases and nonzero exits. Compare machine-readable per-case results to selection, record executed names and counts, and fail missing fixture branches instead of returning early. Prove failures with wrong name, skipped suite and absent provider controls.

Use real Chromium for navigation, forms, rendered controls and session transitions. Direct HTTP supplements protocol, Origin, cookie, callback and refusal proof. Route login start, callback and subsequent reads deliberately across two real Rust replicas behind one stable test-only origin, recording which replica handled each. Preserve negative retired OAuth client checks in `identity_e2e.rs`.

### Rust integration fixtures

| Current fixture | Disposition |
| --- | --- |
| `identity_ui_e2e.rs::board_ui_journey` | Keep the public test entry point. Use one bound `WyrdTestServer` per isolated fixture with `WYRD_PUBLIC_URL` matching its origin. Run Account and available entry/shell assertions in 003B. Add populated board scenarios in 004. |
| `identity_ui_e2e.rs::production_ui_bff_journey` | Replace with `production_ui_journey`. Preserve real provider configuration, two Rust replicas, shared identity state, callback continuity, refusal, expiry and logout. Remove `Bff`, `start_bff`, BFF URL arrays, Node server invocation and BFF-only TLS forwarding. |
| `identity_ui_e2e.rs::bff_preserves_trusted_sources` | Replace the BFF hop assertion with direct Rust trusted/untrusted ingress and spoofed-header cases using the existing transport fixtures. |
| `identity_ui_e2e.rs::onboarding_ui_journey` | Keep signup, discovery, invitations, reset, recovery, contact and provider cases. Use the embedded SPA and actual browser auth endpoints. |
| `identity_ui_e2e.rs::usage_ui_journey` | Keep the Rust selector executable as a direct report journey in 003B. Remove the BFF invocation and browser API-key bootstrap. Preserve accounting seed and refusal/outage behavior through the existing Rust usage owners. Restore Chromium execution in 009 using a human with the required grant. |
| `identity_ui_e2e.rs::production_ui_nginx_journey` | Replace with `production_ui_container_journey` at the Rust public origin. Preserve real Keycloak, restart, cookie continuity, refusals and logout. |
| `identity_ui_e2e.rs` board, pull-request and account seed helpers | Keep reusable real-server seeds needed by active tests. Move domain-only seeds to their existing Rust fixture owners when retained there. Do not retain unused BFF fixture structures. |
| `pg_experiment_ui_e2e.rs::experiment_ui_journey` | Remove the obsolete Vitest invocation and distinct free-port BFF origin. Keep the same Rust selector active in 003B and retain the SDK-created Experiment and Run fixture through executable Rust reads and authorization assertions. Restore the Chromium invocation in 006 using the bound Rust origin and `tests/experiment.integration.test.ts`. |

A browser test requiring provider routing across replicas may use a test-only transport fixture for a stable public origin. It must forward real Rust requests without rendering pages, interpreting session state or executing production application logic.

### TypeScript integration tests

| Existing file | Run in 003B | Retained or restored later |
| --- | --- | --- |
| `app/lib/account.integration.test.ts` | Move to `tests/account.integration.test.ts`. Preserve all ten current cases across B and I, including shell geometry, exact cold reads, key lifecycle, entry/dirty state and cross-tab isolation. | 004 adds populated Recent and linked investigation behavior. |
| `app/lib/board.integration.test.ts` | Preserve direct Rust deep-link login, Account switching, sign-out isolation, Account key paging and applicable human-authentication assertions. | 004 restores investigation, Home, Observe, dashboards, query and linked execution cases. 006 restores Card-dependent cases. 007 restores review cases. 008 restores authorization and Gateway pages. |
| `app/lib/experiment.integration.test.ts` | Preserve Run, file, tenant and authorization behavior through the real SDK and `pg_experiment_tracking.rs`. | 006 restores the four Chromium scenarios covering tabs/comparison, file isolation and downloads, bounded loading and unauthorized/second-tenant access. |
| `app/lib/server/auth/onboarding.integration.test.ts` | Move human entry cases to `tests/onboarding.integration.test.ts`. Keep supported signup, discovery, email proof, password reset, contact verification, invitation acceptance, social proof and challenge behavior. | 008 restores platform administration and invitation creation through administrator pages. Use existing authenticated setup for invitation acceptance now. |
| `app/lib/server/auth/production-auth.integration.test.ts` | Move human SSO, advertised methods, required SSO, cross-replica continuity and Account entry to `tests/production-auth.integration.test.ts`. | 008 restores provider replacement, tenant administrator configuration and enforced company SSO settings pages. |
| `app/lib/server/production-host.integration.test.ts` | Retire the merged SSR host assertion. Preserve direct document, session, API and failure behavior in Rust host and browser tests. | 004 restores query interaction. 006 restores file preview/download and Card navigation. |
| `app/lib/server/usage.integration.test.ts` | Preserve exact usage, denial and outage semantics in Rust accounting and tenant-policy tests. | 009 restores month selection, export, denial and unavailable states in `tests/usage.integration.test.ts`. 010 extends the same suite for hosted lifecycle. |
| `app/lib/platform-performance.integration.test.ts` | Preserve existing platform authorization and telemetry behavior at the Rust owners. | 008 restores configured and unconfigured telemetry journeys, replica selection, Back and changed-range reads. |
| `app/lib/spike.integration.test.ts` | Preserve the pure time-bound predicate assertion at its actual Rust or browser owner. Preserve supported approval, publication and cursor behavior through the existing HTTP tests. | 004 restores invocation cursors, approval, publication and analytical plans. 007 restores latest and pinned membership cursors and completed pull-request feedback. Use supported declarations for these outcomes after 005. |
| `packages/ui/src/lib/mcp.integration.test.ts` | Retire interactive MCP App executor parity assertions. Keep existing headless MCP and SDK reads, authorized and refused. | 011 confirms absence of the interactive App and continued headless discovery and execution. |

### Board outcome ownership

The [assertion ledger](../acceptance.md#browser-assertion-transfer) assigns all 32 Board cases and every other integration case, including mixed outcomes. Reconcile against the actual passed 003 tree before deleting any source. Preserve the current Account fixture’s real 55-row continuation and separately exercise 51 active personal credentials across the 50-row boundary. Capture exact ordered IDs and names independently, follow the real returned cursor to the last key and return to newest. Require one initial workspace enumeration, none on paging and zero unrelated administration counts. Synthetic cursors, empty second pages or checking row counts alone fail.

Retire only implementation-specific observations such as React Router `.data` requests, SSR loader counts, BFF upstream SQL snapshots, Node process ownership, server action redirect mechanics and application-package imports.

Replace obsolete behavior with the approved behavior. In particular, Recent is empty after identity replacement, browser API keys cannot establish a session, and analytical work is measured through typed operations and actual server submissions.

Before displacing a supported server assertion, identify the existing executable lower-tier equivalent or add the missing assertion to the established Rust owner. Record its exact test selector and the future browser task. Do not leave ignored copies, skipped suites, empty tests or commands that succeed with zero selected tests.

## Implementation path

1. **Record the coverage transfer.**

   Reconcile the duplication audit with the current working tree. Inventory the remaining SSR consumers and reconcile every displaced product assertion in `acceptance.md` with its current Rust proof, future browser owner and expected observable result.

   Establish the required Rust HTTP/SDK coverage before removing its only browser implementation. Preserve current uncommitted consolidation work where it establishes the designated owner.

2. **Generate the browser contract surface.**

   Extend `gen_schemas.rs`, `gen_ts_types.py` and the two codegen tasks. Add only the enumerated SPA roots. Regenerate and consume the new module from the existing SPA.

   Remove handwritten DTOs, structural SDK comparisons, independent code inventories and copied fallback JSON. Demonstrate the `BrowserCredential` mismatch is rejected.

3. **Consolidate the SPA.**

   Move the retained browser-safe helpers, components and their tests into the target directories. Consolidate theme initialization and persistence, problem handling, routing, session lifetime, Query options and Account controls.

   Convert retained components to direct internal imports. Remove obsolete sources after all active consumers compile against the new owners.

4. **Replace the browser harness.**

   Move Chromium support and request recording outside the production graph. Run all presently usable human journeys against the bound Rust server. Preserve provider, Mailpit, Keycloak and Dex fixtures.

   Remove BFF startup, upstream SQL classification and duplicate user creation. Make active suite selection deterministic and fail on unknown or empty selections.

5. **Delete the previous application and package.**

   Delete `app/`, `packages/ui/`, React Router configuration, package generation, executor code, MCP App assets and Node entry machinery. Consolidate Vite, TypeScript and Vitest configurations. Regenerate the lockfile and theme outputs.

   Confirm no retained source imports removed modules, package exports or SDK runtime code.

6. **Simplify embedding.**

   Update `SERVER/build.rs` and its tests to use the sole application configuration and source tree. Preserve required-bundle checks, missing assets, freshness, clean server-only builds and deterministic embedding.

   Update the real Vite rebuild test in `SERVER/src/http/spa.rs` to use `vite.config.ts`.

7. **Remove the installed second host.**

   Update the native installer, initialization lifecycle, local development fixtures and `scripts/build.sh` together. Build and run a clean installed executable without a UI directory, system Node or separately listening frontend.

8. **Remove the container second host.**

   Update both Dockerfiles, entrypoint, startup scripts and provider test infrastructure. Verify direct Rust HTTP/gRPC, browser entry, image identity, restart and shutdown.

9. **Connect the checks and downstream tasks.**

   Update CI selection, `mise.toml`, contributor instructions and packet references. Confirm each later task starts from an existing Rust owner and the actual 003B application. Remove every instruction to extend or launch a deleted host.

## Mechanical guardrails

### 1. Generated contracts

`mise run codegen:check` must fail when any committed browser contract, SDK wire declaration, error-code projection, safe problem example or retained theme projection differs from its authoritative input.

Use the generator’s existing deterministic lowering and error handling. The browser generation path must reject incomplete registrations and unsupported shapes.

Each actual typed request or response of a browser operation must have a generated consumer. Review the Rust route signature, schema registration and consuming query options together.

### 2. Browser dependency boundary

Implement the check in `UI/tests/boundaries.test.ts` using the installed TypeScript compiler API and Vitest. Do not add ESLint or Biome solely for this task.

Examine static imports, re-exports, dynamic imports and literal `require` calls. Resolve application aliases and relative imports.

Fail when:

- A production SPA module imports `react-router`, `@react-router/*`, `wyrd-ai`, `wyrd-ai/*`, `wyrd-ai-ui`, `@modelcontextprotocol/ext-apps`, a Node built-in or a native `.node` module.
- A production module reaches `tests/`, server-side source, SDK source or a deleted tree through a relative path or alias.
- Another application entry, React Router configuration, Node UI start script or package executor is restored.
- The UI manifest restores the native SDK link, retired application package or React Router dependency.
- A browser source declares a wire type under a name owned by the generated projection.
- A browser source introduces a `WYRD_*` error-code literal absent from the generated Rust catalog.
- A generated file imports application code, SDK runtime code or Node APIs.

Use strict TypeScript and the generated types at the HTTP boundary. Trace resolved types through aliases to generated declarations at operation boundaries. Reject renamed or inline wire DTOs, unrestricted generic results, feature response casts, independent JSON fetch/decoding outside `http.ts` and fabricated problems. Exercise each violation with a failing control. Allow local form state, rendering models, query keys, test fixtures and presentation-only types.

Do not attempt to detect arbitrary semantic duplication through source-text similarity. Use the checks for enforceable ownership and review for behavioral duplication.

### 3. One source tree and build input set

`SERVER/build.rs` watches:

```text
wyrd-ui/spa/
wyrd-ui/brand/
wyrd-ui/package.json
wyrd-ui/pnpm-lock.yaml
wyrd-ui/vite.config.ts
wyrd-ui/tsconfig.json
wyrd-ui/dist-spa/
```

The generated browser module resides inside `spa/`. The build script needs no list of individual application helpers, deleted package paths or external SDK declarations.

Preserve:

- `WYRD_SPA_DIST_DIR` for existing isolated build tests.
- `WYRD_REQUIRE_SPA` for required application builds.
- The existing controlled freshness-test mechanism.
- Missing-bundle behavior for explicitly supported server-only builds.
- Missing local asset and missing script detection.
- Recursive source invalidation for additions, changes and deletions.
- Deterministic ETags and exclusion of non-public Vite metadata.

No release, installed-console or browser journey may bypass freshness validation.

### 4. Session and read ownership

Keep the RT-4 behavior in its existing session and Query owners.

- One selected-session request alongside route import.
- One session-owned QueryClient.
- Shared normalized query options between route and component.
- Existing freshness, retention and transient-read retry limits.
- No retry on mutation, cancellation, authentication, invalid input or refusal.
- Hide, cancel, clear and discard before an identity change.
- Resource-scoped eviction on resource refusal.
- No persisted remote cache or second Router freshness policy.

The recorder starts before preload and measures requests, waves, first useful data, settlement and cancellation. Prove that an extra request and a deliberately delayed independent sibling fail the applicable limit. Remove all assertions that depend on BFF request classification.

004 retains responsibility for typed analytical POST retry, cancellation, Oracle submission counts, populated Recent and waterfall virtualization.

### 5. Single-owner review gate

Every task from 003B through 011 must identify the existing owner of each changed shared responsibility in its implementation evidence.

Review rejects:

- A new wire declaration duplicating a generated contract.
- A domain read implemented through browser-side SQL for a built-in widget.
- A second problem formatter, login workflow, theme initializer or tenant predicate.
- A feature-owned QueryClient or independent authenticated remote cache.
- A second Chromium launcher, recorder or human provisioning workflow.
- A replacement package or server layer introduced to recover a deleted import.
- A browser journey counted as passing solely because its Rust counterpart passes.

A new owner is acceptable only when the change identifies a distinct responsibility that existing owners cannot reasonably support.

## Acceptance in delivery order

### 1. Add a typed console read without maintaining two contracts (RT-2, READ-1/2)

Start with a real registered Rust contract and its generated browser consumer. Change a nested serialized field through the generator fixture and observe the resulting TypeScript difference.

Demonstrate that a browser-only root is emitted without adding an SDK operation or editing a second root list. Demonstrate that an unsupported schema and stale committed output fail their respective checks.

Compile the application against generated sessions, methods, Account, credential, problem, Card and execution types with no native SDK installation.

Verify that browser credential variants, optional fields and problem examples agree with the actual Rust wire values.

### 2. Enter the console and manage an account through Rust alone (RT-1, RT-4–6, AC-1)

Start the bound server with its embedded SPA, repository PostgreSQL and the existing human fixtures. Open a deep login link in Chromium.

Exercise advertised authentication, signup, discovery, proof, recovery, invitation acceptance, contact verification, Account, key issuance and revocation. Preserve negative cases for wrong browser, expired proof, denied access, browser API keys and mandatory SSO.

Observe a selected session and the approved Account read budget. Confirm independent starts, absence of Bifrost work for Account, cancellation, late-result rejection, resource-only refusal, cross-tab logout and cleared Recent.

Verify the shell, keyboard, narrow layouts, both themes, reload behavior and existing visual requirements. No browser journey may start the retired application.

### 3. Install and start without Node (RT-1/3)

Build the server bundle from a clean checkout. Inspect the archive and install it through the real CLI.

Run initialization with Node unavailable on the installed process’s PATH. Observe the public server origin, human sign-in link and interactive SPA. Verify the HTTP and gRPC listeners, saved configuration and subsequent SDK clients.

Interrupt setup, repeat initialization, restart the server and terminate it. Confirm existing credentials and configuration survive as required, and that shutdown releases the owned listeners.

Reject altered or incomplete signed bundles through the existing installer safeguards.

### 4. Run the official images with one server process (RT-1/3)

Build the supported Debian and Rocky images on their supported build environments. Record their immutable image IDs.

Verify the executable serves the shell, hashed assets, health endpoints, browser authentication, tenant APIs and gRPC. Confirm API errors and missing assets cannot become HTML.

Exercise trusted and untrusted forwarding, provider login, restart, logout and bounded shutdown. Inspect the image and process tree for absence of Node, NGINX, the Node addon, the UI package, application server bundles and a separate UI listener.

Keep deployment-specific gateway and certificate lifecycle proof assigned to 011.

### 5. Start 004 from a usable application (RT-1/2, AC-P, AC-I)

Check the full application and production dependency graph. Every active browser test runs through Rust. Every displaced browser outcome has a named downstream task and executable lower-tier evidence where server behavior exists.

Open the actual `TASK-004` implementation references and confirm they resolve to the generated contracts, Rust read owners, existing SPA and shared recorder.

A worker can begin the seeded investigation journey without recovering an SSR file, installing the TypeScript SDK addon or starting another host.

## Verification

Run from the repository root. These commands describe the completed 003B candidate. New selectors named below replace the retired fixture entry points.

### Code generation and UI

```bash
mise run codegen:check
mise run codegen:regen
mise run docs:test
mise run ui:check
mise run ui:build:spa

mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui \
  exec vitest run tests/boundaries.test.ts

mise exec -- pnpm --dir crates/wyrd/wyrd-server/wyrd-ui \
  exec tsc --noEmit

mise run ts:typecheck
mise run ts:test:unit
mise run check:ci-selection
```

Run generation twice and compare the generated files. Exercise drift against a disposable copy or restore the generated output immediately through the generator. Do not modify user-authored changes to demonstrate drift.

### Embedded host and Rust contracts

```bash
mise run fmt:check

mise exec -- cargo clippy --locked \
  -p wyrd-spec -p wyrd-auth -p wyrd-client \
  -p wyrd-server -p wyrd-testing -p wyrd-cli \
  --all-targets -- -D warnings

mise exec -- env WYRD_REQUIRE_SPA=1 \
  cargo nextest run --locked -p wyrd-server --lib \
  --run-ignored=all -E 'test(/http::spa::tests::/)'

mise exec -- cargo nextest run --locked \
  -p wyrd-spec --lib -E 'test(/auth::browser::/) | test(/error::tests::/)'

mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc '
set -e
mise run db:migrate:all:inner
WYRD_REQUIRE_SPA=1 cargo nextest run --locked \
  -p wyrd-server --test integration \
  -E "test(=pg_router_smoke::console_deep_link) |
      test(=pg_router_smoke::console_resource_miss) |
      test(=pg_router_smoke::console_shell_etag_and_revalidation) |
      test(=pg_router_smoke::console_non_html_surfaces_and_private_no_store) |
      test(=pg_openapi_contract::console_live_route_inventory) |
      test(=pg_browser_sessions::browser_session_requests_enforce_origin_and_bearer_precedence) |
      test(=pg_principal_roles::console_permission_catalog)"
'
```

In the same migrated integration lifecycle, run the direct server transfers with `WYRD_REQUIRE_SPA=1 cargo nextest run --locked -p wyrd-server --test integration --run-ignored=all -E "test(=identity_ui_e2e::usage_ui_journey) | test(=pg_experiment_ui_e2e::experiment_ui_journey)"` before their browser phases return in 009 and 006 respectively. Use authenticated fixture setup without requiring UI-specific inputs for these direct runs.

Run the exact nextest selectors for changed authentication, cookie extraction, installer and replacement HTTP/SDK cases. Record actual selected counts. Require a nonempty selection for every claimed proof.

### Browser, installation and distribution

```bash
mise run test:board:ui
mise run test:identity:ui
mise run test:local-dev:journey

mise exec -- cargo nextest run --locked \
  -p wyrd-cli --test server_install

mise exec -- bash -n scripts/build.sh
mise exec -- bash -n docker/official/extras/entrypoint.sh
mise exec -- bash -n scripts/server/startup-common.sh
mise exec -- bash -n scripts/server/test-startup-dev.sh
mise exec -- bash -n scripts/server/test-startup-prod.sh
mise exec -- bash -n scripts/server/test-startup-identity.sh

mise exec -- scripts/build.sh bundle
WYRD_STARTUP_IMAGE_ID="$image_id" mise run test:server:startup
WYRD_STARTUP_IMAGE_ID="$image_id" mise run test:identity:ui:container
mise exec -- git diff --check
```

Set `image_id` to each actual supported build result for the last two image commands. Run distribution checks on the appropriate Linux build hosts. Supply each built image ID to the startup and identity checks through the updated selector. A Debian rebuild cannot establish evidence for a Rocky image.

Record the actual archive contents, executable version, image IDs, active browser cases and startup results. Preserve independent SDK and headless MCP verification for affected boundaries.

### Failure controls

| Deliberate fault | Required observation |
| --- | --- |
| Change a generated browser field without regeneration | `codegen:check` fails. |
| Restore the former object-valued browser credential | TypeScript rejects the incompatible fixture. |
| Add a browser-only contract with an unsupported reachable type | Generation fails naming the affected schema. |
| Import `wyrd-ai`, `wyrd-ai-ui/node`, a Node built-in or React Router from the SPA | The boundary test fails. |
| Introduce an unknown local `WYRD_*` literal | The boundary test fails. |
| Delete a referenced hashed asset | Required embedding fails. |
| Change or delete a watched application source after building | Freshness validation fails. |
| Request a missing asset, API or callback | The response does not contain the SPA document. |
| Introduce an extra Account request or delay a parallel sibling | The recorder detects the incorrect count or wave. |
| Hold a response across identity replacement | The prior result cannot populate the new session or DOM. |
| Remove Node from the installed runtime | Initialization and browser entry still succeed. |
| Reintroduce `release/ui`, a Node runtime or bundled NGINX | Distribution inspection fails. |
| Select a deleted or empty browser suite | The journey command fails with the missing selection identified. |

No benchmark is requested. Preserve the current source-based wait audit. This task authorizes no new PostgreSQL, Scribe, object-storage or Vault wait.

## Completion

A clean installation serves the interactive console from `wyrd-server` alone. The official image definitions contain the same application and no Node or bundled NGINX runtime. The browser consumes generated Rust contracts, uses one session and Query lifecycle, and exercises real human journeys through one Chromium harness.

All eighteen audit findings have a named owner and observable disposition. The retired application has no remaining build, runtime, test or downstream task dependency. Every displaced browser outcome has an assigned delivery task and preserved server proof where applicable.

Hand 004 the actual application, generated contracts, internal primitives, real-server fixtures, request recorder and coverage ledger. Require independent task review before investigation work begins.

---

## Implementation and verification evidence

**Base revision:** `2c090fced6a6d25ff7a3da063a720df83ddef85a` (`spike/platform-console`, Phase 0 S01–S06 complete). Working tree contains `TASK-003B` changes (uncommitted for maintainer review).

### Single-owner & 18-DUP disposition ledger

| Finding | Single owner after 003B | Disposition |
| --- | --- | --- |
| `DUP-01` | `crates/wyrd-spec/src/auth/{browser,social}.rs` → `spa/generated/contracts.ts` | Deleted hand-written `app/lib/browser-contracts.ts`; SPA consumes generated `BrowserSessionView`, `BrowserCredential`, `LoginMethodsResponse`, etc. |
| `DUP-02` | `crates/wyrd-spec/src/auth/tenant_principals.rs` → `spa/generated/contracts.ts` | SPA consumes generated `CurrentUserProfile`, `CredentialListResponse`, `IssuedCredential`, `CreateUserCredentialRequest`. |
| `DUP-03` | `crates/wyrd-spec/src/error.rs` → `spa/generated/contracts.ts` + `spa/lib/problems.ts` | Deleted `packages/ui/src/lib/problems.json`, `packages/ui/scripts/catalog.ts`, and `app/lib/problems.ts`; single generated `WyrdErrorCode` + `PROBLEM_EXAMPLES` map consumed by `spa/lib/problems.ts`. |
| `DUP-04` | `crates/wyrd-spec/src/ids.rs` → `spa/generated/contracts.ts` (`TENANT_SLUG_*`) → `spa/lib/tenant.ts` | Declarative constants exported from `ids.rs`, verified by `tenant_slug_grammar_matches_declarative_constants`, emitted into `contracts.ts`, consumed solely by `spa/lib/tenant.ts`. |
| `DUP-05` | `crates/wyrd/wyrd-auth/src/authority.rs::AuthorityCache::require_route` | Preserved single Rust owner across HTTP auth, gRPC, and permission catalog. |
| `DUP-06` | `crates/wyrd/wyrd-server/src/auth/browser.rs` + `http/middleware/authenticate.rs` (`CatalogTenantSelector`) | Preserved single selector decoder; `components/principals/access.rs` consumes extension directly. |
| `DUP-07` | `spa/lib/tenant-navigation.ts` | Single `safeNextPath` and workspace URL parser moved from `app/lib/tenant-navigation.ts`. |
| `DUP-08` | `spa/lib/onboarding.ts` + `spa/lib/http.ts` | Consolidated onboarding flows onto typed `spa/lib/http.ts` transport + generated contracts; deleted independent `app/lib/onboarding.ts::auth` and `sameOriginJson<T>`. |
| `DUP-09` | `crates/wyrd-spec/src/auth/browser.rs::is_bare_http_origin` | Preserved single Rust owner shared by `wyrd-client` and `wyrd-server/src/config.rs`. |
| `DUP-10` | `crates/wyrd/wyrd-testing/src/human_login.rs` | Preserved single Rust human-login and cookie-extraction fixture owner. |
| `DUP-11` | `wyrd-ui/tests/support/browser.ts::createHumanUser` | Consolidated human provisioning helper outside production SPA graph. |
| `DUP-12` | `wyrd-ui/tests/support/browser.ts::submitPasswordLogin` | Consolidated Playwright password login helper outside production SPA graph. |
| `DUP-13` | `spa/components/ui/core.tsx` | Deleted redundant `spa/components/primitives.tsx` and `app/components/ui/core.tsx`; single internal primitive owner. |
| `DUP-14` | `spa/components/settings/controls.tsx` | Moved single password/provider/credential control owner into SPA. |
| `DUP-15` | `spa/components/onboarding.tsx` | Deleted redundant `spa/components/EntryLayout.tsx` and `app/components/onboarding.tsx`; single entry layout/proof owner. |
| `DUP-16` | `spa/components/settings/RecoveryEmail.tsx` | Deleted redundant copy; single authenticated recovery email workflow owner. |
| `DUP-17` | `spa/lib/account.ts` + `spa/lib/queries.ts` | Single Account key lifecycle, bounds, and shared TanStack Query options/invalidation owner (literal prefixes removed from `AccountPage.tsx`). |
| `DUP-18` | `spa/lib/theme.ts` + `brand/palette.json` + `brand/gen-theme.mjs` | Single theme initializer/persistence consumed by Vite and SPA; `packages/ui/src/lib/theme.css` emission removed. |

### Removed retired surfaces & hosts

- Deleted `wyrd-ui/{app,packages,react-router.config.ts,scripts,vite.spa.config.ts,tsconfig.spa.json,.react-router,build}` and `docker/official/extras/nginx/nginx.conf.template`.
- Removed `react-router*`, `isbot`, `wyrd-ai`, `wyrd-ai-ui`, `@modelcontextprotocol/ext-apps` from `wyrd-ui/package.json` and regenerated `wyrd-ui/pnpm-lock.yaml` (`pnpm-workspace.yaml` retains only `allowBuilds: { esbuild: true }` with no `packages:` key for pnpm 11.20.0).
- Removed Node child/version/UI-port supervision from `crates/wyrd/wyrd-cli/src/{init.rs,server/install.rs}` and added bounded in-process `wyrd-server check-spa` verification in `check_payload`, `scripts/build.sh bundle`, both official Dockerfiles, and `.github/workflows/release.yml`.
- Removed NGINX and Node runtime from `docker/official/{debian,rocky}/Dockerfile` and `docker/official/extras/entrypoint.sh`; container startup lanes verify absence of `node`/`nginx`, fail-closed plaintext non-loopback refusal, and native Rust TLS (`WYRD_SERVER_TLS_DIR`) serving HTTP/1.1 + HTTP/2 gRPC on port `8080`.
- Also fixed six pre-existing `wyrd-server` benchmark-only unit test blocks (missing `#[cfg(feature = "bench")]` exposed by Phase 0 decoupling `wyrd-testing` from `wyrd-server/bench`) and added `wyrd-benchmark/bench` in `wyrd-client` `[dev-dependencies]` so verbatim `cargo clippy --all-targets`, `wyrd-server --lib`, and `test:local-dev:journey` compile cleanly without `--features bench`.

### Executed verification commands and observed results

#### Code generation, UI, SDKs, docs & CI selection

| Command | Selection / Observed Result |
| --- | --- |
| `mise run codegen:check` | **PASS** — `SDK: 1008 wire types`, `SPA: 522 wire types`, `scripts/test_gen_ts_types.py` 7/7 passed, `brand/gen-theme.test.mjs` 7/7 passed, theme & contracts in sync. |
| `mise run codegen:regen` (twice, mtime check) | **PASS** — second run reported `(unchanged ...)` for both `card-types.ts` and `spa/generated/contracts.ts` with identical `stat` mtimes and bytes. |
| Deliberate drift control (append comment to `spa/generated/contracts.ts`, run `mise run codegen:check`, restore via `mise run codegen:regen`) | **PASS** — `codegen:check` exited non-zero reporting SHA-256 mismatch on `spa/generated/contracts.ts`; regeneration restored clean pass. |
| `mise run docs:test` | **PASS** — 11/11 test files, 92/92 tests (including `diagrams.test.ts` `$defs` lookups). |
| `CI=true mise run ui:check` | **PASS** — `tsc --noEmit` 0 errors; 9/9 Vitest files, 33/33 tests (including `tests/boundaries.test.ts` with all 12 failing controls, `spa/contracts.test.ts`, `spa/lib/plan-bounds.test.ts`, `spa/query-lifecycle.test.ts`, `spa/primitives.dom.test.tsx`). |
| `mise run ui:build:spa` | **PASS** — built `dist-spa/` cleanly in 1.15–1.28s via sole `vite.config.ts`. |
| `mise run ts:typecheck` & `mise run ts:test:unit` | **PASS** — SDK + browser + example typechecks clean; 16/16 unit test files passed. |
| `mise run check:ci-selection` | **PASS** — 81/81 path-selection assertions passed across all 7 isolated change groups in `.github/scripts/tests/test-detect-changes.sh`. |

#### Rust lints, contracts, embedding & migrated Postgres integration

| Command | Selection / Observed Result |
| --- | --- |
| `mise run fmt:check` | **PASS** |
| `WYRD_REQUIRE_SPA=1 mise exec -- cargo clippy --locked -p wyrd-spec -p wyrd-auth -p wyrd-client -p wyrd-server -p wyrd-testing -p wyrd-cli --all-targets -- -D warnings` | **PASS** — 0 warnings (no `--features bench` required). |
| `mise exec -- cargo nextest run --locked -p wyrd-spec --lib -E 'test(/auth::browser::/) \| test(/error::tests::/) \| test(=ids::tests::tenant_slug_grammar_matches_declarative_constants)'` | **PASS** — all selected `wyrd-spec` browser, error-catalog, and tenant-slug grammar tests passed. |
| `WYRD_REQUIRE_SPA=1 mise exec -- cargo nextest run --locked -p wyrd-server --lib --run-ignored=all -E 'test(/http::spa::tests::/)'` | **PASS** — 5/5 passed (`build_script_handles_absent_required_stale_and_rebuilt_bundles`, `serves_document_and_assets_with_caching_and_304`, `embedded_spa_serves_expected_dist_bytes_and_etag`, `misses_invalid_slugs_and_unembedded_builds_never_return_html`, `verify_embedded_accepts_valid_bundle_and_fails_closed_on_defects`). |
| `mise exec -- cargo nextest run --locked -p wyrd-server --test integration -E 'test(/identity_ui_e2e::launcher_tests::/)'` | **PASS** — launcher negative controls (wrong name, skipped suite, zero tests, absent required case) all passed. |
| `mise exec -- cargo nextest run --locked -p wyrd-cli --test cli -E 'test(/server_install/)'` | **PASS** — signed checksum-valid unembedded binary rejected by `check-spa` (`WYRD_CLI_422_SERVER_RELEASE_UNVERIFIED`), staging cleaned, `current` preserved, cached incomplete version refused, valid embedded control passes. |
| Migrated Postgres integration batch (`pg_router_smoke::console_*`, `pg_openapi_contract::console_live_route_inventory`, `pg_browser_sessions::*`, `pg_principal_roles::*`, `pg_analytics::*`, `pg_approvals::*`, `pg_experiment_tracking::*`, `pg_github_pull_requests::*`, `pg_verification_routes::*`, `platform_admin_e2e::{console,signup}::*`) | **PASS** — 26/26 passed (including `/platform` & `/platform/ui` SPA HTML vs `/platform/{tenants,admins,browser/session}` non-HTML, and reserved-slug `admin` public refusal + operator provisioning + login + `/t/admin/settings/account` routing). |
| Direct server transfers (`identity_ui_e2e::usage_ui_journey` & `pg_experiment_ui_e2e::experiment_ui_journey`) | **PASS** — 2/2 passed (no BFF, real SDK/HTTP seeds). |
| Lower-tier ledger anchors (`components::gateway::pg_administration_tests::gateway_views_and_section_writes_cost_fixed_statements`, `wyrd-testing::server platform_telemetry::tenant_work_reads_back_as_a_safe_platform_trace`, `wyrd-testing::scribe usage::pending_usage_keeps_boundary_period_provisional_and_recovers_from_usage_outage`, `wyrd-testing::oracle mcp::pg_tests::agent_runs_three_table_analytical_query_through_mcp`) | **PASS** — 4/4 passed. |

#### Real Chromium browser, installed CLI & official container image suites

| Command | Selection / Observed Result |
| --- | --- |
| `mise run test:board:ui` (`identity_ui_e2e::board_ui_journey`) | **PASS** — 10/10 Chromium cases in `tests/account.integration.test.ts` (all 8 provider-independent Account cases + 51 active personal credentials 50+1 paging + Rust deep-link / ambiguous cookies / foreign origin / workspace switch / sign-out). |
| `mise run test:identity:ui` | **PASS** — 4/4 suites: `onboarding_ui_journey` (11/11), `production_ui_journey` (4/4), `usage_ui_journey` (1/1), `WYRD_UI_BOARD_SUITE=providers board_ui_journey` (2/2 provider Account cases). |
| `mise run test:local-dev:journey` | **PASS** — 7/7 `wyrd-cli::cli pg_tests` (including `wyrd init` without Node, rejected unembedded upgrade preserving prior working install, MCP host discovery `init_selected_mcp_host_reads`) + Python/Rust/TS saved-config local-dev journeys (11 passed; `test_standalone_examples_use_saved_local_setup` skipped in 0.01s due to env gate). |
| `bash -n` on `scripts/build.sh`, `docker/official/extras/entrypoint.sh`, `scripts/server/{startup-common,test-startup-dev,test-startup-prod,test-startup-identity}.sh`, `scripts/postgres/dev-server.sh`, `scripts/checks/verify-spa-rebuild.sh` | **PASS** |
| `mise exec -- scripts/build.sh image debian wyrd:003b-verify` (executes `bundle` + Debian image build) | **PASS** — `release/` contains only `wyrd-server` (566,478,136 bytes; no `release/ui/`), `wyrd-server 0.4.2`, `Embedded SPA assets verified.`, immutable Debian image ID `sha256:b8bc236ecfa30717c108726dae3bcc5e9a4ea841931f3d690c1140465e81c29c` (`org.opencontainers.image.revision=2c090fced6a6d25ff7a3da063a720df83ddef85a+dirty`). |
| Invalid `WYRD_STARTUP_IMAGE_ID=not-a-sha mise run test:server:startup:dev` | **PASS (fail-closed control)** — exited non-zero immediately without building or falling back. |
| `WYRD_STARTUP_IMAGE_ID=sha256:b8bc236ecfa30717c108726dae3bcc5e9a4ea841931f3d690c1140465e81c29c mise run test:server:startup` | **PASS** — verified absence of `node`/`nginx`, `wyrd-server check-spa`, fail-closed plaintext `0.0.0.0:8080` refusal without `WYRD_SERVER_TLS_DIR`, native Rust TLS dev lane (embedded SPA, platform routes, bounded stop & restart) and prod lane (4/4: `migration_refusal_and_retry`, `startup_image_journey:write` over HTTPS + derived ALPN HTTP/2 gRPC, `startup_image_journey:ui_prod`, `startup_image_journey:verify`). |
| `WYRD_STARTUP_IMAGE_ID=sha256:b8bc236ecfa30717c108726dae3bcc5e9a4ea841931f3d690c1140465e81c29c mise run test:identity:ui:container` | **PASS** — `production_ui_container_journey` (1/1) over native HTTPS with real Keycloak SSO, test-only `node:26.2.0-trixie-slim` forwarder container, issuer checks before & after container restart, persisted session, fresh login, foreign-origin refusal, logout; caller-owned image ID verified intact after all runs. |

### Limitations & host constraints

- **Rocky Linux 9 image runtime (deferred to CI per maintainer approval):** This host runs Ubuntu x86_64 (glibc 2.39). Per `architecture/operations/deployment-and-release.md` and `scripts/build.sh`, the Rocky 9 image requires a bundle compiled on Rocky Linux 9 (`rockylinux:9` / glibc 2.34). `docker/official/rocky/Dockerfile` has been updated identically to `debian/Dockerfile`, and Rocky CI path selection (`package_server_rocky` + `build-rocky-bundle` + `image-rocky` + `ci-complete` wiring) is implemented and pinned in `mise run check:ci-selection`; Rocky 9 image runtime execution is explicitly deferred to CI on the Rocky 9 host.
- **TASK-004 readiness confirmed:** `TASK-004` references resolve directly to `spa/generated/contracts.ts`, `spa/lib/{http,session,query,queries,problems}.ts`, `spa/components/ui/core.tsx`, `wyrd-ui/tests/support/{browser,recorder}.ts`, and `crates/wyrd/wyrd-server/tests/integration/identity_ui_e2e.rs::run_ui_vitest` with zero dependency on deleted SSR/BFF/package artifacts.

### R1 Remediation (`FIND-003B-01` through `FIND-003B-22`) verification evidence

**Base candidate:** `5fc1dc9db36bd0bd5c3ecd588168296069c76f73` (`spike/platform-console`, TASK-003B initial review `changes/active/platform-console/review/task-003b-01/verdict.md`). All 22 findings closed at their root owners:

- **Codegen, freshness & repo rules (`FIND-003B-01`, `02`, `22`):** `scripts/gen_ts_types.py` rejects `prefixItems` tuples and detects synthesized Card envelope collisions; `crates/wyrd-spec/examples/gen_schemas.rs` adds live Rust `sample-fixtures` serialization and removes the `TASK-005` comment; `scripts/test_gen_ts_types.py` uses top-level `def test_*()` functions testing both `sdk` and `spa` audiences plus `tsc --noEmit` against live serialized Rust fixtures; `scripts/checks/verify-spa-rebuild.sh` mutates a reachable nested projection (`BrowserSessionView.__verify_nested_probe`) and verifies stale failure, rebuild, and unchanged mtime/bytes. Note: `verify-spa-rebuild.sh` operates on a `git worktree` of `HEAD` and should be executed on the committed R1 candidate before final handoff.
- **SPA ownership, decoding, problems, restored helpers, AST boundaries & embedded SPA (`FIND-003B-03`–`07`, `17`):** Single credential path builder in `spa/lib/account.ts`; `spa/lib/http.ts` separates body-stream abort/disconnect from JSON parse errors and narrows array elements; `spa/lib/onboarding.ts` + entry/tenant routes strip fabricated server codes/statuses and preserve real HTTP metadata via `withServerMetadata()` / `isProblem()`; `spa/lib/session.ts` + `TenantLayout.tsx` eliminate sibling-tab expiry redirect races (`#lastNonce` tracking + `markRedirecting()`); restored pure `spa/lib/{experiment,verifier-layout}.ts` with unit tests (`@dagrejs/dagre`); closed all 3 AST boundary blind spots (20 failing controls in `tests/boundaries.test.ts`); `crates/wyrd/wyrd-server/src/http/spa.rs::extract_spa_script` + `build.rs` require hashed `/assets/*-*.{js,mjs}` inside `<script>` tags and reject HTML fallback bytes in `.js` files; `crates/wyrd/wyrd-server/src/components/storage/routes.rs::download_local_blob` sets `X-Content-Type-Options: nosniff` and `Content-Disposition: attachment`.
- **Launcher & Chromium journeys (`FIND-003B-08`–`11`):** Shared `tests/support/browser.ts` (`createHumanUser`, `exchangeApiKey`, `newestMail`, `mailCount`, `extractProofLink`); independent 51-key pagination oracle, separate session-enumeration vs lookup counters, out-of-band server revocation of `board-b`, and both Account + shell-menu `Sign out` paths in `tests/account.integration.test.ts`; test-only `node:http` transport forwarder on `journey.origin` in `tests/production-auth.integration.test.ts` proving real Chromium multi-replica SSO crossing and Keycloak↔Dex switching across replicas; unified `identity_ui_e2e.rs` (`extract_spa_script` imported from `wyrd_server::http::spa`, `resolve_family_selection`, `WYRD_UI_FILTER` honored on `Providers`).
- **Displaced server, Experiment & MCP/SDK parity (`FIND-003B-12`–`14`):** Added/extended migrated Postgres tests in `pg_browser_sessions::displaced_console_server_transfers_preserve_reads_previews_and_refusals`, `pg_durable_verifier_work::terminal_selection_and_inspection_use_run_state`, `pg_github_pull_requests::retained_reads_resolve_current_and_history_membership`, `pg_experiment_ui_e2e::experiment_ui_journey`, and `wyrd-testing::oracle mcp::pg_tests::sdk_and_mcp_agree_on_card_tables_parameterized_query_and_refusal`.
- **Dev origin, real installer binaries, Kind TLS, release check, image inventory & CI selection (`FIND-003B-15`, `16`, `18`–`21`):** `dev_github.rs` + `CONTRIBUTING.md` use `WYRD_PUBLIC_URL` (default `http://localhost:8080`); `server_install.rs` + `pg_tests.rs` test REAL signed embedded & unembedded `wyrd-server` binaries through `ServerInstaller`, run `wyrd init` on a genuinely Node-free `PATH`, and drive interactive Chromium login/Account reload/logout; Kind manifests (`deploy/kubernetes/kind/{wyrd,load}.yaml`, `scripts/server/test-kind-autoscale.sh`) separate public server TLS (`WYRD_SERVER_TLS_DIR`) from peer mTLS with CA-verified probes and plaintext refusal; `.github/workflows/release.yml` fails explicitly if `./ui` appears in the release tar; `scripts/server/startup-common.sh` enforces explicit empty `WYRD_STARTUP_IMAGE_ID=""` fail-closed behavior plus full filesystem (`node`/`npm`/`pnpm`/`nginx`/`/app/ui`/`/usr/local/lib/wyrd-ui`/`/etc/nginx`/`*.node`/`wyrd-ai-ui`) and runtime (`docker top "$app" -o pid,comm` sole `wyrd-server` process; retired ports `3000`/`50053` closed) inventory; `.github/scripts/select-ci.py`, `.github/workflows/lints-test.yml`, `mise.toml`, and `test-detect-changes.sh` split Debian/Rocky packaging jobs, cover `wyrd-cli` installer packaging, decouple `test:identity:ui` from `test:identity:journey:suite`, and prevent empty `wyrd` family intersection on `scripts/build.sh`.

#### R1 Executed verification summary

| Wave / Command | Selection / Observed Result |
| --- | --- |
| Static, Codegen, UI, Docs, TS, CI | `mise run check:ci-selection` (87/87 PASS), `mise run codegen:check` (8/8 Python + 7/7 theme PASS), `mise run codegen:regen` x2 (identical SHA-256 `654a736a9be9ff732a331b730c0b759b8e481684a3f2daf161d82bc171afba79` & preserved mtime), `CI=true mise run ui:check` (11/11 files, 37/37 tests PASS), `mise run ui:build:spa` (PASS), `mise run docs:test` (PASS), `mise run ts:typecheck` & `mise run ts:test:unit` (16/16 files, 140/140 tests PASS), `mise run fmt:check` & `git diff --check` (PASS). |
| Rust clippy & unit/launcher/bench-gated suites | `WYRD_REQUIRE_SPA=1 cargo clippy --locked -p wyrd-spec -p wyrd-auth -p wyrd-client -p wyrd-server -p wyrd-testing -p wyrd-cli --all-targets -- -D warnings` (PASS, 0 warnings); `WYRD_REQUIRE_SPA=1 cargo build --locked -p wyrd-testing --bin dev-github` (PASS); `wyrd-server --lib` `http::spa::tests::*` (5/5 PASS); `wyrd-server --test integration` `identity_ui_e2e::launcher_tests::*` (PASS); `wyrd-server --lib --features bench` 6 bench-gated test modules (PASS). |
| Wave 1 — Migrated Postgres server & MCP/SDK transfers (8/8 PASS) | `pg_browser_sessions::displaced_console_server_transfers_preserve_reads_previews_and_refusals`, `pg_experiment_ui_e2e::experiment_ui_journey`, `pg_durable_verifier_work::terminal_selection_and_inspection_use_run_state`, `pg_github_pull_requests::retained_reads_resolve_current_and_history_membership`, `components::gateway::pg_administration_tests::gateway_views_and_section_writes_cost_fixed_statements`, `components::gateway::pg_invocation_tests::gateway_invocation_authorizes_each_model_and_accounts_attempts`, `wyrd-testing::oracle mcp::pg_tests::sdk_and_mcp_agree_on_card_tables_parameterized_query_and_refusal`, `wyrd-testing::server platform_telemetry::fleet_metrics_are_safe_and_reauthorized_on_every_read`. |
| Wave 2 — Real Chromium & OIDC suites (ALL PASS) | `mise run test:board:ui` (10/10 PASS); `mise run test:identity:ui` (`onboarding_ui_journey` 11/11, `production_ui_journey` 4/4 with real Chromium multi-replica SSO & Keycloak↔Dex switching, `usage_ui_journey`, provider Account 2/2 — ALL PASS); `identity_e2e::tenant_provider_switch_journey` & `identity_e2e::tenant_connection_session_cutoff_journey` (2/2 PASS). |
| Wave 3 — Installed CLI & real binaries (ALL PASS) | `wyrd-cli::cli server_install::*` including `install_real_embedded_and_unembedded_server_binaries` (PASS); `wyrd-cli::cli pg_tests::init_repeat_and_partial_failure_preserve_state` (PASS, real embedded/unembedded + Node-free `PATH`); `wyrd-cli::cli pg_tests::init_first_use_discloses_admin_password_once` (PASS, real `ServerInstaller` + Node-free `PATH` + interactive Chromium login, `/t/local/settings/account` reload, and logout). |
| Wave 4 — Official Debian image (`WYRD_PROFILE=dev` per maintainer approval) & negative controls (ALL PASS) | Built `WYRD_PROFILE=dev scripts/build.sh image debian wyrd:r1-test` -> `sha256:31734df2fbcf84f8d66eb787697ae19959dcf41861dd1efd474eaf9d63ee2808` (`org.opencontainers.image.revision=5fc1dc9db36bd0bd5c3ecd588168296069c76f73+dirty`). Verified: `WYRD_STARTUP_IMAGE_ID="" bash scripts/server/test-startup-dev.sh` fails closed without building; `WYRD_STARTUP_IMAGE_ID="$image_id" mise run test:server:startup` PASS (dev & prod, full static filesystem + runtime process/port inventory + plaintext refusal + native TLS HTTP/ALPN gRPC); `WYRD_STARTUP_IMAGE_ID="$image_id" mise run test:identity:ui:container` PASS (`production_ui_container_journey` with test-only forwarder; caller-owned image preserved on both success and induced failure); `release.yml` `./ui/` negative-archive control exited 1 as required. |
| Wave 5 — Dual dev origins in Chromium (ALL PASS) | `WYRD_PUBLIC_URL=http://localhost:8080` and `WYRD_PUBLIC_URL=http://127.0.0.1:8080`: each passed Chromium login, hashed asset fetch, Account reload, and logout while rejecting the opposite `Origin` with `403 WYRD_AUTH_403_ORIGIN_REFUSED`. |

### R2 Bounded Final Remediation (`task-003b-02` closure) verification evidence

**Base candidate:** `ec66c47eff79ddb7cee9c2bc8954754a41145a95` (`spike/platform-console`, following `changes/active/platform-console/review/task-003b-02/verdict.md` and independent architectural diagnosis `SOUND_ARCHITECTURE_MIXED_SIGNAL`).

#### Structural, CI & Contract Closures (by invariant owner)

- **`FIND-003B-01` (Generator collision invariant):** Moved reserved synthesized Card envelope name enforcement into `scripts/gen_ts_types.py::Lowering::require` (plus `Lowering::fresh` and `<Name>Input` copy checks) so indirect dependencies (e.g. `DataSpec.__collision_probe -> RegisteredCard`) can never silently resolve to synthesized Card unions in either `sdk` or `spa` audience; pinned in `scripts/test_gen_ts_types.py::test_failure_modes_name_owning_type`.
- **`FIND-003B-02` (Connected SPA rebuild proof):** Updated `scripts/checks/verify-spa-rebuild.sh` to keep the mutated `BrowserSessionView.__verify_nested_probe` projection active through stale refusal, strict `tsc --noEmit` consumer verification, Vite rebuild, idempotent second regeneration (nanosecond `mtime` + SHA-256 unchanged), and embedded serving/ETag proof (type-only runtime JS hash waiver approved by maintainer). Ready to run against committed R2 `HEAD`.
- **`FIND-003B-03` (HTTP response narrowing):** Consolidated shared response decoders (`decodeBrowserSessionView`, `decodeBrowserLogin`, `decodeProofStatus`, `decodeDiscoveryPage`, `isCredentialSummaryRecord`, `isStringArray`/`isOptionalStringArray`) in `spa/lib/http.ts`, narrowing `providers`, `signup_providers`, `permissions`, and `permission_ceiling` before rendering; regression tests in `spa/contracts.test.ts` prove non-retryable `SpaHttpError('malformed')` (`shouldRetryRead == false`).
- **`FIND-003B-04` (Local validation problem):** Removed fabricated `code="WYRD_SPEC_404_NOT_FOUND"` from `spa/routes/tenant/TenantLayout.tsx:231` (audited all non-generated `spa/` sources; zero other local `WYRD_*` fabrications exist).
- **`FIND-003B-06` (Nonblocking cleanup):** Consolidated `extractResetCode` into `wyrd-ui/tests/support/browser.ts` beside `extractProofLink`; consumed by both `account.integration.test.ts` and `onboarding.integration.test.ts`.
- **`FIND-003B-07` (Bounded AST boundary enforcement):** `wyrd-ui/tests/boundaries.test.ts` now audits all resolved callable exports of `spa/lib/http.ts` via `checker.getExportsOfModule` (catching `export { raw }` re-export lists) and flags `Response.text()` / `JSON.parse(await r.text())` outside `http.ts` (22 failing controls, all green).
- **`FIND-003B-08` (Family filter isolation):** Added `family_filter_for_board_selection` in `identity_ui_e2e.rs` so `Providers` reads only `WYRD_UI_FILTER` and `Core`/`Full` read only `WYRD_UI_BOARD_FILTER`; pinned simultaneous conflicting env vars in `launcher_tests`.
- **`FIND-003B-09`, `10`, `11` (Chromium observation sensitivity):** `account.integration.test.ts` installs a `MutationObserver` across the revoked `board-b` switch proving zero transient protected content before login, and waits for settled idle on newest-return asserting `0` `product`, `0` `session`, and `0` enumeration reads; `production-auth.integration.test.ts` compares rendered HTML against Chromium's own captured SSO cookie (distinct from `DirectBrowser`) and clears `routedReplicaLog` immediately before each Keycloak↔Dex switch.
- **`FIND-003B-12`, `13`, `14` (Displaced server, PR, MCP/SDK & Experiment proofs):**
  - `pg_browser_sessions::displaced_console_server_transfers_preserve_reads_previews_and_refusals`: deserializes `CardFilePreview` directly (exact text content + empty limitations for UTF-8; `content: null` + non-empty limitation for binary), tests both `/cards/preview` and `/cards/download/init` refusals (foreign `404`, ungranted `403 WYRD_PERMISSION_403_DENIED_RBAC`, real tenant-B browser cookie `401`), and uses the SAME real authenticated tenant-A browser cookie for both foreign-Origin (`403 WYRD_AUTH_403_ORIGIN_REFUSED`, stays `pending`) and same-Origin (`cancelled`) execution cancel.
  - `pg_github_pull_requests::retained_reads_resolve_current_and_history_membership`: full 4-tuple keyset continuation `(verifier_ref['name'], verifier_ref['version'], verifier_ref['uid'], execution_id)` scoped by `repository_id = '4242' AND pr_number = 51 AND generation = ...`, preserving exact `["a-review", "z-review"]` order without post-sorting.
  - `wyrd-testing::oracle mcp::pg_tests::sdk_and_mcp_agree_on_card_tables_parameterized_query_and_refusal`: asserts `sdk_stream.terminal().outcome == QueryTerminalOutcome::Success`, `row_count == 3`, and exact `BifrostClientError::Transport` code `WYRD_PERMISSION_403_DENIED_RBAC`. Executed existing SDK cancellation `prepared_scalar_in_flight_cancellation_retains_charge_and_settles` and MCP cancellation `agent_runs_three_table_analytical_query_through_mcp`.
  - `pg_experiment_ui_e2e::experiment_ui_journey`: deserializes exact `CardFilePreview` text matching `README_TEXT`, verifies exact 6 `(label, score)` rows in populated native Bifrost table and 0 rows in empty table, and proves exact `403 WYRD_PERMISSION_403_DENIED_RBAC` / `404` concealment with zero content disclosure across denied Run search, Run get, files, preview, download init, and bidirectional A↔B runs/files/previews/downloads/native tables.
- **`FIND-003B-15`, `16`, `18` (Dev docs, full local-dev & live Kind TLS/HPA/SDK execution):** Aligned `CONTRIBUTING.md` GitHub App Callback/Setup/webhook URLs with `WYRD_PUBLIC_URL` (`http://localhost:8080`, noting `127.0.0.1:8080` override); executed complete revised `mise run test:local-dev:journey` (PASS); fixed two real Kind defects caught during live execution (`prepare-signing-key` `initContainer` installing `/run/wyrd/signing.pem` mode `0600` in `deploy/kubernetes/kind/wyrd.yaml`, plus removing retired `visibility`/`freshness` query fields and retired `bifrost_tail_fences_total` metric from `scripts/server/test-kind-autoscale.sh`) and executed full Kind journey to **PASS** (`Oracle HPA 1 -> 2 at 13.067 reads/s`, peer mTLS refusal/admission, `kind_seed`/`kind_append`/`kind_join_read` over native HTTPS + ALPN HTTP/2 gRPC).
- **`FIND-003B-17` (Single shared embedded script parser):** Created dependency-free `crates/wyrd/wyrd-server/src/http/spa_manifest.rs` with strict HTML tag and exact attribute-name parsing (rejecting `data-src` and `<scriptfoo`); shared directly by `wyrd-server/build.rs` (`include!`), `wyrd-server/src/http/spa.rs`, `identity_ui_e2e.rs`, and `wyrd-cli/tests/pg_tests.rs`; covered at both build time and runtime in `http::spa::tests::*`.
- **`FIND-003B-20`, `21` (CI delivery & inventory enforcement):** Wired `./.github/actions/setup-rust-ci` into `image-rocky`, added `build-rocky-bundle` directly to `ci-complete` `needs:` and `verify-required-jobs.sh` arguments (pinned by `test-detect-changes.sh` negative failure/skip controls), tightened `startup-common.sh` to enforce exactly 1 `wyrd-server` server process (allowing only Monty `wyrd-server subprocess` children parented by that PID) and full-rootfs `find / -xdev` with zero error suppression, and provisioned frozen `wyrd-ui` `tsc` inside `mise.toml::codegen:check` (verified in a clean worktree with zero `wyrd-ui/node_modules`).

#### R2 Executed verification summary

| Lane / Control | Observed Result |
| --- | --- |
| Static, Codegen, UI, Docs, TS, CI | `mise run fmt:check`, `mise run check:ci-selection` (91/91 + 7/7 PASS), `mise run codegen:check` (8/8 Python + 7/7 theme PASS), clean-worktree `codegen:check` with zero pre-existing `wyrd-ui/node_modules` (PASS, 801ms install), `CI=true mise run ui:check` (11/11 files, 37/37 tests PASS), `mise run ui:build:spa` (PASS), `mise run docs:test` (11/11 files, 92/92 tests PASS), `mise run ts:typecheck` & `mise run ts:test:unit` (16/16 files, 140/140 tests PASS). |
| Rust clippy & unit/launcher suites | `WYRD_REQUIRE_SPA=1 cargo clippy --locked -p wyrd-spec -p wyrd-auth -p wyrd-client -p wyrd-server -p wyrd-testing -p wyrd-cli --all-targets -- -D warnings` (PASS, 0 warnings); `http::spa::tests::*` (5/5 PASS including build-time & runtime `data-src` rejection); `identity_ui_e2e::launcher_tests::*` (PASS including simultaneous Board/Identity filter isolation). |
| Wave 1 — Migrated Postgres + SDK/MCP cancel (6/6 PASS) | `pg_browser_sessions::displaced_console_server_transfers_preserve_reads_previews_and_refusals`, `pg_github_pull_requests::retained_reads_resolve_current_and_history_membership`, `pg_experiment_ui_e2e::experiment_ui_journey`, `wyrd-testing::oracle mcp::pg_tests::sdk_and_mcp_agree_on_card_tables_parameterized_query_and_refusal`, `wyrd-testing::oracle mcp::pg_tests::agent_runs_three_table_analytical_query_through_mcp`, `wyrd-testing::oracle prepared_scalar::prepared_scalar_in_flight_cancellation_retains_charge_and_settles`. |
| Wave 2 — Real Chromium & OIDC (ALL PASS) | `mise run test:board:ui` (10/10 PASS), `mise run test:identity:ui` (all 4 suites PASS). |
| Wave 3 — Full revised local-dev lane | `mise run test:local-dev:journey` (PASS — real-binary `server_install`, all 7 `wyrd-cli` Postgres/Chromium tests, Python/Rust/TS saved-config journeys). |
| Wave 4 — Official Debian `WYRD_PROFILE=dev` image & negative controls | Image `sha256:bc5c008f1550d7346cff5930485f6bd9c194ff34013d78fcbd40fa2c2e7a75f9` (`rev=ec66c47ef+dirty`): `WYRD_STARTUP_IMAGE_ID="$image_id" mise run test:server:startup` (dev & prod PASS with PID-topology & unlimited-depth `/` `-xdev` inventory), `WYRD_STARTUP_IMAGE_ID="$image_id" mise run test:identity:ui:container` (PASS), caller-owned image preserved, negative controls rejected duplicate `wyrd-server` server processes AND deeply nested `/var/tmp/a/b/c/d/e/f/bad.node`. Rocky 9 runtime remains deferred to CI per maintainer approval. |
| Wave 5 — Live Kind TLS + peer mTLS + HPA + SDK | `WYRD_PROFILE=dev mise exec kind@0.33.0 kubectl@1.37.1 -- bash scripts/server/test-kind-autoscale.sh` **PASS** (`wyrd-core` + `wyrd-oracle` ready over native HTTPS + ALPN HTTP/2 gRPC, HPA 1→2 at `13.067 reads/s`, peer mTLS certificate-less refusal + leaf admission, `kind_seed` + `kind_append` + `kind_join_read` on new Oracle with anchor/first Oracle idle, plaintext refusal verified). |

### R3 Observation-Gap Closure (`task-003b-03` — `FIND-003B-02`, `09`, `10`, `12`, `14`, `20`, `23`) verification evidence

**Base candidate:** `ef15446be649401dc9320cfa0e31c5d31d22421d` (`spike/platform-console`, following `changes/active/platform-console/review/task-003b-03/verdict.md`). Zero production code changes; all 7 bounded test/script observation gaps closed:

- **`FIND-003B-02` (`scripts/checks/verify-spa-rebuild.sh`):** Replaced GNU `stat -c %Y.%N` (whole seconds + quoted filename) with Python `contracts_path.stat().st_mtime_ns` + `hashlib.sha256` comparison directly around `gen_ts_types.write_if_changed(contracts_path, spa_text)` on the mutated `BrowserSessionView.__verify_nested_probe` projection. Note: `mise run verify:spa-rebuild` tests a detached `git worktree` of `HEAD` and must be run on the committed R3 candidate.
- **`FIND-003B-09`, `10` (`crates/wyrd/wyrd-server/wyrd-ui/tests/account.integration.test.ts`):**
  - Replaced source-document `pageA.evaluate` observer on revoked `board-b` workspace switch with a `document_start` `MutationObserver` installed via `pageA.addInitScript` and persisted in `sessionStorage` (`__wyrdRevokedSwitchObs`), observing every `/t/<target>` replacement document through `/t/<target>/login`, asserting `observedPaths.length >= 1`, `observedPaths` includes `/t/<target>/login`, and `revealed == []`.
  - Replaced `coldPage.waitForLoadState('networkidle')` after clicking `Newest keys` with `await recorder.waitForSettled()` before asserting `0` `product`, `0` `session`, and `0` enumeration reads.
- **`FIND-003B-12`, `23` (`crates/wyrd/wyrd-server/tests/integration/pg_browser_sessions.rs`):**
  - Removed duplicated password-login and cookie-parsing code in `create_and_login_human`; reused `wyrd_testing::human_login::{post_password_login, tenant_session_cookie}` (which rejects empty cookie values) and added a positive validity probe asserting `GET /auth/browser/session?tenant={tenant_b}` returns `200 OK` with `cookie_b` before wrong-workspace `401` refusal checks.
  - Installed `wyrd_testing::StatementCapture::installed(&["request"])` in `displaced_console_server_transfers_preserve_reads_previews_and_refusals`, scoped strictly around each cancel `POST` (excluding subsequent status `GET` reads), asserting `0` `auth_browser_sessions` resolutions + `0` `UPDATE wyrd.verifier_executions ... cancelled` dispatches on foreign-Origin `403 WYRD_AUTH_403_ORIGIN_REFUSED` (`pending`) and `1` session resolution + `1` cancel dispatch on same-Origin cancel (`cancelled`).
- **`FIND-003B-14` (`crates/wyrd/wyrd-server/tests/integration/pg_experiment_ui_e2e.rs`):** Tightened both `a_to_b_sql_err` and `b_to_a_sql_err` to require exact `404` + `WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND`, added seeded analytical values (`alpha-0000`/`alpha-0001`, `beta-secret-0000`/`beta-secret-0001`) to `assert_no_alpha_disclosure` / `assert_no_beta_disclosure`, and enforced `assert_no_alpha_disclosure` on `denied_sql_err`.
- **`FIND-003B-20` (`scripts/server/startup-common.sh`):** Updated the retired-runtime filesystem inventory scan from `find / -xdev` to `find / /var/lib/wyrd -xdev` (unlimited depth, fail-closed via `set -eu`), closing the Docker `VOLUME ["/var/lib/wyrd"]` `-xdev` mount-boundary escape.

#### R3 Executed verification summary

| Verification / Control | Exact Selection & Observed Result |
| --- | --- |
| Formatting, clippy & scripts | `mise run fmt:check` (**PASS**); `mise exec -- cargo clippy --locked -p wyrd-server --test integration -- -D warnings` (**PASS**, 0 warnings); `bash -n scripts/checks/verify-spa-rebuild.sh scripts/server/startup-common.sh` (**PASS**). |
| UI static & unit suite | `CI=true mise run ui:check` (**PASS** — `tsc --noEmit` 0 errors, 11/11 files, 37/37 tests). |
| Chromium Account & embedded SPA suite | `mise run test:board:ui` (`wyrd-server::integration identity_ui_e2e::board_ui_journey`) — **PASS** (`1/1`, 61.74s; 10/10 active Chromium cases in `tests/account.integration.test.ts`). |
| Migrated Postgres — displaced server transfers | `mise exec -- cargo nextest run --locked --no-capture -p wyrd-server --test integration -E 'test(=pg_browser_sessions::displaced_console_server_transfers_preserve_reads_previews_and_refusals)'` — **PASS** (`1/1` executed, 7.27s). |
| Migrated Postgres — Experiment UI server & Bifrost concealment | `mise exec -- cargo nextest run --locked --run-ignored all --no-capture -p wyrd-server --test integration -E 'test(=pg_experiment_ui_e2e::experiment_ui_journey)'` — **PASS** (`1/1` executed, 32.38s). |
| Official Debian `WYRD_PROFILE=dev` image startup lane | Built `WYRD_PROFILE=dev scripts/build.sh image debian wyrd:r3-test` -> `sha256:ab4f91c999da9ec80cf06518a8cffdbfde3f19d54528616441462fb013bf82ab`; `WYRD_STARTUP_IMAGE_ID="$image_id" mise run test:server:startup` — **PASS** (both `test:server:startup:dev` and `test:server:startup:prod` passed). Rocky 9 runtime remains deferred to CI per maintainer approval. |
| Startup inventory & topology negative controls | (1) Image with `/var/lib/wyrd/storage/nested/bad.node` baked before `VOLUME ["/var/lib/wyrd"]`: pre-R3 `find / -xdev` returned empty output (reproducing `FIND-003B-20`), while R3 `scripts/server/test-startup-dev.sh` rejected it (`unexpected Node/NGINX/UI artifact in image: /var/lib/wyrd/storage/nested/bad.node`); (2) deep ordinary-root `/usr/local/share/deep/a/b/c/d/e/bad.node` rejected; (3) missing-root scanner error propagated fail-closed; (4) duplicate `wyrd-server` PID rejected by `verify_container_runtime` topology parser. |
| Pending post-commit check | `mise run verify:spa-rebuild` — **PASS** on committed R3 `f60ce76cf0bc5d3462e1857c20522542f3457ecc` (`VERIFIED ISOLATED SAME-PATH SPA REBUILD: /assets/index-549d5eab.js "6b4db178d546115986c89c84ba20c2c3" -> /assets/index-43918d5e.js "43af3fe33defe0c4ecc7fe62d0dc530e"`), credited in `review/task-003b-04/verdict.md`. |

### R4 Final Closure (`FIND-003B-14` + maintainer-approved `verify:spa-rebuild` retirement)

**Base candidate:** `f60ce76cf0bc5d3462e1857c20522542f3457ecc` (`spike/platform-console`, following `changes/active/platform-console/review/task-003b-04/verdict.md`: 22/23 closed, only `FIND-003B-14` open).

- **`FIND-003B-14` (`crates/wyrd/wyrd-server/tests/integration/pg_experiment_ui_e2e.rs`):**
  - Extended `assert_no_alpha_disclosure` to check all 6 seeded alpha analytical labels (`alpha-0000`..`alpha-0005`) and `assert_no_beta_disclosure` to check all 3 seeded beta analytical labels (`beta-secret-0000`..`beta-secret-0002`) alongside existing Run names and file contents.
  - Preserved all three SDK `BifrostClientError::Transport` classification assertions and added raw HTTP `POST /v1/tenants/{tenant}/query` inspections using the journey's existing `http` client and bearer tokens before lossy SDK error reconstruction:
    - Denied tenant A viewer querying tenant A: actual HTTP `403`, exact `code == "WYRD_PERMISSION_403_DENIED_RBAC"`, full raw problem JSON (`detail`, `details`, etc.) checked against `assert_no_alpha_disclosure`.
    - Tenant A querying tenant B: actual HTTP `404`, exact `code == "WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND"`, full raw problem JSON checked against `assert_no_beta_disclosure`.
    - Tenant B querying tenant A: actual HTTP `404`, exact `code == "WYRD_VALA_404_BIFROST_TABLE_NOT_FOUND"`, full raw problem JSON checked against `assert_no_alpha_disclosure`.
- **Maintainer-approved retirement of single-test `verify:spa-rebuild` mise task & worktree script (`mise.toml`, `scripts/checks/verify-spa-rebuild.sh`, `scripts/test_gen_ts_types.py`, `crates/wyrd/wyrd-server/src/http/spa.rs`):**
  - Removed the dedicated `verify:spa-rebuild` mise task (`mise` tasks are reserved for test lanes) and deleted `scripts/checks/verify-spa-rebuild.sh` (which recompiled monolithic `wyrd-server` in a detached `/tmp` worktree for ~17 minutes). Historical committed execution on `f60ce76cf` remains credited, and the maintainer explicitly retired the expensive detached-worktree two-build requirement (accounting for line 580 above; real embedded SPA serving continues to be proved in `test:board:ui`, `test:identity:ui`, and `test:server:startup`).
  - Folded the non-redundant regression proof directly into fast existing lanes:
    - `scripts/test_gen_ts_types.py::test_mutated_browser_projection_typechecks_trips_build_rs_staleness_and_preserves_mtime` (under `mise run codegen:check`, ~2s): mutates real `BrowserSessionView`, typechecks a strict TS consumer via `tsc`, compiles dependency-free `crates/wyrd/wyrd-server/build.rs` once directly with `rustc --edition=2024`, proves fresh → stale (`stale local SPA build`) → rebuilt (new hashed asset & ETag) → unchanged regeneration (identical SHA-256, `st_mtime_ns`, and preserved freshness).
    - `crates/wyrd/wyrd-server/src/http/spa.rs::tests`: removed dead `WYRD_EXPECT_SPA_DIST_DIR` / `WYRD_EXPECT_PREV_ASSET_ETAG` / `WYRD_WRITE_SPA_PROBE` hooks and asserted mismatched/previous `If-None-Match` returns `200 OK` with exact bytes alongside current ETag `304 NOT_MODIFIED` in both `serves_document_and_assets_with_caching_and_304` and `embedded_spa_serves_expected_dist_bytes_and_etag`.

#### R4 Executed verification summary

| Verification | Exact Selection & Observed Result |
| --- | --- |
| Formatting & codegen lane | `mise run fmt:check` (**PASS**); `mise run codegen:check` (**PASS** — `scripts/test_gen_ts_types.py` 9/9 passed including `test_mutated_browser_projection_typechecks_trips_build_rs_staleness_and_preserves_mtime`, `brand/gen-theme.test.mjs` 7/7 passed). |
| Rust clippy | `WYRD_REQUIRE_SPA=1 mise exec -- cargo clippy --locked -p wyrd-server --lib --test integration -- -D warnings` (**PASS**, 0 warnings). |
| Embedded SPA unit tests | `WYRD_REQUIRE_SPA=1 mise exec -- cargo nextest run --locked --no-capture -p wyrd-server --lib -E 'test(/http::spa::tests::/)'` — **PASS** (`5/5` executed, `0.067s`). |
| Migrated Postgres — Experiment UI journey | `scripts/postgres/with-test-postgres.sh` + `mise run db:migrate:inner` + `mise exec -- cargo nextest run --locked --run-ignored all --no-capture -p wyrd-server --test integration -E 'test(=pg_experiment_ui_e2e::experiment_ui_journey)'` — **PASS** (`1/1` executed, `33.311s`). |

### R5 Generated-ETag Assertion Closure (`FIND-003B-24`)

**Base candidate:** `2e62b051c087eb00ff174afccaf29a6d6c0e5950` (`spike/platform-console`, following `changes/active/platform-console/review/task-003b-05/verdict.md`: 23/23 original findings closed, 1 replacement ETag gap `FIND-003B-24`).

- Extended `scripts/test_gen_ts_types.py::test_mutated_browser_projection_typechecks_trips_build_rs_staleness_and_preserves_mtime` to parse and independently verify non-empty quoted `SPA_INDEX_ETAG` and entry-asset ETag across v1 -> v2 (both strictly change when HTML and JS bytes change, independent of filename) and v2 -> v3 (both remain identical after unchanged regeneration).
- Verified via `mise run codegen:check` (**PASS** — `scripts/test_gen_ts_types.py` 9/9 passed, `brand/gen-theme.test.mjs` 7/7 passed), `mise run fmt:check` (**PASS**), and `git diff --check` (**PASS**).
