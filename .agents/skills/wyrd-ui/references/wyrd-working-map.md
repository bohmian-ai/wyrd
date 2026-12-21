# Wyrd console working map

Paths start at `crates/wyrd/wyrd-server/wyrd-ui` unless noted.

- `brand/DESIGN.md`, `brand/palette.json`, `brand/gen-theme.mjs` own visual
  rules, token input and generation. Check all generated consumers.
- `spa/` owns the single Rust-embedded TanStack Router + TanStack Query SPA:
  - `spa/generated/contracts.ts` is generated from `wyrd-spec` via
    `mise run codegen:regen` (never hand-edited).
  - `spa/lib/http.ts` is the sole same-origin `fetch` and JSON wire owner.
  - `spa/lib/problems.ts` owns RFC 9457 server problems and local failures.
  - `spa/lib/queries.ts` owns query keys, fetch options, and invalidations.
  - `spa/components/ui/core.tsx` and `spa/components/` hold internal reusable
    presentation components; keep them independent of transport.
- `tests/` holds the real-server Chromium journeys (`account`, `onboarding`,
  `production-auth`), `tests/support/`, and TypeScript Compiler API boundary
  checks (`tests/boundaries.test.ts`).
- `crates/wyrd-spec` owns wire contracts. `crates/wyrd/wyrd-server` owns
  authentication, static serving, query compilation and product behavior.
  Bifrost serves retained evidence. Postgres serves control metadata.
- Full authored SQL belongs to Workbench and authored dashboard panels.
  Product searches supply structured inputs and optional bounded predicates.
- Use the assigned packet's coverage table to locate the selected studies.
  Keep the host, tests and documentation aligned when retiring a surface.
