// @vitest-environment jsdom
/**
 * The list's type: a 28px header, words in the interface face and mono only
 * for machine values, and a neutral glyph beside an `unset` status.
 */
import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { expect, test } from 'vitest';
import type { RecordTableProps } from 'wyrd-ai-ui/loaders';
import { LiveRecordTable } from './RecordTable';

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

test('a record list sets words in the interface face and machine values in mono', () => {
  const columns = ['name', 'status_code', 'request_id', 'attempts'];
  const table = {
    input: {},
    result: { state: 'populated', data: { rows: { columns: columns.map((name) => ({ name })), rows: [['support desk', 0, '01JFE4XY96BD7', 3]] } } },
  } as unknown as RecordTableProps;
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  act(() => root.render(<LiveRecordTable table={table} />));

  expect([...container.querySelectorAll('thead th')].every((th) => th.className.split(' ').includes('h-7'))).toBe(true);
  const [name, status, id, attempts] = [...container.querySelectorAll<HTMLElement>('tbody td')].map((td) => td.firstElementChild as HTMLElement);
  expect(status.textContent).toBe('○unset');
  expect(status.querySelector('[aria-hidden="true"]')!.textContent).toBe('○');
  expect([name, status].map((each) => each.className.includes('font-mono'))).toEqual([false, false]);
  expect([id, attempts].map((each) => each.className.includes('font-mono'))).toEqual([true, true]);
  expect(container.querySelector('tbody')!.className).not.toContain('font-mono');
  act(() => root.unmount());
});
