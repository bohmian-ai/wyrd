// @vitest-environment jsdom
/**
 * A publication the page already read is drawn at once, file and directory
 * alike, without reading it again; its downloads stay their own links.
 */
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { RouterProvider, createMemoryRouter } from 'react-router';
import { afterEach, beforeAll, expect, test } from 'vitest';
import type { CardTypes } from 'wyrd-ai';
import type { PublicationRead } from '~/routes/tenant-verify-execution-api';
import { PublicationPreview } from './artifacts';

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  document.body.innerHTML = '';
});

const producer = { step_id: 'build', attempt: 1 } as CardTypes.PublicationSummary['producer'];
const file = (path: string) => ({ path, size_bytes: 5, sha256: 'ab'.repeat(32) });

/** Draw one preview of `loaded`, counting every `/publication` read the page makes. */
async function draw(kind: 'file' | 'directory', loaded: PublicationRead) {
  const reads: string[] = [];
  const router = createMemoryRouter(
    [
      { path: '/', Component: () => <PublicationPreview base="/x" summary={{ name: 'out', kind, producer }} loaded={loaded} /> },
      { path: '/x/publication', loader: ({ request }) => (reads.push(request.url), loaded) },
    ],
    { initialEntries: ['/'] },
  );
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));
  await act(async () => {
    for (let i = 0; i < 10; i += 1) await new Promise((resolve) => setTimeout(resolve, 0));
  });
  return { container, reads };
}

test('a loaded file publication shows its text and download without a second read', async () => {
  const loaded = { publication: { state: 'populated', data: { kind: 'file', manifest: { files: [file('report.txt')] } } }, text: { state: 'populated', data: { text: 'hello', truncated: false } } } as unknown as PublicationRead;
  const { container, reads } = await draw('file', loaded);
  expect(container.textContent).toContain('hello');
  expect(container.textContent).not.toContain('Load preview');
  expect(container.querySelector('a[download]')?.getAttribute('href')).toContain('/x/download?');
  expect(reads).toEqual([]);
});

test('a loaded directory publication lists its files without a second read', async () => {
  const loaded = { publication: { state: 'populated', data: { kind: 'directory', manifest: { files: [file('a.txt'), file('b.txt')] } } } } as unknown as PublicationRead;
  const { container, reads } = await draw('directory', loaded);
  expect([...container.querySelectorAll('[data-file]')].map((card) => card.getAttribute('data-file'))).toEqual(['a.txt', 'b.txt']);
  expect(container.textContent).not.toContain('Load files');
  expect([...container.querySelectorAll('a[download]')].map((link) => link.getAttribute('href'))).toEqual([expect.stringContaining('path=a.txt'), expect.stringContaining('path=b.txt')]);
  expect(reads).toEqual([]);
});
