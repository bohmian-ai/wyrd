---
id: TASK-003B
kind: implementation
status: proposed
spec: SPEC-platform-console
spec_revision: 4
requirements: [RT-1, RT-2, RT-3, RT-4, RT-5, RT-6, VIS-1, AC-1, DATA-1, READ-1, READ-2, READ-3, PERF-1, PERF-2, AC-P, AC-I]
depends_on: [TASK-003]
---

# Give the console one application, one contract projection and one production host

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
| Tenant slug syntax and reserved values | `SPEC`’s existing `TenantSlug` implementation | Rust route admission, clients and server. Generate or derive browser validation inputs from this owner. Browser validation is advisory. |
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

The existing Rust consolidations for DUP-05, DUP-06, DUP-09 and DUP-10 should survive intact where they meet these responsibilities. Do not introduce another authentication abstraction to reorganize already-correct code.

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

Keep existing brand sources and assets omitted from the abbreviated tree. Colocate unit and component tests with the code they exercise. Keep real-server Chromium tests under `tests/`. Create feature directories only when they have a consumer.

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
| HTTP and problem handling | `SPA/lib/problems.ts` | Consolidate the existing problem projection and SPA error handling. Own fallback lookup, narrowing, `SpaHttpError`, refusal classification, retry extraction and user-facing guidance. |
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

A route composes its feature and shared components. Add a feature-level `queries.ts` when the feature introduces remote reads. Keep presentation-only state and derived view models local. Do not introduce a generic repository, service, DTO or query abstraction between generated contracts and the domain options.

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

Extend `gen_schemas.rs::contracts()` to distinguish the SDK and browser audiences while continuing to populate a single schema graph.

Use the existing root registration mechanism to record each root’s exposure alongside its schema registration. Support SDK-only, browser-only and shared roots. Emit the selected root names in the transient bundle.

Move the SDK root selection currently maintained in `scripts/gen_ts_types.py::WIRE_ROOTS` to this Rust registration. Preserve the current SDK public selection and its existing envelope behavior. Do not broaden the public SDK to expose internal analytical read operations.

The Python emitter consumes the audience selections from the bundle. It does not maintain another list of browser roots.

For 003B include the following coverage.

| Contract family | Required roots and reachable definitions |
| --- | --- |
| Browser entry | Browser login requests and responses, advertised methods, social providers, local credentials, signup begin/complete, proof status and verification |
| Discovery and recovery | Contact request and verification, discovery request/query/page, discovered workspace, password signup/login/change/reset requests and responses |
| Sessions | `BrowserSessionQuery`, `BrowserLogoutRequest`, `BrowserSessionsResponse`, `BrowserSessionView`, `BrowserCredential`, tenant and principal identities |
| Account | `AccountAuthentication`, `CurrentUserProfile`, `CredentialListQuery`, `CredentialListResponse`, `CredentialMetadata`, `CreateUserCredentialRequest`, `IssuedCredential`, `CredentialRevoked` |
| Access | Browser-consumed permission catalog, access vocabulary, scopes, invitation and principal contracts |
| Registry | Existing Card envelopes, identity, references, summaries, supported specs, file metadata and inventory contracts |
| Verification | Existing execution state, execution paging, result, evidence, approval, cancellation, plan and related request/response contracts |
| Analytical reads | Existing browser-consumed analytics, query, dashboard and file-read contracts |
| Problems | `WyrdProblem`, emitted stable code union and safe catalog examples |

Register actual Rust wire roots. Do not manufacture a name for an endpoint returning an empty response, a redirect, bytes or an existing shared envelope.

For 004–011, introducing a new browser-facing typed read requires its Rust owner to register its request and response roots with the browser audience in the same change. Every reachable nested type follows automatically. Adding a field to an already registered type requires no further registration.

No new Python root list, UI declaration, SDK export, runtime adapter or handwritten type assertion is permitted.

Where a handler currently owns a public serialized contract outside `wyrd-spec`, relocate that exact contract to its narrow domain owner before registering it. Preserve its wire behavior. Do not expose private handler state, sessions, secrets or internal database rows through generation.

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

Use the same Rust-derived Card inventory and existing envelope logic for the browser. TASK-005 owns the approved declaration cutover. Regenerate both audiences there without maintaining an independent UI list of supported kinds.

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

Expose the existing `TenantSlug` wire constraint and reserved values through the generator. Where those constraints are implemented entirely in Rust, factor their declarative inputs into the existing `TenantSlug` owner and emit those inputs alongside the browser projection.

`SPA/lib/tenant.ts` is the sole browser predicate and extractor. It consumes the generated inputs. It cannot grant access or replace server verification.

Exercise valid, malformed, reserved, encoded and cross-tenant inputs in both owners using matching observable examples. Preserve the target tenant on pasted URLs and never navigate to the pasted origin.

### 6. Prove contract drift is visible

Extend `mise.toml`’s `GENERATED` list with `spa/generated/contracts.ts`. Preserve the existing before/after digest comparison, theme generation tests and SDK checks.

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

Use the generator’s existing tests and strict TypeScript checks for these properties. Do not add runtime schema parsing to production requests solely to prove generated type compatibility.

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
| `UI/app/lib/*-host.ts`, server-facing domain orchestration and route-data helpers | Delete. Later tasks implement domain reads through their typed Rust owners. |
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

Implement the document routing required by the deployment authority for `/platform`, `/platform/ui` and its registered page subtree without allowing platform APIs, authentication callbacks or protocol failures to fall through to HTML. TASK-008 owns the functional platform pages and their authenticated navigation.

Keep `/auth/device` with its existing Rust owner. Remove assumptions that a tenant login form POST is handled by an SSR action. Exercise the real browser authentication API with the correct Origin and cookie behavior.

003B proves the new bundle and both image definitions work. TASK-011 repeats the complete release matrix against the integrated candidate, including supported architectures, gateway deployment, certificate rotation and deployment continuity.

### Mise, CI and generated artifacts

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
| `UI/.gitignore`, repository `.gitignore` | Retain `dist-spa`, dependency and tooling output exclusions. Remove obsolete application/package build entries. |
| `docs/` | Preserve the independent documentation application, React Router dependencies and documentation build. Correct console deployment instructions and generated references through their authoring owners. |
| `.agents/skills/wyrd-ui/references/wyrd-working-map.md` and related UI guidance | Point contributors at the single SPA, generated contracts, internal components and Rust browser harness. Remove instructions to extend deleted hosts. |

Do not apply a repository-wide ban on React Router, Node, TypeScript SDK builds or independent documentation tooling. Enforce the deletion at the console application and production distribution boundaries.

## Browser journey disposition

The existing browser suite mixes product behavior, stale product assumptions and assertions about the old host. Separate those before deleting the harness.

A retained Rust HTTP or SDK test proves the server behavior it exercises. It cannot establish a browser outcome. Record displaced browser coverage as outstanding until its assigned SPA task passes.

### Rust integration fixtures

| Current fixture | Disposition |
| --- | --- |
| `identity_ui_e2e.rs::board_ui_journey` | Keep the public test entry point. Use one bound `WyrdTestServer` per isolated fixture with `WYRD_PUBLIC_URL` matching its origin. Run Account and available entry/shell assertions in 003B. Add populated board scenarios in 004. |
| `identity_ui_e2e.rs::production_ui_bff_journey` | Replace with `production_ui_journey`. Preserve real provider configuration, two Rust replicas, shared identity state, callback continuity, refusal, expiry and logout. Remove `Bff`, `start_bff`, BFF URL arrays, Node server invocation and BFF-only TLS forwarding. |
| `identity_ui_e2e.rs::bff_preserves_trusted_sources` | Replace the BFF hop assertion with direct Rust trusted/untrusted ingress and spoofed-header cases using the existing transport fixtures. |
| `identity_ui_e2e.rs::onboarding_ui_journey` | Keep signup, discovery, invitations, reset, recovery, contact and provider cases. Use the embedded SPA and actual browser auth endpoints. |
| `identity_ui_e2e.rs::usage_ui_journey` | Remove the BFF invocation and browser API-key bootstrap. Preserve accounting seed and refusal/outage behavior through the existing Rust usage owners. Restore Chromium execution in 009 using a human with the required grant. |
| `identity_ui_e2e.rs::production_ui_nginx_journey` | Replace with `production_ui_container_journey` at the Rust public origin. Preserve real Keycloak, restart, cookie continuity, refusals and logout. |
| `identity_ui_e2e.rs` board, pull-request and account seed helpers | Keep reusable real-server seeds needed by active tests. Move domain-only seeds to their existing Rust fixture owners when retained there. Do not retain unused BFF fixture structures. |
| `pg_experiment_ui_e2e.rs::experiment_ui_journey` | Remove the obsolete Vitest invocation and distinct free-port BFF origin. Retain the SDK-created Experiment and Run fixture through executable Rust reads and authorization assertions. Restore the Chromium invocation in 006 using the bound Rust origin and `tests/experiment.integration.test.ts`. |

A browser test requiring provider routing across replicas may use a test-only transport fixture for a stable public origin. It must forward real Rust requests without rendering pages, interpreting session state or executing production application logic.

### TypeScript integration tests

| Existing file | Run in 003B | Retained or restored later |
| --- | --- | --- |
| `app/lib/account.integration.test.ts` | Move to `tests/account.integration.test.ts`. Preserve all five existing cases, including shell geometry, exact cold reads, key lifecycle, entry/dirty state and cross-tab isolation. | 004 adds populated Recent and linked investigation behavior. |
| `app/lib/board.integration.test.ts` | Preserve direct Rust deep-link login, Account switching, sign-out isolation, Account key paging and applicable human-authentication assertions. | 004 restores investigation, Home, Observe, dashboards, query and linked execution cases. 006 restores Card-dependent cases. 007 restores review cases. 008 restores authorization and Gateway pages. |
| `app/lib/experiment.integration.test.ts` | Preserve Run, file, tenant and authorization behavior through the real SDK and `pg_experiment_tracking.rs`. | 006 restores the four Chromium scenarios covering tabs/comparison, file isolation and downloads, bounded loading and unauthorized/second-tenant access. |
| `app/lib/server/auth/onboarding.integration.test.ts` | Move human entry cases to `tests/onboarding.integration.test.ts`. Keep supported signup, discovery, email proof, password reset, contact verification, invitation acceptance, social proof and challenge behavior. | 008 restores platform administration and invitation creation through administrator pages. Use existing authenticated setup for invitation acceptance now. |
| `app/lib/server/auth/production-auth.integration.test.ts` | Move human SSO, advertised methods, required SSO, cross-replica continuity and Account entry to `tests/production-auth.integration.test.ts`. | 008 restores provider replacement, tenant administrator configuration and enforced company SSO settings pages. |
| `app/lib/server/production-host.integration.test.ts` | Retire the merged SSR host assertion. Preserve direct document, session, API and failure behavior in Rust host and browser tests. | 004 restores query interaction. 006 restores file preview/download and Card navigation. 008 restores administration-dependent behavior. |
| `app/lib/server/usage.integration.test.ts` | Preserve exact usage, denial and outage semantics in Rust accounting and tenant-policy tests. | 009 restores month selection, export, denial and unavailable states in `tests/usage.integration.test.ts`. 010 extends the same suite for hosted lifecycle. |
| `app/lib/platform-performance.integration.test.ts` | Preserve existing platform authorization and telemetry behavior at the Rust owners. | 008 restores configured and unconfigured telemetry journeys, replica selection, Back and changed-range reads. |
| `app/lib/spike.integration.test.ts` | Preserve the pure time-bound predicate assertion at its actual Rust or browser owner. Preserve supported approval, publication and cursor behavior through the existing HTTP tests. | 004 restores cursor and investigation behavior. 007 restores completed pull-request feedback. Retire assertions invalidated by the approved declaration cutover. |
| `packages/ui/src/lib/mcp.integration.test.ts` | Retire interactive MCP App executor parity assertions. Keep existing headless MCP and SDK reads, authorized and refused. | 011 confirms absence of the interactive App and continued headless discovery and execution. |

### Board outcome ownership

Move the following observable outcomes into the acceptance ledger before deleting the original board file.

| Owner | Outcomes |
| --- | --- |
| 003B | Rust login deep link, human authentication, browser-key refusal, Account-only workspace switching, personal key paging without unrelated totals, session selection, logout and empty Recent |
| 004 | Populated workspace isolation, late replies, execution detail, approved cancellation, board support, filters, exact WHERE result sets, cursor reset, Live arrivals, trace selection, correlated logs, graph topology, scoped service display, Home partial results and retry, executed queries, dashboards, layout editing and responsive behavior |
| 006 | Linked Card version identity, service relationships, registered files and Experiment navigation |
| 007 | Exact Verifier version, review generation, selected pull request, review report and history reuse |
| 008 | Changed grants, platform entry, Gateway sibling panels, model paging and frozen usage windows |

Retire only implementation-specific observations such as React Router `.data` requests, SSR loader counts, BFF upstream SQL snapshots, Node process ownership, server action redirect mechanics and application-package imports.

Replace obsolete behavior with the approved behavior. In particular, Recent is empty after identity replacement, browser API keys cannot establish a session, and analytical work is measured through typed operations and actual server submissions.

Before retiring a product assertion, identify the existing executable lower-tier equivalent or add the missing assertion to the established Rust owner. Record its exact test selector and the future browser task. Do not leave ignored copies, skipped suites, empty tests or commands that succeed with zero selected tests.

## Implementation path

1. **Record the coverage transfer.**

   Reconcile the duplication audit with the current working tree. Inventory the remaining SSR consumers and record every displaced product assertion in `acceptance.md` with its current Rust proof, future browser owner and expected observable result.

   Establish the required Rust HTTP/SDK coverage before removing its only browser implementation. Preserve current uncommitted consolidation work where it establishes the designated owner.

2. **Generate the browser contract surface.**

   Extend `gen_schemas.rs`, `gen_ts_types.py` and the two codegen tasks. Add browser session, account, entry, problem and existing domain roots. Regenerate and consume the new module from the existing SPA.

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

A browser-facing typed operation is incomplete until its request and response have generated consumers. Review the Rust route signature, schema registration and consuming query options together.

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

Use strict TypeScript and the generated types at the HTTP boundary. Fail direct browser request/response DTO declarations and inline response assertions at the shared fetch boundary. Allow local form state, rendering models, query keys, test fixtures and presentation-only types.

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
mise run codegen:regen
mise run codegen:check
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
mise run test:server:startup
mise run test:identity:ui:container
mise exec -- git diff --check
```

Run distribution checks on the appropriate Linux build hosts. Supply each built image ID to the startup and identity checks through the updated selector. A Debian rebuild cannot establish evidence for a Rocky image.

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

## Required packet amendments

**SPEC_REVISION_REQUIRED before execution.** RT-1 and RT-2 already authorize the final architecture and removal. Revision 4 explicitly approves eleven sequential tasks and the current 003 handoff retains the old application for subsequent browser cases. Inserting a twelfth checkpoint and changing the timing of removal requires an explicit maintainer amendment to the delivery agreement.

The following amendments preserve product requirements, the six outcomes, all approved studies, analytical budgets and release obligations. They change sequencing and evidence ownership only.

Keep this proposal against revision 4 until the amendment is approved. Apply the approved revision number consistently to active task metadata when the amendment is recorded.

### `spec.md`

Replace the first two sentences of the approval paragraph with:

> The maintainer approved twelve sequential implementation tasks, numbered 001–003, 003B and 004–011. TASK-003B removes the unshipped React Router application, Node BFF, published UI package and production proxy before analytical page implementation begins. Product requirements, evidence and limits remain unchanged.

In **How to apply this contract**, replace:

> Implement eleven tasks in order.

with:

> Implement Tasks 001–003, 003B and 004–011 in order. TASK-003B establishes the single Rust-hosted SPA and generated browser contracts. Preserve existing server behavior and assign displaced browser assertions to the first task delivering the corresponding SPA page. Every assigned browser assertion must pass before integrated change review.

Keep RT-1 through RT-7 unchanged.

### `design/delivery-sequence.md`

Replace both references to eleven sequential assignments with twelve. Insert after 003:

| Task | Outcome | Acceptance |
| --- | --- | --- |
| 003B | [Give the console one application, one contract projection and one production host](../tasks/TASK-003B-single-console.md) | AC-1 foundation, RT-1/2 distribution cleanup and shared proof |

Add:

> 003B deletes the former application and production runtime. Subsequent tasks build missing pages in the existing TanStack SPA. Historical UI sources identify prior behavior only. Every task consumes the generated browser contracts, shared Query lifecycle and Rust-hosted Chromium harness.

Preserve the existing 78-study assignment. Introduce no new visual study.

### `acceptance.md`

Retain the historical approval and execution evidence for 001–003. Add a separate handoff after the existing 003 boundary:

> TASK-003B is the required predecessor of 004. Start only after 003 has passed independent review and the amended sequence is approved. Remove React Router, SSR, the Node BFF, bundled NGINX, the external UI package and interactive MCP App. Run the currently available browser journeys against the embedded application. Record every displaced browser assertion with its executable server proof and first required SPA task. Do not count server proof as browser coverage. Require independent PASS before 004.

Replace the **002–004** coverage bullet with:

> 002–003B retain authentication, grants, session isolation, shell, Account and installed-host coverage. 003B removes the former host. 004 adds populated investigation, Home and analytical identity transitions through the existing Rust browser harness.

Replace the command-key description for B and I with:

> B runs `mise run test:board:ui` against the embedded SPA and a bound Wyrd server. I runs `mise run test:identity:ui` against the embedded application and real identity fixtures. Neither command builds or starts a Node application server. Browser selections expand as their assigned pages become available.

Replace the current browser conversion table with the **Browser journey disposition** and **Board outcome ownership** tables from 003B, retaining prior line numbers only as historical references to the pre-deletion revision.

Add columns for the exact retained Rust selector, owning SPA task and completed browser proof. A missing required proof remains open.

Replace the 006 Experiment invocation’s application path with `tests/experiment.integration.test.ts`. Keep `pg_experiment_ui_e2e::experiment_ui_journey` as the 006 Rust entry point when restored.

Add to **Proof applied to each task entry**:

> Every browser-facing Rust request and response is registered with the shared generator and consumed through `spa/generated/contracts.ts`. Every feature uses the shared session, Query policy, problem handling, primitives and Chromium helpers. Review rejects duplicated owners and removed-host dependencies. Final integrated review requires all transferred browser outcomes to have passed on the candidate.

### `tasks/TASK-003-spa-shell.md`

Preserve the reviewed implementation evidence and historical instructions. Add the following handoff after **Completion**:

> TASK-003B supersedes the temporary requirement to retain the React Router build and its mixed browser harness. The passed SPA, human Account journey and Rust host are the inputs to 003B. No later task may depend on the former host.

### `tasks/TASK-004-investigation.md`

Change:

```yaml
depends_on: [TASK-003B]
```

Replace references to the 003 application, legacy board classifier and `app/lib/{verify,observe}-host.ts` with:

> Begin with 003B’s embedded SPA, generated browser contracts, session-owned QueryClient, `tests/support/browser.ts` and `tests/support/recorder.ts`. Add typed Rust read roots to the shared generator. Implement Verify, execution, Observe, Trace, Home, Query and dashboard behavior under `spa/features/`. Restore the assigned board outcomes in `tests/board.integration.test.ts` using seeded direct executions and independent expected identities. Measure actual typed requests, SQL statements and Oracle submissions. No browser-side SQL for built-in widgets, host loaders or upstream proxy classification.

Replace historical `packages/ui/src/lib/{observe,execution,schemas}.ts` references with the retained presentation owners under `spa/features/` and actual Rust analytical owners.

Preserve every approved investigation budget, negative case, cancellation check and virtualization requirement.

### `tasks/TASK-005-declaration-cutover.md`

Add:

> Regenerate both selected TypeScript audiences from the changed Rust declarations. Update existing SPA consumers through the generated projection. Remove retired Card, binding and delivery variants from the authoritative generator selection and wire owners. Do not maintain a separate UI inventory or edit generated declarations.

Preserve the existing cutover, historical access and persisted-state obligations.

### `tasks/TASK-006-registry-experiments.md`

Replace `app/lib/{cards,service}-host.ts`, `tenant-cards*` and `app/lib/experiment-host.ts` with:

> Use `spa/features/{cards,service,experiments}/`, generated contracts and shared domain Query options. Restore all four Experiment Chromium scenarios in `tests/experiment.integration.test.ts` through `pg_experiment_ui_e2e::experiment_ui_journey` at the bound Rust origin. Reuse the preserved SDK seeds and shared browser support.

Preserve the existing Card, Run, file, authorization and read-budget assertions.

### `tasks/TASK-007-verification-workflows.md`

Replace `app/routes/tenant-repositor*` and the old mixed board-harness instruction with:

> Implement repository, review and delivery presentation under `spa/features/{repositories,review,delivery}/`. Extend `tests/board.integration.test.ts` through the existing Rust harness. Restore execution-to-Verifier, selected generation, report, pull request and history-reuse outcomes using actual identities and the 004 return path.

Preserve the GitHub mock, extraction, delivery, readiness and exact-version requirements.

### `tasks/TASK-008-administration-gateway.md`

Replace `app/lib/access.ts`, `tenant-settings-roles*` and `app/lib/gateway.ts` with:

> Consume the authorized Rust catalog under `spa/features/access/`. Implement membership, Gateway and platform presentation under `spa/features/{members,gateway,platform}/`. Keep Gateway usage queries in the assigned Rust service owners. Restore administrator invitation creation, provider configuration, changed grants, platform entry and isolation, configured and unconfigured performance, and Gateway browser outcomes through the shared harness.

Keep the existing administration, authorization, Gateway and deployment-performance budgets.

### `tasks/TASK-009-usage-capacity.md`

Add:

> Implement usage and capacity presentation under `spa/features/{usage,capacity}/`. Restore `tests/usage.integration.test.ts` against the Rust server using a human session with explicit usage access. Preserve exact month selection, export, denial and unavailable-state behavior. Reuse the accounting fixtures preserved by 003B.

Keep the current storage, replay, outage, pricing and measured-zero requirements.

### `tasks/TASK-010-hosted-lifecycle.md`

Replace `tenant-settings-usage.tsx` and the former usage test path with:

> Extend `spa/features/usage/` and `tests/usage.integration.test.ts` through 009’s existing options, presentation and human administrator journey. Add the hosted-operation contracts to the shared Rust generator. Browser history reconciles server state through the existing session-owned QueryClient.

Keep the hosted provider, reservation, idempotency and recovery requirements unchanged.

### `tasks/TASK-011-onboarding-release.md`

Replace the opening ownership sentence with:

> This task owns developer onboarding, integrated product journeys and final distribution verification. TASK-003B owns removal of the previous application and production runtime.

Replace acceptance section 2 with:

> **2. Verify the single distribution (RT-1/2)**
>
> Inventory live navigation from every rail entry, shared link and callback. Compare anonymous, authenticated and denied deep links. Inspect the application manifest, browser dependency graph, generated contracts, compiled SPA, signed bundle, MCP resources and official images. Confirm the absence of React Router, runtime SSR, a Node application server, bundled NGINX, the interactive MCP App, external UI package exports and executors. Verify internal rendering, headless MCP discovery and both retained operations. Confirm every browser outcome transferred by 003B has passed through its assigned SPA journey.

Replace the removal instructions in acceptance section 3 with:

> Use the single-process packaging and image selectors delivered by 003B. Test each actual immutable release image on its supported platform. Exercise direct and gateway deployment, authenticated encrypted upstreams, native certificate rotation, browser cookies, provider continuity, spoofed headers, streaming disconnect, restart and shutdown. Confirm no release step restores a separate frontend payload, listener or runtime.

Keep the quickstart matrix, all four connected journeys, old-tab behavior, compatibility proof, final image matrix and integrated change review.

## Completion

A clean installation serves the interactive console from `wyrd-server` alone. The official image definitions contain the same application and no Node or bundled NGINX runtime. The browser consumes generated Rust contracts, uses one session and Query lifecycle, and exercises real human journeys through one Chromium harness.

All eighteen audit findings have a named owner and observable disposition. The retired application has no remaining build, runtime, test or downstream task dependency. Every displaced browser outcome has an assigned delivery task and preserved server proof where applicable.

Hand 004 the actual application, generated contracts, internal primitives, real-server fixtures, request recorder and coverage ledger. Require independent task review before investigation work begins.

**Planning status — SPEC_REVISION_REQUIRED.** The proposed task preserves revision 4’s product contract and advances its runtime removal. The sequencing and coverage amendments above require maintainer approval. No repository files were modified and no implementation or verification commands were executed.