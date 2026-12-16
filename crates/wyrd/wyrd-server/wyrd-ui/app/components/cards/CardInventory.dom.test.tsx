// @vitest-environment jsdom
/**
 * The inventory's rows: a click anywhere on a row opens its exact version,
 * a nested control keeps its own click, and each name link says which
 * version it opens. A row's age read a minute on in the browser hydrates
 * without a mismatch.
 */
import { act } from 'react';
import { createRoot, hydrateRoot, type Root } from 'react-dom/client';
import { renderToString } from 'react-dom/server';
import { MemoryRouter } from 'react-router';
import { afterEach, beforeAll, expect, test, vi } from 'vitest';
import type { CardInventoryProps } from 'wyrd-ai-ui/cards';
import type { ActionIntent } from 'wyrd-ai-ui/contract';
import { CardInventory } from './CardInventory';

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  document.body.innerHTML = '';
});

const item = (version: string, uid: string) => ({ kind: 'Experiment', name: 'churn', version, card_uid: uid, status: 'active', updated_at: '2026-12-01T10:00:00Z' });
const PROPS = { input: {}, result: { state: 'populated', data: { items: [item('1.0.0', 'u1'), item('2.0.0', 'u2')] } } } as unknown as CardInventoryProps;

test('a row click opens its exact version, while the name link and the copy control keep their own behavior', async () => {
  vi.stubGlobal('navigator', { clipboard: { writeText: () => Promise.resolve() } });
  const onaction = vi.fn<(intent: ActionIntent) => void>();
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  await act(async () =>
    root.render(
      <MemoryRouter>
        <CardInventory {...PROPS} onaction={onaction} link={(intent) => (intent.name === 'card.open' ? '/card' : undefined)} />
      </MemoryRouter>,
    ),
  );

  const rows = [...container.querySelectorAll('tbody tr')];
  const links = rows.map((row) => row.querySelector('a')!);
  expect(links.map((link) => link.textContent)).toEqual(['churn Experiment version 1.0.0', 'churn Experiment version 2.0.0']);
  // Names are interface text in the sans face; only machine-shaped values are mono.
  expect(links[0].closest('.font-mono')).toBeNull();

  await act(async () => (rows[1].querySelector('time') as HTMLElement).click());
  expect(onaction).toHaveBeenCalledTimes(1);
  expect(onaction).toHaveBeenLastCalledWith({ name: 'card.open', input: { card_ref: { kind: 'Experiment', name: 'churn', version: '2.0.0', uid: 'u2' } } });

  await act(async () => (rows[0].querySelector('button[aria-label^="Copy uid"]') as HTMLElement).click());
  expect(onaction).toHaveBeenCalledTimes(1);
  vi.unstubAllGlobals();
});

test('the Experiment-filtered inventory is headed Experiments, and choosing another kind heads it Cards again', async () => {
  const onaction = vi.fn<(intent: ActionIntent) => void>();
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  const render = (input: CardInventoryProps['input']) =>
    act(async () =>
      root.render(
        <MemoryRouter>
          <CardInventory {...PROPS} input={input} onaction={onaction} />
        </MemoryRouter>,
      ),
    );
  const heading = () => container.querySelector('h1')?.textContent;

  await render({ kind: 'Experiment' });
  expect(heading()).toBe('Experiments');

  // Changing the kind is a filter action; the host's URL then carries the new kind back as the input.
  const tab = [...container.querySelectorAll<HTMLButtonElement>('nav[aria-label="Kind"] button')].find((button) => button.textContent === 'Model')!;
  await act(async () => tab.click());
  expect(onaction).toHaveBeenLastCalledWith({ name: 'cards.filter', input: { kind: 'Model' } });
  await render({ kind: 'Model' });
  expect(heading()).toBe('Cards');
});

test('a row whose age moves on a minute between the server render and hydration hydrates without a mismatch', async () => {
  const registered = Date.parse('2026-12-01T10:00:00Z');
  const page = (
    <MemoryRouter>
      <CardInventory {...PROPS} />
    </MemoryRouter>
  );
  const now = vi.spyOn(Date, 'now').mockReturnValue(registered + 59_000);
  const container = document.body.appendChild(document.createElement('div'));
  container.innerHTML = renderToString(page);
  expect(container.querySelector('time')?.textContent).toBe('now');

  now.mockReturnValue(registered + 61_000);
  const failures: unknown[] = [];
  const logged = vi.spyOn(console, 'error').mockImplementation((...args) => void failures.push(args));
  await act(async () => void mounted.push(hydrateRoot(container, page, { onRecoverableError: (error) => void failures.push(error) })));
  expect(failures).toEqual([]);
  logged.mockRestore();
  now.mockRestore();
});
