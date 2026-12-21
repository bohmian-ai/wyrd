// @vitest-environment node
import { expect, test } from 'vitest';
import {
  HEAD,
  STATE_ROOM,
  layoutDefinition,
  needsText,
  type DefinitionGraph,
} from './verifier-layout';

const sampleGraph: DefinitionGraph = {
  inputs: [
    { key: 'input:prompt', id: 'prompt', kind: 'text', detail: 'Customer query' },
  ],
  steps: [
    {
      key: 'step:extract',
      id: 'extract',
      kind: 'code',
      detail: 'parse fields',
      needs: [],
      chips: ['timeout 30s'],
      requirements: [
        {
          key: 'req:non_empty',
          id: 'non_empty',
          kind: 'assert',
          statement: 'Output is non-empty',
          step: 'extract',
        },
      ],
    },
    {
      key: 'step:judge',
      id: 'judge',
      kind: 'llm',
      detail: 'evaluate quality',
      needs: ['extract'],
      chips: [],
      ref: { kind: 'Model', name: 'judge-model', version: '1.0.0' },
      requirements: [],
    },
  ],
  requirements: [
    {
      key: 'req:overall',
      id: 'overall',
      kind: 'assert',
      statement: 'All checks pass',
    },
  ],
  edges: [
    { source: 'input:prompt', target: 'step:extract', label: 'prompt' },
    { source: 'step:extract', target: 'step:judge', label: 'fields' },
    { source: 'step:judge', target: 'req:overall' },
  ],
};

test('layoutDefinition places inputs, ranked steps, and requirements with orthogonal edges and stable targets', () => {
  const laid = layoutDefinition(sampleGraph, STATE_ROOM);
  expect(laid.width).toBeGreaterThan(0);
  expect(laid.height).toBeGreaterThan(HEAD);

  const byKey = new Map(laid.nodes.map((node) => [node.key, node]));
  const input = byKey.get('input:prompt')!;
  const extract = byKey.get('step:extract')!;
  const judge = byKey.get('step:judge')!;
  const overall = byKey.get('req:overall')!;
  expect(input).toBeDefined();
  expect(extract).toBeDefined();
  expect(judge).toBeDefined();
  expect(overall).toBeDefined();

  // Columns advance left-to-right: inputs -> steps -> whole-Verifier requirements.
  expect(input.x).toBeLessThan(extract.x);
  expect(extract.x).toBeLessThan(overall.x);

  // Attached requirement rows are included in keyboard focus targets.
  expect(laid.targets.map((t) => t.key)).toEqual(
    expect.arrayContaining(['input:prompt', 'step:extract', 'req:non_empty', 'step:judge', 'req:overall']),
  );

  // Every declared edge produces a multi-point orthogonal polyline.
  expect(laid.edges).toHaveLength(3);
  for (const edge of laid.edges) {
    expect(edge.points.length).toBeGreaterThanOrEqual(2);
    for (let i = 1; i < edge.points.length; i += 1) {
      const [x1, y1] = edge.points[i - 1];
      const [x2, y2] = edge.points[i];
      expect(x1 === x2 || y1 === y2, `${edge.id} segment ${i} must be orthogonal`).toBe(true);
    }
  }
});

test('needsText formats step dependencies deterministically', () => {
  expect(needsText(sampleGraph.steps[0])).toBe('no step dependencies');
  expect(needsText(sampleGraph.steps[1])).toBe('needs extract');
});
