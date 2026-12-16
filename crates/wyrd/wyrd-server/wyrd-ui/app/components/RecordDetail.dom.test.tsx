// @vitest-environment jsdom
/**
 * A log record reads as its body: a string body is recorded as `body_text`, any
 * other value as `body`. A span's header names its kind as plain text and its
 * status as a glyph and a word, never in a boxed badge.
 */
import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { RouterProvider, createMemoryRouter } from 'react-router';
import { beforeAll, expect, test } from 'vitest';
import { LiveRecordDetail } from './RecordDetail';

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

const logRecord = (body: unknown, bodyText: string | null) =>
  ({
    input: { log: { time_unix_nano: '1765872000000000000', wyrd_row_id: 'r1' } },
    result: {
      state: 'populated',
      data: {
        columns: ['time_unix_nano', 'severity_text', 'service_name', 'trace_id', 'span_id', 'body', 'body_text'].map((name) => ({ name })),
        rows: [['1765872000000000000', 'INFO', 'api', 't1', 's1', body, bodyText]],
      },
    },
  }) as unknown as Parameters<typeof LiveRecordDetail>[0]['record'];

async function shown(record: Parameters<typeof LiveRecordDetail>[0]['record']) {
  const router = createMemoryRouter([{ path: '/', Component: () => <LiveRecordDetail record={record} onFilterAction={() => {}} /> }], { initialEntries: ['/'] });
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  await act(async () => root.render(<RouterProvider router={router} />));
  const text = container.textContent ?? '';
  act(() => root.unmount());
  container.remove();
  return text;
}

test('a log record shows its string body from body_text, any other body from body, and says when there is none', async () => {
  expect(await shown(logRecord(null, 'checkout failed'))).toContain('checkout failed');
  expect(await shown(logRecord(null, 'checkout failed'))).not.toContain('No body recorded');
  expect(await shown(logRecord('{"code":7}', null))).toContain('code');
  expect(await shown(logRecord(null, null))).toContain('No body recorded');
});

test("a span's header shows its kind as plain text and its status as a glyph and a word, unboxed", async () => {
  const span = {
    input: { traceId: 't1', spanId: 's1' },
    result: {
      state: 'populated',
      data: {
        columns: ['trace_id', 'span_id', 'name', 'service_name', 'start_time_unix_nano', 'duration_nano', 'status_code', 'kind'].map((name) => ({ name })),
        rows: [['t1', 's1', 'tool.call', 'api', '1765872000000000000', 5e6, 2, 3]],
      },
    },
  } as unknown as Parameters<typeof LiveRecordDetail>[0]['record'];
  const router = createMemoryRouter([{ path: '/', Component: () => <LiveRecordDetail record={span} onFilterAction={() => {}} /> }], { initialEntries: ['/'] });
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  await act(async () => root.render(<RouterProvider router={router} />));
  const heading = container.querySelector('h3')!.parentElement!;
  const marks = [...heading.children].slice(1);
  expect(marks.map((each) => each.textContent)).toEqual(['CLIENT', '✕error']);
  expect(marks[1].querySelector('[aria-hidden="true"]')?.textContent).toBe('✕');
  // Neither mark, nor anything inside it, draws a border or a filled box.
  for (const element of marks.flatMap((each) => [each, ...each.querySelectorAll('*')])) expect(element.className).not.toMatch(/\bborder\b|\bbg-|rounded/);
  act(() => root.unmount());
  container.remove();
});
