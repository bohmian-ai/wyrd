// @vitest-environment jsdom
/**
 * The execution workbench as a reader drives it: the pipeline list draws
 * recorded step durations on one scale, and the selected node and its
 * evidence survive switching to the Verifier's graph and back.
 */
import { act, useState } from 'react';
import { createRoot, type Root } from 'react-dom/client';
import { afterEach, beforeAll, expect, test, vi } from 'vitest';
import type { Loaded } from 'wyrd-ai-ui/contract';
import type { ExecutionData } from 'wyrd-ai-ui/execution';
import { VerificationExecution, type ExecutionSelection } from './VerificationExecution';

beforeAll(() => {
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
  // React Flow measures its canvas; jsdom has no layout, so the observer only has to exist.
  vi.stubGlobal(
    'ResizeObserver',
    class {
      observe() {}
      unobserve() {}
      disconnect() {}
    },
  );
});

const mounted: Root[] = [];
afterEach(() => {
  for (const root of mounted.splice(0)) act(() => root.unmount());
  document.body.innerHTML = '';
});

const subject = { kind: 'Agent', name: 'support-agent', version: '2.4.0' };
const verifier = { kind: 'Verifier', name: 'policy-check', version: '1.3.0' };
const judgment = {
  id: 'grounded',
  outcome: 'passed',
  statement: 'The reply cites the refund policy.',
  reason: 'The reply quotes the retained policy.',
  citations: [{ slot: 'reply', quote: 'within 30 days of delivery' }],
};

/** A completed execution: an untimed input, steps of 10 and 20ms, and an untimed whole-Verifier requirement. */
const result = {
  state: 'populated',
  data: {
    status: {
      execution_id: 'exec-1',
      status: 'completed',
      dispatches: [],
      result: { execution_id: 'exec-1', subject, verifier, outcome: { verdict: 'passed', requirements: [judgment] } },
    },
    definition: {
      state: 'populated',
      data: {
        ref: verifier,
        spec: { inputs: { reply: { type: 'text' } }, steps: [{ id: 'fetch' }, { id: 'judge' }], requirements: [{ id: 'grounded' }] },
        graph: {
          inputs: [{ key: 'input:reply', id: 'reply', kind: 'text', detail: 'reply' }],
          steps: [
            { key: 'step:fetch', id: 'fetch', kind: 'code', detail: 'fetch', needs: [], chips: [], requirements: [] },
            { key: 'step:judge', id: 'judge', kind: 'agent', detail: 'judge', needs: ['fetch'], chips: [], requirements: [] },
          ],
          requirements: [{ key: 'req:grounded', id: 'grounded', kind: 'agent', statement: judgment.statement }],
          edges: [
            { source: 'input:reply', target: 'step:fetch' },
            { source: 'step:fetch', target: 'step:judge' },
          ],
        },
      },
    },
    details: {
      state: 'populated',
      data: {
        execution_id: 'exec-1',
        subject,
        outcome: {
          steps: [
            { id: 'fetch', status: 'succeeded', attempts: 1, duration_ms: 10 },
            { id: 'judge', status: 'succeeded', attempts: 1, duration_ms: 20 },
          ],
          requirements: [],
          evidence: {},
        },
      },
    },
  },
} as unknown as Loaded<ExecutionData>;

function Harness() {
  const [selection, setSelection] = useState<ExecutionSelection>({});
  return <VerificationExecution executionId="exec-1" base="/t/acme/verify/executions/exec-1" result={result} selection={selection} onselect={setSelection} onaction={() => {}} />;
}

const list = () => document.querySelectorAll('[role="listbox"][aria-label="Pipeline nodes"]');
const row = (name: string) => [...document.querySelectorAll<HTMLElement>('[role="option"]')].find((each) => each.querySelector('.nm')?.getAttribute('title') === name);
const bar = (name: string) => row(name)?.querySelector<HTMLElement>('.track > i') ?? null;
const tab = (name: string) => [...document.querySelectorAll<HTMLButtonElement>('[role="tab"]')].find((each) => each.textContent === name);
const headings = (text: string) => [...document.querySelectorAll('h1, h2')].filter((each) => each.textContent === text);

test('pipeline uses one time scale and keeps selection across graph', () => {
  const host = document.body.appendChild(document.createElement('div'));
  const root = createRoot(host);
  mounted.push(root);
  act(() => root.render(<Harness />));

  // One scale from a common zero: the 20ms step spans the track, the 10ms step half of it, and nothing untimed draws a bar.
  const axes = [...document.querySelectorAll('.nodes-head .axis')].map((each) => each.textContent).filter(Boolean);
  expect(axes).toHaveLength(1);
  expect(axes[0]).toMatch(/^0 – /);
  expect(bar('fetch')?.style.width).toBe('50%');
  expect(bar('judge')?.style.width).toBe('100%');
  expect(bar('fetch')?.style.left).toBe('');
  expect(bar('reply')).toBeNull();
  expect(bar('grounded')).toBeNull();

  // The keyboard walks the list from the opening step to the requirement.
  const nodes = list()[0] as HTMLElement;
  expect(row('fetch')?.getAttribute('aria-selected')).toBe('true');
  for (let i = 0; i < 2; i++) act(() => void nodes.dispatchEvent(new KeyboardEvent('keydown', { key: 'ArrowDown', bubbles: true })));
  expect(row('grounded')?.getAttribute('aria-selected')).toBe('true');
  expect(document.querySelector('[data-inspect]')?.getAttribute('data-inspect')).toBe('req:grounded');
  expect(document.body.textContent).toContain('within 30 days of delivery');

  // The graph replaces the list and keeps the same node selected with its evidence inline.
  act(() => tab('Graph')?.click());
  expect(list()).toHaveLength(0);
  expect(document.querySelector('[data-node="req:grounded"]')?.getAttribute('aria-pressed')).toBe('true');
  expect(document.querySelector('[data-inspect]')?.getAttribute('data-inspect')).toBe('req:grounded');
  expect(document.body.textContent).toContain('within 30 days of delivery');

  act(() => tab('List')?.click());
  expect(list()).toHaveLength(1);
  expect(row('grounded')?.getAttribute('aria-selected')).toBe('true');
  expect(document.body.textContent).toContain('within 30 days of delivery');
  expect(document.querySelectorAll('h1')).toHaveLength(1);
  expect(headings('grounded')).toHaveLength(1);
});
