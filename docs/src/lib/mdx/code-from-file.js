import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import path from 'node:path';

// `<CodeFromFile>` resolution: the one place that turns an embed tag into the
// repository source it names. The site build (the remark plugin in
// ./plugins.js), the plain-Markdown projection (./page-text.js), and the
// README check all resolve through here, so a page, its `.md` twin, and
// llms-full.txt can never show different code. Node-only: embeds resolve at
// build time and no repository source reaches the browser unrendered.

const REPO_ROOT = fileURLToPath(new URL('../../../../', import.meta.url));

/**
 * @typedef {object} Embed
 * @property {string} code the embedded source, without anchor comments
 * @property {string} lang
 * @property {string} title the `title` attribute, else the file name
 * @property {string} [highlight] 1-based lines to mark, counted within `code`
 * @property {string} file absolute path of the embedded file
 */

/**
 * Resolve one embed from its literal attributes. `file` is a repo path under
 * crates/, examples/, fixtures/, python/, or sdks/ (leading `../` or `/` is
 * tolerated). `region` names the lines between mdBook-style `ANCHOR: name`
 * and `ANCHOR_END: name` comments, so an embed follows its code as the file
 * changes; `range` is an inclusive 1-based line span such as `5-10`.
 * `highlight` marks lines, counted within the embedded span, such as `2,4-6`.
 * @param {Record<string, string | undefined>} props
 * @param {string} tag the tag as authored, for error messages
 * @returns {Embed}
 * @throws for a missing `file` or `lang`, a missing file, a missing region,
 *   both `region` and `range`, or a range past the end of the file
 */
export function resolveEmbed(props, tag) {
  const tail = props.file?.match(/(?:crates|examples|fixtures|python|sdks)\/.*$/)?.[0];
  if (!tail || !props.lang) throw new Error(`CodeFromFile: needs a repo "file" and a "lang": ${tag}`);
  const abs = path.join(REPO_ROOT, tail);
  if (path.relative(REPO_ROOT, abs).startsWith('..')) throw new Error(`CodeFromFile: file not found: ${props.file}`);
  let src;
  try {
    src = readFileSync(abs, 'utf8');
  } catch {
    throw new Error(`CodeFromFile: file not found: ${props.file}`);
  }
  if (props.region && props.range) throw new Error(`CodeFromFile: use "region" or "range", not both: ${tag}`);
  const body = props.region ? sliceRegion(src, props.region, tail) : props.range ? sliceRange(src, props.range) : src;
  return {
    code: stripAnchors(body),
    lang: props.lang,
    title: props.title ?? path.basename(tail),
    highlight: props.highlight,
    file: abs
  };
}

/**
 * Replace every `<CodeFromFile file lang [title] [region|range] [highlight] />`
 * tag in `content` with what `render` returns for its resolved source: a
 * Markdown fence for the plain-text agent reference, or the bare body for the
 * README check. Returns the embedded files alongside.
 * @param {string} content
 * @param {(code: string, lang: string, title: string, marked?: string) => string} render
 * @returns {{ code: string, dependencies: string[] }}
 * @throws for any embed `resolveEmbed` refuses, or a non-literal attribute
 */
export function embedCodeFromFile(content, render) {
  /** @type {string[]} */
  const dependencies = [];
  const code = content.replace(/<CodeFromFile\b([^>]*?)\/>/g, (tag, attrs) => {
    if (attrs.includes('{')) throw new Error(`CodeFromFile: attributes must be literal strings: ${tag}`);
    const props = Object.fromEntries([...attrs.matchAll(/(\w+)="([^"]*)"/g)].map((m) => [m[1], m[2]]));
    const embed = resolveEmbed(props, tag);
    dependencies.push(embed.file);
    return render(embed.code, embed.lang, embed.title, embed.highlight);
  });
  return { code, dependencies };
}

/**
 * The 1-based line numbers in a list such as `3,5-7`.
 * @param {string} [spec]
 * @returns {Set<number>}
 */
export function parseLines(spec) {
  const lines = new Set();
  for (const part of (spec ?? '').split(',')) {
    const [a, b] = part.trim().split('-').map((n) => Number.parseInt(n, 10));
    if (!Number.isFinite(a)) continue;
    for (let n = a; n <= (Number.isFinite(b) ? b : a); n++) lines.add(n);
  }
  return lines;
}

/**
 * @param {string} src
 * @param {string} range
 */
function sliceRange(src, range) {
  const [a, b] = range.split('-');
  const start = Number.parseInt(a, 10);
  const end = Number.parseInt(b ?? a, 10);
  if (!Number.isFinite(start) || !Number.isFinite(end) || start < 1 || end < start) {
    throw new Error(`CodeFromFile: invalid range "${range}"`);
  }
  const lines = src.split('\n');
  if (end > lines.length) throw new Error(`CodeFromFile: range "${range}" ends past line ${lines.length}`);
  return lines.slice(start - 1, end).join('\n');
}

const ANCHOR = /\bANCHOR(_END)?:\s*([\w-]+)/;

/**
 * The lines strictly between `ANCHOR: name` and `ANCHOR_END: name`, dedented.
 * @param {string} src
 * @param {string} name
 * @param {string} file
 * @throws when `file` has no such region
 */
export function sliceRegion(src, name, file) {
  const lines = src.split('\n');
  const at = (/** @type {boolean} */ end) => lines.findIndex((l) => {
    const m = l.match(ANCHOR);
    return m !== null && m[2] === name && Boolean(m[1]) === end;
  });
  const start = at(false);
  const end = at(true);
  if (start < 0 || end <= start) throw new Error(`CodeFromFile: region "${name}" not found in ${file}`);
  return dedent(lines.slice(start + 1, end));
}

/**
 * `body` without its `ANCHOR:` and `ANCHOR_END:` lines.
 * @param {string} body
 */
export function stripAnchors(body) {
  return body.split('\n').filter((l) => !ANCHOR.test(l)).join('\n');
}

/**
 * Remove the indentation every non-blank line shares, so a region cut from a
 * function body reads as top-level code.
 * @param {string[]} lines
 */
function dedent(lines) {
  const indents = lines.filter((l) => l.trim()).map((l) => l.length - l.trimStart().length);
  const cut = indents.length ? Math.min(...indents) : 0;
  return lines.map((l) => l.slice(cut)).join('\n');
}
