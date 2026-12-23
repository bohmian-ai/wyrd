import { readFileSync } from 'node:fs';
import { describe, expect, it, vi } from 'vitest';
import { embedCodeFromFile } from './code-from-file.js';
import { metaHighlight, remarkBodyHeadings, remarkCodeFromFile, remarkComponentsNeedMdx } from './plugins.js';

// One example file stands in for an anchored source; every other path reads
// the real repository.
const ANCHORED = [
  'def serve():',
  '    # ANCHOR: ask',
  '    answer = run.invoke(question)',
  '    if answer:',
  '        return answer',
  '    # ANCHOR_END: ask',
  ''
].join('\n');
vi.mock('node:fs', async (real) => {
  const fs = await real<typeof import('node:fs')>();
  const read = ((file: string, ...rest: unknown[]) =>
    String(file).endsWith('examples/anchored.py') ? ANCHORED : (fs.readFileSync as Function)(file, ...rest)) as typeof readFileSync;
  return { ...fs, readFileSync: read };
});

const INDEX = 'sdks/wyrd-sdk-ts/wyrd/src/index.ts';
const body = (code: string) => code;

// Embeds resolve at build time, so a page carries only the sample, never the
// repository source tree.
describe('embedCodeFromFile', () => {
  it('hands the renderer the source, language, and a title defaulting to the file name', () => {
    const { code, dependencies } = embedCodeFromFile(
      `<CodeFromFile file="${INDEX}" lang="typescript" />`,
      (source, lang, title) => `${lang}|${title}|${source.length > 0}`
    );
    expect(code).toBe('typescript|index.ts|true');
    expect(dependencies).toHaveLength(1);
    expect(dependencies[0]).toMatch(/sdks\/wyrd-sdk-ts\/wyrd\/src\/index\.ts$/);
  });

  it('embeds only the requested line range', () => {
    const first = readFileSync(new URL(`../../../../${INDEX}`, import.meta.url), 'utf8').split('\n')[0];
    const one = embedCodeFromFile(`<CodeFromFile file="../../${INDEX}" lang="text" range="1-1" title="x" />`, (source, _lang, title) => `${title}:${source}`);
    expect(one.code).toBe(`x:${first}`);
  });

  it('fails the build for a missing file, a bad range, or a non-literal attribute', () => {
    expect(() => embedCodeFromFile('<CodeFromFile file="sdks/missing.ts" lang="typescript" />', body)).toThrow(/file not found/);
    expect(() => embedCodeFromFile(`<CodeFromFile file="${INDEX}" lang="text" range="9-2" />`, body)).toThrow(/invalid range/);
    expect(() => embedCodeFromFile('<CodeFromFile file={path} lang="text" />', body)).toThrow(/literal/);
  });

  it('embeds a named region dedented, without its anchor comments', () => {
    const { code } = embedCodeFromFile('<CodeFromFile file="examples/anchored.py" lang="text" region="ask" />', body);
    expect(code).toBe('answer = run.invoke(question)\nif answer:\n    return answer');
  });

  it('fails the build for a missing region or a range past the end of the file', () => {
    expect(() => embedCodeFromFile('<CodeFromFile file="examples/anchored.py" lang="text" region="gone" />', body)).toThrow(
      /region "gone" not found/
    );
    expect(() => embedCodeFromFile('<CodeFromFile file="examples/anchored.py" lang="text" range="1-99" />', body)).toThrow(
      /ends past line 7/
    );
  });
});

// The site build sees an embed as a parsed tag and swaps in a code fence, so
// an embed is highlighted, titled, and copied exactly like an authored fence.
describe('remarkCodeFromFile', () => {
  const tag = (attrs: Record<string, unknown>) => ({
    type: 'mdxJsxFlowElement',
    name: 'CodeFromFile',
    attributes: Object.entries(attrs).map(([name, value]) => ({ type: 'mdxJsxAttribute', name, value }))
  });

  it('replaces an embed, alone or nested in a component, with a titled fence', () => {
    const embed = tag({ file: 'examples/anchored.py', lang: 'python', region: 'ask', highlight: '2-3' });
    const wrapped = { type: 'mdxJsxFlowElement', name: 'Tab', attributes: [], children: [embed] };
    const tree = { type: 'root', children: [embed, wrapped] };
    remarkCodeFromFile()(tree);
    const fence = {
      type: 'code',
      lang: 'python',
      meta: 'title="anchored.py" {2-3}',
      value: 'answer = run.invoke(question)\nif answer:\n    return answer'
    };
    expect(tree.children[0]).toEqual(fence);
    expect(wrapped.children).toEqual([fence]);
  });

  it('fails the build for an expression attribute', () => {
    const tree = { type: 'root', children: [tag({ file: { type: 'mdxJsxAttributeValueExpression' }, lang: 'text' })] };
    expect(() => remarkCodeFromFile()(tree)).toThrow(/literal/);
  });
});

describe('metaHighlight', () => {
  it('marks the lines a fence names in its info string', () => {
    const marked: number[] = [];
    const context = { options: { meta: { __raw: 'title="app.py" {2,4-5}' } }, addClassToHast: (node: number) => marked.push(node) };
    for (const line of [1, 2, 3, 4, 5]) metaHighlight.line!.call(context as never, line as never, line);
    expect(marked).toEqual([2, 4, 5]);
  });
});

describe('remarkBodyHeadings', () => {
  it('fails the build for a top-level heading in a page body, naming the file', () => {
    const check = remarkBodyHeadings();
    expect(() => check({ type: 'root', children: [{ type: 'heading', depth: 1 } as never] }, { path: 'docs/x.md' })).toThrow(/docs\/x\.md/);
    expect(() => check({ type: 'root', children: [{ type: 'heading', depth: 2 } as never] }, { path: 'docs/x.md' })).not.toThrow();
  });
});

describe('remarkComponentsNeedMdx', () => {
  it('fails the build for a component tag in a plain Markdown page, naming the file and tag', () => {
    const check = remarkComponentsNeedMdx();
    const page = (value: string) => ({ type: 'root', children: [{ type: 'paragraph', children: [{ type: 'html', value }] }] }) as never;
    expect(() => check(page('<LangTabs langs={["python"]}>'), { path: 'docs/x.md' })).toThrow(/docs\/x\.md: <LangTabs>/);
    expect(() => check(page('<br />'), { path: 'docs/x.md' })).not.toThrow();
  });
});
