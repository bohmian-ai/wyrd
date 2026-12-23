// @vitest-environment node
import { expect, test } from 'vitest';
import { layoutDefinition, type DefinitionGraph, type DefinitionStep } from './verifier-layout';

const step = (id: string, needs: readonly string[], requirements: readonly string[] = []): DefinitionStep => ({
  key: `step:${id}`,
  id,
  kind: 'code',
  detail: 'code',
  needs,
  chips: [],
  requirements: requirements.map((each) => ({ key: `req:${each}`, id: each, kind: 'assert', statement: each, step: id })),
});
const input = (id: string) => ({ key: `input:${id}`, id, kind: 'text', detail: id });
const requirement = (id: string) => ({ key: `req:${id}`, id, kind: 'agent', statement: id });

const graph: DefinitionGraph = {
  inputs: [input('customer_message'), input('agent_response')],
  steps: [step('left', []), step('right', []), step('release', ['left', 'right'], ['release-answer'])],
  requirements: [requirement('refund-window'), requirement('no-refund-promise'), requirement('tone')],
  edges: [
    ...['left', 'right'].flatMap((id) => [
      { source: 'input:customer_message', target: `step:${id}` },
      { source: 'input:agent_response', target: `step:${id}` },
      { source: `step:${id}`, target: 'step:release', label: 'any succeeded' },
    ]),
    ...['left', 'right', 'release'].flatMap((id) =>
      ['refund-window', 'no-refund-promise', 'tone'].map((each) => ({ source: `step:${id}`, target: `req:${each}` })),
    ),
  ],
};

test('layoutDefinition stacks inputs, ranked steps, and requirements downward without overlap', () => {
  const laid = layoutDefinition(graph);
  const at = (key: string) => laid.nodes.find((node) => node.key === key)!;

  const order = ['input:customer_message', 'input:agent_response', 'step:left', 'step:release', 'req:refund-window', 'req:tone'];
  for (const [index, key] of order.entries()) {
    if (index > 0) expect(at(key).y, key).toBeGreaterThanOrEqual(at(order[index - 1]).y + at(order[index - 1]).height);
  }
  expect(at('step:left').y).toBe(at('step:right').y);

  for (const a of laid.nodes) {
    expect(a.x).toBeGreaterThanOrEqual(0);
    expect(a.x + a.width).toBeLessThanOrEqual(laid.width);
    expect(a.y + a.height).toBeLessThanOrEqual(laid.height);
    for (const b of laid.nodes) {
      if (a === b) continue;
      const apart = a.x + a.width <= b.x || b.x + b.width <= a.x || a.y + a.height <= b.y || b.y + b.height <= a.y;
      expect(apart, `${a.key} overlaps ${b.key}`).toBe(true);
    }
  }
});

test('layoutDefinition keeps every dependency and repeats no shared label', () => {
  const { edges } = layoutDefinition(graph);
  // A requirement waits for every step, so only the last step's edge is drawn.
  expect(edges.map(({ id }) => id).sort()).toEqual([
    'input->step:left',
    'input->step:right',
    'step:left->step:release',
    'step:release->req',
    'step:right->step:release',
  ]);
  expect(edges.filter(({ label }) => label === 'any succeeded')).toHaveLength(2);
  expect(edges.filter(({ labelAt }) => labelAt)).toHaveLength(1);
});

test('layoutDefinition keeps many requirements in one narrow column', () => {
  const requirements = Array.from({ length: 12 }, (_, index) => requirement(`requirement-${index}`));
  const laid = layoutDefinition({
    inputs: [input('answer')],
    steps: [],
    requirements,
    edges: requirements.map(({ key }) => ({ source: 'input:answer', target: key })),
  });
  expect(laid.width).toBeLessThanOrEqual(300);
  expect(laid.edges.map(({ id }) => id)).toEqual(['input->req']);
  expect(laid.frames.map(({ text }) => text)).toEqual(['Inputs', 'Requirements']);
});
