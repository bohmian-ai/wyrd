// The one syntax-highlighting owner for every code block in the preview. Shiki's grammars come from the docs site's
// installed copy (build.mjs); only the languages below are bundled, with the JavaScript regex engine (no WASM, no
// fetch). Tokens carry a role class that app.css maps onto the Wyrd code tokens; the text itself is never HTML.
import { createHighlighterCoreSync, createCssVariablesTheme } from 'shiki/core';
import { createJavaScriptRegexEngine } from 'shiki/engine/javascript';
import python from 'shiki/langs/python.mjs';
import typescript from 'shiki/langs/typescript.mjs';
import tsx from 'shiki/langs/tsx.mjs';
import rust from 'shiki/langs/rust.mjs';
import sql from 'shiki/langs/sql.mjs';
import json from 'shiki/langs/json.mjs';
import yaml from 'shiki/langs/yaml.mjs';
import toml from 'shiki/langs/toml.mjs';
import markdown from 'shiki/langs/markdown.mjs';

/** Display name per supported language id; `text` is the plain fallback and is never tokenized. */
export const LANG_NAME = {
  python: 'Python', typescript: 'TypeScript', tsx: 'TSX', javascript: 'JavaScript', jsx: 'JSX', rust: 'Rust', sql: 'SQL',
  json: 'JSON', yaml: 'YAML', toml: 'TOML', markdown: 'Markdown', text: 'Plain text',
};
// JavaScript and JSX are tokenized with the TypeScript and TSX grammars (their supersets), saving two large grammars.
const GRAMMAR = { javascript: 'typescript', jsx: 'tsx' };
const ALIAS = {
  py: 'python', ts: 'typescript', mts: 'typescript', cts: 'typescript', js: 'javascript', mjs: 'javascript',
  cjs: 'javascript', rs: 'rust', yml: 'yaml', md: 'markdown', txt: 'text',
};
const THEME = 'wyrd';
let highlighter = null;

/** A supported language id from a file extension or a fence/info word, else `text`. Never guesses from content. */
export function langFor(word) {
  const w = (word ?? '').toLowerCase();
  const id = ALIAS[w] ?? w;
  return id in LANG_NAME ? id : 'text';
}
/** The language of a source path, from its extension only (`webhooks/retry.py` → python, `Makefile` → text). */
export const langOfPath = (path) => langFor(/\.([a-z0-9]+)$/i.exec(path ?? '')?.[1]);

const plain = (code) => code.split('\n').map((text) => [{ text, role: '' }]);

/**
 * `code` split into lines of `{ text, role }` tokens. The joined token text of each line is exactly that line of
 * `code`; if a grammar fails or would change the text, the block falls back to plain lines so evidence stays readable.
 */
export function tokenize(code, lang) {
  if (lang === 'text' || !(lang in LANG_NAME)) return plain(code);
  try {
    highlighter ??= createHighlighterCoreSync({
      themes: [createCssVariablesTheme({ name: THEME, variablePrefix: '--hl-', fontStyle: false })],
      langs: [python, typescript, tsx, rust, sql, json, yaml, toml, markdown],
      engine: createJavaScriptRegexEngine(),
    });
    const src = code.split('\n');
    const lines = highlighter.codeToTokensBase(code, { lang: GRAMMAR[lang] ?? lang, theme: THEME }).map((line) =>
      line.map((t) => ({ text: t.content, role: /--hl-token-([a-z]+)/.exec(t.color ?? '')?.[1] ?? '' })));
    if (lines.length !== src.length || lines.some((l, k) => l.map((t) => t.text).join('') !== src[k])) return plain(code);
    return lines;
  } catch (err) {
    console.warn('highlight fell back to plain text', lang, err);
    return plain(code);
  }
}

/**
 * Highlights fenced code that micromark rendered (`<pre><code class="language-x">`) in place, building token spans
 * with textContent only. A fence without a supported language stays as micromark left it.
 */
export function highlightFences(root) {
  for (const code of root.querySelectorAll('pre > code[class*="language-"]')) {
    const lang = langFor(/language-(\S+)/.exec(code.className)[1]);
    if (lang === 'text') continue;
    const lines = tokenize(code.textContent, lang);
    code.replaceChildren(...lines.flatMap((line, k) => [
      ...line.map((t) => { const s = document.createElement('span'); if (t.role) s.className = `t-${t.role}`; s.textContent = t.text; return s; }),
      ...(k < lines.length - 1 ? [document.createTextNode('\n')] : []),
    ]));
    code.parentElement.dataset.lang = lang;
  }
}
