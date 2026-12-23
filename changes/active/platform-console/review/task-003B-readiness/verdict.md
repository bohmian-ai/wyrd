# TASK-003B Readiness Review

**Verdict — `SPEC_REVISION_REQUIRED`**

**Secondary disposition — `REVISE_TASKS`**

TASK-003B is directionally correct. I recommend approving the earlier cutover **after correcting the execution packet**. The proposed architecture is consistent with the approved end state, but the task changes the approved delivery sequence and leaves several material ownership and verification decisions unresolved.

This was an independent, source-based readiness review. No implementation, test execution, or repository changes were performed.

## 1. Executive summary

- **Revision 4 does not authorize this delivery sequence.** It explicitly approves eleven sequential tasks. TASK-003B introduces a twelfth checkpoint and moves distribution removal and browser coverage responsibilities forward.
- **The shared application structure is largely sound.** The missing pieces are an authoritative HTTP transport, generated request/response selection rules, shared query-key ownership, and explicit boundaries for reusable feature behavior.
- **The deletion inventory is unusually thorough, but incomplete.** The brand validation suite, installer validation, release verification, CI selection, and several downstream references require corrections.
- **Browser coverage can regress while the proposed checks pass.** The most concrete example is replacing the existing 51-credential pagination journey with the SPA's fabricated second-page cursor.
- **TASK-003B should remain a single architectural checkpoint.** Its responsibilities are tightly coupled. Splitting the application, generator, harness, and distribution cutover into independently accepted migrations would recreate the temporary boundaries this task intends to eliminate.

## 2. Readiness findings

### READINESS-1 — The approved sequence and coverage transfer must change

**Classification:** `SPEC_REVISION_REQUIRED`  
**Affected:** [spec.md](changes/active/platform-console/spec.md), lines 13, 26 and 193; TASK-003B, Required packet amendments; TASK-003, §1; TASK-011, §§2–3.

Revision 4 explicitly approves eleven tasks. TASK-003 requires the old host to remain available for mixed browser journeys. TASK-011 owns its eventual removal.

TASK-003B correctly identifies this conflict. However, its proposed amendment leaves the AC-P heading referring to eleven tasks and does not sufficiently distinguish temporary browser coverage deferral from permanent retirement.

**Smallest correction**

Approve a new revision containing this delivery amendment:

> Deliver twelve sequential tasks in the order 001–003, 003B, 004–011. TASK-003B removes the former console application, production Node runtime, bundled proxy, external UI package and interactive MCP App after TASK-003 passes independent review. Preserve supported server behavior throughout the transition. Record displaced browser assertions and restore them in the first task delivering their corresponding SPA capability. Require every transferred browser assertion to pass before integrated change approval. No intermediate checkpoint is releasable.

Update the approval paragraph, implementation order and AC-P heading. Preserve RT-1–7, all six outcomes, 78 studies, performance limits and final release obligations.

No additional product architecture amendment is necessary for the proposed single-host design.

### READINESS-2 — The proposed packet amendments contain broken and incomplete references

**Classification:** `REVISE_TASKS`  
**Affected:** TASK-003B, Required packet amendments; [acceptance.md](changes/active/platform-console/acceptance.md); [delivery-sequence.md](changes/active/platform-console/design/delivery-sequence.md).

The proposed delivery-sequence link targets `TASK-003B-single-console.md`, which does not exist.

Other unresolved references include:

- `acceptance.md:5` still specifies eleven assignments.
- TASK-004 §3 retains `tenant-observe-*` and `tenant-rum-*`.
- TASK-004 §4 retains the old Home and dashboard loader orchestration.
- TASK-008 §5 still names `platform-performance.tsx`.
- TASK-009 §2 still names `tenant-settings-usage.tsx`.
- TASK-011 §3 separately instructs its implementer to introduce image selection and remove the product-image Node forwarder.
- Incorporated design documents contain live links to files scheduled for deletion.

**Smallest correction**

Apply the packet amendments before implementation begins. Use the actual TASK-003B filename, update remaining active references, and distinguish historical source citations from executable implementation inputs.

Preserve historical evidence against its original revision. Apply the new spec revision consistently to proposed work without rewriting completed historical results.

### READINESS-3 — The generator has more selection owners than the proposal accounts for

**Classification:** `REVISE_TASKS`  
**Affected:** TASK-003B, Exact codegen design §§1–3; [gen_schemas.rs](crates/wyrd-spec/examples/gen_schemas.rs); [gen_ts_types.py](scripts/gen_ts_types.py).

The proposed Rust audience registration is appropriate. Moving `WIRE_ROOTS` alone does not establish single registration.

The Python generator currently owns four relevant selections:

| Existing selection | Responsibility |
|---|---|
| `SUPPORTED_KINDS` | Typed Card envelope specialization |
| `WIRE_ROOTS` | SDK wire exports |
| `REQUEST_ROOTS` | Input representations |
| `SPLIT_REQUEST_ROOTS` | Types needing distinct input and output representations |

The last two affect required, optional and nullable properties. A newly registered browser request can otherwise inherit response semantics.

`SUPPORTED_KINDS` also currently contains historical kinds, including Audit, Trigger and Operator. The task describes an existing Rust-derived supported inventory that the current Python implementation does not fully provide.

**Smallest correction**

Make each Rust root registration identify its audience and wire direction. Derive the lowering selections from that registration, including existing split behavior. Preserve the SDK's present public exports and Card specialization until TASK-005 performs the approved declaration cutover.

Require a shared nested type with different request and response optionality as a regression case.

### READINESS-4 — The browser contract inventory remains underspecified

**Classification:** `REVISE_TASKS`  
**Affected:** TASK-003B, Exact codegen design §2.

The entry and Account families have useful specificity. The Registry, Verification and Analytical families are open-ended.

An implementer must still decide which existing analytical contracts qualify, whether to generate unused legacy package contracts, and which handler-local types should move.

For example, the handwritten UI `LoginMethods` corresponds to Rust's `LoginMethodsResponse`. The existing onboarding helper also contains `AuthAnswer`, `DiscoveryWorkspace`, `DiscoveryPage` and inline request shapes.

**Smallest correction**

Include a bounded registration table identifying the actual Rust root, audience, direction and first SPA consumer.

Separate:

1. Active 003B entry, session, Account, access and problem contracts.
2. Existing wire contracts required by retained presentation logic.
3. Future browser operations registered by their owning downstream task.

Do not generate every existing handler contract speculatively. Explicitly cover mutations as well as reads.

Preserve the `$defs` bundle consumed by `mise run docs:test` and `docs/src/lib/diagrams/diagrams.test.ts`.

### READINESS-5 — HTTP transport and error handling still have competing owners

**Classification:** `REVISE_TASKS`  
**Affected:** TASK-003B, Browser ownership and Mechanical guardrails §§1–2.

The current sources contain three material responsibilities:

- [spa/lib/session.ts](crates/wyrd/wyrd-server/wyrd-ui/spa/lib/session.ts) owns `sameOriginJson<T>`, accepts an unrestricted body and returns `parsed as T`.
- [app/lib/onboarding.ts](crates/wyrd/wyrd-server/wyrd-ui/app/lib/onboarding.ts) independently calls `fetch`, parses responses and creates problem-shaped presentation values.
- `spa/lib/problems.ts` handles problem parsing and classification.

TASK-003B assigns HTTP and problem handling to `problems.ts` without explicitly resolving the existing transport implementations.

A renamed DTO, unrestricted generic response, or independent domain `fetch` can evade the proposed name-based ownership checks.

**Smallest correction**

Establish these owners explicitly:

| Owner | Responsibility |
|---|---|
| `spa/lib/http.ts` | Move the existing same-origin transport here. Own credentials, signal forwarding, status handling and JSON decoding. |
| `spa/lib/problems.ts` | Generated problem lookup, narrowing, classification and display guidance. |
| `spa/lib/session.ts` | Identity lifecycle, cancellation, cache ownership and cross-tab reconciliation. |
| Domain request functions | Bind actual operations to generated request and response types. |

Permit one reviewed decoding boundary. Prohibit feature-level response assertions, duplicate JSON transport and fabricated server problems.

Preserve onboarding's distinct successful statuses, empty responses and browser-bound proof behavior.

### READINESS-6 — Tenant routing and signup reservation are different contracts

**Classification:** `REVISE_TASKS`  
**Affected:** TASK-003B, Rust and generated contracts; Exact codegen design §5.

The proposed owner map incorrectly assigns reserved signup names to `TenantSlug`.

Actual ownership:

- [ids.rs:541](crates/wyrd-spec/src/ids.rs) validates route-key grammar.
- [provisioning.rs:74](crates/wyrd/wyrd-server/src/components/platform/provisioning.rs) defines `RESERVED_SIGNUP_SLUGS`.
- `provisioning.rs:430` applies reservations specifically to self-service signup.
- `app/lib/onboarding.ts:267` implements narrower workspace creation guidance.

Operators can create tenants with names reserved from public signup. Applying signup restrictions to the general browser predicate could make existing workspaces unreachable.

**Smallest correction**

Generate route grammar from `TenantSlug`. Keep signup-specific restrictions with their existing provisioning owner and maintain the indistinguishable unavailable-name response.

Require an operator-created, signup-reserved workspace to remain routable while public signup refuses the same name. Preserve short and underscore-containing route keys.

### READINESS-7 — Shared query keys and cross-feature consumption need explicit rules

**Classification:** `REVISE_TASKS`  
**Affected:** TASK-003B, Browser ownership and Subsequent feature ownership.

`spa/lib/queries.ts` already defines query keys. `AccountPage.tsx:190,213` independently constructs credential invalidation prefixes.

The proposed domain layout permits the same problem across Verify, Home, Execution, Cards, Service and Review. For example, Home and Verify could independently implement the same execution read with different keys while each feature follows the prescribed folder structure.

**Smallest correction**

Specify that:

- `lib/query.ts` owns shared QueryClient policy.
- `lib/queries.ts` owns shared identity and Account options and invalidation keys.
- Each `features/<domain>/queries.ts` owns its operation's keys, normalization, options and invalidation.
- Routes, components and other features import the originating domain's options.
- Mutations invalidate through those same factories.
- Feature-specific hooks remain beside their feature. Promote reusable hooks only when a second consumer exists.

Require one cross-feature pending/fresh reuse case and one targeted invalidation case using the actual operation.

### READINESS-8 — Deleting the package breaks a retained brand check

**Classification:** `REVISE_TASKS`  
**Affected:** TASK-003B, Application and package; Mise, CI and generated artifacts; `UI/brand/`.

The proposal addresses removal of the package theme output. It misses another concrete dependency.

[brand/gen-theme.test.mjs:148–159](crates/wyrd/wyrd-server/wyrd-ui/brand/gen-theme.test.mjs) reads:

- `packages/ui/src/lib/index.ts`
- `packages/ui/src/lib/catalog.json`

It compares both with `brand/components.json`. Those inputs disappear in 003B. The retained component inventory also references deleted application routes.

Additionally, `spa/main.tsx` currently imports `~/app.css`, whose Tailwind sources include the deleted application and package.

**Smallest correction**

Explicitly transfer `app/app.css` to `spa/app.css`, update its import and source discovery, and preserve generated brand tokens.

Retire the external package export/catalog assertion with its removed contract. Reconcile `brand/components.json` and contributor guidance with retained internal components. Preserve applicable theme, contrast, typography and documentation checks.

### READINESS-9 — Browser coverage transfer is insufficiently precise

**Classification:** `REVISE_TASKS`  
**Affected:** TASK-003B, Browser journey disposition and Board outcome ownership.

The proposal correctly requires a transfer ledger. Its current tables still group materially different assertions under broad labels.

The board suite contains 32 named cases, including multiple distinct range, identity, cursor, execution and layout behaviors. The acceptance document's historical line references have already shifted.

The existing Account coverage demonstrates a realistic false pass:

- `board.integration.test.ts:2582` creates 51 real credentials and verifies genuine pagination.
- `account.integration.test.ts:163–190` injects a synthetic `page-2` cursor and an empty second response.

Preserving the five Account tests does not preserve the real credential journey.

**Smallest correction**

Require an assertion-level transfer inventory before deletion, using stable case names and original source references.

For each supported outcome, record its retained server assertion where applicable, first SPA task and completed browser assertion. Browser-only outcomes remain explicitly outstanding.

Require 003B to exercise real credential pagination across the 50-row boundary, exact identities, no repeated workspace discovery, and no unrelated administration counts.

Preserve separately:

- Cross-origin execution cancellation and exactly-once authorized execution.
- URL, Back/Forward and explicit empty facet selection.
- Dashboard keyboard editing, Escape and persisted layout behavior.
- Pinned and latest membership cursors.
- Review feedback and analytical plan observations.
- CLI approval following invitation enrollment.
- Provider replacement, revoked sessions and headless key continuity.

### READINESS-10 — The shared browser harness needs a concrete execution contract

**Classification:** `REVISE_TASKS`  
**Affected:** TASK-003B, Rust integration fixtures and Implementation path §4.

The current `identity_ui_e2e.rs` contains multiple Vitest launch paths. `pg_experiment_ui_e2e.rs` independently launches Vitest. Some production authentication checks use HTTP clients and cookie management to inspect SSR responses.

Changing test paths and origins alone cannot establish interactive SPA behavior.

The task also forbids a second Chromium launcher while directing TASK-006 to restore its independent invocation.

**Smallest correction**

Name one shared Rust Vitest invocation owner within the existing integration harness. Keep domain seeds and journey orchestration with their respective fixtures.

Define:

- Explicit suite selection and filter behavior.
- Required embedded application and matching public origin.
- Failure for zero selected or entirely skipped cases.
- Real Chromium for navigation, forms, rendered controls and session changes.
- Direct HTTP for protocol, cookie, Origin and refusal assertions.
- Stable public origin across the two real Rust replicas.

Reuse this launcher in TASK-006 and TASK-009.

### READINESS-11 — Native installation can accept an executable without a console

**Classification:** `REVISE_TASKS`  
**Affected:** TASK-003B, Native installation; [deployment-and-release.md:365–381](architecture/operations/deployment-and-release.md).

Deployment authority explicitly requires that an installation missing its embedded UI cannot replace the current installation.

`server/install.rs::check_payload` currently verifies the separate UI payload. TASK-003B deletes those checks and requires validation of the authenticated executable, without specifying how the embedded console is validated.

A correctly signed, executable server-only build could pass those instructions and subsequently return 503 for every console document.

**Smallest correction**

Require the staged, authenticated executable to demonstrate a usable embedded document and referenced hashed asset before atomic activation. Reuse the existing embedded asset owner and installer staging lifecycle.

Include an authenticated executable without embedded assets and prove that the previous installation remains active.

Require the corresponding prepublication bundle check in `release.yml`. An archive listing and `wyrd-server --version` cannot establish embedded application availability.

### READINESS-12 — CI selection and generation can produce false confidence

**Classification:** `REVISE_TASKS`  
**Affected:** TASK-003B, Mise, CI and generated artifacts; Mechanical guardrails §3.

Current source reveals three gaps:

1. `.github/workflows/lints-test.yml` runs `ui:check`, which excludes real-server journeys. `test:board:ui` does not have an explicit corresponding CI selection.
2. `scripts/gen_ts_types.py:775` rewrites generated output unconditionally. Once the browser projection is inside the watched SPA tree, unchanged regeneration can invalidate existing embedded builds.
3. `build.rs` and `http/spa.rs:548` still reference `build:spa`, including a diagnostic assertion the proposal does not explicitly replace.

**Smallest correction**

Define the required selection matrix for SPA-only, generated-projection-only, Rust contract, generator, installer and image changes.

Ensure that:

- Browser contract drift selects `codegen:check`.
- Relevant application changes select actual Chromium coverage.
- Browser generation writes only changed content, or generation/build ordering otherwise guarantees freshness.
- Required server builds set `WYRD_REQUIRE_SPA=1`.
- Removed build commands disappear from diagnostics and assertions.
- Independent SDK checks retain native prerequisites.

The current generator has no dedicated `gen_ts_types` test suite visible in source. Replace the instruction to use its existing tests with explicit generator-level regression coverage in the owning lane.

### READINESS-13 — Distribution and development entry points need exact acceptance observations

**Classification:** `REVISE_TASKS`  
**Affected:** TASK-003B, Official images and deployment; Verification; TASK-011 §3.

The proposal correctly identifies Debian, Rocky, NGINX, the Node forwarder and the unconditional image rebuild. Several mechanics remain open.

- `startup-common.sh:147` always builds Debian.
- `test-startup-identity.sh:58` starts Node from the product image.
- The release workflow's image smoke check currently runs only `--version`.
- `dev:backend` directly compiles the server without a preceding SPA build.
- The existing server default is `http://localhost:8080`, while development scripts frequently use `127.0.0.1`.

Exact-origin authentication makes the advertised browser origin consequential.

**Smallest correction**

Define one immutable image selector shared by startup and identity lanes. Require supplied IDs to bypass rebuilding and preserve caller-owned images during cleanup.

Specify the test-only provider forwarder and its restart lifecycle. Keep the same issuer reachable by browser and server.

Require clean `dev:backend`, `dev:both` and `dev:full` entry to produce a usable embedded application at the configured public origin. Verify browser login through the displayed URL.

Keep the full release matrix, gateway, certificate rotation and integrated continuity in TASK-011.

---

## 3. Frontend and backend organization assessment

### Frontend

**Recommendation — retain `spa/` as the sole application root.**

The current `app/` plus `spa/` split is transitional. Removing `app/` resolves the architectural problem. Renaming `spa/` to `src/` would be conventional but adds no material benefit once there is only one application.

The following is the recommended target layout.

```text
wyrd-ui/
├── brand/
│   ├── palette.json
│   ├── theme.css
│   ├── gen-theme.mjs
│   └── gen-theme.test.mjs
├── spa/
│   ├── index.html
│   ├── main.tsx
│   ├── router.tsx
│   ├── app.css
│   ├── generated/
│   │   └── contracts.ts
│   ├── lib/
│   │   ├── http.ts
│   │   ├── problems.ts
│   │   ├── session.ts
│   │   ├── query.ts
│   │   ├── queries.ts
│   │   ├── tenant.ts
│   │   ├── tenant-navigation.ts
│   │   ├── onboarding.ts
│   │   ├── account.ts
│   │   └── theme.ts
│   ├── components/
│   │   ├── ui/
│   │   ├── settings/
│   │   ├── WorkspaceShell.tsx
│   │   ├── PreloadErrorBanner.tsx
│   │   └── onboarding.tsx
│   ├── routes/
│   │   ├── entry/
│   │   ├── tenant/
│   │   └── platform/          # TASK-008
│   └── features/
│       └── <domain>/
│           ├── queries.ts
│           ├── mutations.ts   # when needed
│           ├── components/    # when needed
│           └── domain-specific modules and tests
├── tests/
│   ├── support/
│   │   ├── browser.ts
│   │   └── recorder.ts
│   ├── boundaries.test.ts
│   └── *.integration.test.ts
├── package.json
├── pnpm-lock.yaml
├── tsconfig.json
├── vite.config.ts
└── vitest.config.ts
```

The only additional shared production module recommended here is `http.ts`. Existing duplicate transports justify it.

Keep the application private. Use `@spa/*` consistently. Avoid a package facade, global hooks directory, second contracts directory, generic repository layer, and speculative feature scaffolding.

### Downstream ownership

| Task | Canonical feature ownership | Required reuse |
|---|---|---|
| 004 | `verify`, `execution`, `observe`, `trace`, `home`, `query`, `dashboards` | Shared transport, domain options, normalized inputs, recorder |
| 005 | Existing generated contract consumers | Rust declaration inventory and both generated audiences |
| 006 | `cards`, `service`, `experiments` | 004 evidence navigation, dashboards and file contracts |
| 007 | `repositories`, `review`, `delivery` | Execution queries, exact Card identity and investigation return state |
| 008 | `access`, `members`, `gateway`, `platform` | Account controls, permission catalog, separate platform identity |
| 009 | `usage`, `capacity` | Existing accounting owners, shared request and presentation infrastructure |
| 010 | `usage` | 009 options, mutation invalidation and administrator journeys |
| 011 | `quickstarts` | Existing shell, example sources, distribution and integrated journeys |

Cross-feature operations must have one originating feature. For example, selecting an execution from Home, Verify or a review should consume the same execution options.

### Backend

The proposed Rust boundaries are appropriate with the corrections above.

| Owner | Assessment |
|---|---|
| `wyrd-spec/src/<domain>` | Correct owner of public wire contracts, domain constraints and errors. |
| `wyrd-spec/examples/gen_schemas.rs` | Correct root registration and schema production owner. Add audience and direction metadata. |
| `scripts/gen_ts_types.py` | Correct single lowering implementation. Remove independent browser and direction inventories. |
| `wyrd-auth/src/authority.rs` | Preserve `AuthorityCache::require_route`. |
| `wyrd-server/src/auth/browser.rs` | Preserve browser session selection and validated selectors. |
| `wyrd-server/src/http/middleware/authenticate.rs` | Preserve authentication and route verification. |
| `wyrd-server/src/http/spa.rs` | Correct owner of document admission, static assets and caching. |
| `wyrd-server/build.rs` | Correct embedding and freshness boundary. |
| `wyrd-server/src/components/<domain>` | Correct owner of authorized operations and read budgets. |
| `wyrd-testing/src/human_login.rs` | Correct shared human authentication fixture owner. |
| `wyrd-server/tests/integration/` | Correct location for browser orchestration, domain seeds and shared invocation. |

Do not introduce a new Rust UI service crate, browser DTO hierarchy, authentication abstraction or production browser adapter.

### Contract generation pipeline

```text
wyrd-spec domain types and error catalog
                │
                ▼
gen_schemas.rs
  Root audience + wire direction + shared definitions
                │
                ▼
Transient schema bundle
       ├── docs diagram checks
       └── gen_ts_types.py
                ├── SDK card-types.ts
                └── SPA generated/contracts.ts

Shared Rust error catalog
       ├── SDK error-codes.ts
       ├── canonical safe problem examples
       └── SPA generated problem constants

mise run codegen:check
       └── verifies every committed projection
```

The current SDK's root export loads N-API through `index.cjs`. Its existing `wyrd-ai/browser` export is browser-safe RUM functionality. Neither supplies the required complete console contract surface. The self-contained generated SPA projection is justified.

## 4. Consumer and harness impact matrix

**Covered** means the proposed task names a sufficient disposition. **Partial** means the consumer is identified but needs a correction. **Missed** identifies a dependency the current instructions do not adequately cover.

Paths beginning with `UI/` refer to `crates/wyrd/wyrd-server/wyrd-ui/`.

### Application and generation

| Consumer | Status | Required disposition |
|---|---|---|
| `UI/app/routes.ts`, `app/routes/**`, root and entries | Covered | Delete after transferring supported assertions. |
| `UI/app/server/**`, `app/lib/server/**` | Covered | Remove SSR, session forwarding and BFF orchestration. |
| `UI/app/lib/browser-contracts.ts` and parity tests | Covered | Replace with generated contracts and direct wire regression coverage. |
| `UI/app/lib/onboarding.ts` | Partial | Remove independent transport, untyped responses and fabricated problems. |
| `UI/app/lib/{theme,account,tenant-navigation,problems}.ts` | Covered | Move and consolidate under SPA owners. |
| `UI/app/app.css`, `spa/main.tsx` | Partial | Explicitly move CSS and update Tailwind discovery and imports. |
| `UI/app/components/**` | Covered | Retain shared controls, presentation and behavioral tests. |
| `UI/app/lib/*-host.ts` | Partial | Preserve domain correctness assertions and concrete handoffs before deletion. |
| `UI/spa/lib/{session,queries,query,problems}.ts` | Partial | Resolve HTTP ownership and query invalidation prefixes. |
| `UI/packages/ui/src/lib/tenant.ts` | Partial | Preserve route grammar separately from signup restrictions. |
| `UI/packages/ui/src/lib/components/**` and domain calculations | Covered | Internalize useful rendering and tested calculations. |
| `UI/packages/ui/src/{app,lib}` executors, MCP App, exports and catalog | Covered | Remove retired external boundaries. |
| `UI/packages/ui/scripts/catalog.ts` | Covered | Remove generated package catalog invocation. |
| `UI/brand/gen-theme.mjs` | Covered | Preserve brand and documentation tokens. |
| `UI/brand/gen-theme.test.mjs:148–159` | **Missed** | Remove deleted package index/catalog dependencies. |
| `UI/brand/components.json`, `brand-skill.md` | **Missed** | Reconcile retained component inventory and guidance. |
| `UI/react-router.config.ts`, `scripts/emit-entry.mjs` | Covered | Delete. |
| `UI/vite*.config.ts`, `tsconfig*.json`, `vitest.config.ts` | Covered | Consolidate configurations and include active tests. |
| `UI/package.json`, lockfile, workspace, ignore files | Covered | Remove workspace links, retired scripts and native runtime dependencies. |
| `wyrd-spec/examples/gen_schemas.rs` | Partial | Include direction, audiences and shared inventory. |
| `scripts/gen_ts_types.py` | Partial | Resolve request selection, split types and unchanged-output writes. |
| SDK `src/index.ts`, `src/browser.ts`, package exports | Covered | Preserve independently from SPA runtime. |
| `docs/src/lib/diagrams/diagrams.test.ts` | **Missed** | Preserve transient schema definitions and verify diagram consumption. |
| Documentation's independent React Router application | Covered | Leave functional and independent. |

### Browser and integration harnesses

| Consumer | Status | Required disposition |
|---|---|---|
| `app/lib/account.integration.test.ts` | Partial | Keep five cases and add genuine cursor coverage from Board. |
| `app/lib/board.integration.test.ts` | Partial | Transfer all 32 named cases at assertion level. |
| `app/lib/board-test-support.ts` | Covered | Keep human setup, remove BFF and recording proxy. |
| `app/lib/spa-recorder.ts` | Covered | Move shared recorder and preserve its controls. |
| `app/lib/experiment.integration.test.ts` | Covered | Preserve all four scenarios for 006 and executable server assertions now. |
| `app/lib/server/auth/onboarding.integration.test.ts` | Partial | Preserve human entry, invitation enrollment and CLI approval. Assign platform administration to 008. |
| `app/lib/server/auth/production-auth.integration.test.ts` | Partial | Replace SSR HTML and action assertions with actual SPA interaction plus direct protocol checks. |
| `app/lib/server/production-host.integration.test.ts` | Partial | Separate application, query, file, tenant and refusal outcomes before retirement. |
| `app/lib/server/usage.integration.test.ts` | Covered | Preserve three outcomes and restore human Chromium coverage in 009. |
| `app/lib/platform-performance.integration.test.ts` | Partial | Retain both configured and unconfigured cases, including Back and range-specific work. |
| `app/lib/spike.integration.test.ts` | Partial | Preserve approval, publication, membership cursors, feedback and analytical proof separately. |
| `packages/ui/src/lib/mcp.integration.test.ts` | Covered | Retire interactive executor parity and preserve authorized/refused headless operations. |
| `identity_ui_e2e.rs::board_ui_journey` | Partial | Make active suite selection and genuine executed-case counting explicit. |
| `identity_ui_e2e.rs::production_ui_bff_journey` | Partial | Retain replica continuity with a stable test origin. |
| `identity_ui_e2e.rs::bff_preserves_trusted_sources` | Covered | Transfer trusted/untrusted ingress and spoofing observations. |
| `identity_ui_e2e.rs::onboarding_ui_journey` | Covered | Retain provider, challenge, Mailpit and human setup. |
| `identity_ui_e2e.rs::usage_ui_journey` | Partial | Replace retired selection with executable lower-tier coverage and restore the browser selector in 009. |
| `identity_ui_e2e.rs::production_ui_nginx_journey` | Covered | Replace with the direct container journey. |
| `pg_experiment_ui_e2e.rs::experiment_ui_journey` | Partial | Preserve executable seeds and reuse the shared launcher when restored. |
| `pg_router_smoke.rs`, `pg_openapi_contract.rs` | Covered | Extend actual document and non-HTML routing proof. |
| `pg_browser_sessions.rs`, `pg_principal_roles.rs` | Covered | Preserve session, Origin, bearer and catalog assertions. |
| `identity_e2e.rs` retired `wyrd-ui` client checks | Preserve | These are negative OAuth assertions. Keep them. |
| `wyrd-testing/src/{human_login,server,github}.rs` | Covered | Preserve existing shared authentication fixtures. |
| `wyrd-auth/src/authority.rs` and server authentication consumers | Covered | Preserve existing route and catalog validation ownership. |

### Installation, images, development and CI

| Consumer | Status | Required disposition |
|---|---|---|
| `wyrd-server/build.rs` | Partial | Consolidate watched inputs, diagnostics and regeneration ordering. |
| `wyrd-server/src/http/spa.rs` | Partial | Update Vite config, stale build-command assertion and platform document inventory. |
| `wyrd-server/src/http/router.rs` | Covered | Preserve explicit routing and protocol isolation. |
| `wyrd-server/src/config.rs` | Covered | Remove proxy assumptions and retain exact public-origin policy. |
| `wyrd-cli/src/init.rs` | Covered | Single server child, origin and listener lifecycle. |
| `wyrd-cli/src/server/install.rs` | Partial | Validate actual embedded UI before activation. |
| `wyrd-cli/tests/{server_install,pg_tests}.rs` | Partial | Add authenticated server-only rejection and preserve installation recovery. |
| Python `test_local_development.py` | Covered | Remove Node assumptions and retain saved-configuration journeys. |
| `scripts/build.sh` bundle and image functions | Partial | Preserve embedded build ordering and require executable console verification. |
| `.dockerignore` | Covered | Remove obsolete UI payload exceptions. |
| Debian and Rocky Dockerfiles | Covered | Remove Node, NGINX, proxy configuration and legacy listeners. |
| `docker/official/extras/entrypoint.sh` | Covered | Preserve storage preparation and direct process execution. |
| `docker/official/extras/nginx/nginx.conf.template` | Covered | Delete. |
| `scripts/server/startup-common.sh` | Partial | Specify image selection, ownership, cleanup and direct platform route checks. |
| `scripts/server/test-startup-{dev,prod}.sh` | Covered | Preserve setup, authentication, restart and failure recovery. |
| `scripts/server/test-startup-identity.sh` | Partial | Define a working external forwarder with restart continuity. |
| `wyrd-client/tests/integration/startup_image_journey.rs` | Covered | Preserve actual gRPC, SDK, replay and data assertions. |
| `scripts/server/test-kind-autoscale.sh` | Verify unchanged | Indirect image consumer through `scripts/build.sh image`. |
| `docker-compose.yml`, `deploy/**` | Verify unchanged | Preserve compatible public-port and peer configurations. |
| `scripts/postgres/dev-server.sh` | Partial | Align the displayed browser origin with configured public origin. |
| `scripts/dev/review_repository.py` | Covered | Remove the separate frontend port. |
| `mise.toml` UI, server, local-dev and provider tasks | Partial | Require build-before-embed and deterministic browser selections. |
| `mise.toml` development tasks | Partial | Prove clean startup and interactive login without a separate host. |
| `mise.toml` startup and container tasks | Partial | Define common supplied-image behavior for every lane. |
| `mise.toml` codegen and docs tasks | Partial | Preserve SDK, browser, theme and diagram consumers together. |
| `.github/scripts/select-ci.py` and selection tests | Partial | Exercise generated-only drift and real Chromium lane selection. |
| `.github/workflows/lints-test.yml` | Partial | Remove addon coupling and ensure relevant browser checks execute. |
| `.github/workflows/release.yml` | Partial | Verify embedded entry and hashed assets from the actual release bundle. |
| `CONTRIBUTING.md`, `TESTING.md`, UI skill references | Covered | Update active development and verification instructions. |
| `docs/PRODUCT.md`, deployment authoring sources | Verify unchanged or update | Remove obsolete console guidance without changing independent docs tooling. |
| Benchmark UI SQL fixtures | Preserve | Historical analytical inputs have no production host dependency. |

The production deletion inventory covers the major runtime callers. The remaining risks are concentrated in validation, transferred coverage and indirect build consumers.

## 5. Exact checklist to reach `READY`

### Human approval

- [ ] Approve the twelve-task sequence and immediate 003B cutover.
- [ ] Explicitly authorize temporary browser coverage transfer while preserving every supported outcome.
- [ ] Update the approval paragraph, implementation order and AC-P wording.
- [ ] Preserve all existing product, deployment, performance and integrated acceptance obligations.

### Packet coherence

- [ ] Correct the TASK-003B filename in the delivery sequence.
- [ ] Update acceptance instructions, command descriptions and coverage ownership.
- [ ] Preserve TASK-003's historical evidence and supersede its temporary host-retention instruction.
- [ ] Set TASK-004's dependency to TASK-003B.
- [ ] Remove remaining executable legacy-host assumptions from 004–011 and incorporated implementation references.
- [ ] Keep release verification with 011 and distribution removal with 003B.

### Shared ownership

- [ ] Specify Rust audience, direction, split-type and Card inventory generation rules.
- [ ] Name the bounded 003B root inventory and downstream registration obligations.
- [ ] Preserve the documentation schema consumer.
- [ ] Establish one HTTP transport and problem-handling boundary.
- [ ] Separate route grammar from signup reservation policy.
- [ ] Establish one query-key and invalidation owner per operation.
- [ ] Specify cross-feature reuse and shared rendering boundaries.
- [ ] Resolve brand catalog, CSS and package deletion dependencies.

### Harness and distribution

- [ ] Define the assertion-level transfer ledger and its completion rules.
- [ ] Preserve real 51-credential pagination and the other identified mixed outcomes.
- [ ] Specify one shared Vitest launcher and fail unknown, skipped-only or empty selections.
- [ ] Require genuine browser navigation for retained interactive journeys.
- [ ] Define embedded-console validation before installer activation and publication.
- [ ] Define supplied-image selection and test-only provider forwarding.
- [ ] Specify CI selection for generated drift, SPA changes and real browser coverage.
- [ ] Resolve generation freshness, clean development startup and public-origin consistency.

**Final assessment:** The proposed single SPA, Rust-owned contracts and embedded production host are the right architecture. Approve the sequencing amendment and close READINESS-2 through READINESS-13 in the packet before authorizing execution. TASK-003's independent PASS remains the execution prerequisite; its named output is sufficient for this readiness review.