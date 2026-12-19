# Wyrd console brand

Use the [design system](DESIGN.md) for visual decisions and the approved
page study for composition. Plum identifies links, selection and focus.
Primary actions use citrus with dark ink. Pair status words with glyphs.
Use Inter for the interface, IBM Plex Mono for machine values and Caprasimo
for the wordmark. Keep the Wyrd mark geometry unchanged.

The full doctrine, tokens, and component contracts live in this directory:

- `DESIGN.md` — rules doctrine (read this first)
- `palette.json` — canonical tokens → `node brand/gen-theme.mjs` regenerates every
  projection; `mise run codegen:check` fails on drift
- `components.json` — per-component contracts
- `renders/styleguide.html` — the rendered visual reference (open from `file://` after
  `pnpm install`, which provides the local fonts)
