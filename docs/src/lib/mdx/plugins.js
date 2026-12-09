// Build-time MDX plugins for the content tree, wired in source.config.ts.
// Node-only: they read repository files and git history while a page compiles.
import { readFileSync } from 'node:fs';
import { parseLines, resolveEmbed } from './code-from-file.js';
import { isDraft } from './pages.js';

/**
 * @typedef {{ type: string, name?: string | null, value?: unknown, lang?: string, meta?: string,
 *   attributes?: { type: string, name?: string, value?: unknown }[], children?: MdNode[],
 *   data?: Record<string, unknown> }} MdNode
 * @typedef {{ path?: string }} MdFile
 */

/**
 * Drafts are reviewed on the dev server only. Everywhere else (production
 * build, tests, type checks) a draft compiles to its frontmatter alone, so
 * neither its prose nor any source it embeds reaches the build output or must
 * exist to build the site. Runs first, before any plugin that reads the body.
 * @returns {(tree: MdNode, file: MdFile) => void}
 */
export function remarkDrafts() {
  return (tree, file) => {
    if (process.env.NODE_ENV === 'development' || !file.path) return;
    if (isDraft(readFileSync(file.path, 'utf8'))) tree.children = [];
  };
}

/**
 * The page heading is the frontmatter `title`, rendered once by the page
 * shell, so a body starts at `##`.
 * @returns {(tree: MdNode, file: MdFile) => void}
 * @throws failing the build, for a `#` heading in a page body
 */
export function remarkBodyHeadings() {
  return (tree, file) => {
    if (tree.children?.some((node) => node.type === 'heading' && /** @type {{ depth?: number }} */ (node).depth === 1)) {
      throw new Error(`${file.path}: start the body at "##"; the page heading comes from the frontmatter title.`);
    }
  };
}

/**
 * The compiler picks a page's format from its extension: `.mdx` compiles as
 * MDX, `.md` as plain Markdown, where a component tag is raw HTML and would
 * publish as literal text. Fail instead, so a page that uses a component is
 * always `.mdx`.
 * @returns {(tree: MdNode, file: MdFile) => void}
 * @throws failing the build, for a component tag in a `.md` page
 */
export function remarkComponentsNeedMdx() {
  /** @param {MdNode} node @param {MdFile} file */
  const visit = (node, file) => {
    const tag = node.type === 'html' && typeof node.value === 'string' ? node.value.match(/^<\/?([A-Z]\w*)/)?.[1] : undefined;
    if (tag) throw new Error(`${file.path}: <${tag}> is a component, which only an .mdx page compiles; rename the page to .mdx.`);
    node.children?.forEach((child) => visit(child, file));
  };
  return visit;
}

/**
 * Replace every `<CodeFromFile file lang [title] [region|range] [highlight] />`
 * with a fenced code node holding that repository source, so an embed is
 * highlighted, titled, and copied exactly like an authored fence.
 * @returns {(tree: MdNode) => void}
 * @throws failing the build, for any embed `resolveEmbed` refuses or an
 *   attribute that is not a literal string
 */
export function remarkCodeFromFile() {
  /** @param {MdNode} node */
  const embed = (node) => {
    /** @type {Record<string, string>} */
    const props = {};
    for (const attr of node.attributes ?? []) {
      if (attr.type !== 'mdxJsxAttribute' || !attr.name || typeof attr.value !== 'string') {
        throw new Error(`CodeFromFile: attributes must be literal strings: <CodeFromFile ${attr.name ?? '{...}'} />`);
      }
      props[attr.name] = attr.value;
    }
    const tag = `<CodeFromFile ${Object.entries(props).map(([k, v]) => `${k}="${v}"`).join(' ')} />`;
    const { code, lang, title, highlight } = resolveEmbed(props, tag);
    return { type: 'code', lang, meta: `title="${title}"${highlight ? ` {${highlight}}` : ''}`, value: code };
  };
  const isEmbed = (/** @type {MdNode} */ node) =>
    (node.type === 'mdxJsxFlowElement' || node.type === 'mdxJsxTextElement') && node.name === 'CodeFromFile';
  /** @param {MdNode} node */
  const visit = (node) => {
    if (!node.children) return;
    node.children = node.children.map((child) => {
      if (isEmbed(child)) return embed(child);
      // A tag alone on its line inside other markup parses as a paragraph
      // holding one inline element; the block replaces the whole paragraph.
      if (child.type === 'paragraph' && child.children?.length === 1 && isEmbed(child.children[0])) {
        return embed(child.children[0]);
      }
      visit(child);
      return child;
    });
  };
  return visit;
}

/**
 * Mark a bold lead-in (`**Declare.** ...`) that opens a paragraph with the
 * `term` class, so the stylesheet can underline it without raw HTML in content.
 * @returns {(tree: HastNode) => void}
 * @typedef {{ tagName?: string, value?: string, properties?: Record<string, unknown>, children?: HastNode[] }} HastNode
 */
export function rehypeLeadIns() {
  /** @param {HastNode} node */
  const visit = (node) => {
    const first = node.children?.[0];
    if (node.tagName === 'p' && first?.tagName === 'strong' && /\.$/.test(first.children?.[0]?.value ?? '')) {
      first.properties = { ...first.properties, className: ['term'] };
    }
    node.children?.forEach(visit);
  };
  return visit;
}

/**
 * Shiki transformer: mark the lines a fence names in its info string
 * (` ```py title="app.py" {2,4-6} `), which is also how a `<CodeFromFile
 * highlight>` arrives. Marked lines carry the `highlighted` class.
 * @type {import('shiki').ShikiTransformer}
 */
export const metaHighlight = {
  name: 'wyrd:meta-highlight',
  line(node, line) {
    const raw = /** @type {{ __raw?: string } | undefined} */ (this.options.meta)?.__raw ?? '';
    if (parseLines(raw.match(/\{([\d,\s-]+)\}/)?.[1]).has(line)) this.addClassToHast(node, 'highlighted');
  }
};
