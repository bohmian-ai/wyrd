import { expect, test } from 'vitest';
import { EXECUTION_FIELDS, EXECUTION_WHERE_BYTES, executionSql, executionWhereProblem, parseExecutionWhere } from './schemas.js';

/** The SQL and ordered binds of `text`, binding from `$1`. */
function sql(text: string) {
  const params: string[] = [];
  const parsed = parseExecutionWhere(text);
  return parsed && { sql: executionSql(parsed, (value) => `$${params.push(value)}`), params };
}

test('the grammar names exactly the 23 execution fields', () => {
  expect(EXECUTION_FIELDS).toHaveLength(23);
  for (const field of EXECUTION_FIELDS) expect(executionWhereProblem(`${field} IS NULL`)).toBeUndefined();
  expect(executionWhereProblem("pull_request = 'p#1'")).toBe('pull_request is not an execution field');
});

test('each operator family binds its literals in order from fixed operators', () => {
  expect(sql("STATUS = 'a' and verdict != 'b' AND origin <> 'c'")).toEqual({ sql: '((status = $1 AND verdict <> $2) AND origin <> $3)', params: ['a', 'b', 'c'] });
  expect(sql("run_id < 'a' OR run_id <= 'b' OR run_id > 'c' OR run_id >= 'd'")?.sql).toBe('(((run_id < $1 OR run_id <= $2) OR run_id > $3) OR run_id >= $4)');
  expect(sql('verdict IS NULL AND result_id is not null')?.sql).toBe('(verdict IS NULL AND result_id IS NOT NULL)');
  expect(sql("status IN ('pending', 'running') AND origin NOT IN ('direct')")).toEqual({ sql: '(status IN ($1, $2) AND origin NOT IN ($3))', params: ['pending', 'running', 'direct'] });
  expect(sql("subject_name BETWEEN 'a' AND 'm' AND run_id NOT BETWEEN 'x' AND 'z'")?.sql).toBe('(subject_name BETWEEN $1 AND $2 AND run_id NOT BETWEEN $3 AND $4)');
  expect(sql("subject_name LIKE 'O''Brien%' OR subject_name NOT ILIKE '%x'")).toEqual({ sql: '(subject_name LIKE $1 OR subject_name NOT ILIKE $2)', params: ["O'Brien%", '%x'] });
  expect(sql("recorded_at >= '2026-12-01T00:00:00Z' AND ended_at BETWEEN '2026-12-01 00:00:00.123456+00:00' AND '2026-12-02T00:00:00-05:00'")).toEqual({
    sql: '(recorded_at >= $1::timestamptz AND ended_at BETWEEN $2::timestamptz AND $3::timestamptz)',
    params: ['2026-12-01T00:00:00Z', '2026-12-01 00:00:00.123456+00:00', '2026-12-02T00:00:00-05:00']
  });
  expect(sql("window_start IN ('2026-12-01T00:00:00Z')")?.sql).toBe('window_start IN ($1::timestamptz)');
  expect(sql("ended_at = '2028-02-29 23:59:59.123456789+05:30'")?.sql).toBe('ended_at = $1::timestamptz');
});

test('NOT binds tighter than AND, AND tighter than OR, and parentheses group', () => {
  expect(sql("status = 'a' OR status = 'b' AND NOT verdict = 'c'")?.sql).toBe('(status = $1 OR (status = $2 AND NOT (verdict = $3)))');
  expect(sql("(status = 'a' OR status = 'b') AND NOT (verdict = 'c' OR verdict IS NULL)")?.sql).toBe('((status = $1 OR status = $2) AND NOT ((verdict = $3 OR verdict IS NULL)))');
  const deep = `${'('.repeat(4000)}status = 'a'${')'.repeat(4000)}`;
  expect(sql(deep)?.sql).toBe('status = $1');
});

test('blank is none and the limit counts UTF-8 bytes before trimming', () => {
  expect(parseExecutionWhere('   ')).toBeUndefined();
  // `subject_name = ''` is 17 bytes; each é is two.
  const sized = (bytes: number) => `subject_name = '${'é'.repeat((bytes - 17) / 2)}'`;
  expect(new TextEncoder().encode(sized(EXECUTION_WHERE_BYTES + 1)).length).toBe(EXECUTION_WHERE_BYTES + 1);
  expect(executionWhereProblem(`${sized(EXECUTION_WHERE_BYTES - 1)} `)).toBeUndefined();
  expect(executionWhereProblem(sized(EXECUTION_WHERE_BYTES + 1))).toBe('at most 8192 UTF-8 bytes');
  expect(executionWhereProblem(`${sized(EXECUTION_WHERE_BYTES - 1)}  `)).toBe('at most 8192 UTF-8 bytes');
  expect(executionWhereProblem(' '.repeat(EXECUTION_WHERE_BYTES + 1))).toBe('at most 8192 UTF-8 bytes');
});

test('statements, subqueries, comments, parameters, functions and malformed input are refused', () => {
  const refused: [string, string][] = [
    ["status = 'a'; DROP TABLE x", 'statement delimiters'],
    ['status IN (SELECT status FROM x)', 'subqueries'],
    ["status = 'a' -- x", 'comments'],
    ["status = 'a' /* x */", 'comments'],
    ['status = $1', 'parameters'],
    ["lower(status) = 'a'", 'functions'],
    ["executions.status = 'a'", 'qualified'],
    ['"status" = \'a\'', 'quoted names'],
    ["secret = 'a'", 'not an execution field'],
    ['status = 1', 'quoted text'],
    ['status = NULL', 'IS NULL'],
    ["recorded_at = 'yesterday'", 'with a zone'],
    ["recorded_at = '2026-12-01T00:00:00'", 'with a zone'],
    ["recorded_at = '2026-02-30T00:00:00Z'", 'with a zone'],
    ["recorded_at = '2026-13-01T00:00:00Z'", 'with a zone'],
    ["recorded_at = '2026-12-01T24:00:00Z'", 'with a zone'],
    ["recorded_at = '2026-12-01T00:60:00Z'", 'with a zone'],
    ["recorded_at = '2026-12-01T00:00:00+16:00'", 'with a zone'],
    ["started_at LIKE '2026%'", 'patterns match text'],
    ["status = 'a' status = 'b'", 'after a complete test'],
    ["status = 'a' AND", 'ends before'],
    ["(status = 'a'", 'unbalanced ('],
    ["status = 'a')", 'unbalanced )'],
    ["status = 'a", 'not closed'],
    ['status IN ()', 'quoted text'],
    ["status = 'a' || 'b'", 'unsupported syntax'],
    ['status', 'expected a comparison']
  ];
  for (const [text, reason] of refused) expect(executionWhereProblem(text), text).toContain(reason);
});
