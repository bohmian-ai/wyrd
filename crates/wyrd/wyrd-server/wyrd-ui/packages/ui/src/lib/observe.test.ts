import { expect, test } from 'vitest';
import type { Executor, QueryParam, WireRequest } from './contract.js';
import { loadPanel, type LoadContext } from './loaders.js';
import { loadExecutionCharts, loadExecutionDiscovery, loadRecordTable } from './observe.js';

const RANGE = { from: '2026-12-01T00:00:00.000Z', to: '2026-12-02T00:00:00.000Z' };
const SERVICE = { column: 'service_name', value: 'support-desk' };
const EXPRESSION = "(status = 'pending' OR verdict IS NULL) AND subject_name LIKE 'O''Brien%'";

/** An executor that answers every read empty and records each request it was sent. */
function recording() {
  const sent: WireRequest[] = [];
  const executor: Executor = {
    run: (async (requests: readonly WireRequest[]) => {
      sent.push(...requests);
      return requests.map((request) =>
        request.op === 'bifrost.validate_predicate'
          ? { ok: true, value: { expression: request.expression } }
          : { ok: true, value: { columns: [{ name: 'value' }, { name: 'n' }], rows: [], terminal: {} } }
      );
    }) as Executor['run']
  };
  const context: LoadContext = { executor, range: RANGE };
  return { sent, context };
}

const queries = (sent: readonly WireRequest[]) => sent.filter((each): each is Extract<WireRequest, { op: 'bifrost.query' }> => each.op === 'bifrost.query');

/**
 * A plan carries the bound condition in the WHERE of its outer executions
 * relation, before any GROUP BY, ORDER BY or LIMIT, with both literals bound
 * in order and never written into the SQL.
 */
function expectCondition(plan: { sql: string; params?: readonly QueryParam[] }) {
  const params = plan.params ?? [];
  const first = params.indexOf('pending') + 1;
  expect(params[first]).toBe("O'Brien%");
  const condition = `((status = $${first} OR verdict IS NULL) AND subject_name LIKE $${first + 1})`;
  const outerWhere = plan.sql.split(') AS executions WHERE ').at(-1)!;
  const beforeGrouping = outerWhere.split(/ GROUP BY | ORDER BY | LIMIT /)[0];
  expect(beforeGrouping).toContain(condition);
  expect(plan.sql).not.toContain('Brien');
}

test('verify binds the derived population', async () => {
  const filtered = { signal: 'executions', where: [SERVICE], where_sql: EXPRESSION, range: RANGE };
  const { sent, context } = recording();
  const panels = await Promise.all([
    loadPanel('RecordTable', filtered, context),
    loadPanel('RecordTable', { ...filtered, columns: ['recorded_at', 'service_name'], groupBy: 'service_name' }, context),
    loadPanel('FacetRail', { ...filtered, range: undefined, facets: ['service_name'] }, context)
  ]);
  for (const panel of panels) expect(panel).not.toHaveProperty('code');
  await loadExecutionDiscovery({ signal: 'executions', where: [SERVICE], where_sql: EXPRESSION, facets: ['verdict'] }, context);
  await loadExecutionCharts({ where: [SERVICE], where_sql: EXPRESSION, range: RANGE }, context);
  const plans = queries(sent);
  // A list, a grouped list, a facet; discovery's facet and two charts; two charts more.
  expect(plans).toHaveLength(8);
  for (const plan of plans) {
    expectCondition(plan);
    expect(plan.params).toContain('support-desk');
  }
  expect(sent.filter((each) => each.op === 'bifrost.validate_predicate')).toEqual([]);

  // Without an expression no condition is read; a Logs expression is still the server's to validate.
  const plain = recording();
  await loadPanel('RecordTable', { signal: 'executions', where: [SERVICE], range: RANGE }, plain.context);
  await loadExecutionCharts({ where: [SERVICE], range: RANGE }, plain.context);
  for (const plan of queries(plain.sent)) expect(plan.params).not.toContain('pending');
  const logs = recording();
  await loadPanel('RecordTable', { signal: 'logs', where_sql: "severity_text = 'ERROR'", range: RANGE }, logs.context);
  expect(logs.sent.map((each) => each.op)).toEqual(['bifrost.validate_predicate', 'bifrost.query']);
});

test('an invalid execution expression is refused before any read, at every entry', async () => {
  const { sent, context } = recording();
  const bad = "status = 'pending'; DROP TABLE x";
  const listed = await loadPanel('RecordTable', { signal: 'executions', where_sql: bad, range: RANGE }, context);
  expect(listed).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  expect((listed as { detail: string }).detail).toContain('where_sql');
  const rail = await loadPanel('FacetRail', { signal: 'executions', where_sql: bad, facets: ['status'] }, context);
  expect(rail).toMatchObject({ code: 'WYRD_SPEC_400_VALIDATION' });
  const charts = await loadExecutionCharts({ where_sql: bad, range: RANGE }, context);
  expect([charts.verdicts.result.state, charts.verifiers.result.state]).toEqual(['error', 'error']);
  const discovery = await loadExecutionDiscovery({ signal: 'executions', where_sql: bad, facets: ['status'] }, context);
  expect([discovery.facets.result.state, discovery.charts.verdicts.result.state]).toEqual(['error', 'error']);
  expect(sent).toEqual([]);
});

test('an exactly full first page reached backward reads once, newest first, with no newer page', async () => {
  // The read runs backward, oldest first: 50 rows from 00:01 to 00:50, none past the page.
  const minute = (n: number) => `2026-12-01T00:${String(n).padStart(2, '0')}:00.000Z`;
  const rows = Array.from({ length: 50 }, (_, index) => [minute(index + 1), `e${index + 1}`]);
  const sent: WireRequest[] = [];
  const executor: Executor = {
    run: (async (requests: readonly WireRequest[]) => {
      sent.push(...requests);
      return requests.map(() => ({ ok: true, value: { columns: [{ name: 'recorded_at' }, { name: 'execution_id' }], rows, terminal: {} } }));
    }) as Executor['run']
  };

  const loaded = await loadRecordTable({ signal: 'executions', before: [minute(51), 'e51'] }, { executor, range: RANGE });

  expect(queries(sent)).toHaveLength(1);
  if (loaded.result.state !== 'populated') throw new Error(`expected a populated page, got ${loaded.result.state}`);
  expect(loaded.result.data.rows.rows.map((row) => row[1])).toEqual(Array.from({ length: 50 }, (_, index) => `e${50 - index}`));
  expect(loaded.result.data.page).toEqual({ older: [minute(1), 'e1'], newer: undefined });
});
