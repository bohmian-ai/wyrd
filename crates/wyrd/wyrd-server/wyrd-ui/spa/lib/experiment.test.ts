// @vitest-environment node
import { expect, test } from 'vitest';
import type { HardwareSample, MetricPoint, ParameterValue } from '@spa/generated/contracts';
import {
  cardLabel,
  curvePoints,
  fmtDelta,
  fmtMetric,
  hardwareGroups,
  metricNames,
  parameterRows,
  parameterText,
  parameterType,
  runOrder,
  toggleRun,
} from './experiment';

test('parameters format their recorded type and value including false, zero, JSON, and absent', () => {
  expect(parameterType({ type: 'float', value: 0.1 })).toBe('float');
  expect(parameterType(undefined)).toBe('not recorded');
  expect(parameterText({ type: 'json', value: { layers: [64, 32] } })).toBe('{"layers":[64,32]}');
  expect(parameterText({ type: 'bool', value: false })).toBe('false');
  expect(parameterText({ type: 'int', value: 0 })).toBe('0');
  expect(parameterText({ type: 'str', value: 'adamw' })).toBe('adamw');
  expect(parameterText(undefined)).toBe('not recorded');
});

test('cardLabel formats an exact Card reference as name@version', () => {
  expect(cardLabel({ name: 'churn-model', version: '1.2.0' })).toBe('churn-model@1.2.0');
});

/** A 64-bit integer as the client decodes one a double cannot hold; the generated types call it a number. */
const exact = (value: bigint) => value as unknown as number;
const run = (parameters: Record<string, ParameterValue>) => ({ parameters });

test('compared parameters differ by type, value or absence, and never by key order or rounding', () => {
  const rows = parameterRows([
    run({
      same: { type: 'json', value: { a: 1, b: [exact(9223372036854775806n)] } },
      close: { type: 'int', value: exact(9223372036854775806n) },
      typed: { type: 'int', value: 1 },
      absent: { type: 'int', value: 0 },
    }),
    run({
      same: { type: 'json', value: { b: [exact(9223372036854775806n)], a: 1 } },
      close: { type: 'int', value: exact(9223372036854775807n) },
      typed: { type: 'float', value: 1 },
    }),
  ]);
  expect(rows.map(({ name, differs }) => [name, differs])).toEqual([
    ['absent', true],
    ['close', true],
    ['same', false],
    ['typed', true],
  ]);
  expect(rows[0].values).toEqual([{ type: 'int', value: 0 }, undefined]);
  expect(parameterText(rows[1].values[0])).toBe('9223372036854775806');
});

test('a measured zero, a tiny value and a change from the reference all read as themselves', () => {
  expect(fmtMetric(0)).toBe('0');
  expect(fmtMetric(0.00000012)).toBe('1.2e-7');
  expect(fmtDelta(0.3, 0.1)).toBe('+0.2');
  expect(fmtDelta(0, 0.5)).toBe('−0.5');
  expect(fmtDelta(0.5, 0.5)).toBe('0');
});

test('the selection keeps its order, drops a repeat and holds at most three Runs', () => {
  expect(toggleRun(['b', 'a'], 'c')).toEqual(['b', 'a', 'c']);
  expect(toggleRun(['b', 'a', 'c'], 'd')).toEqual(['b', 'a', 'c']);
  expect(toggleRun(['b', 'a', 'c'], 'a')).toEqual(['b', 'c']);
});

test('a listing order names a metric that itself holds a colon', () => {
  expect(runOrder('asc:metric:eval:loss')).toEqual({ by: 'metric', name: 'eval:loss', direction: 'asc' });
  expect(runOrder(undefined)).toEqual({ by: 'started_at', direction: 'desc' });
});

test('metrics most Runs share come first, and elapsed curves run in time order', () => {
  const point = (name: string, step: number, second: number, value = step): MetricPoint => ({
    name,
    step,
    value,
    timestamp: `2026-12-01T00:00:0${second}Z`,
    recorded_at: '2026-12-01T00:01:00Z',
  });
  expect(metricNames([{ metrics: [point('a', 1, 1), point('z', 1, 1)] }, { metrics: [point('z', 1, 1)] }])).toEqual(['z', 'a']);
  const recorded = [point('z', 1, 5), point('z', 2, 3)];
  expect(curvePoints(recorded, 'step', '2026-12-01T00:00:00Z').map(({ x }) => x)).toEqual([1, 2]);
  expect(curvePoints(recorded, 'elapsed', '2026-12-01T00:00:00Z')).toEqual([
    { x: 3000, y: 2 },
    { x: 5000, y: 1 },
  ]);
});

test('hardware groups resources and leaves a gap where the producer had no sample', () => {
  const sample = (name: string, second: number, value: number): HardwareSample => ({
    name,
    value,
    observed_at: `2026-12-01T00:00:0${second}Z`,
    run_sequence: 1,
    record_ordinal: 0,
  });
  const groups = hardwareGroups(
    [
      sample('network.bytes_recv', 2, 0),
      sample('cpu.cpu_percent_per_core.10', 1, 5),
      sample('cpu.cpu_percent_per_core.2', 1, 7),
      sample('gpu.power', 1, 9),
    ],
    {
      enabled: true,
      measurements: [],
      limitations: [{ measurement: 'network.bytes_recv', reason: 'no baseline', observed_at: '2026-12-01T00:00:01Z' }],
    },
    '2026-12-01T00:00:00Z',
  );
  expect(groups.map(({ title, unit }) => [title, unit])).toEqual([
    ['CPU cores', 'percent'],
    ['Network', 'bytes_per_interval'],
    ['Other measurements', null],
  ]);
  expect(groups[0].series.map(({ name }) => name)).toEqual(['cpu.cpu_percent_per_core.2', 'cpu.cpu_percent_per_core.10']);
  expect(groups[1].series[0].points).toEqual([
    { x: 1000, y: null },
    { x: 2000, y: 0 },
  ]);
});
