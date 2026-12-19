# Wyrd console working map

Paths start at `crates/wyrd/wyrd-server/wyrd-ui` unless noted.

- `brand/DESIGN.md`, `brand/palette.json`, `brand/gen-theme.mjs` own visual
  rules, token input and generation. Check all generated consumers.
- `app/` owns pages, URL state, composition and route-local controls.
  Reuse `app/components/ui/primitives.tsx` and the internal components in
  `packages/ui/src/lib`. Keep reusable presentation independent of transport.
- `crates/wyrd-spec` owns wire contracts. `crates/wyrd/wyrd-server` owns
  authentication, static serving, query compilation and product behavior.
  Bifrost serves retained evidence. Postgres serves control metadata.
- Full authored SQL belongs to Workbench and authored dashboard panels.
  Product searches supply structured inputs and optional bounded predicates.
- Use the assigned packet's coverage table to locate the selected studies.
  Keep the host, tests and documentation aligned when retiring a surface.
