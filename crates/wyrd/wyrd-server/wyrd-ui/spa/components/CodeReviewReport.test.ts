/** Which report is read, and which retained lines a finding may show. */
import { expect, test } from 'vitest';
import type { FindingInspection, SourceAnchor, StepResult, VerificationDetails } from '@spa/generated/contracts';
import { excerpt, selectReport } from './CodeReviewReport';

const report = (summary: string) => ({
  format: 'code_review',
  version: 1,
  summary,
  coverage: { complete: true, limitations: [] },
  findings: [],
});
const steps = (...outputs: Array<readonly [string, unknown]>) => outputs.map(([id, output]) => ({ id, output })) as unknown as StepResult[];
const details = (review: unknown, ...outputs: Array<readonly [string, unknown]>) =>
  ({ review, outcome: { steps: steps(...outputs) } }) as unknown as VerificationDetails;

test('only the source the server selected is read as the report', () => {
  const chosen = details({ state: 'selected', source: { step: 'final', item: 1 }, findings: [] }, ['draft', report('draft')], [
    'final',
    [report('first'), report('second')],
  ]);
  expect(selectReport(chosen)).toMatchObject({ state: 'selected', report: { summary: 'second' } });

  const uncaptured = details({ state: 'selected', source: { step: 'gone' }, findings: [] }, ['draft', report('draft')]);
  expect(selectReport(uncaptured)).toMatchObject({ state: 'uncaptured' });
  const several = details({ state: 'ambiguous', candidates: 2, sources: [{ step: 'a' }, { step: 'b' }] }, ['a', report('a')], ['b', report('b')]);
  expect(selectReport(several)).toEqual({ state: 'ambiguous', why: '2 step values are code review reports (a, b), so none is chosen.' });
  expect(selectReport(details(undefined, ['draft', report('draft')]))).toMatchObject({ state: 'absent' });
});

test('an excerpt is cut from the retained text at the server placement, or says why there is none', () => {
  const anchor: SourceAnchor = { path: 'a/b.ts', commit: 'c0ffee', start_line: 11, end_line: 11 };
  const placed = (source: unknown) => ({ id: 'F', anchors: [{ role: 'location', index: 0, source }] }) as unknown as FindingInspection;
  const retained = steps(['pr', { files: { 'a/b.ts': 'ten\neleven\ntwelve\nthirteen\nfourteen\n' } }]);
  const at = { state: 'retained', step: 'pr', pointer: '/files/a~1b.ts', first_line: 10, changed: true };

  expect(excerpt(retained, placed(at), 'location', 0, anchor)).toEqual({
    changed: true,
    lines: [
      { no: 10, text: 'ten', hit: false },
      { no: 11, text: 'eleven', hit: true },
      { no: 12, text: 'twelve', hit: false },
      { no: 13, text: 'thirteen', hit: false },
    ],
  });
  expect(excerpt(retained, placed({ state: 'refused', reason: 'anchor_out_of_range' }), 'location', 0, anchor)).toEqual({
    why: 'No source shown: the lines are beyond the retained text.',
  });
  expect(excerpt(retained, placed({ ...at, pointer: '/files/other.ts' }), 'location', 0, anchor)).toHaveProperty('why');
  expect(excerpt(retained, placed(at), 'evidence', 0, anchor)).toHaveProperty('why');
});
