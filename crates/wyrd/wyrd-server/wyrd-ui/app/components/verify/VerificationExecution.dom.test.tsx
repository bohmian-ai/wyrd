// @vitest-environment jsdom
/**
 * The execution workbench draws the publication a link names whatever
 * invocation or publication page is shown, and refuses the named publication
 * and the publication list each on its own, so neither outcome hides the other.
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

const chosen = { node: 'step:draft', producer: { item_index: null, iteration_index: null, attempt: 1 }, output: 'report' };

async function draw(selection: ExecutionSelection, shown: ExecutionData = data) {
  const router = createMemoryRouter(
    [{ path: '/', Component: () => <VerificationExecution executionId="ex-1" base="/x" result={{ state: 'populated', data: shown }} selection={selection} onselect={() => undefined} /> }],
    { initialEntries: ['/'] },
  );
  const container = document.body.appendChild(document.createElement('div'));
  const root = createRoot(container);
  mounted.push(root);
  await act(async () => root.render(<RouterProvider router={router} />));
  return container;
}

test('a loaded publication shows on its step and among the artifacts though its invocation is on another page', async () => {
  const step = await draw({ ...chosen, tab: 'pipeline', view: 'artifacts' });
  expect(step.querySelector('[data-artifact="report"]')?.textContent).toContain('spike-report');
  document.body.innerHTML = '';
  const tab = await draw({ ...chosen, tab: 'artifacts' });
  expect(tab.querySelector('[data-artifact="report"]')?.textContent).toContain('spike-report');
});

const failed = (title: string) => ({ state: 'error', problem: { code: 'upstream', title, status: 502 } });
/** Both execution views: the step's artifacts and the Artifacts tab. */
const views: ExecutionSelection[] = [
  { ...chosen, tab: 'pipeline', view: 'artifacts' },
  { ...chosen, tab: 'artifacts' },
];

test.each(views)('a failed publication whose summary is on another page still shows its refusal (%o)', async (selection) => {
  const view = await draw(selection, { ...data, publication: failed('publication read failed') } as unknown as ExecutionData);
  expect(view.querySelector('[data-part="Output"]')?.textContent).toContain('Output: publication read failed');
});

test.each(views)('a loaded publication does not hide a failed publication list (%o)', async (selection) => {
  const view = await draw(selection, { ...data, publications: failed('list read failed') } as unknown as ExecutionData);
  expect(view.querySelector('[data-artifact="report"]')?.textContent).toContain('spike-report');
  expect(view.querySelector('[data-part="Retained outputs"]')?.textContent).toContain('Retained outputs: list read failed');
});
