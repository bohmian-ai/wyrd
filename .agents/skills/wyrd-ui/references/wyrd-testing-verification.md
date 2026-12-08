# Wyrd UI Testing and Verification

Run `pnpm` commands from `crates/wyrd/wyrd-server/wyrd-ui`. `check`, `test`, and `build`
build `wyrd-ai-ui` first and need the `wyrd-ai` addon built (`mise run ts:build`).

| Changed | Run |
|---|---|
| Any `.tsx` or `.ts` file | `mise run ui:check` (the CI `ui` job) |
| Fast iteration, addon already built | `pnpm check`, `pnpm test` |
| A single test | `pnpm exec vitest run app/lib/<file>.test.ts -t '<name>'` |
| `brand/palette.json` or `gen-theme.mjs` | `pnpm tokens`, then `mise run codegen:check` |
| `packages/ui/src/lib/schemas.ts` or the Rust error catalog | `pnpm --filter wyrd-ai-ui catalog`, then `mise run codegen:check` |
| Sign-in, sessions, tenant routing, BFF routes | `mise run test:identity:journey:suite` (needs Postgres, Keycloak, Dex) |
| Production BFF journey against Keycloak and Dex | `mise run test:identity:ui` |
| Bundle or production entry | `pnpm build`, then `node build/index.js` |

## Tests

- Unit tests are `app/**/*.test.ts`, run by Vitest in Node (`vitest.config.ts`). They
  cover loaders, actions, request helpers and pure host modules; they do not render
  components.
- `packages/ui/src/**/*.test.{ts,tsx}` run in the same `pnpm test`, in jsdom per file:
  `WyrdView.test.tsx` holds executor replies to pin the view lifecycle, and
  `app/wyrd-view.test.ts` drives the built `dist/wyrd-view.html` through an ext-apps
  `AppBridge`.
- `*.integration.test.ts` run against a real server and are skipped unless
  `WYRD_UI_INTEGRATION=1`; each file's header gives its command.
- Call a route's `loader` or `action` with a real `Request`. Stub `fetch`, or mock
  `browserSessions.read` and `wyrd-ai-ui/node`'s `nodeExecutor`, and assert the REST
  calls and Bifrost reads it makes. A read's statement count is pinned this way.
- A refused action answers `{ init: { status }, data: { problem } }`; a refused loader
  throws a `Response` or that same shape.
- `pnpm test` first smoke-imports the built `wyrd-ai-ui/loaders` and `wyrd-ai-ui/mcp`.
- Node-lifetime behavior is tested in TypeScript. A user-facing capability also needs
  its journey test (see `TESTING.md`).

## Manual visual check

`mise run dev:frontend`, then open the affected route at 1440×900 in both modes. For a
page with an approved mock, compare as `SKILL.md` § Matching an approved mock says.
Confirm:

- no page error and no console error
- text fits, focus is visible, and no layout shifts when counts or labels change
- empty, loading, error, and unauthorized states are reachable
- 1px rules and 2px radius, no elevation, no color-only meaning
- a narrow viewport scrolls dense data instead of clipping it
