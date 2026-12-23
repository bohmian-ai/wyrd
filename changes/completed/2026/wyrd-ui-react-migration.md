# Wyrd UI React migration and Fumadocs docsite cutover

| | |
|---|---|
| Change ID | `wyrd-ui-react-migration` |
| Completed | 2026-12-09 |
| Reviewed target | `5c9aaddf4e3da39f2305959aeda4660e7565f7c8` (`thorrester/wyrd-ui-react`), base `060713eadbcbb05b382a2ba303b39ec66d2b2da1` |
| Approved specification | none specific to this change; behavior is governed by the carry-forward specifications below |
| Delivery reference | not supplied |
| Completion authority | **human override**, see "Completion authority" |

## Intent and user value

The Wyrd UI moves from Svelte 5 and SvelteKit to one React stack: React 19 on React Router v7 framework mode (server-rendered BFF), Tailwind v4, Radix primitives, TanStack Table, Apache ECharts and React Flow. The docs site moves to Fumadocs. The migration keeps every supported workflow, public URL, read budget and Rust-owned authorization and session contract. It also gives the investigation, verification and code-review pages a console-grade redesign.

Most durable UI logic was already framework-agnostic TypeScript: the loaders, schemas, contracts, formatting, layout, Observe and execution modules in `packages/ui/src/lib`, and the server BFF modules. Those carried over largely unchanged. The Svelte components, routes and SvelteKit adapters were rebuilt in React. No Rust server contract changed for the migration.

## Shipped externally observable behavior

- **One React application** at `crates/wyrd/wyrd-server/wyrd-ui`. It has a native Web `Request`/`Response` BFF host app for sign-in, sessions, tenant routing, loaders, actions and resource routes. A publishable `wyrd-ai-ui` package holds the components, Zod input schemas, `catalog.json`, `WyrdView`, the portable loaders, the Node and MCP App executors and `theme.css`. `dist/wyrd-view.html` remains the single-file MCP App behind `ui://wyrd/view`. No Svelte source, dependency or compatibility shim remains outside historical change mocks.
- **The same routes and URLs** for tenant sign-in and onboarding, Home, Observe (Traces, Logs, Metrics, RUM, Dashboards), Verify and Execution detail, Repositories and PR code review, Query, Cards, tenant Settings and the Platform console. The Experiment Card detail remains deferred.
- **Sign-in and sessions** as before:
  - Tenant method selection, company SSO, social providers and the API-key recovery route.
  - Rust-directed cookie changes propagate, including clearing a dead credential while a second tenant's session stays live.
  - Each request resolves the selected session once and reads the principal profile once through `/principals/me`. Account keeps its multi-session enumeration.
  - Cookie-authenticated mutations pass the inbound Origin gate before any session or mutation work. Page-form cross-site refusal is React Router's 400. Resource mutations return the stable Wyrd problem.
- **Verify and Observe boards:**
  - Live refresh runs one request at a time. It holds an investigated list, counts distinct arrivals and stops on Pause or on leaving the page.
  - Drag-to-zoom and reset update charts, facets and list as one unit.
  - Server-issued Older and Newer cursors page the list. A population or sort change starts over.
  - Facets follow the URL. An explicit empty choice stays empty.
  - The Traces `Spans / min` rate is computed over the displayed range.
  - Support and facet answers display only when their tenant, population and resolved window match the displayed list. A superseded or other-workspace reply, whether success or refusal, never becomes visible output.
  - Card and PR links from an execution open the exact Card version and the pull-request generation that admitted it.
- **Saved Dashboards** rerun every panel in one abortable batch on a drag. Reset reuses the loaded answer. At narrow widths, panels read in saved visual order. Keyboard move and resize can be cancelled with Escape, and a kept edit saves exactly `x, y, w, h`.
- **The dev-only component gallery** is at `/_gallery` and is absent from the production build.
- **Execution workbench and code review redesign:**
  - A code-review execution opens on `Review (N)`. The left navigator lists files and findings. The finding view puts code first, with an excerpt, suggested change, explanation and feedback. `j`/`k` and Prev/Next update `?finding=`.
  - Other executions open on `Pipeline`: a DAG beside a Step Inspector (Output, Inputs, Artifacts, Declaration), with the first failed node selected.
  - Artifact previews load on click, are cached by id, and are size-guarded.
- **Docs** are published under `/wyrd` from Fumadocs with the same slugs and Markdown twins. Language tabs, repository-sourced snippets and accessible diagrams render in the built HTML.
- **Developer startup.** `dev:frontend` and `dev:full` prepare the shared package after a clean frozen install. The official image serves the React Router entry behind nginx.

## Lasting invariants and constraints

- The Rust server owns durable behavior. The UI owns presentation only and never re-derives status, judgments, sorting, paging or aggregation. Every path is tenant-scoped, and the browser never holds a credential.
- Board support is keyed by tenant, population and resolved bounds, at one owner (`app/lib/board.ts`) used by both board routes. Superseded reads are aborted. Lists are bounded and paged by server cursors and are never fetched whole for client sorting.
- State that a reader shares, reloads or returns to with Back lives in the URL.
- `brand/palette.json` stays the single, contrast-checked token source. The generated theme files are never hand-edited.
- Read budgets in the governing specifications are unchanged. A page or drawer does not rerun its parent's reads.

## Material decisions and rationale

- **React Router v7 framework mode** for the BFF. It is Vite-native and emits the standalone Node server that `wyrd init`, the installer and the image already expect.
- **Radix primitives with local, shadcn-style wrappers** using Wyrd tokens and flat 2px geometry, instead of a themed component library.
- **Apache ECharts** compact tiles matching the previous chart proportions, with canvas rendering and brush zoom. React Flow with dagre layout for server-declared graphs.
- **A sibling React app first, then cutover**, so that phase-0 comparison against the Svelte app ran on live data. The sibling scaffold was removed at cutover.
- **Tiered image proof (maintainer decision).** Identity is proven at the BFF and server tiers, and nginx routing is proven at the image tier. A container identity lane and a clean-commit image ID were not required for remediation. Build-on-target-system and Debian 13 were approved.

## Spec revisions and material deviations

- No change-specific specification was approved. The behavioral authority is carried forward from:
  - [UI main integration](../../inactive/wyrd-ui-main-integration/spec.md) rev 28 (notably REQ-028, REQ-033, REQ-036, REQ-039, REQ-062, AC-001–004, AC-015, AC-022, AC-041)
  - [UI refresh](../../inactive/wyrd-ui-refresh/spec.md) rev 9
  - [verification workflow UI](../../inactive/verification-workflow-ui/spec.md) rev 13
  - [local server bootstrap](../../inactive/local-server-bootstrap/spec.md) rev 8
  - [docsite incremental reset](../../inactive/docsite-incremental-reset/spec.md) rev 9

  The task inputs were the maintainer-approved migration plan and the Step 0B workbench decisions, summarized above. The docs migration plan is [docs-fumadocs-migration](../../inactive/docs-fumadocs-migration/plan.md).
- Board deviations:
  - Logs has no sort control, so its sort is entered through the URL.
  - Neither Logs nor Verify shows a rate; Traces does.
  - Dashboard reset reuses the loaded run rather than re-executing.
  - The Verify pull-request column appears by grouping by pull request.
- The tiered image proof replaces the container identity lane (see above).

## Acceptance-to-evidence closure

The first combined review (`7bbd7380e3`) returned FIX_REQUIRED with findings FIND-REACT-MIGRATION-01 to 17. Three remediation rounds closed them:

| Round | Candidate | Closed |
|---|---|---|
| R1 | `2dc4783ad` | Sign-in and recovery (01), identity journeys (02), session cookie propagation (04), docs component compilation (15), dev launcher (11), gallery (12), view lifecycle and MCP App assertions (14), tiered image proof (16) |
| R2 | `33eaf4dca` | Board scope, URL facets and Live hold (06, 08), cursor paging (09), exact Card/PR links (10), Origin-gated execution resource (03), session/profile read budgets (05), Dashboard layout save (13) |
| R3 | `5c9aaddf4` | Traces rate over the brushed and reset range (07); tenant identity as the only differing scope input across a workspace transition (17) |

Final evidence, with executable source at `821e085e9` identical to the reviewed target:

- `mise run test:board:ui`: `identity_ui_e2e::board_ui_journey` passed 13 of 13. It drives a real Chromium through the emitted production BFF and a recording proxy, against a bound Wyrd server, over two public-HTTP-seeded workspaces.
- `mise run ui:check`: 80 tests passed.
- Workspace formatting and clippy with `-D warnings` passed.
- The R3 remediation review independently re-ran the focused cases and returned PASS.

Disclosed limits:

- Superseded reads are cancelled before a late answer is released, so the proof is absence of stale output rather than delivery after cancellation.
- The browser harness synchronizes on a half-second network-idle wait backed by content assertions.
- Hosted release and image jobs keep their earlier disclosed limits.
- A multi-Card `/v1/cards` declaration returning 500 was observed outside scope and not investigated.

## Completion authority

This record is written under an **explicit human override**. No final integrated `$wyrd-change-review` ran. The last review was the R3 remediation review, which returned PASS for the combined remediation packet and states that it does not substitute for final integrated change review. The packet also had no change-specific approved specification. Completion proceeded on the maintainer's instruction. The integrated review across the whole migration range has not been performed.

## Links

- Design authority: [brand/DESIGN.md](../../../crates/wyrd/wyrd-server/wyrd-ui/brand/DESIGN.md), [Wyrd UI skill](../../../.agents/skills/wyrd-ui/SKILL.md)
- Code owners: [routes](../../../crates/wyrd/wyrd-server/wyrd-ui/app/routes.ts), [board state](../../../crates/wyrd/wyrd-server/wyrd-ui/app/lib/board.ts), [shared layout](../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/layout.ts)
- Tests: [board browser journey](../../../crates/wyrd/wyrd-server/wyrd-ui/app/lib/board.integration.test.ts), [journey seed and runner](../../../crates/wyrd/wyrd-server/tests/integration/identity_ui_e2e.rs)
- Operations: [deployment and release](../../../architecture/operations/deployment-and-release.md)
