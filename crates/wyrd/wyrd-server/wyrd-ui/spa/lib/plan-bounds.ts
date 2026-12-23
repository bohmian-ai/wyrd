/**
 * Pure EXPLAIN logical/physical plan time-bound detector preserved from
 * `spike.integration.test.ts:750` for analytical plan verification in 004+.
 */

export interface PlanLine {
  readonly depth: number;
  readonly text: string;
}

const TIME_BOUNDS = [
  { table: 'execution_inputs', column: 'recorded_at' },
  { table: 'execution_events', column: 'occurred_at' },
  { table: 'results', column: 'ended_at' },
] as const;

export const REQUIRED_BOUNDS = [
  'execution_inputs.recorded_at lower',
  'execution_inputs.recorded_at upper',
  'execution_events.occurred_at lower',
  'results.ended_at lower',
] as const;

export const INPUT_LOWER_BOUND =
  /[\w.]*\brecorded_at(?:@\d+)?\s*>=?\s*(?:TimestampMicrosecond\(\d+, (?:None|Some\("[^"]*"\))\)|\d+)/g;

export function isScan(line: PlanLine): boolean {
  return /^(?:TableScan:|\w*(?:Scan|Source)\w*Exec:|ParquetExec:)/.test(line.text);
}

export function predicateOf(line: PlanLine): string {
  if (/^Filter(?:Exec)?:/.test(line.text)) return line.text;
  const pushed = /\b(?:full_filters|partial_filters|filters|predicate)\s*[:=]/.exec(line.text);
  return isScan(line) && pushed ? line.text.slice(pushed.index) : '';
}

export function sidesOf(predicate: string, column: string): { lower: boolean; upper: boolean } {
  const name = `\\b${column.replace('.', '\\.')}(?:@\\d+)?\\b`;
  return {
    lower: new RegExp(`${name}\\s*>|<(?!>)=?\\s*[\\w.]*${name}`).test(predicate),
    upper: new RegExp(`${name}\\s*<(?!>)|(?<!<)>=?\\s*[\\w.]*${name}`).test(predicate),
  };
}

export function boundsIn(lines: readonly PlanLine[], type: 'logical_plan' | 'physical_plan'): string[] {
  return TIME_BOUNDS.flatMap(({ table, column }) => {
    const name = type === 'logical_plan' ? `${table}.${column}` : column;
    return (['lower', 'upper'] as const)
      .filter((side) => lines.some((line) => sidesOf(predicateOf(line), name)[side]))
      .map((side) => `${table}.${column} ${side}`);
  });
}

export function missingBounds(lines: readonly PlanLine[], type: 'logical_plan' | 'physical_plan'): string[] {
  const present = boundsIn(lines, type);
  return REQUIRED_BOUNDS.filter((bound) => !present.includes(bound));
}

export function unboundedScans(lines: readonly PlanLine[]): number {
  return lines.filter(
    (line) => isScan(line) && !TIME_BOUNDS.some(({ column }) => sidesOf(predicateOf(line), column).lower),
  ).length;
}

export function withoutInputLowerBound(lines: readonly PlanLine[]): PlanLine[] {
  return lines.map((line) => ({ ...line, text: line.text.replace(INPUT_LOWER_BOUND, 'TRUE') }));
}
