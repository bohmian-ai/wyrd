---
name: wyrd-ui
description: "Use this repo-level skill when building, editing, debugging, styling, or extending the Wyrd UI in `crates/wyrd/wyrd-server/wyrd-ui`: the React Router v7 host app, its routes, loaders and actions, the `wyrd-ai-ui` React component package, Tailwind v4 styling, Radix primitives, ECharts and React Flow views, theme tokens, view documents, loaders and executors, and any request mentioning Wyrd UI, Evidence Thread, dark mode, or Wyrd frontend patterns. This skill holds styling conventions; an approved change mock decides how that change's pages look, and the server owns product behavior."
---

# Wyrd UI

Use this skill before touching anything under `crates/wyrd/wyrd-server/wyrd-ui/`. The
Wyrd UI is one React application: React 19 on React Router v7 (framework mode, server
rendered), Tailwind v4, Radix primitives, Apache ECharts, and React Flow.

When sources disagree, follow the first that applies:

1. the user's instructions;
2. for a page or component a change packet builds, that change's approved mock in
   `changes/active/<slug>/design/mock/`;
3. `brand/DESIGN.md`;
4. current code, then this skill.

Use with `$wyrd-implement` when working a task; its scope rules apply here too.

## Matching an approved mock

The mock's source (`design/mock/src/`) is the specification for look and wording.
Before building, read the mock's source for the page, not only its screenshots.
Before claiming a match:

- compare against the source for colours, labels, legends, controls, column
  order, empty and error states, and how each control behaves;
- capture the mock with its `selfcheck.mjs --shots` and the production page at the
  same widths, in light and dark, and look at them side by side;
- list every remaining difference in the task's evidence and get the user's ruling
  on each one.

Do not replace a mock element with an existing component's different look, and do
not add a control the mock lacks, without the user's approval. A mock element that
another task owns, or no task names, is out of scope: report it, do not build it.

## Product boundary

The Rust server owns durable behavior; the UI is one client among MCP, CLI, HTTP, and
the SDKs. Never add a workflow only the UI can perform, and never re-derive
server-owned meaning: status, judgments, thresholds, lineage, sorting, pagination,
aggregation. The UI owns presentation only: display formatting (`wyrd-ai-ui`'s
`format.ts`), widths, relative time, truncation, verdict→token mapping. Every path is
tenant-scoped; the browser never holds a credential.

## Two packages

| Path | What it is | Put here |
|---|---|---|
| `packages/ui` (`wyrd-ai-ui`) | Publishable React components, Zod input schemas, `catalog.json`, view documents (`WyrdView`), portable loaders, the Node and MCP App executors, `theme.css` | Reusable components and anything another host (e.g. MCP App) renders |
| `app/` (host app) | React Router BFF: sign-in and sessions, tenant routing, the `t/:tenantKey/…` pages, loaders, actions, resource routes, URL state | Routes, server-only code, page composition, host URL state |

Map and conventions: `references/wyrd-working-map.md`. Server/client split, errors,
and auth: `references/wyrd-react-architecture.md`.

## Styling: Evidence Thread

Authority is `brand/`: read `DESIGN.md` first, then `palette.json` and
`components.json`; `renders/styleguide.html` is the rendered reference.

- **Tokens only.** Tailwind v4 utilities that read the tokens (`bg-[var(--surface)]`,
  `border-[var(--border)]`, `text-[var(--muted)]`). No hex in components, no inline
  styles that bypass tokens.
- **Modes.** Light and dark swap token values, never structure. Check every change in
  both.
- **Semantics.** `--declare` is Declaration, links, selection, focus, and the primary
  action. `--observe` is observed fact. `--evidence` is retained Evidence only, never an
  accent, hover, or secondary action. `--ok`/`--warn`/`--danger` mean state and always
  pair with a glyph or word; chart series carry a dash and marker, not color alone.
- **Geometry.** 1px rules (`--border`, `--border-soft`), 2px radius (`rounded-[2px]`).
  No shadows, glow, gradients, scanlines, or lift/sink motion.
- **Type.** DM Sans (`--font-sans`) for interface and reading; Caprasimo
  (`--font-wordmark`) for the Wyrd wordmark only; JetBrains Mono
  (`--font-mono`) only for machine-shaped values. Fonts ship via `@fontsource`; never
  import a font service.
- **Primitives.** Compose pages, drawers and dialogs from
  `app/components/ui/primitives.tsx` (`Button`, `Badge`, `Drawer`, `Modal`,
  `PageHeader`, `Section`, `Input`, `Select`, `Notice`, `EmptyState`, `Tabs`, `Crumbs`),
  which wrap Radix once. Do not restyle Radix in a page or add a second wrapper.
- **Charts and graphs.** ECharts through `app/components/EChart.tsx`, themed from the
  tokens by `app/lib/chartTheme.ts`. React Flow (`@xyflow/react`) with dagre layout for
  drawings of real server-declared structure. Tables use TanStack Table; code uses
  Shiki; Markdown uses `react-markdown` with GFM.
- **Generated, never hand-edited:** `brand/theme.css`, `packages/ui/src/lib/theme.css`,
  `docs/src/styles/wyrd-tokens.css`, the mark SVGs. Change `palette.json`, run
  `pnpm tokens`. `palette.json`'s `pairs` block is a contrast gate in both modes.

## Adding or changing a component

1. Contract in `brand/components.json` (`status: "spec"`).
2. Component in `packages/ui/src/lib/components/` as a `.tsx` file with its `.css`
   beside it, exported from `index.ts`. Data components render from typed props alone;
   fetching belongs to loaders.
3. If hosts can place it in a view document, add its input schema to
   `packages/ui/src/lib/schemas.ts` and a loader in `loaders.ts`, then run
   `pnpm --filter wyrd-ai-ui catalog` (regenerates `catalog.json` and `problems.json`).
4. Flip the contract to `built`, set `catalog` to match `catalog.json`, and add a test.
   `brand/gen-theme.test.mjs` fails if the contracts, exports, and catalog disagree.

A component only one page uses stays in `app/components/<area>/`.

## Frontend rules

- Dense, scannable, task-oriented. One dominant work region per page; progressive
  disclosure; names before IDs (`DESIGN.md` § Workbench composition).
- Read in route `loader`s and write in route `action`s, as the signed-in session
  (`requireTenantSession`, `tenantAction` in `app/server/session.ts`). Browser-called
  reads go through host resource routes that use the session cookie, never the backend
  directly.
- A read has a budget. Declare `shouldRevalidate` so a drawer, filter or page of one
  table does not rerun its parents, and never read once per row.
- State users share, reload, or go Back to lives in the URL (`cards-host.ts`,
  `observe-host.ts`, `verify-host.ts`). Page through bounded results from the server;
  never fetch all pages to sort or filter in the browser.
- React: derive during render, keep `useEffect` for external side effects, and lift
  state only when several components share it. Strict TypeScript; `unknown` at
  boundaries, then narrow with the Zod schemas.
- Empty, loading, error, unauthorized, and unavailable states are distinct and
  reachable. Errors are stable problems (code, title, remediation), not raw messages.
- Accessibility: semantic elements, keyboard reach, visible focus in both modes, dense
  data in a labeled horizontal scroll region rather than crushed.
- No new dependency unless the user asks.

## Verification

Narrowest first: `references/wyrd-testing-verification.md`. The minimum for any change
under `wyrd-ui/` is `mise run ui:check`, the same lane CI's `ui` job runs. It builds the
`wyrd-ai` addon, then runs `pnpm check` and `pnpm test`. Add `mise run codegen:check`
when touching `palette.json`, `schemas.ts`, or the error catalog. For visual work,
check the affected route at 1440×900 in both modes with no page or console error, and
compare with the approved mock as described above.

## Handoff

Report the visible outcome, the changed route or component, verification status, and
every remaining difference from the approved mock.
