import { expect, test } from 'vitest';
import type { QueryResult } from './contract.js';
import {
  HARDWARE_PAGE,
  MAX_EXPERIMENT_READS,
  OUTPUT_ROWS,
  TABLE_PAGE,
  cardLabel,
  hardwareAfter,
  parameterText,
  parameterType,
  planExperimentRead,
  tablesAfter,
  validateExperimentReads,
  type ExperimentRead
} from './experiment.js';

const EXPERIMENT = 'exp_01';
const RUN = '0190f3a2-7c1e-7000-8000-000000000001';

function page(rows: unknown[][]): QueryResult {
  return { columns: [], rows, terminal: {} } as unknown as QueryResult;
}

function valid(reads: unknown): ExperimentRead[] {
  const checked = validateExperimentReads(reads);
  if (!Array.isArray(checked)) throw new Error(`refused: ${checked.detail}`);
  return checked;
}

test('every closed read validates and plans onto its owner', () => {
  const reads = valid([
    { read: 'runs', query: { experiment: { name: 'churn' }, limit: 50 } },
    { read: 'run', run_id: RUN },
    { read: 'metric', run_id: RUN, name: 'val/loss', query: { order: 'step' } },
    { read: 'files', run_id: RUN, query: { search: 'roc', cursor: 'c1' } },
    { read: 'preview', card_uid: 'art_1', relative_path: 'plots/roc.png', selection: { kind: 'text' } },
    { read: 'tables', experiment_uid: EXPERIMENT, run_id: RUN }
  ]);
  expect(reads.map(planExperimentRead)).toEqual([
    { op: 'experiments.search_runs', experiment: { name: 'churn' }, limit: 50 },
    { op: 'experiments.get_run', run_id: RUN },
    { op: 'experiments.metric_history', run_id: RUN, name: 'val/loss', order: 'step' },
    { op: 'experiments.run_files', run_id: RUN, search: 'roc', cursor: 'c1' },
    { op: 'cards.preview_file', card_uid: 'art_1', relative_path: 'plots/roc.png', selection: { kind: 'text' } },
    expect.objectContaining({ op: 'bifrost.query', params: [EXPERIMENT, RUN], max_rows: TABLE_PAGE })
  ]);
});

test('reads outside the closed set, empty batches and oversized batches are refused naming the read and field', () => {
  expect(validateExperimentReads([])).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(validateExperimentReads('runs')).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  const many = Array.from({ length: MAX_EXPERIMENT_READS + 1 }, () => ({ read: 'run', run_id: RUN }));
  expect(validateExperimentReads(many)).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect(validateExperimentReads([{ read: 'run', run_id: RUN }, { read: 'sql', sql: 'SELECT 1' }])).toMatchObject({
    code: 'WYRD_SPEC_400_VALIDATION',
    detail: expect.stringContaining('Experiment reads.1')
  });
  expect(validateExperimentReads([{ read: 'run', run_id: RUN, sql: 'x' }])).toMatchObject({ detail: expect.stringContaining('Experiment reads.0') });
});

test('identities that would reach generated SQL are refused before planning', () => {
  const refused = [
    { read: 'hardware', experiment_uid: "x' OR '1'='1", run_id: RUN },
    { read: 'output', table_name: 'bifrost.t; DROP TABLE x', run_id: RUN },
    { read: 'output', table_name: 'Bifrost.Datasets', run_id: RUN },
    { read: 'output', table_name: 'predictions', run_id: RUN },
    { read: 'judgments', models: [], since: '2026-01-01T00:00:00Z' },
    { read: 'tables', experiment_uid: 'exp 1', run_id: RUN },
    { read: 'hardware', experiment_uid: EXPERIMENT, run_id: RUN, after: ['yesterday', 1, 2] }
  ];
  for (const read of refused) expect(validateExperimentReads([read]), JSON.stringify(read)).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
});

test('hardware pages bind identities and continue strictly after the last sample', () => {
  const [first, next] = valid([
    { read: 'hardware', experiment_uid: EXPERIMENT, run_id: RUN },
    { read: 'hardware', experiment_uid: EXPERIMENT, run_id: RUN, after: ['2026-12-01T10:00:00.000000+00:00', '7', 3] }
  ]).map(planExperimentRead);
  expect(first).toMatchObject({ op: 'bifrost.query', params: [EXPERIMENT, RUN], max_rows: HARDWARE_PAGE });
  expect(next).toMatchObject({ op: 'bifrost.query', params: [EXPERIMENT, RUN, '2026-12-01T10:00:00.000000+00:00', 7, 3] });
  if (first.op !== 'bifrost.query' || next.op !== 'bifrost.query') throw new Error('hardware plans a query');
  expect(first.sql).not.toContain(EXPERIMENT);
  expect(first.sql).toMatch(/ORDER BY observed_at, run_sequence, record_ordinal LIMIT 2000$/);
  expect(next.sql).toContain('observed_at > $3::timestamptz');
});

test('a full hardware page continues from its last sample and a short page ends', () => {
  const rows = Array.from({ length: HARDWARE_PAGE }, (_, index) => ['cpu.cpu_percent_utilization', 10, `2026-12-01T10:00:${String(index % 60).padStart(2, '0')}+00:00`, 1, index]);
  rows[HARDWARE_PAGE - 1] = ['memory.used_memory', 5, '2026-12-01T10:59:59.123456+00:00', 4, 9];
  const after = hardwareAfter(page(rows));
  expect(after).toEqual(['2026-12-01T10:59:59.123456+00:00', 4, 9]);
  expect(valid([{ read: 'hardware', experiment_uid: EXPERIMENT, run_id: RUN, after }])).toHaveLength(1);
  expect(hardwareAfter(page(rows.slice(1)))).toBeUndefined();
});

test('judgments bind every exact Model version and continue newest first', () => {
  const [first, next] = valid([
    { read: 'judgments', models: ['m1', 'm2'], since: '2026-11-01T00:00:00Z' },
    { read: 'judgments', models: ['m1'], since: '2026-11-01T00:00:00Z', after: ['2026-11-30T00:00:00Z', 'ex_9'] }
  ]).map(planExperimentRead);
  expect(first).toMatchObject({ params: ['2026-11-01T00:00:00Z', 'm1', 'm2'] });
  expect(next).toMatchObject({ params: ['2026-11-01T00:00:00Z', 'm1', '2026-11-30T00:00:00Z', 'ex_9'] });
  if (first.op !== 'bifrost.query' || next.op !== 'bifrost.query') throw new Error('judgments plan a query');
  expect(first.sql).toContain('subject_card_uid IN ($2, $3)');
  expect(next.sql).toContain('recorded_at < $3::timestamptz');
});

test('a native output previews only the exact Run rows of its recorded table, bounded', () => {
  const [output] = valid([{ read: 'output', table_name: 'bifrost.datasets.predictions', run_id: RUN }]).map(planExperimentRead);
  expect(output).toMatchObject({ op: 'bifrost.query', params: [RUN], max_rows: OUTPUT_ROWS });
  if (output.op !== 'bifrost.query') throw new Error('output plans a query');
  expect(output.sql).toBe(`SELECT * FROM bifrost.datasets.predictions WHERE run_id = $1 LIMIT ${OUTPUT_ROWS}`);
});

test('native table references are each path current selection, paged by path', () => {
  const [first, next] = valid([
    { read: 'tables', experiment_uid: EXPERIMENT, run_id: RUN },
    { read: 'tables', experiment_uid: EXPERIMENT, run_id: RUN, after: 'tables/predictions' }
  ]).map(planExperimentRead);
  if (first.op !== 'bifrost.query' || next.op !== 'bifrost.query') throw new Error('tables plan a query');
  expect(first.sql).toContain('FROM bifrost.experiments.artifacts');
  expect(first.sql).toContain('PARTITION BY path ORDER BY run_sequence DESC, record_ordinal DESC');
  expect(first.sql).toContain("kind = 'table'");
  expect(first.sql).toMatch(new RegExp(`ORDER BY path LIMIT ${TABLE_PAGE}$`));
  expect(next.params).toEqual([EXPERIMENT, RUN, 'tables/predictions']);
  expect(next.sql).toContain('path > $3');
});

test('a native table lookup by path binds the path and reads only its current reference', () => {
  const [lookup] = valid([{ read: 'tables', experiment_uid: EXPERIMENT, run_id: RUN, path: "tables/o'brien" }]).map(planExperimentRead);
  expect(lookup).toMatchObject({ op: 'bifrost.query', params: [EXPERIMENT, RUN, "tables/o'brien"], max_rows: 1 });
  if (lookup.op !== 'bifrost.query') throw new Error('a table lookup plans a query');
  expect(lookup.sql).not.toContain("o'brien");
  expect(lookup.sql).toContain('AND path = $3) AS outputs');
  expect(lookup.sql).toContain('PARTITION BY path ORDER BY run_sequence DESC, record_ordinal DESC');
  expect(lookup.sql).toMatch(/WHERE selection = 1 AND kind = 'table' LIMIT 1$/);
  for (const read of [
    { read: 'tables', experiment_uid: EXPERIMENT, run_id: RUN, path: '' },
    { read: 'tables', experiment_uid: EXPERIMENT, run_id: RUN, path: 'tables/a', after: 'tables/0' }
  ])
    expect(validateExperimentReads([read]), JSON.stringify(read)).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
});

test('a full table-reference page continues after its last path and a short page ends', () => {
  const rows = Array.from({ length: TABLE_PAGE }, (_, index) => [`t/${String(index).padStart(3, '0')}`, `uid${index}`, 'bifrost.datasets.p', '2026-12-01T00:00:00+00:00']);
  expect(tablesAfter(page(rows))).toBe(`t/${String(TABLE_PAGE - 1).padStart(3, '0')}`);
  expect(tablesAfter(page(rows.slice(1)))).toBeUndefined();
});

test('parameters read as their recorded type and value, and an absent one says so', () => {
  expect(parameterType({ type: 'float', value: 0.1 })).toBe('float');
  expect(parameterType(undefined)).toBe('not recorded');
  expect(parameterText({ type: 'json', value: { layers: [64, 32] } })).toBe('{"layers":[64,32]}');
  expect(parameterText({ type: 'bool', value: false })).toBe('false');
  expect(parameterText({ type: 'int', value: 0 })).toBe('0');
  expect(parameterText(undefined)).toBe('not recorded');
});

test('an exact Card reference reads as name@version', () => {
  expect(cardLabel({ name: 'churn-model', version: '1.2.0' })).toBe('churn-model@1.2.0');
});
