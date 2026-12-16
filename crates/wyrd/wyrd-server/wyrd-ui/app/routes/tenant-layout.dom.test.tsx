// @vitest-environment jsdom
/**
 * The tenant rail and Registry destinations: Experiments opens the Cards inventory filtered to the
 * Experiment kind and is the current destination there and on an
 * Experiment's detail page, while every other Cards page stays Cards.
 */
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { RouterProvider, createMemoryRouter } from 'react-router';
import { afterEach, beforeAll, beforeEach, expect, test, vi } from 'vitest';
import TenantLayout from './tenant-layout';

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

beforeEach(() => {
  // The memory router builds its loader requests with jsdom's AbortSignal, which Node's Request refuses.
  vi.stubGlobal(
    'Request',
    class {
      readonly url: string;
      readonly method: string;
      readonly signal?: AbortSignal;
      constructor(url: string | URL, init: { method?: string; signal?: AbortSignal } = {}) {
        this.url = String(url);
        this.method = init.method ?? 'GET';
        this.signal = init.signal;
      }
    },
  );
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  document.body.innerHTML = '';
  vi.unstubAllGlobals();
});

async function rail(path: string) {
  const router = createMemoryRouter(
    [{ path: '/t/:tenantKey', Component: TenantLayout, loader: () => ({ tenant: { key: 'acme', name: 'Acme' }, me: { name: 'Ada Lovelace', detail: null } }), children: [{ path: '*', Component: () => null }] }],
    { initialEntries: [path] },
  );
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));
  await act(async () => {
    for (let i = 0; i < 5; i += 1) await Promise.resolve();
  });
  const texts = (nav: Element | null) => [...(nav?.querySelectorAll('a[aria-current="page"]') ?? [])].map((link) => link.textContent);
  const destinations = container.querySelector('nav[aria-label$=" destinations"]');
  const experiments = container.querySelector<HTMLAnchorElement>('nav[aria-label="Registry destinations"] a[href*="kind=Experiment"]');
  return { product: texts(container.querySelector('nav[aria-label="Products"]')), current: texts(destinations), experiments: experiments?.getAttribute('href') };
}

test('Experiments links to the Experiment-filtered inventory and is current only on Experiment pages', async () => {
  expect(await rail('/t/acme/cards?kind=Experiment')).toEqual({ product: ['Registry'], current: ['Experiments'], experiments: '/t/acme/cards?kind=Experiment' });
  expect((await rail('/t/acme/cards/detail?kind=Experiment&name=churn&version=1&tab=runs')).current).toEqual(['Experiments']);
  expect((await rail('/t/acme/cards')).current).toEqual(['Cards']);
  expect((await rail('/t/acme/cards/detail?kind=Model&name=churn-model&version=1')).current).toEqual(['Cards']);
  expect(await rail('/t/acme/verify')).toEqual({ product: ['Verify'], current: ['Executions'], experiments: undefined });
});
