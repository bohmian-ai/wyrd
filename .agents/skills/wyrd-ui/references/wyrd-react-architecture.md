# Wyrd React Architecture

Stack: React 19 on React Router v7 (framework mode, `ssr: true`), TypeScript, Vite,
Tailwind v4, Radix primitives, Apache ECharts, React Flow (`@xyflow/react`) with dagre,
TanStack Table, Shiki, Zod, and `@fontsource` fonts.

## Server and client split

- The host is a BFF. Route `loader`s and `action`s call the server through the
  `wyrd-ai` SDK via `wyrd-ai-ui/node`, as the signed-in session.
- The browser calls host resource routes for reads and writes. The BFF forwards
  the selected session cookie and trusted public origin to Rust. The host-only
  HttpOnly session cookie contains only an opaque session ID. Rust creates,
  validates, expires, and revokes browser sessions.
  [First-party browser sessions](../../../../architecture/wyrd-security-posture.md#first-party-browser-sessions)
- Tenant comes from the `:tenantKey` route param and the session's memberships, never
  from the request body. A route that cannot prove the tenant refuses the request.
- `wyrd-ai` is SSR-external and `wyrd-ai-ui` is bundled into the server build
  (`vite.config.ts`). Never import `wyrd-ai` into browser code; `contract.ts` imports
  only its types.
- Every route is listed in `app/routes.ts`; there is no file-system routing.

## Sessions and mutations

- `app/server/session.ts` owns the request helpers. `requireTenantSession` resolves the
  session for a page loader and redirects to sign-in without one. `requireApiSession`
  does the same for a resource route and answers the unauthenticated problem instead of
  a redirect. `tenantAction` and `publicAction` run a form action.
- A mutation must carry this public origin. The helpers refuse another origin before
  reading the form or the session.
- The root route's middleware marks every response `private, no-store`; a route does
  not set caching itself.

## Errors

- Errors are problems projected from the Rust `WyrdError` catalog: stable `code`,
  `title`, and `remediation`. Use `wyrdProblem` (`packages/ui`) and
  `app/lib/server/problem.ts` (host); never invent a response envelope or a code.
- `problem.ts` keeps known canonical metadata only and drops arbitrary upstream
  diagnostics.
- A refused loader throws its safe problem under the problem's status, which the root
  `ErrorBoundary` renders. A refused action returns `{ problem }` under its status with
  nothing assumed changed.

## Routes and state

- Shareable view state round-trips through the URL (`cards-host.ts`,
  `observe-host.ts`, `verify-host.ts`), so reload, Back, and shared links restore the
  view.
- Signed-out pages sit outside the `tenant-layout.tsx` layout route in `app/routes.ts`.
- After a mutation, revalidate the narrowest loader: export `shouldRevalidate`, or have
  the action answer what it stored so the page applies it in place.
- Validate form fields with `app/lib/server/form.ts`.

## Production entry

`pnpm build` runs `react-router build`, then `scripts/emit-entry.mjs` writes
`build/index.js`: a Node server that serves `build/client/` and hands every other
request to the React Router request listener. It honors `HOST`, `PORT`, and the public
origin from `ORIGIN`, or from the proxy headers `PROTOCOL_HEADER` and `HOST_HEADER`
name.
