# Wyrd Design System — Evidence Thread

The rules every Wyrd documentation and workbench surface obeys. This is the prose source of
truth; it pairs with:

- **`palette.json`** — the one canonical token source (machine-readable).
- **`gen-theme.mjs`** — projects `palette.json` into every consumer: `theme.css` (workbench),
  `docs/src/styles/wyrd-tokens.css` (docs), the `wyrd-ui` skill theme, and every Wyrd mark
  rendering (`logo.svg`, `logo-light.svg`, `app-icon.svg`, `docs/src/assets/wyrd-mark.svg`,
  `docs/public/favicon.svg`).
- **`components.json`** — per-component contracts (machine-readable; consumed by A2UI/agents).
- **`./renders/styleguide.html`** — the rendered visual reference.

Evidence Thread expresses Wyrd's product truth: an exact Declaration is connected to
observed behavior, a versioned Verifier, its Judgment, and the retained Evidence that makes
the result attributable. It is scientific provenance — archival finding aids and laboratory
accession records — not crime-scene, policing, or compliance theater.

There are two consumers and **one** design contract. The docs site is the *read* surface,
optimized for comprehension and task completion. The workbench is the *operate* surface,
optimized for dense inspection, comparison, and action. They share identity, token roles,
geometry, and state language; only density and layout composition differ.

In the workbench there is **one** set of standardized pieces: a piece is "standardized" only
when its contract entry and its real component agree. Contracts marked `status: "spec"` are
designed but not yet built.

---

## Tokens & modes

- Every color and geometry value is a token in `palette.json`. Never hardcode a hex in a
  consumer — use `var(--token)` (or the workbench's Tailwind `bg-*`/`text-*`/`border-*`
  utilities, which resolve per mode). No consumer owns a second palette.
- The one exception is a fixed provider mark: Google's "G" keeps its
  official colours and the GitHub mark follows `currentColor`.
- Regenerate after any token edit: `node brand/gen-theme.mjs` (from
  `crates/wyrd/wyrd-server/wyrd-ui`). `mise run codegen:check` runs the generator tests and
  fails on any projection drift. Never hand-edit a generated file.
- Every token carries a documented `role` and a literal value per mode; the generator
  rejects aliases (`var(--x)` values) and undocumented tokens.
- Light and dark are **two complete renderings of the same system**: same information,
  hierarchy, actions, geometry, and accessibility semantics. Neither is a fallback or an
  inversion.
- Light mode uses a neutral near-white canvas and white panels. Dark mode keeps the blue-black canvas and lighter panels.
  Cobalt action fills, lime signals and status colors stay fixed across modes.
  Links and status labels use separate text shades for contrast.
  Code blocks use a light surface and dark ink in light mode, and the dark panel
  field in dark mode. Light mode deepens the syntax hues toward ink, so every token holds
  4.5:1 on the code field and on an anchored line (`--code-hit`).
  An editor the reader types into, such as the Query SQL editor, is a work surface rather
  than a code block: it sits on `--surface` with `--text` ink in both modes, keywords and
  binds in `--declare`, with syntax-role colors readable against each theme's field.
  Layout, type, geometry, and interaction behavior remain shared.
- The React host toggles `.dark` on the root element. Embedded components use
  `data-mode="light|dark"` and the docs site uses `data-theme="light|dark"`.
  All three read the same palette.

### Semantic roles

| Role | Token | Light | Dark | Meaning |
|---|---|---:|---:|---|
| Canvas | `--bg` | `#f5f6f8` | `#0b0c12` | application/page field |
| Surface | `--surface` | `#ffffff` | `#12141c` | primary panel and chrome |
| Surface secondary | `--surface-2` | `#eef0f4` | `#1a1d28` | subordinate regions, neutral controls |
| Surface hover | `--surface-hover` | `#e9ecf2` | `#1f2230` | neutral interaction feedback |
| Ink | `--text` | `#1d1830` Ink | `#edf0f7` | primary text, strongest rule |
| Muted ink | `--muted` | `#5e5769` | `#8f92a5` | supporting text, metadata |
| Rule | `--border` | `#d9dde5` | `#2b3044` | structural dividers, control borders |
| Rule soft | `--border-soft` | `#e8ebf0` | `#212536` | row and subordinate dividers |
| Declare | `--declare` | `#2f5fc8` Blue | `#7c9cf0` | Declaration, links, selection, focus |
| Primary fill | `--declare-fill` | `#2f5fc8` Blue | `#2f5fc8` Blue | the primary action's fill |
| Declare soft | `--declare-soft` | `#e4e7f3` | `#1a2040` | selected/contextual declaration field |
| On declare | `--declare-ink` | `#ffffff` | `#ffffff` | label on a `--declare-fill` |
| Observe | `--observe` | `#b4d335` Lime | `#b4d335` Lime | observed facts, Observation identity |
| Observe soft | `--observe-soft` | `#eef0cf` | `#394523` | selected/contextual observation field |
| Observe text | `--observe-text` | `#4a6b00` | `#b4d335` Lime | observation word or badge label |
| Retained Evidence | `--evidence` | `#b4d335` Lime | `#b4d335` Lime | retained-evidence signal, mark spine |
| On evidence | `--evidence-ink` | `#1d1830` Ink | `#1d1830` Ink | label/outline on an `--evidence` fill |
| Success | `--ok` | `#3dbe5a` | `#3dbe5a` | success fill, border, glyph |
| Warning | `--warn` | `#f08a24` Orange | `#f08a24` Orange | caution fill, border, glyph |
| Failure | `--danger` | `#e0402f` Red | `#e0402f` Red | failure fill, border, glyph |
| Failure soft | `--danger-soft` | `#fbe9ea` | `#2b1a22` | failure context field |
| Success soft | `--ok-soft` | `#e9f9ed` | `#152b1d` | success badge or field |
| Warning soft | `--warn-soft` | `#fef5e7` | `#2e2313` | warning badge or field |
| Success text | `--ok-text` | `#1f6b35` | `#3dbe5a` | success word |
| Warning text | `--warn-text` | `#9a4d06` | `#f08a24` | warning word |
| Failure text | `--danger-text` | `#b3291b` | `#f0675a` | failure word |
| Code surface | `--code-bg` | `#ffffff` | `#12141c` | code and terminal blocks |
| Code ink | `--code-text` | `#1d1830` | `#edf0f7` | default code text |
| Code comment | `--code-muted` | `#5e5769` | `#8f92a5` | code comments, punctuation and line numbers |
| Code keyword | `--code-keyword` | `#2f5fc8` | `#7c9cf0` | keywords and storage |
| Code string | `--code-string` | `#5c6f21` | `#b4d335` | strings and literal values |
| Code number | `--code-number` | `#a84b06` | `#f08a24` | numbers, constants, function names |
| Anchored line | `--code-hit` | `#e4e7f3` | `#21253c` | the lines a finding names, with a `--declare` edge |
| Critical | `--sev-critical` | `#b91c1c` | `#f87171` | critical finding badge |
| High | `--sev-high` | `#c2410c` | `#fb923c` | high finding badge |
| Medium | `--sev-medium` | `#a16207` | `#f2c230` Yellow | medium finding badge |
| Low | `--sev-low` | `#475569` | `#94a3b8` | low finding badge |
| Navigation surface | `--nav-surface` | `#eef0f4` | `#0e1017` | the primary navigation rail |
| Selected/filter border | `--selected-border` | `#2f5fc8` | `#3a4170` | applied WHERE, pressed segment, open filter control, zoom badge |
| Log info fill | `--level-info` | `#2f5fc8` | `#3a4170` | info segment of a severity timeline; warn and error use `--warn` and `--danger` |
| Series 3 | `--series-3` | `#7a55c7` Violet | `#7a55c7` Violet | third chart/waterfall series, with a dash, marker or label |
| Series 4 | `--series-4` | `#56399a` Robe | `#a58be6` | fourth chart/waterfall series, with a dash, marker or label |
| Series 5 | `--series-5` | `#8fae2a` | `#8fae2a` | fifth chart/waterfall series, with a dash, marker or label |
| Strong weight | `--weight-strong` | `700` | `600` | headings, labels, emphasis; lighter in dark, where light ink renders heavier |

### Color semantics

- **Blue (`--declare`)** is Declaration: links, selection, focus. The one strong action on a
  surface fills with `--declare-fill`, the same Blue in both modes, labelled white; dark mode
  lifts `--declare` so links stay readable on dark panels.
- **Lime (`--observe`)** is observed fact and Observation identity. It is the same lime in
  both modes and is never text on a light field: render it as a fill carrying
  `--evidence-ink`, a chart line, or a two-pixel underline beneath ordinary ink.
- **Lime (`--evidence`)** marks retained Evidence, the Wyrd mark's center spine,
  and direct interaction feedback that signifies evidence capture or retention (for example
  a "copied" or "retained" confirmation). `--observe` shares this hue in both modes, so
  observation and evidence must always be distinguished by labels and context. Lime is never
  a general accent, secondary action, hover, or wash. It is a fill carrying `--evidence-ink`;
  it is never text on a light surface. As a line it is 1px.
- **Red, Orange, and success green** keep failure, warning, and success meaning and are the
  same hue in both modes, as fills, borders, and glyphs. A status word uses `--danger-text`,
  `--warn-text`, or `--ok-text`, readable shades of the same hues, and always carries a glyph
  or word. Orange and Red are not palette accents.
- **Violet (`--series-3`)** is the visualization hue after Blue and Lime.
- No accent becomes a decorative page wash. The canvas stays neutral near-white or blue-black:
  no full-screen blue, lime, gradient, or neon background.

---

## Type

Three faces, shipped with each application that uses them (`@fontsource/dm-sans`,
`@fontsource/jetbrains-mono`, `@fontsource/caprasimo`). Production never requests a
third-party font service.

| Token | Face | Job |
|---|---|---|
| `--font-sans` | DM Sans | interface, navigation, headings, documentation reading |
| `--font-mono` | JetBrains Mono | code, commands, identifiers, timestamps, measurements, compact metadata |
| `--font-wordmark` | Caprasimo | the "Wyrd" wordmark beside the mark, nothing else |

JetBrains Mono is limited to genuinely machine-shaped values. Prose, labels, and headings are
never set in mono for flavor. Strong text uses `--weight-strong` (700 light, 600 dark), never a
literal bold weight.

---

## The Wyrd mark

The mark is the exact geometry of the README mark — two wings and a center spine on a
100×100 grid. `gen-theme.mjs` owns that geometry and renders it in palette colors:

- wings `--declare`, spine `--evidence`, outline `--text` (light) / `--bg` (dark);
- `logo-light.svg` for light surfaces, `logo.svg` for dark surfaces;
- `app-icon.svg`, `docs/src/assets/wyrd-mark.svg`, and `docs/public/favicon.svg` follow the
  viewer's color scheme, for places the page cannot pass a mode (favicons, the README).

Recolor, never redraw. A parent-company mark or an evidence-thread diagram never stands in
for the Wyrd mark in product chrome or favicons. Prose always uses the proper name **Wyrd**;
chrome reads **mark → `Wyrd`**.

---

## Geometry

Flat and ruled. The grammar is the same in both modes and at every width.

- **Radius:** 2px (`--r`). True circles only for dots and avatars.
- **Rules:** 1px solid. `--border` for structure and control borders, `--border-soft` for
  rows and subordinate dividers, `--text` for the page's single attention surface.
- **No decorative elevation.** No hard-offset shadows, glassmorphism, glow, scanlines, CRT
  effects, pixel treatments, faux terminal chrome, or AI gradients. State is carried by
  fill and rule, never by lifting or sinking a control.
- Functional overlays (a drawer, a dialog) may use a restrained scrim —
  `color-mix(in srgb, var(--bg) 72%, transparent)` — to preserve context.

### Rules are structure

`--border` is 2.0–2.4:1 against `--surface`/`--bg`: calm enough for long sessions, too quiet
to be the only thing identifying a control. So a control is never identified by its rule
alone: it also carries a visible label, a fill (`--surface-2`), or text, and focus draws a
2px `--declare` ring (≥4.5:1). The `pairs` contract records rules at `min: 2.0` with this
reason rather than hiding the exception.

---

## Never colour alone

Status hues can collapse under colour-vision deficiency, so **every meaning carries a second,
non-chromatic channel**:

- **Status carries a glyph and a word.** `StatusPill` renders `✓` / `!` / `✕` / `●` before its
  label; `EmptyState` writes the state out.
- **Thresholds carry a tick.** A threshold is a labeled dashed rule plus a positional tick.
- **Chart series carry a dash and marker.** Series use `--declare`, `--observe`, `--series-3`,
  `--series-4`, `--series-5` in that order with distinct dash patterns and markers, mirrored in
  the legend. A host that names a semantic series maps it explicitly: duration p95 is
  `--observe`, p50 is `--declare`; log severity is `--level-info`, `--warn`, `--danger`. Fills
  are drawn at full strength, never blended by opacity. Waterfall bars take the same series
  order by recorded service, with errors in `--danger` plus a `✕` glyph and a legend naming
  each service.
- **Evidence connectors are real.** A thread between Declaration, Observation, Verifier,
  Judgment, and Evidence is drawn only when the interface shows a real causal path from
  server data — never as decoration, serial numbers, or custody marks.

### The contrast contract

`palette.json` carries a `pairs` block declaring every foreground/background pairing the
applications render, with the WCAG floor for its role (4.5 text, 3.0 non-text, 7.0 where we
hold AAA). `gen-theme.mjs` asserts all of them **in both modes** and fails the token gate on
a violation. Do not lower a `min` to make a failure pass. Fix the value, or correct the pair
if the role genuinely changed.

---

## Workbench composition

The workbench is effective through hierarchy, not decoration. Every page answers one
current question through one dominant work region. Supporting context stays subordinate;
selected detail appears only after selection. Empty space is preferable to filler panels.

- Use progressive disclosure instead of showing every state, explanation, and technical
  detail simultaneously. Complexity is earned by the user's action: opening a record,
  expanding a Claim, selecting a task, or requesting provenance.
- State a decision once at the highest useful level. Do not repeat the same conclusion in a
  banner, rail, summary card, and row badge.
- Lead with human-readable names and explanations. IDs, hashes, implementation nouns, and
  provider payload details are secondary metadata or drilldowns.
- Shared shell and controls repeat. Page composition follows the work being performed.
- Add only controls backed by the current workflow.

The authenticated desktop shell: a full-height sidebar owns the mark and `Wyrd` wordmark,
the destinations, Settings, and the identity menu (tenant switch, Account, theme, Sign out).
The sidebar exposes Home and Cards, then Observe, Verify, and Query; deferred work is not
listed. The approved verification mock adds a topbar for breadcrumbs and the theme control
(`Topbar`, `status: "spec"`). Contextual
navigation stays inside the active workspace. Use a drawer when the selected record needs
substantial inspection; it preserves page context under a restrained scrim.

---

## Layout & responsiveness

Both surfaces are laptop/monitor-first and degrade gracefully to a narrow viewport without
clipping, hidden content, or a separate mobile product.

- **Components are container-robust, not viewport-coupled.** Prefer `flex-wrap`,
  `min-width: 0`, `overflow-x: auto` on dense tabular content, and container queries
  (`container-type: inline-size`). Reserve viewport `@media` for page-level layout.
- **Dense data scrolls, it doesn't crush.** Tables, trace waterfalls, and code keep their
  widths inside a focusable, labeled horizontal scroll region.
- **Navigation stays reachable** and primary actions keep touch-sized targets on narrow
  screens.
- **Geometry is invariant across sizes.** Only layout flow changes.

---

## Data vs. presentation

The server owns **meaning**; the UI owns **presentation**. Wyrd is agent-first and
headless, so the API serves the CLI, MCP, other-language clients, and the A2UI renderer,
not just these surfaces.

- **The server owns, and the UI must not re-derive:** canonical values, units, rounding
  that changes truth, derived status (`pass`, `drifted`), judgments, lineage, thresholds and
  policy, sorting, pagination, aggregation.
- **The UI owns:** display formatting (`1400` → `"1.4k"`), bar widths, relative time,
  truncation, and verdict→token mapping.

The server sends `value: 0.79, threshold: 0.8, pass: false`; the UI decides the value
renders as a failure. Typed-domain components take raw semantic values and humanize them
via `packages/ui/src/lib/format.ts`.

---

## Workbench stack

The workbench is one React application: React 19 on React Router v7 (framework mode, server
rendered), styled with Tailwind v4 utilities that read these tokens (`bg-[var(--surface)]`,
`border-[var(--border)]`).

- **Primitives:** Radix UI (Dialog, Popover, Select, Tabs) wrapped once in
  `app/components/ui/primitives.tsx`. Pages compose those wrappers; they do not restyle Radix.
- **Charts:** Apache ECharts, themed from the tokens (`app/lib/chartTheme.ts`).
- **Graphs:** React Flow (`@xyflow/react`) laid out with dagre, for drawings of real
  server-declared structure only.
- **Tables:** TanStack Table. **Code:** Shiki. **Markdown:** `react-markdown` with GFM.
- **Two packages:** `packages/ui` (`wyrd-ai-ui`) holds the publishable React components,
  view documents, loaders and executors another host renders; `app/` is the host: routes,
  loaders, actions, sessions and page composition.

## Building a new component

1. Add its contract to `components.json` with `status: "spec"` (props, tokens, altitude,
   rules).
2. Build it as a React component in `packages/ui/src/lib/components/` against the tokens (no
   hardcoded hex; 1px rules; 2px radius; no elevation) and export it from `index.ts`.
3. Flip its contract `status` to `built`, set `catalog` to whether `catalog.json` lists it,
   and write a test. `brand/gen-theme.test.mjs` fails when the contracts, the exports, and
   the catalog disagree.

---

## What this system retired

Recorded so nobody re-adds it by accident: the parent-company mark and wordmark in Wyrd
chrome; lime secondary actions; the client/server/control plane color roles; the five-pixel radius, 2–3px borders, and
hard-offset shadow dial with its lift/sink motion; Archivo, Space Grotesk, Familjen Grotesk,
Fragment Mono, Fraunces, and the arcade/pixel faces; runtime Google Fonts imports; and the
SvelteKit host with its Svelte component package.

### Finding severity

A code review finding's severity has its own `--sev-*` tokens, independent of the status
and verdict tokens: severity describes a finding and is never a verdict. Every severity
badge has the same shape (2px outline, `--surface` fill, same weight) and carries its
glyph and word: critical ■, high ▲, medium ◆, low ○. The hue colours word, glyph and
outline; the `--surface` fill keeps each label at 4.5:1 in both modes on every row,
open summary and hover field.
