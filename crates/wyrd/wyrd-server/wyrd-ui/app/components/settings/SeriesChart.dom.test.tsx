// @vitest-environment jsdom
/** The settings chart's legend renders the same markup on the server and in the browser, so the page hydrates cleanly. */
import { act } from 'react';
import { hydrateRoot, type Root } from 'react-dom/client';
import { renderToString } from 'react-dom/server';
import { afterEach, beforeAll, expect, test, vi } from 'vitest';
import { SeriesChart } from './SeriesChart';

vi.mock('~/components/EChart', () => ({ EChart: () => null }));

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  document.body.innerHTML = '';
  document.documentElement.removeAttribute('style');
});

const format = (value: number) => String(value);

test.each([true, false])('a toggled legend (bars %s) hydrates over the server render without a mismatch', async (bars) => {
  const chart = (
    <SeriesChart label="Usage" x={[0, 1]} series={[{ label: 'calls', values: [1, 2] }, { label: 'tokens', values: [3, null] }]} xFormat={format} yFormat={format} unit="calls" bars={bars} hidden={new Set()} onToggle={() => {}} />
  );
  // The server resolves no theme colour; the browser's document does.
  const container = document.body.appendChild(document.createElement('div'));
  container.innerHTML = renderToString(chart);
  document.documentElement.style.setProperty('--declare', '#7c9cf0');

  const failures: unknown[] = [];
  const logged = vi.spyOn(console, 'error').mockImplementation((...args) => void failures.push(args));
  await act(async () => void mounted.push(hydrateRoot(container, chart, { onRecoverableError: (error) => void failures.push(error) })));
  expect(failures).toEqual([]);
  logged.mockRestore();
});
