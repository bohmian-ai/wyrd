# Change Packet: Migrate Wyrd Docs Site (`docs/`) to Fumadocs (React Router v7)

**Status:** Draft plan — independent change packet (scheduled after `wyrd-ui` Phase 5 cutover, or runnable in its own worktree).
**Location:** `docs/`
**Goal:** Eliminate Svelte from `docs/` so the entire Wyrd repository uses a single frontend framework (**React 19 + React Router v7 + Vite + Tailwind v4 + Shiki**), preserving 100% of existing docs content, URLs, Wyrd brand styling, and `docs:check` gates while adopting **Fumadocs** best practices for **SEO** and **GEO (Generative Engine Optimization)**.

---

## 1. Non-Negotiable Requirements

1. **Zero Content or URL Loss**
   - All **52** Markdown/MDX pages under `docs/src/content/docs/` migrate intact with identical route slugs under `BASE = '/wyrd'` and `ORIGIN = 'https://docs.bohmian.ai'` (from `docs/site.js`).
   - All existing `docs/AGENTS.md` writing rules and page shapes (`Landing`, `Guide`, `Concept`, `Reference`) remain unchanged.
   - `<CodeFromFile file="examples/...">` journey-tested snippet embedding continues to resolve directly from repository files at build time (zero hand-copied snippets).
2. **Exact Wyrd Brand Styling Preserved**
   - `crates/wyrd/wyrd-server/wyrd-ui/brand/palette.json` remains the single WCAG-checked color source of truth, emitting `docs/src/styles/wyrd-tokens.css` via `brand/gen-theme.mjs`.
   - Map Fumadocs UI Tailwind v4 CSS variables (`--color-fd-background`, `--color-fd-foreground`, `--color-fd-card`, `--color-fd-muted`, `--color-fd-border`, `--color-fd-primary`, `--color-fd-accent`, `--font-sans`, `--font-mono`) directly to `wyrd-tokens.css` in both Light and Dark modes.
   - Keep sharp `2px` geometry (`--r: 2px`), `Inter` + `JetBrains Mono`, and Shiki paired light/dark code highlighting.
3. **Zero Svelte Remaining in `docs/`**
   - Remove `@sveltejs/adapter-static`, `@sveltejs/kit`, `@sveltejs/vite-plugin-svelte`, `mdsvex`, `svelte`, `svelte-check`, `svelte.config.js`, and all 29 `.svelte` files.
   - Replace `docs:svelte:check` in `mise.toml` with TypeScript / React Router typecheck (`react-router typegen && tsc --noEmit`).
4. **All Existing Docs Verification Gates Preserved**
   - `docs:generate` (`scripts/generate_api_docs.py` + `scripts/generate_llms_txt.py`)
   - `docs:test` (`WYRD_CONTRACTS` contract + navigation/content/index Vitest suite)
   - `docs:check:commands` (`scripts/check_commands.py`)
   - `docs:linkcheck` (`scripts/check_links.py`)
   - `docs:a11y` (`scripts/check_a11y.py` — landmarks, heading order, WCAG AA contrast, keyboard controls over prerendered static build)
   - `docs:build` (static GitHub Pages output under `/wyrd`)

---

## 2. Target Architecture (Fumadocs + React Router v7 Static Prerender)

- **Framework:** **React Router v7 (Framework Mode)** with `ssr: false` + `prerender` in `react-router.config.ts` (matching `wyrd-ui`'s exact React 19 + Vite + Tailwind v4 toolchain) and `basename: '/wyrd'` (`docs/site.js`).
- **Docs Engine:** **Fumadocs** (`fumadocs-core`, `fumadocs-ui`, `fumadocs-mdx` with `fumadocs-ui/provider/react-router`).
- **Search:** Static client-side search (Fumadocs static Orama index or Pagefind — keep zero server requirement for GitHub Pages).
- **Syntax Highlighting:** Shiki via Fumadocs MDX rehype pipeline with paired light/dark Wyrd-compatible themes.
- **Component Mapping (29 `.svelte` files → Fumadocs built-ins + ~7 React JSX ports):**
  - **Replaced by Fumadocs built-ins (drop custom plumbing):**
    - `Sidebar.svelte`, `Toc.svelte`, `Pagination.svelte`, `Search.svelte`, `PageHead.svelte`, `Layout.svelte`, `CodeBlock.svelte`, `Aside.svelte` → Fumadocs `Callout`, `Steps.svelte` → Fumadocs `Steps`, `Tabs.svelte` / `Tab.svelte` → Fumadocs `Tabs` / `Tab`.
    - Provide thin MDX component aliases (`Aside`, `LangTabs`, `LangTab`, `Steps`, `Tabs`, `Tab`) so existing Markdown/MDX pages require minimal or zero prose edits.
  - **Ported to React 19 JSX (Wyrd-specific visual & contract components):**
    - `CodeFromFile` (build-time remark/MDX transform reading `examples/...` with region support, preserving journey-tested example provenance)
    - `CoverScene.tsx`, `WyrdMark.tsx`, `CardSummary.tsx`, `DataTable.tsx`
    - Diagram components: `WyrdDiagram.tsx`, `WyrdSequence.tsx`, `WyrdTimeline.tsx`, `FinanceFlow.tsx`, `WorkflowStrip.tsx`, and `diagram/{Frame,Markers,NodeShape}.tsx` (preserving text alternatives & a11y contracts).

---

## 3. SEO & GEO (Generative Engine Optimization) Best Practices

### SEO (Search Engines)
1. **Static HTML Prerendering:** Every doc route is prerendered to static HTML (`react-router.config.ts` `prerender`) so crawlers receive complete semantic HTML without executing JS.
2. **Canonical & Social Metadata:** Every page emits:
   - `<title>{page.title} — Wyrd</title>` and unique `<meta name="description" content={page.description}>` (sourced from frontmatter).
   - `<link rel="canonical" href="https://docs.bohmian.ai/wyrd/...">` using `ORIGIN + BASE` from `docs/site.js` (never advertising `localhost` in dev/preview).
   - OpenGraph (`og:title`, `og:description`, `og:type`, `og:url`, `og:site_name`, `og:image`) and Twitter Card (`twitter:card`, `twitter:title`, `twitter:description`).
3. **Crawl Infrastructure:**
   - Generate `sitemap.xml` (with `lastmod` and full `https://docs.bohmian.ai/wyrd/...` URLs) and `robots.txt` referencing the sitemap on every build.
   - Preserve exact existing URL slugs; if any path changes, emit static redirect stubs.
4. **Structured Data (JSON-LD):**
   - `SoftwareApplication` / `WebSite` on the Landing page.
   - `TechArticle` + `BreadcrumbList` JSON-LD on Guide, Concept, and Reference pages.
5. **Accessibility & Core Web Vitals:**
   - Single `<h1>`, strict heading hierarchy, proper `<main>`/`<nav>`/`<aside>` landmarks, skip-to-content link, self-hosted `@fontsource/inter` and `@fontsource/jetbrains-mono`, verified by `docs/scripts/check_a11y.py`.

### GEO (AI / LLM Crawlers & Coding Agents)
1. **`llms.txt` & `llms-full.txt`:**
   - Continue publishing `/wyrd/llms.txt` (curated site index with page titles, one-sentence descriptions, and canonical URLs) and `/wyrd/llms-full.txt` (full concatenated clean Markdown corpus), generated deterministically via `docs:generate` / Fumadocs static build.
2. **Per-Page Raw Markdown Endpoints (Fumadocs GEO Pattern):**
   - Emit a clean static `.md` / `.mdx` counterpart for every prerendered doc page (e.g. `/wyrd/get-started/quickstart.md`) with `<CodeFromFile>` snippets expanded inline so LLMs/agents can fetch exact Markdown with zero HTML boilerplate.
   - Include `<link rel="alternate" type="text/markdown" href="..." />` in `<head>` on every HTML page so agents discover the Markdown version automatically.
3. **Reader-Facing AI Actions (Fumadocs Page Actions):**
   - Add a lightweight **"Copy Markdown"** button (and optional "View raw `.md`" link) in the page header/toolbar using Fumadocs' standard pattern, keeping the UI clean and unobtrusive.
4. **Clean, Self-Contained Semantics:**
   - Ensure every diagram retains its accessible text alternative (`docs/AGENTS.md`) and every code example includes language tags and expected output blocks so retrieval chunks remain self-contained.

---

## 4. Phased Implementation Plan

### Step 1 — Scaffold Fumadocs + React Router v7 Static Build
- Replace SvelteKit config/deps in `docs/package.json` with React 19, React Router v7, `fumadocs-core`, `fumadocs-ui`, `fumadocs-mdx`, `@tailwindcss/vite`, and Shiki.
- Configure `react-router.config.ts` (`ssr: false`, `basename: '/wyrd'`, static `prerender` over all content pages + `sitemap.xml` + per-page `.md` exports).
- Wire `app/root.tsx` with `RootProvider` from `fumadocs-ui/provider/react-router`.

### Step 2 — Port Wyrd Design Tokens & Theme
- Import `wyrd-tokens.css` and map all `--color-fd-*` Fumadocs tokens to Wyrd's light/dark palette (`brand/palette.json`), `2px` radius, and `Inter` / `JetBrains Mono`.
- Verify visual parity in both Light and Dark modes (zero contrast regressions in `check_a11y.py`).

### Step 3 — Port Custom Components & MDX Pipeline
- Implement build-time `<CodeFromFile>` remark/MDX plugin preserving journey-tested example embedding.
- Provide MDX component wrappers for `<Aside>`, `<LangTabs>`/`<LangTab>`, `<Steps>`, `<Tabs>`/`<Tab>`.
- Port Wyrd-specific visual/diagram components (`CoverScene`, `WyrdDiagram`, `WyrdSequence`, `WyrdTimeline`, `FinanceFlow`, `WorkflowStrip`, `WyrdMark`, `CardSummary`, `DataTable`) to React JSX (delegated to **Claude Code: `claude -p --model fable --effort medium --permission-mode acceptEdits`**).

### Step 4 — Migrate Content, SEO & GEO Outputs
- Migrate all 52 `.md`/`.svx` pages to Fumadocs MDX with zero content or URL loss.
- Implement per-page canonical/OG/Twitter/JSON-LD metadata, `sitemap.xml`, `robots.txt`, per-page `.md` outputs + `<link rel="alternate" type="text/markdown">`, `Copy Markdown` page action, and verify `generate_api_docs.py` + `generate_llms_txt.py` integration.

### Step 5 — Verification, Audit & Cleanup
- Update `mise.toml` (`docs:svelte:check` → `docs:typecheck`) and `docs/CONTRIBUTING.md`.
- Run all docs gates:
  - `mise run docs:generate`
  - `mise run docs:test`
  - `mise run docs:check:commands`
  - `mise run docs:linkcheck`
  - `mise run docs:build`
  - `mise run docs:a11y`
- Capture and visually inspect Playwright screenshots (Landing, Guide with `<LangTabs>` + `<CodeFromFile>`, Concept with `<WyrdDiagram>`, Reference page) in **both Light and Dark modes** (`1440×900` + mobile `390×844`, 0 console/page errors).
- Run independent read-only audit with **Codex (`codex exec -m gpt-6.1-sol -s read-only -`)**.
