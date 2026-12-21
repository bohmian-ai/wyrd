// @vitest-environment node
import { expect, test } from 'vitest';
import { missingBounds, unboundedScans, withoutInputLowerBound } from './plan-bounds';

test('the time-bound check needs both input bounds and each lower bound, in either operand order', () => {
  const plan = (...texts: string[]) => texts.map((text, depth) => ({ depth, text }));
  const logical = (inputs: string) =>
    plan(
      `Filter: ${inputs}`,
      'TableScan: bifrost.verification.execution_events projection=[occurred_at], partial_filters=[bifrost.verification.execution_events.occurred_at >= TimestampMicrosecond(1, None)]',
      'Filter: TimestampMicrosecond(1, None) <= bifrost.verification.results.ended_at',
    );
  const physical = (inputs: string) =>
    plan(
      `DataSourceExec: file_groups={1 group}, file_type=vortex, predicate: ${inputs}`,
      'FilterExec: occurred_at@6 > 1',
      'DataSourceExec: file_groups={1 group}, predicate: 1 < ended_at@3',
    );
  const both =
    'bifrost.verification.execution_inputs.recorded_at >= TimestampMicrosecond(1, None) AND TimestampMicrosecond(2, None) > bifrost.verification.execution_inputs.recorded_at';
  expect(missingBounds(logical(both), 'logical_plan')).toEqual([]);
  expect(missingBounds(physical('1 <= recorded_at@5 AND recorded_at@5 <= 2'), 'physical_plan')).toEqual([]);
  expect(
    missingBounds(logical('bifrost.verification.execution_inputs.recorded_at < TimestampMicrosecond(2, None)'), 'logical_plan'),
  ).toEqual(['execution_inputs.recorded_at lower']);
  expect(missingBounds(physical('recorded_at@5 < 2'), 'physical_plan')).toEqual([
    'execution_inputs.recorded_at lower',
  ]);
  expect(missingBounds(physical('2 > recorded_at@5 AND recorded_at@5 <> 1'), 'physical_plan')).toEqual([
    'execution_inputs.recorded_at lower',
  ]);
  expect(missingBounds(physical('recorded_at@5 >= 1'), 'physical_plan')).toEqual([
    'execution_inputs.recorded_at upper',
  ]);
  expect(missingBounds(withoutInputLowerBound(logical(both)), 'logical_plan')).toEqual([
    'execution_inputs.recorded_at lower',
  ]);
  expect(
    missingBounds(
      plan('FilterExec: recorded_at@5 >= 1 AND recorded_at@5 < 2 AND occurred_at@6 < 3 AND 4 >= ended_at@3'),
      'physical_plan',
    ),
  ).toEqual(['execution_events.occurred_at lower', 'results.ended_at lower']);
  expect(unboundedScans(physical('recorded_at@5 < 2'))).toBe(1);
  expect(unboundedScans(physical('recorded_at@5 >= 1 AND recorded_at@5 < 2'))).toBe(0);
});
