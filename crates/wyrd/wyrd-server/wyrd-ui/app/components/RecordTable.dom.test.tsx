// @vitest-environment jsdom
/**
 * The explorer table's own controls: Group by and ungroup, keyboard resize,
 * CSV of the visible rows, Open in Query on the executed plan, and opening a
 * log record by its exact key. Its type: a 28px header, words in the interface face and mono only
 * for machine values, and a neutral glyph beside an `unset` status.
 */
import { act, useState } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { RouterProvider, createMemoryRouter } from 'react-router';
import type { RecordTableProps } from 'wyrd-ai-ui/loaders';
import { afterEach, beforeAll, expect, test, vi } from 'vitest';
import { useLiveHold } from '~/lib/board';
import { LiveRecordTable } from './RecordTable';

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  document.body.innerHTML = '';
  vi.unstubAllGlobals();
});

const COLUMNS = ['time_unix_nano', 'severity_text', 'service_name', 'body_text', 'exception_type', 'trace_id', 'span_id', 'wyrd_row_id', 'severity_number'];
const logs = (groupBy?: string): RecordTableProps =>
  ({
    input: { signal: 'logs', where: [], ...(groupBy ? { groupBy } : {}) },
    executed: { sql: 'SELECT * FROM logs WHERE time_unix_nano >= $1', params: ['2026-12-16T08:00:00.000Z', 7] },
    result: {
      state: 'populated',
      data: {
        rows: {
          columns: COLUMNS.map((name) => ({ name })),
          rows: [
            ['1765872000000000000', 'INFO', 'api', 'first', null, 't1', 's1', 'r1', 9],
            ['1765872001000000000', 'WARN', 'worker', 'second', null, 't2', 's2', 'r2', 13],
          ],
        },
      },
    },
  }) as unknown as RecordTableProps;

async function render(props: Parameters<typeof LiveRecordTable>[0]) {
  const router = createMemoryRouter([{ path: '/', Component: () => <LiveRecordTable {...props} /> }], { initialEntries: ['/'] });
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));
  return container;
}

test('Group by groups the rows and none ungroups them', async () => {
  const onGroup = vi.fn();
  const container = await render({ table: logs(), groupColumns: ['service_name', 'severity_text'], onGroup });
  const select = [...container.querySelectorAll('label')].find((label) => label.textContent?.startsWith('Group by'))!.querySelector('select')!;
  await act(async () => {
    select.value = 'service_name';
    select.dispatchEvent(new Event('change', { bubbles: true }));
  });
  expect(onGroup).toHaveBeenLastCalledWith('service_name');

  const grouped = await render({ table: logs('service_name'), groupColumns: ['service_name'], onGroup });
  expect([...grouped.querySelectorAll('tbody th')].map((th) => th.textContent)).toEqual(['api1', 'worker1']);
  const again = [...grouped.querySelectorAll('label')].find((label) => label.textContent?.startsWith('Group by'))!.querySelector('select')!;
  expect(again.value).toBe('service_name');
  await act(async () => {
    again.value = '';
    again.dispatchEvent(new Event('change', { bubbles: true }));
  });
  expect(onGroup).toHaveBeenLastCalledWith(undefined);
});

test('a column resizes with the arrow keys and keeps its width locally', async () => {
  const container = await render({ table: logs() });
  const handle = container.querySelector<HTMLElement>('[role="separator"][aria-label="Resize Message"]')!;
  expect(handle.tabIndex).toBe(0);
  await act(async () => handle.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true })));
  await act(async () => handle.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowRight', bubbles: true })));
  // jsdom lays nothing out, so the first step lands on the narrowest width and the second widens it.
  expect(handle.getAttribute('aria-valuenow')).toBe('64');
  expect(handle.closest('th')!.style.width).toBe('64px');
  await act(async () => handle.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowLeft', bubbles: true })));
  expect(handle.getAttribute('aria-valuenow')).toBe('48');
});

test('CSV downloads the visible columns and rows', async () => {
  const blobs: Blob[] = [];
  vi.stubGlobal('URL', Object.assign(URL, { createObjectURL: (blob: Blob) => (blobs.push(blob), 'blob:csv') }));
  const click = vi.spyOn(HTMLAnchorElement.prototype, 'click').mockImplementation(() => undefined);
  const container = await render({ table: logs() });
  await act(async () => [...container.querySelectorAll('button')].find((b) => b.textContent === 'CSV')!.click());
  expect(click).toHaveBeenCalledTimes(1);
  const csv = (await blobs[0].text()).trim().split(/\r?\n/);
  expect(csv[0]).toBe(['time_unix_nano', 'severity_text', 'service_name', 'body_text', 'exception_type'].join(','));
  expect(csv.slice(1).map((line) => line.split(',')[3])).toEqual(['first', 'second']);
});

test('Open in Query carries the exact executed SQL and binds', async () => {
  const queryHref = vi.fn((sql: string, params: readonly unknown[]) => `/q?sql=${encodeURIComponent(sql)}&params=${encodeURIComponent(JSON.stringify(params))}`);
  const container = await render({ table: logs(), queryHref });
  const link = [...container.querySelectorAll('a')].find((a) => a.textContent?.startsWith('Open in Query'))!;
  expect(queryHref).toHaveBeenCalledWith('SELECT * FROM logs WHERE time_unix_nano >= $1', ['2026-12-16T08:00:00.000Z', 7]);
  expect(link.getAttribute('href')).toBe(queryHref.mock.results[0].value);
  // A table read before planning offers no handoff.
  const unplanned = await render({ table: { ...logs(), executed: undefined }, queryHref });
  expect([...unplanned.querySelectorAll('a')].some((a) => a.textContent?.startsWith('Open in Query'))).toBe(false);
});

test('a log row opens by its exact key', async () => {
  const onOpen = vi.fn();
  const container = await render({ table: logs(), onOpen });
  await act(async () => container.querySelectorAll<HTMLTableRowElement>('tbody tr')[1].click());
  expect(onOpen).toHaveBeenCalledWith({ log: { time_unix_nano: '1765872001000000000', wyrd_row_id: 'r2' } });
});

test('a Live hold watches its notice with the list: moving onto the notice keeps the hold, and Resume shows the newest rows', async () => {
  let arrive!: () => void;
  const third = ['1765872002000000000', 'INFO', 'api', 'third', null, 't3', 's3', 'r3', 9];
  const withThird = () => {
    const table = logs() as unknown as { result: { data: { rows: { rows: unknown[][] } } } };
    table.result.data.rows.rows.unshift(third);
    return table as unknown as RecordTableProps;
  };
  function Held() {
    const [table, setTable] = useState(logs);
    arrive = () => setTable(withThird);
    const hold = useLiveHold(table, { live: true, scope: 'acme', opened: false, keys: (each) => ('data' in each.result ? each.result.data.rows.rows.map((row) => String(row[7])) : []) });
    return <LiveRecordTable table={hold.shown} hold={hold} />;
  }
  const router = createMemoryRouter([{ path: '/', Component: Held }], { initialEntries: ['/'] });
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));
  const cell = () => container.querySelector('tbody td')!;
  const notice = () => [...container.querySelectorAll('button')].find((button) => button.textContent?.startsWith('Live paused'));
  const move = (from: Element | null, to: Element) =>
    act(() => {
      from?.dispatchEvent(new PointerEvent('pointerout', { bubbles: true, relatedTarget: to }));
      to.dispatchEvent(new PointerEvent('pointerover', { bubbles: true, relatedTarget: from }));
    });

  move(null, cell());
  expect(notice()?.textContent).toBe('Live paused · Resume');
  await act(async () => arrive());
  expect(notice()?.textContent).toBe('Live paused · ↑ 1 new records');
  // The pointer reaches the notice from the list: still the list's reader, so the hold and its count stay.
  move(cell(), notice()!);
  expect(notice()?.textContent).toBe('Live paused · ↑ 1 new records');
  await act(async () => notice()!.click());
  expect(notice()).toBeUndefined();
  expect(container.querySelector('tbody')!.textContent).toContain('third');
});

test('a column choice shows checked at once, while the host reads the list for it', async () => {
  const onColumns = vi.fn();
  const container = await render({ table: logs(), onColumns });
  await act(async () => [...container.querySelectorAll('button')].find((button) => button.textContent === 'Columns')!.click());
  const box = (name: string) => [...container.querySelectorAll('label')].find((label) => label.textContent === name)!.querySelector('input')!;
  await act(async () => box('Exception').click());
  expect(onColumns).toHaveBeenLastCalledWith(['time_unix_nano', 'severity_text', 'service_name', 'body_text']);
  expect(box('Exception').checked).toBe(false);
  // A second toggle composes with the first, though the list has not answered yet.
  await act(async () => box('Message').click());
  expect(onColumns).toHaveBeenLastCalledWith(['time_unix_nano', 'severity_text', 'service_name']);
  expect(box('Exception').checked).toBe(false);
});

test('a record list sets words in the interface face and machine values in mono', () => {
  const columns = ['name', 'status_code', 'request_id', 'attempts'];
  const table = {
    input: {},
    result: { state: 'populated', data: { rows: { columns: columns.map((name) => ({ name })), rows: [['support desk', 0, '01JFE4XY96BD7', 3]] } } },
  } as unknown as RecordTableProps;
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  act(() => root.render(<LiveRecordTable table={table} />));

  expect([...container.querySelectorAll('thead th')].every((th) => th.className.split(' ').includes('h-7'))).toBe(true);
  const [name, status, id, attempts] = [...container.querySelectorAll<HTMLElement>('tbody td')].map((td) => td.firstElementChild as HTMLElement);
  expect(status.textContent).toBe('○unset');
  expect(status.querySelector('[aria-hidden="true"]')!.textContent).toBe('○');
  expect([name, status].map((each) => each.className.includes('font-mono'))).toEqual([false, false]);
  expect([id, attempts].map((each) => each.className.includes('font-mono'))).toEqual([true, true]);
  expect(container.querySelector('tbody')!.className).not.toContain('font-mono');
});
