# Wyrd UI Working Map

Paths are relative to `crates/wyrd/wyrd-server/wyrd-ui`.

## Brand (`brand/`)

- `DESIGN.md`: doctrine. `palette.json`: canonical tokens. `components.json`: component
  contracts. `gen-theme.mjs`: emits every token projection and the mark SVGs.
- `renders/styleguide.html`: the rendered visual reference. `renders/product/`: older
  route sheets whose visual treatment is superseded (see its README).

A change's approved page mock lives in `changes/active/<slug>/design/mock/`.

## Component package (`packages/ui/src/lib`, published as `wyrd-ai-ui`)

- `components/*.tsx`: every reusable React component, each with its `.css` beside it,
  exported from `index.ts`.
- `schemas.ts`: Zod input schemas, the view-document schema, and the layout schema.
  `scripts/catalog.ts` derives `catalog.json` (and `problems.json` from the Rust error
  catalog) from them.
- `contract.ts`: the read contract (`Executor`, `Problem`, `wyrdProblem`) shared by
  loaders, executors, and components. Domain types come from `wyrd-ai` wire types.
- `loaders.ts`: portable loaders. They plan reads, run them through an executor, and
  shape the props. No Node, browser, or credential.
- `node.ts`: server-only executor over the `wyrd-ai` SDK. `mcp.ts`: the MCP App
  executor over `App.callServerTool`.
- `view.ts` and `WyrdView.tsx`: render a view document; `mountView` serves hosts that
  do not render React themselves.
- `format.ts`: display formatting. `theme.css`: generated tokens.
- `src/app/main.ts`: the standalone single-file MCP App bundle (`wyrd-view.html`).

`examples/ui-app` is a second consumer of the package; keep its contract working.

## Host app (`app/`)

- `root.tsx`: the document, the private-cache middleware, and the error boundary.
  `routes.ts`: every route. `app.css`: Tailwind and the host's token layer.
- `routes/*.tsx`: one module per route, flat. `tenant-*` are the `t/:tenantKey/…`
  pages and their resource routes, `platform-*` the platform admin console, and
  `signup*`, `workspaces*`, `tenant-login`, `tenant-signup`, `tenant-reset` the
  signed-out pages.
- `server/`: request helpers that depend on React Router. `session.ts` (session
  lookup, origin check, form actions), `cookies.ts`, and per-area reads.
- `lib/server/`: server-only code with no router dependency. `auth/` (sessions),
  `upstream.ts` (the internal server origin), `problem.ts` (safe problem projection),
  `http.ts`, `form.ts`, `routing/`, `development.ts` (local sign-in, unavailable in
  production builds).
- `lib/cards-host.ts`, `lib/observe-host.ts`, `lib/verify-host.ts` and their siblings:
  URL state for each page. `lib/chartTheme.ts`: the mode and the ECharts theme.
- `components/ui/primitives.tsx`: the Radix-backed primitives every page composes.
  `components/<area>/`: components one area's pages share.
- `scripts/emit-entry.mjs`: writes the production entry `build/index.js`.

## Where a change goes

- A reusable visual or data component another host renders goes in the package.
- A component used only by the host stays in `app/components/`, beside its area.
- Code that must hold a credential or reach the backend goes in `app/lib/server/`,
  `app/server/`, or a route's `loader`/`action`.
- A type stays with its feature until a second feature needs it. Wire types come from
  `wyrd-ai`; never redeclare them.
