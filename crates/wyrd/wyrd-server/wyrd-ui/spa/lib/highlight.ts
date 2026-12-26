/**
 * The one syntax highlighter every code block shares: a synchronous Shiki
 * core built on first use with a fixed grammar set and the JavaScript regex
 * engine (no WASM, no fetch). The language comes from metadata (a path's
 * extension or a declared format), never from the text. Tokens are returned
 * as plain text with a role, so source never becomes markup.
 */
import { createCssVariablesTheme, createHighlighterCoreSync, type HighlighterCore } from 'shiki/core';
import { createJavaScriptRegexEngine } from 'shiki/engine/javascript';
import json from 'shiki/langs/json.mjs';
import markdown from 'shiki/langs/markdown.mjs';
import python from 'shiki/langs/python.mjs';
import rust from 'shiki/langs/rust.mjs';
import sql from 'shiki/langs/sql.mjs';
import toml from 'shiki/langs/toml.mjs';
import tsx from 'shiki/langs/tsx.mjs';
import typescript from 'shiki/langs/typescript.mjs';
import yaml from 'shiki/langs/yaml.mjs';

/** Display name per supported language; `text` is the plain fallback and is never tokenized. */
export const LANGUAGES = {
  python: 'Python',
  typescript: 'TypeScript',
  tsx: 'TSX',
  javascript: 'JavaScript',
  jsx: 'JSX',
  rust: 'Rust',
  sql: 'SQL',
  json: 'JSON',
  yaml: 'YAML',
  toml: 'TOML',
  markdown: 'Markdown',
  text: 'Plain text'
} as const;
export type Language = keyof typeof LANGUAGES;

/** JavaScript and JSX are tokenized with their TypeScript supersets. */
const GRAMMAR: Partial<Record<Language, string>> = { javascript: 'typescript', jsx: 'tsx' };
const ALIAS: Record<string, Language> = { py: 'python', ts: 'typescript', mts: 'typescript', cts: 'typescript', js: 'javascript', mjs: 'javascript', cjs: 'javascript', rs: 'rust', yml: 'yaml', md: 'markdown', txt: 'text' };
/** The longest text tokenized; a longer block stays plain so one value cannot stall the page. */
const MOST = 65_536;
const THEME = 'wyrd';
const ROLES = createCssVariablesTheme({ name: THEME, variablePrefix: '--hl-', fontStyle: false });
/** JSON braces and brackets, which the stock theme leaves without a role. */
const BRACKETS = {
  scope: ['punctuation.definition.dictionary', 'punctuation.definition.array'],
  settings: { foreground: 'var(--hl-token-punctuation)' }
};

/** One run of a line's text and its syntax role; an empty role is plain. */
export interface Token {
  readonly text: string;
  readonly role: string;
}

/** One gutter entry of a code block: the line's number or mark, and whether it is anchored, removed or added. */
export interface GutterLine {
  readonly no: string | number;
  readonly mark?: 'hit' | 'del' | 'add';
}

let highlighter: HighlighterCore | undefined;

/** A supported language from a file extension or format word, else `text`. */
export function languageOf(word: string | undefined): Language {
  const lower = (word ?? '').toLowerCase();
  const id = ALIAS[lower] ?? lower;
  return id in LANGUAGES ? (id as Language) : 'text';
}

/** The language of a source path from its extension alone (`retry.py` → python, `Makefile` → text). */
export const languageOfPath = (path: string) => languageOf(/\.([a-z0-9]+)$/i.exec(path)?.[1]);

/** Where each quote first occurs in `text`, in order and without overlaps. */
export function quoteRanges(text: string, quotes: readonly string[]): { readonly start: number; readonly end: number }[] {
  const found = quotes
    .filter((quote) => quote !== '')
    .map((quote) => ({ start: text.indexOf(quote), length: quote.length }))
    .filter(({ start }) => start >= 0)
    .sort((a, b) => a.start - b.start);
  const ranges: { start: number; end: number }[] = [];
  let at = 0;
  for (const { start, length } of found) {
    const end = start + length;
    if (end <= at) continue;
    ranges.push({ start: Math.max(start, at), end });
    at = end;
  }
  return ranges;
}

const plain = (code: string): Token[][] => code.split('\n').map((text) => [{ text, role: '' }]);

/**
 * `code` as lines of tokens whose joined text is exactly that line. A grammar
 * failure, a token stream that would change the text, or text past the bound
 * falls back to plain lines, so evidence always stays readable.
 */
export function tokenize(code: string, language: Language): Token[][] {
  if (language === 'text' || code.length > MOST) return plain(code);
  try {
    highlighter ??= createHighlighterCoreSync({
      themes: [{ ...ROLES, tokenColors: [...(ROLES.tokenColors ?? []), BRACKETS] }],
      langs: [python, typescript, tsx, rust, sql, json, yaml, toml, markdown],
      engine: createJavaScriptRegexEngine()
    });
    const source = code.split('\n');
    const lines = highlighter
      .codeToTokensBase(code, { lang: GRAMMAR[language] ?? language, theme: THEME })
      .map((line) => line.map((token) => ({ text: token.content, role: /--hl-token-([a-z]+)/.exec(token.color ?? '')?.[1] ?? '' })));
    return lines.length === source.length && lines.every((line, index) => line.map((token) => token.text).join('') === source[index]) ? lines : plain(code);
  } catch {
    return plain(code);
  }
}
