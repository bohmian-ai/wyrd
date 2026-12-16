// @vitest-environment jsdom
/**
 * The execution workbench draws the publication a link names whatever
 * invocation or publication page is shown.
 */
import { act } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { RouterProvider, createMemoryRouter } from 'react-router';
import { afterEach, beforeAll, expect, test } from 'vitest';
import type { ExecutionData } from 'wyrd-ai-ui/execution';
import { VerificationExecution, type ExecutionSelection } from './VerificationExecution';

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  document.body.innerHTML = '';
});

const producer = { step_id: 'draft', item_index: null, iteration_index: null, attempt: 1 };
/** A running execution whose shown invocation and publication pages hold none of the chosen publication's producer. */
const data = {
  status: { execution_id: 'ex-1', status: 'running', dispatches: [] },
  definition: { state: 'empty', reason: 'not read' },
  invocations: { state: 'populated', data: { items: [{ state: 'started', producer: { ...producer, attempt: 9 } }], next_cursor: 'c2', history: { pending: 0, failed: 0 } } },
  publications: { state: 'populated', data: { items: [], next_cursor: 'p2' } },
  publication: { state: 'populated', data: { kind: 'json', name: 'report', producer, value: { text: 'spike-report' } } },
} as unknown as ExecutionData;

async function draw(selection: ExecutionSelection) {
  const router = createMemoryRouter(
    [{ path: '/', Component: () => <VerificationExecution executionId="ex-1" base="/x" result={{ state: 'populated', data }} selection={selection} onselect={() => undefined} /> }],
    { initialEntries: ['/'] },
  );
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));
  return container;
}

test('a loaded publication shows on its step and among the artifacts though its invocation is on another page', async () => {
  const chosen = { node: 'step:draft', producer: { item_index: null, iteration_index: null, attempt: 1 }, output: 'report' };
  const step = await draw({ ...chosen, tab: 'pipeline', view: 'artifacts' });
  expect(step.querySelector('[data-artifact="report"]')?.textContent).toContain('spike-report');
  document.body.innerHTML = '';
  const tab = await draw({ ...chosen, tab: 'artifacts' });
  expect(tab.querySelector('[data-artifact="report"]')?.textContent).toContain('spike-report');
});
