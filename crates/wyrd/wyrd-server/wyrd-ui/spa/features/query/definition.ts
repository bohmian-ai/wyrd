/** Pure reading and shaping of what the Workbench opens, edits, inserts and draws. */
import type { PlotTable } from '@spa/components/Charts';
import type {
  AnalyticsDefinition,
  AssetRevisionRef,
  DataTypeSpec,
  ParameterBinding,
  QueryDefinition,
  QueryParam,
  ScalarType,
  Visualization,
} from '@spa/generated/contracts';

export interface QueryRouteSearch {
  readonly tab?: string;
  readonly sql?: string;
  readonly params?: string | readonly unknown[];
  readonly asset?: string;
  readonly revision?: string | number;
  readonly from?: string;
  readonly to?: string;
}

export const DEFAULT_SQL = 'SELECT 1 AS ok';

export type WorkbenchDefinition = Exclude<AnalyticsDefinition, { kind: 'dashboard' }>;

/** What the page was asked to open. */
export type WorkbenchTarget =
  | { readonly source: 'draft'; readonly sql: string; readonly params: readonly QueryParam[] }
  | { readonly source: 'saved'; readonly id: string; readonly revision: number | null };

/** The query a bare `/query` opens. */
export const NEW_TARGET: WorkbenchTarget = { source: 'draft', sql: DEFAULT_SQL, params: [] };

export const targetKey = (target: WorkbenchTarget | null) => JSON.stringify(target);

/** The search that opens `target` again. */
export function targetSearch(target: WorkbenchTarget): QueryRouteSearch {
  if (target.source === 'saved') {
    return { asset: target.id, ...(target.revision === null ? {} : { revision: target.revision }) };
  }
  if (targetKey(target) === targetKey(NEW_TARGET)) return {};
  return { sql: target.sql, ...(target.params.length > 0 ? { params: JSON.stringify(target.params) } : {}) };
}

function scalarType(param: QueryParam): ScalarType {
  if (typeof param === 'boolean') return 'boolean';
  if (typeof param === 'number') return Number.isInteger(param) ? 'integer' : 'float';
  return 'string';
}

/** A new query over `sql`, with one variable per positional value it arrived with. */
export function draftDefinition(sql: string, params: readonly QueryParam[]): WorkbenchDefinition {
  const parameters = params.map(
    (param, index): ParameterBinding => ({
      binding: 'variable',
      name: `p${index + 1}`,
      value_type: scalarType(param),
      default: param,
    }),
  );
  return { kind: 'query', spec: { sql, ...(parameters.length > 0 ? { parameters } : {}) } };
}

export function savedReference(definition: AnalyticsDefinition): AssetRevisionRef | null {
  return definition.kind === 'chart' && 'saved' in definition.spec.query ? definition.spec.query.saved : null;
}

/** The SQL and bindings a definition runs, or null when only its reference knows them. */
export function ownQuery(definition: WorkbenchDefinition): QueryDefinition | null {
  if (definition.kind === 'query') return definition.spec;
  return 'inline' in definition.spec.query ? definition.spec.query.inline : null;
}

export function withQuery(definition: WorkbenchDefinition, query: QueryDefinition): WorkbenchDefinition {
  return definition.kind === 'query'
    ? { kind: 'query', spec: query }
    : { kind: 'chart', spec: { ...definition.spec, query: { inline: query } } };
}

/* ── Tables and columns ────────────────────────────────────────────────── */

export interface TableName {
  readonly namespace: string;
  readonly name: string;
}

export const fullName = (table: TableName) => `${table.namespace}.${table.name}`;

/** Every table is under this root, so labels leave it out and a typed prefix may too. */
const ROOT = 'bifrost.';
export const shortName = (qualified: string) => (qualified.startsWith(ROOT) ? qualified.slice(ROOT.length) : qualified);
export const namePrefix = (typed: string) => (typed === '' || typed.startsWith('bifrost') ? typed : `${ROOT}${typed}`);

/** The fully-qualified tables a statement names, in order. */
export function tablesIn(sql: string): readonly TableName[] {
  // ponytail: a name inside a string or comment also matches; it only picks which schema shows first.
  const names = new Set([...sql.matchAll(/\bbifrost\.\w+\.\w+\b/g)].map(([name]) => name));
  return [...names].map((name) => {
    const dot = name.lastIndexOf('.');
    return { namespace: name.slice(0, dot), name: name.slice(dot + 1) };
  });
}

/** Put a column's name into `sql` at `offset`, apart from the words beside it. */
export function insertColumn(sql: string, offset: number, column: string): { readonly sql: string; readonly cursor: number } {
  const at = Math.max(0, Math.min(sql.length, offset));
  const word = /[\w"$]/;
  const name = /^[a-z_][a-z0-9_]*$/.test(column) ? column : `"${column.replaceAll('"', '""')}"`;
  const text = `${word.test(sql.charAt(at - 1)) ? ' ' : ''}${name}`;
  const gap = word.test(sql.charAt(at)) ? ' ' : '';
  return { sql: `${sql.slice(0, at)}${text}${gap}${sql.slice(at)}`, cursor: at + text.length };
}

/** A column type as SQL readers know it → "Int64" / "Timestamp(Nanosecond)" / "List<Utf8>". */
export function typeLabel(type: DataTypeSpec): string {
  if (typeof type === 'string') return type;
  if ('FixedSizeBinary' in type) return `FixedSizeBinary(${type.FixedSizeBinary.len})`;
  if ('Timestamp' in type) return `Timestamp(${[type.Timestamp.unit, type.Timestamp.tz].filter(Boolean).join(', ')})`;
  if ('Time32' in type) return `Time32(${type.Time32.unit})`;
  if ('Time64' in type) return `Time64(${type.Time64.unit})`;
  if ('Decimal128' in type) return `Decimal128(${type.Decimal128.precision}, ${type.Decimal128.scale})`;
  if ('List' in type) return `List<${typeLabel(type.List.data_type)}>`;
  if ('Map' in type) return `Map<${typeLabel(type.Map.key.data_type)}, ${typeLabel(type.Map.value.data_type)}>`;
  return `Struct<${type.Struct.map((field) => `${field.name}: ${typeLabel(field.data_type)}`).join(', ')}>`;
}

export type TypeGroup = 'text' | 'number' | 'time' | 'nested';

/** What kind of value a type label holds, for both described columns and returned ones. */
export function typeGroup(label: string): TypeGroup {
  if (/^(U?Int|Float|Decimal)/.test(label)) return 'number';
  if (/^(Timestamp|Date|Time)/.test(label)) return 'time';
  if (/^(List|LargeList|Map|Struct|Variant)/.test(label)) return 'nested';
  return 'text';
}

/* ── Charts ────────────────────────────────────────────────────────────── */

/** How a result is drawn before it is saved as a chart. */
export interface ChartSketch {
  readonly visualization: Visualization;
  readonly unit: string | null;
}

/** `type` over the result's columns, keeping what `previous` already plots. */
export function visualizationOfType(
  type: Visualization['type'],
  previous: Visualization | null,
  columns: PlotTable['columns'] = [],
): Visualization {
  const named = (group: TypeGroup) => columns.filter((column) => typeGroup(column.type ?? '') === group);
  const plotted = previous?.type === 'timeseries' || previous?.type === 'bar' ? previous : null;
  const kept = plotted?.y ?? (previous?.type === 'stat' && previous.y ? [previous.y] : []);
  const y = kept.length > 0 ? kept : named('number').slice(0, 1).map((column) => column.name);
  const axis = type === 'timeseries' ? (named('time')[0] ?? columns[0]) : (named('text')[0] ?? columns[0]);
  const x = plotted?.x || axis?.name || '';
  switch (type) {
    case 'timeseries':
    case 'bar':
      return { type, x, y };
    case 'stat':
      return y.length > 0 ? { type, y: y[0] } : { type };
    case 'table':
      return { type };
    default: {
      const unhandled: never = type;
      return unhandled;
    }
  }
}

/** A first drawing of a query's result: over time, by category, one number, or the rows themselves. */
export function suggestVisualization(columns: PlotTable['columns']): Visualization {
  const groups = columns.map((column) => typeGroup(column.type ?? ''));
  if (!groups.includes('number')) return { type: 'table' };
  if (columns.length === 1) return visualizationOfType('stat', null, columns);
  if (groups.includes('time')) return visualizationOfType('timeseries', null, columns);
  return groups.includes('text') ? visualizationOfType('bar', null, columns) : { type: 'table' };
}
