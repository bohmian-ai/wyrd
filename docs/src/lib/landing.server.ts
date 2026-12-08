import { codeToHtml, codeToTokens } from 'shiki';
import { sliceRegion, stripAnchors } from './mdx/code-from-file.js';
import { wyrdCode } from './shiki-theme.js';

// The landing page shows slices of the Quickstart's report-release example,
// which the SDK journeys run: the finance API, the Verifier in each language
// and in YAML, the verify call, and its output. The full program lives only on
// the Quickstart. Vite inlines the sources at build time and the page is
// prerendered, so neither the sources nor the highlighter reach the browser.
const sources: Record<string, string> = import.meta.glob('../../../examples/finance-release/*.{py,rs,ts,txt,yaml}', {
  query: '?raw',
  import: 'default',
  eager: true
});

const finance = (file: string) => sources[`../../../examples/finance-release/${file}`];
const region = (file: string, name: string) => stripAnchors(sliceRegion(finance(file), name, `examples/finance-release/${file}`));
const highlight = (code: string, lang: string) => codeToHtml(code, { lang, theme: wyrdCode });

const LANGS = [
  { lang: 'python', ext: 'py', declare: 'finance_service.py', observe: 'finance_release.py' },
  { lang: 'rust', ext: 'rs', declare: 'src/finance_service.rs', observe: 'src/main.rs' },
  { lang: 'typescript', ext: 'ts', declare: 'finance_service.ts', observe: 'finance_release.ts' }
] as const;

type Sample = { lang: 'python' | 'rust' | 'typescript' | 'yaml'; title: string; html: string };

/** What the landing page renders from the finance-release example. */
export type LandingData = {
  /** The finance API handler as highlighted tokens, one array per line. */
  flow: { content: string; color: string }[][];
  declare: Sample[];
  observe: Sample[];
  verify: { title: string; html: string };
};

/**
 * Highlight the landing page's example slices.
 *
 * # Errors
 * Rejects, failing the build, when an example file or a named region is gone.
 */
export async function landingData(): Promise<LandingData> {
  // The finance API's import and handler, with the blank line Python puts between them.
  const api = `${region('api.py', 'import')}\n\n${region('api.py', 'handler')}`;
  const { tokens } = await codeToTokens(api, { lang: 'python', theme: wyrdCode });
  return {
    flow: tokens.map((line) => line.map((t) => ({ content: t.content, color: t.color ?? 'var(--shiki-foreground)' }))),
    declare: [
      ...(await Promise.all(
        LANGS.map(async (l) => ({ lang: l.lang, title: l.declare, html: await highlight(region(`finance_service.${l.ext}`, 'verifier'), l.lang) }))
      )),
      { lang: 'yaml', title: 'release-check.yaml', html: await highlight(region('release-check.yaml', 'verifier'), 'yaml') }
    ],
    observe: await Promise.all(
      LANGS.map(async (l) => ({ lang: l.lang, title: l.observe, html: await highlight(region(`finance_release.${l.ext}`, 'verify'), l.lang) }))
    ),
    verify: { title: 'output', html: await highlight(finance('output.txt'), 'text') }
  };
}
