// @vitest-environment jsdom
/** A log record reads as its body: a string body is recorded as `body_text`, any other value as `body`. */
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
