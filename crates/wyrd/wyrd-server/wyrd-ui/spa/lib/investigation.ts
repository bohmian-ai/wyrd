/**
 * Shareable investigation state: strict URL parsing for every investigation
 * route, and the one lifecycle that applies filter edits and refreshes a live
 * window.
 *
 * A parser never drops or repairs a malformed parameter, and Verify and Observe
 * refuse one they do not define. It returns the problem instead, so a page
 * refuses to read anything rather than reading a different population than the
 * link names. Parsed values are canonical and JSON-safe: parsing a parsed value
 * returns it unchanged.
 */
import { useEffect, useRef, useState } from 'react';
import { useLocation, useNavigate } from '@tanstack/react-router';
import {
  hashKey,
  useQueryClient,
  type FetchQueryOptions,
  type QueryClient,
  type QueryKey,
} from '@tanstack/react-query';
import type {
  CardKind,
  CardLifecycleStatus,
  ExecutionDetailTab,
  ObserveFilter,
  ObserveLogDetailRequest,
  ObserveMetricAggregation,
  ObserveMetricIdentity,
  ObserveShortLinkState,
  ObserveSortDirection,
  ObserveTraceSortField,
  QueryParam,
  RumExplorerTab,
  RunStatus,
  TraceLogScope,
  TraceOriginState,
  TraceOriginTab,
  TraceShortLinkState,
  TraceViewKind,
  VerifyFacetField,
  VerifyFilter,
  VerifyGroupBy,
  VerifyShortLinkState,
  VerifySortDirection,
  VerifySortField,
} from '@spa/generated/contracts';
import { fmtNumber } from './format';
import { shownProblem, type ShownProblem } from './problems';
import { parseInstantNanos, presetRange, slideRangeToNow, validateUtcRange, type UtcRange } from './time';

/* ── Parsing primitives ────────────────────────────────────────────────── */

export type SearchResult<T> =
  | { readonly ok: true; readonly value: T }
  | { readonly ok: false; readonly problem: ShownProblem };

export type RawSearch = Readonly<Record<string, unknown>>;

const MAX_PREDICATE_BYTES = 8_192;
const TRACE_ID = /^[0-9a-f]{32}$/;
const SPAN_ID = /^[0-9a-f]{16}$/;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;
const CURSOR = /^[A-Za-z0-9_-]{1,4096}$/;
const LINK_ID = /^[A-Za-z0-9_-]{8,64}$/;

class SearchError extends Error {
  readonly problem: ShownProblem;

  constructor(problem: ShownProblem) {
    super(problem.title);
    this.problem = problem;
  }
}

function refuse(name: string, detail: string): never {
  throw new SearchError({
    code: 'WYRD_SPEC_400_VALIDATION',
    status: 400,
    title: 'Invalid link parameter',
    detail: `\`${name}\` ${detail}`,
  });
}

function attempt<T>(parse: () => T): SearchResult<T> {
  try {
    return { ok: true, value: parse() };
  } catch (cause) {
    if (cause instanceof SearchError) return { ok: false, problem: cause.problem };
    throw cause;
  }
}

/** Parse one URL value as JSON, refusing numbers a JavaScript number cannot represent exactly. */
export function parseSearchValue(text: string): unknown {
  const value: unknown = JSON.parse(text);
  if (typeof value === 'number' && String(value) !== text) throw new SyntaxError('Inexact number');
  return value;
}

function isRecord(value: unknown): value is RawSearch {
  return typeof value === 'object' && value !== null && !Array.isArray(value);
}

/** The router decodes `12` and `true` into primitives; both convert back to exactly the text supplied. */
function scalarText(name: string, value: unknown): string {
  if (typeof value === 'string') return value;
  if (typeof value === 'number' || typeof value === 'boolean') return String(value);
  return refuse(name, 'must be a single value.');
}

/** A present value including the empty string, or `undefined` when absent. */
function rawText(raw: RawSearch, name: string): string | undefined {
  return raw[name] === undefined ? undefined : scalarText(name, raw[name]);
}

function text(raw: RawSearch, name: string): string | undefined {
  const value = rawText(raw, name);
  return value === '' ? refuse(name, 'must not be empty.') : value;
}

function matching(raw: RawSearch, name: string, pattern: RegExp, expected: string): string | undefined {
  const value = text(raw, name);
  return value !== undefined && !pattern.test(value) ? refuse(name, `must be ${expected}.`) : value;
}

const cursor = (raw: RawSearch, name: string) => matching(raw, name, CURSOR, 'a page cursor returned by Wyrd');
const uuid = (raw: RawSearch, name: string) => matching(raw, name, UUID, 'a UUID');
const traceId = (raw: RawSearch, name: string) =>
  matching(raw, name, TRACE_ID, 'exactly 32 lowercase hexadecimal characters');
const spanId = (raw: RawSearch, name: string) =>
  matching(raw, name, SPAN_ID, 'exactly 16 lowercase hexadecimal characters');

function choice<T extends string>(name: string, value: string, allowed: readonly T[]): T {
  return allowed.find((each) => each === value) ?? refuse(name, `must be one of ${allowed.join(', ')}.`);
}

function oneOf<T extends string>(raw: RawSearch, name: string, allowed: readonly T[]): T | undefined {
  const value = text(raw, name);
  return value === undefined ? undefined : choice(name, value, allowed);
}

function integer(raw: RawSearch, name: string, minimum: number): number | undefined {
  const value = text(raw, name);
  if (value === undefined) return undefined;
  const parsed = Number(value);
  return /^\d+$/.test(value) && Number.isSafeInteger(parsed) && parsed >= minimum
    ? parsed
    : refuse(name, `must be a whole number of at least ${minimum}.`);
}

function milliseconds(raw: RawSearch, name: string): number | undefined {
  const value = text(raw, name);
  if (value === undefined) return undefined;
  const parsed = Number(value);
  return /^\d+(\.\d+)?$/.test(value) && Number.isFinite(parsed)
    ? parsed
    : refuse(name, 'must be a non-negative number of milliseconds.');
}

/** Values in supplied order without repeats. One bare value is a list of one, commas included. */
function orderedList(raw: RawSearch, name: string): string[] | undefined {
  const value = raw[name];
  if (value === undefined) return undefined;
  if (!Array.isArray(value)) {
    const single = text(raw, name);
    return single === undefined ? undefined : [single];
  }
  return [...new Set(value.map((each) => scalarText(name, each)))];
}

/** An unordered selection: equal selections are equal arrays, and an empty one is absent. */
function selection(raw: RawSearch, name: string): string[] | undefined {
  const values = orderedList(raw, name);
  return values?.length ? values.sort() : undefined;
}

function mapped(
  raw: RawSearch,
  name: string,
  codes: Readonly<Record<string, string>>,
): string[] | undefined {
  const values = selection(raw, name)?.map((value) =>
    Object.hasOwn(codes, value)
      ? codes[value]
      : refuse(name, `must be one of ${Object.keys(codes).join(', ')}.`),
  );
  return values && [...new Set(values)].sort();
}

/** An open-facet list, where `[]` (or an empty value) means every facet was deliberately closed. */
function facetList<T extends string>(raw: RawSearch, name: string, allowed: readonly T[]): T[] | undefined {
  if (raw[name] === '') return [];
  return orderedList(raw, name)
    ?.map((value) => choice(name, value, allowed))
    .sort();
}

/** Only `0` is meaningful: an open rail is the absent default. */
function closedFlag(raw: RawSearch, name: string): 0 | undefined {
  const value = text(raw, name);
  if (value === undefined || value === '1') return undefined;
  return value === '0' ? 0 : refuse(name, 'must be 0 or 1.');
}

function setFlag(raw: RawSearch, name: string): 1 | undefined {
  const value = text(raw, name);
  if (value === undefined || value === '0') return undefined;
  return value === '1' ? 1 : refuse(name, 'must be 0 or 1.');
}

function range(raw: RawSearch): Partial<UtcRange> {
  const from = rawText(raw, 'from');
  const to = rawText(raw, 'to');
  if (from === undefined && to === undefined) return {};
  const checked = validateUtcRange(from, to);
  if (!checked.ok) throw new SearchError(checked.problem);
  return checked.range;
}

/** The predicate exactly as written; its size is judged before anything is trimmed. */
function predicate(raw: RawSearch, name: string): string | undefined {
  const value = rawText(raw, name);
  if (value === undefined) return undefined;
  const bytes = new TextEncoder().encode(value).length;
  if (bytes > MAX_PREDICATE_BYTES) {
    throw new SearchError({
      code: 'WYRD_VALA_400_QUERY_INVALID_SQL',
      status: 400,
      title: 'Invalid SQL predicate',
      detail: `The predicate is ${bytes} bytes; the limit is ${MAX_PREDICATE_BYTES} raw UTF-8 bytes.`,
    });
  }
  return value.trim() ? value : undefined;
}

/** Drop absent members, so a value's JSON is its identity. */
function present<T extends object>(value: T): T {
  return Object.fromEntries(Object.entries(value).filter(([, member]) => member !== undefined)) as T;
}

/**
 * The parsed members of a route's whole search, refusing a parameter the route
 * does not define: ignoring one would open a wider population than the link names.
 */
function closed<T extends object>(raw: RawSearch, value: T): T {
  const unknown = Object.keys(raw).find((key) => raw[key] !== undefined && !Object.hasOwn(value, key));
  if (unknown !== undefined) return refuse(unknown, 'is not a known parameter.');
  return present(value);
}

/** A nested object from the URL, refusing members it does not define. */
function nested(raw: RawSearch, name: string, members: readonly string[]): RawSearch | undefined {
  const value = raw[name];
  if (value === undefined) return undefined;
  if (!isRecord(value)) return refuse(name, 'must be an object.');
  const unknown = Object.keys(value).find((key) => !members.includes(key));
  if (unknown !== undefined) return refuse(`${name}.${unknown}`, 'is not a known member.');
  // A nullable wire member set to null means the same as leaving it out.
  return Object.fromEntries(Object.entries(value).filter(([, member]) => member !== null));
}

function required<T>(name: string, value: T | undefined): T {
  return value ?? refuse(name, 'is required.');
}

/** Fill an absent range once from the default window; an explicit range stays exactly as linked. */
export function withDefaultRange<T extends Partial<UtcRange>>(
  parsed: SearchResult<T>,
  durationMs: number,
): SearchResult<T & UtcRange> {
  if (!parsed.ok) return parsed;
  const { from, to } = parsed.value;
  const bounds = from !== undefined && to !== undefined ? { from, to } : presetRange(durationMs);
  return { ok: true, value: { ...bounds, ...parsed.value } };
}

/* ── Verify ────────────────────────────────────────────────────────────── */

export const VERIFY_DEFAULT_RANGE_MS = 24 * 60 * 60_000;

export const VERIFY_FACETS = [
  'verdict',
  'status',
  'verifier_card_uid',
  'service_name',
  'subject_name',
  'repository',
  'run_id',
  'group_id',
  'pull_request',
] as const satisfies readonly VerifyFacetField[];

export const VERIFY_SORTS = [
  'recorded_at',
  'ended_at',
  'started_at',
  'duration_ms',
  'status',
  'verdict',
  'subject_name',
  'service_name',
] as const satisfies readonly VerifySortField[];

export const VERIFY_GROUPS = [
  'subject_name',
  'service_name',
  'run_id',
  'group_id',
  'pull_request',
] as const satisfies readonly VerifyGroupBy[];

const DIRECTIONS = ['asc', 'desc'] as const satisfies readonly VerifySortDirection[];

export type VerifySelectionKey =
  | 'service'
  | 'status'
  | 'verdict'
  | 'verifier'
  | 'repository'
  | 'subject'
  | 'run'
  | 'group'
  | 'pr';

export interface VerifySearch extends Partial<UtcRange>, Partial<Record<VerifySelectionKey, string[]>> {
  where?: string;
  sort?: VerifySortField;
  dir?: VerifySortDirection;
  groupBy?: VerifyGroupBy;
  cursor?: string;
  facets?: VerifyFacetField[];
  facetOpen?: 0;
}

export function parseVerifySearch(raw: RawSearch): SearchResult<VerifySearch> {
  return attempt(() =>
    closed<VerifySearch>(raw, {
      ...range(raw),
      where: predicate(raw, 'where'),
      service: selection(raw, 'service'),
      status: selection(raw, 'status'),
      verdict: selection(raw, 'verdict'),
      verifier: selection(raw, 'verifier'),
      repository: selection(raw, 'repository'),
      subject: selection(raw, 'subject'),
      run: selection(raw, 'run'),
      group: selection(raw, 'group'),
      pr: selection(raw, 'pr'),
      sort: oneOf(raw, 'sort', VERIFY_SORTS),
      dir: oneOf(raw, 'dir', DIRECTIONS),
      groupBy: oneOf(raw, 'groupBy', VERIFY_GROUPS),
      cursor: cursor(raw, 'cursor'),
      facets: facetList(raw, 'facets', VERIFY_FACETS),
      facetOpen: closedFlag(raw, 'facetOpen'),
    }),
  );
}

export function verifyFilters(search: VerifySearch): VerifyFilter {
  return present<VerifyFilter>({
    service_names: search.service,
    statuses: search.status,
    verdicts: search.verdict,
    verifier_card_uids: search.verifier,
    repositories: search.repository,
    subject_names: search.subject,
    run_ids: search.run,
    group_ids: search.group,
    pull_requests: search.pr,
    where_sql: search.where,
  });
}

/** Shared links hold null for an unset member; the URL form leaves it out. */
function unlinked(raw: RawSearch): RawSearch {
  return Object.fromEntries(
    Object.entries(raw).filter(([, value]) => value !== null && value !== undefined),
  );
}

export function verifySearchFromLink(link: VerifyShortLinkState): SearchResult<VerifySearch> {
  return parseVerifySearch(
    unlinked({
      from: link.from,
      to: link.to,
      where: link.where_sql,
      service: link.service,
      status: link.statuses,
      verdict: link.verdicts,
      verifier: link.verifiers,
      repository: link.repositories,
      subject: link.subjects,
      run: link.runs,
      group: link.groups,
      pr: link.pull_requests,
      sort: link.sort,
      dir: link.dir,
      groupBy: link.group_by,
      facets: link.facets,
      facetOpen: link.facet_open === false ? 0 : undefined,
    }),
  );
}

/* ── Observe ───────────────────────────────────────────────────────────── */

export const OBSERVE_DEFAULT_RANGE_MS = 60 * 60_000;

export const OBSERVE_TABS = ['overview', 'logs', 'traces', 'spans', 'metrics', 'rum'] as const;
export type ObserveTab = (typeof OBSERVE_TABS)[number];

export const LOG_FACETS = ['service_name', 'severity_text', 'deployment_environment'] as const;
export const TRACE_FACETS = [
  'service_name',
  'status_code',
  'kind',
  'deployment_environment',
  'gen_ai_request_model',
  'http_request_method',
] as const;
export type ObserveFacet = (typeof LOG_FACETS)[number] | (typeof TRACE_FACETS)[number];
const OBSERVE_FACETS: readonly ObserveFacet[] = ['severity_text', ...TRACE_FACETS];

export const LOG_COLUMNS = ['time', 'severity', 'service', 'body', 'trace'] as const;
export type LogColumn = (typeof LOG_COLUMNS)[number];
export const TRACE_COLUMNS = ['start', 'service', 'operation', 'duration', 'spans', 'matched', 'errors', 'trace'] as const;
export type TraceColumn = (typeof TRACE_COLUMNS)[number];
export const SPAN_COLUMNS = ['start', 'service', 'operation', 'duration', 'kind', 'status', 'trace'] as const;
export type SpanColumn = (typeof SPAN_COLUMNS)[number];

export const TRACE_SORTS = ['start_time', 'duration'] as const satisfies readonly ObserveTraceSortField[];

export const METRIC_AGGREGATIONS = [
  'avg',
  'sum',
  'min',
  'max',
  'p50',
  'p95',
  'p99',
] as const satisfies readonly ObserveMetricAggregation[];

export const RUM_TABS = ['performance', 'sessions', 'errors'] as const satisfies readonly RumExplorerTab[];

/** Facet values are codes, so a linked name selects the same value as its code. */
const STATUS_CODES = { UNSET: '0', OK: '1', ERROR: '2', '0': '0', '1': '1', '2': '2' };
const SPAN_KINDS = {
  INTERNAL: '1',
  SERVER: '2',
  CLIENT: '3',
  PRODUCER: '4',
  CONSUMER: '5',
  '1': '1',
  '2': '2',
  '3': '3',
  '4': '4',
  '5': '5',
};

export type ObserveSelectionKey = 'service' | 'env' | 'severity' | 'status' | 'kind' | 'model' | 'method';

export interface ObserveSearch
  extends Partial<UtcRange>,
    Partial<Record<ObserveSelectionKey | 'operation', string[]>> {
  tab?: ObserveTab;
  where?: string;
  traceId?: string;
  spanId?: string;
  minMs?: number;
  maxMs?: number;
  metric?: string;
  identity?: ObserveMetricIdentity;
  agg?: ObserveMetricAggregation;
  groupBy?: string[];
  sort?: ObserveTraceSortField;
  dir?: ObserveSortDirection;
  cursor?: string;
  facets?: ObserveFacet[];
  facetOpen?: 0;
  /** The columns shown by `tab`; the parser refuses another tab's. */
  cols?: (LogColumn | TraceColumn | SpanColumn)[];
  wrap?: 1;
  log?: ObserveLogDetailRequest;
  rumApp?: string;
  rumTab?: RumExplorerTab;
  /** Only sessions that viewed this page; short links cannot carry it. */
  rumPage?: string;
  rumSession?: string;
  rumError?: string;
  rumErrorType?: string;
  rumCursor?: string;
  rumEventCursor?: string;
  rumOccurrenceCursor?: string;
}

function severities(raw: RawSearch, name: string): string[] | undefined {
  const values = selection(raw, name)?.map((value) =>
    value.trim() ? value.toUpperCase() : refuse(name, 'must not contain a blank severity.'),
  );
  return values && [...new Set(values)].sort();
}

/** The structured selections shared by the Observe URL and a trace link's origin. */
function observeSelections(raw: RawSearch) {
  const minMs = milliseconds(raw, 'minMs');
  const maxMs = milliseconds(raw, 'maxMs');
  if (minMs !== undefined && maxMs !== undefined && minMs > maxMs) refuse('minMs', 'must not exceed `maxMs`.');
  return {
    where: predicate(raw, 'where'),
    service: selection(raw, 'service'),
    env: selection(raw, 'env'),
    severity: severities(raw, 'severity'),
    status: mapped(raw, 'status', STATUS_CODES),
    kind: mapped(raw, 'kind', SPAN_KINDS),
    model: selection(raw, 'model'),
    method: selection(raw, 'method'),
    operation: selection(raw, 'operation'),
    traceId: traceId(raw, 'traceId'),
    spanId: spanId(raw, 'spanId'),
    minMs,
    maxMs,
  };
}

function logSelection(raw: RawSearch): ObserveLogDetailRequest | undefined {
  const log = nested(raw, 'log', ['row_id', 'timestamp']);
  if (!log) return undefined;
  const timestamp = required('log.timestamp', text(log, 'timestamp'));
  if (parseInstantNanos(timestamp) === null) refuse('log.timestamp', 'must be an RFC 3339 timestamp.');
  return { row_id: required('log.row_id', text(log, 'row_id')), timestamp };
}

function metricIdentity(raw: RawSearch): ObserveMetricIdentity | undefined {
  const identity = nested(raw, 'identity', ['metric_name', 'metric_type', 'unit', 'temporality', 'is_monotonic']);
  if (!identity) return undefined;
  const monotonic = identity.is_monotonic;
  if (monotonic !== undefined && typeof monotonic !== 'boolean') {
    return refuse('identity.is_monotonic', 'must be true or false.');
  }
  return present<ObserveMetricIdentity>({
    metric_name: required('identity.metric_name', text(identity, 'metric_name')),
    metric_type: required('identity.metric_type', text(identity, 'metric_type')),
    unit: rawText(identity, 'unit'),
    temporality: rawText(identity, 'temporality'),
    is_monotonic: monotonic,
  });
}

/** Browser RUM continuations, each refused without the selection it continues. */
function rumSelection(raw: RawSearch) {
  const rum = {
    rumApp: text(raw, 'rumApp'),
    rumTab: oneOf(raw, 'rumTab', RUM_TABS),
    rumPage: text(raw, 'rumPage'),
    rumSession: text(raw, 'rumSession'),
    rumError: rawText(raw, 'rumError'),
    rumErrorType: rawText(raw, 'rumErrorType'),
    rumCursor: cursor(raw, 'rumCursor'),
    rumEventCursor: cursor(raw, 'rumEventCursor'),
    rumOccurrenceCursor: cursor(raw, 'rumOccurrenceCursor'),
  };
  if (rum.rumCursor !== undefined && rum.rumTab === 'performance') {
    refuse('rumCursor', 'continues only sessions or errors.');
  }
  if (rum.rumPage !== undefined && rum.rumTab !== 'sessions') refuse('rumPage', 'needs `rumTab=sessions`.');
  if (rum.rumEventCursor !== undefined && rum.rumSession === undefined) {
    refuse('rumEventCursor', 'needs `rumSession`.');
  }
  if ((rum.rumError === undefined) !== (rum.rumErrorType === undefined)) {
    refuse('rumError', 'and `rumErrorType` must be given together.');
  }
  if (rum.rumOccurrenceCursor !== undefined && rum.rumError === undefined) {
    refuse('rumOccurrenceCursor', 'needs `rumError` and `rumErrorType`.');
  }
  return rum;
}

export function parseObserveSearch(raw: RawSearch): SearchResult<ObserveSearch> {
  return attempt(() => {
    const tab = oneOf(raw, 'tab', OBSERVE_TABS);
    const identity = metricIdentity(raw);
    const metric = text(raw, 'metric') ?? identity?.metric_name;
    if (identity && identity.metric_name !== metric) refuse('identity', 'must name the same metric as `metric`.');
    const columns: readonly (LogColumn | TraceColumn | SpanColumn)[] =
      tab === 'traces' ? TRACE_COLUMNS : tab === 'spans' ? SPAN_COLUMNS : LOG_COLUMNS;
    const cols = orderedList(raw, 'cols')?.map((column) => choice('cols', column, columns));
    const groupBy = orderedList(raw, 'groupBy');
    const facets: readonly ObserveFacet[] =
      tab === 'logs' ? LOG_FACETS : tab === 'traces' || tab === 'spans' ? TRACE_FACETS : OBSERVE_FACETS;
    return closed<ObserveSearch>(raw, {
      tab,
      ...range(raw),
      ...observeSelections(raw),
      metric,
      identity,
      agg: oneOf(raw, 'agg', METRIC_AGGREGATIONS),
      groupBy: groupBy?.length ? groupBy : undefined,
      sort: oneOf(raw, 'sort', TRACE_SORTS),
      dir: oneOf(raw, 'dir', DIRECTIONS),
      cursor: cursor(raw, 'cursor'),
      facets: facetList(raw, 'facets', facets),
      facetOpen: closedFlag(raw, 'facetOpen'),
      cols: cols?.length ? cols : undefined,
      wrap: setFlag(raw, 'wrap'),
      log: logSelection(raw),
      ...rumSelection(raw),
    });
  });
}

/** The committed filter one signal understands; a selection it cannot apply is never sent. */
export function observeFilters(search: ObserveSearch, tab: ObserveTab): ObserveFilter {
  const common = { services: search.service, environments: search.env };
  if (tab === 'overview' || tab === 'rum') return present<ObserveFilter>(common);
  if (tab === 'metrics') return present<ObserveFilter>({ ...common, where_sql: search.where });
  const ids = { trace_id: search.traceId, span_id: search.spanId, where_sql: search.where };
  if (tab === 'logs') return present<ObserveFilter>({ ...common, severities: search.severity, ...ids });
  return present<ObserveFilter>({
    ...common,
    statuses: search.status,
    span_kinds: search.kind,
    gen_ai_models: search.model,
    http_methods: search.method,
    operations: search.operation,
    min_duration_ms: search.minMs,
    max_duration_ms: search.maxMs,
    ...ids,
  });
}

export function observeSearchFromLink(link: ObserveShortLinkState): SearchResult<ObserveSearch> {
  return parseObserveSearch(
    unlinked({
      tab: link.tab,
      from: link.from,
      to: link.to,
      where: link.where_sql,
      service: link.services,
      env: link.environments,
      severity: link.severities,
      status: link.statuses,
      kind: link.kinds,
      model: link.gen_ai_models,
      method: link.http_methods,
      operation: link.operations,
      traceId: link.trace_id,
      spanId: link.span_id,
      minMs: link.min_duration_ms,
      maxMs: link.max_duration_ms,
      metric: link.metric,
      identity: link.metric_identity,
      agg: link.aggregation,
      groupBy: link.group_by,
      sort: link.sort,
      dir: link.dir,
      cursor: link.cursor,
      facets: link.facets,
      facetOpen: link.facet_open === false ? 0 : undefined,
      cols: link.cols,
      wrap: link.wrap ? 1 : undefined,
      log: link.log,
      rumApp: link.rum_app,
      rumTab: link.rum_tab,
      rumSession: link.rum_session,
      rumError: link.rum_error,
      rumErrorType: link.rum_error_type,
      rumCursor: link.rum_cursor,
      rumEventCursor: link.rum_event_cursor,
      rumOccurrenceCursor: link.rum_occurrence_cursor,
    }),
  );
}

/* ── Trace ─────────────────────────────────────────────────────────────── */

const TRACE_VIEWS = ['waterfall', 'tree', 'graph'] as const satisfies readonly TraceViewKind[];

export interface TraceSearch {
  span?: string;
  view?: TraceViewKind;
  origin?: TraceOriginState;
  logScope?: TraceLogScope;
  log?: ObserveLogDetailRequest;
}

export interface TraceSelection extends TraceSearch {
  traceId: string;
}

const ORIGIN_FILTERS: Readonly<Record<keyof ObserveFilter, string>> = {
  services: 'service',
  environments: 'env',
  severities: 'severity',
  statuses: 'status',
  span_kinds: 'kind',
  gen_ai_models: 'model',
  http_methods: 'method',
  operations: 'operation',
  trace_id: 'traceId',
  span_id: 'spanId',
  min_duration_ms: 'minMs',
  max_duration_ms: 'maxMs',
  where_sql: 'where',
};

function originState(raw: RawSearch): TraceOriginState | undefined {
  const origin = nested(raw, 'origin', [
    'tab',
    'from',
    'to',
    'filters',
    'sort',
    'dir',
    'cursor',
    'facets',
    'facet_open',
  ]);
  if (!origin) return undefined;
  const tab = required('origin.tab', oneOf(origin, 'tab', ['traces', 'spans'] satisfies TraceOriginTab[]));
  const bounds = range(origin);
  const filters = required('origin.filters', nested(origin, 'filters', Object.keys(ORIGIN_FILTERS)));
  const open = origin.facet_open;
  if (open !== undefined && typeof open !== 'boolean') refuse('origin.facet_open', 'must be true or false.');
  return present<TraceOriginState>({
    tab,
    from: required('origin.from', bounds.from),
    to: required('origin.to', bounds.to),
    filters: observeFilters(present(observeSelections(asObserveNames(filters))), tab),
    sort: required('origin.sort', oneOf(origin, 'sort', TRACE_SORTS)),
    dir: required('origin.dir', oneOf(origin, 'dir', DIRECTIONS)),
    cursor: cursor(origin, 'cursor'),
    facets: facetList(origin, 'facets', TRACE_FACETS),
    facet_open: open === false ? false : undefined,
  });
}

function asObserveNames(filters: ObserveFilter | RawSearch): RawSearch {
  const values: RawSearch = { ...filters };
  return unlinked(
    Object.fromEntries(Object.entries(ORIGIN_FILTERS).map(([wire, name]) => [name, values[wire]])),
  );
}

export function parseTraceSearch(params: RawSearch, raw: RawSearch): SearchResult<TraceSelection> {
  return attempt(() => {
    const span = spanId(raw, 'span');
    const logScope = oneOf(raw, 'logScope', ['trace', 'span'] satisfies TraceLogScope[]);
    if (logScope === 'span' && span === undefined) refuse('logScope', '`span` needs a selected `span`.');
    return present<TraceSelection>({
      traceId: required('traceId', traceId(params, 'traceId')),
      span,
      view: oneOf(raw, 'view', TRACE_VIEWS),
      origin: originState(raw),
      logScope,
      log: logSelection(raw),
    });
  });
}

export function traceSearchFromLink(link: TraceShortLinkState): SearchResult<TraceSelection> {
  return parseTraceSearch(
    { traceId: link.trace_id },
    unlinked({
      span: link.span_id,
      view: link.view,
      origin: link.origin,
      logScope: link.log_scope,
      log: link.log,
    }),
  );
}

/** What a trace opened from this list must carry to return to it unchanged. */
export function traceOrigin(search: ObserveSearch & UtcRange, tab: TraceOriginTab): TraceOriginState {
  return present<TraceOriginState>({
    tab,
    from: search.from,
    to: search.to,
    filters: observeFilters(search, tab),
    sort: search.sort ?? 'start_time',
    dir: search.dir ?? 'desc',
    cursor: search.cursor,
    facets: search.facets?.filter((facet) => facet !== 'severity_text'),
    facet_open: search.facetOpen === 0 ? false : undefined,
  });
}

/** The Observe URL an origin came from. */
export function observeSearchFromOrigin(origin: TraceOriginState): RawSearch {
  return unlinked({
    tab: origin.tab,
    from: origin.from,
    to: origin.to,
    ...asObserveNames(origin.filters),
    sort: origin.sort,
    dir: origin.dir,
    cursor: origin.cursor,
    facets: origin.facets,
    facetOpen: origin.facet_open === false ? 0 : undefined,
  });
}

/* ── Remaining investigation routes ────────────────────────────────────── */

/**
 * These routes read their own flat search, so a valid one is returned as
 * supplied and only its validity is decided here.
 */
function checked(raw: RawSearch, check: () => void): SearchResult<RawSearch> {
  return attempt(() => {
    check();
    return raw;
  });
}

const EXECUTION_TABS = [
  'overview',
  'invocations',
  'publications',
  'inputs',
  'group',
  'drift',
  'review',
] as const satisfies readonly ExecutionDetailTab[];

export function parseExecutionSearch(params: RawSearch, raw: RawSearch): SearchResult<RawSearch> {
  return checked(raw, () => {
    uuid(params, 'executionId');
    uuid(raw, 'result_id');
    oneOf(raw, 'tab', EXECUTION_TABS);
    for (const name of ['requirement', 'invStep', 'pubStep', 'pubName', 'pubPath', 'finding', 'slot']) {
      text(raw, name);
    }
    for (const name of ['invItem', 'invIter', 'pubItem', 'pubIter', 'groupOffset']) integer(raw, name, 0);
    for (const name of ['invAttempt', 'pubAttempt']) integer(raw, name, 1);
    for (const name of ['invCursor', 'pubCursor', 'feedbackCursor']) cursor(raw, name);
  });
}

/** The Bifrost sections that share `/query`. */
const QUERY_TABS = ['workbench', 'tables', 'saved'] as const;
export type QueryTab = (typeof QUERY_TABS)[number];

function isQueryParam(value: unknown): value is QueryParam {
  return value === null || ['string', 'number', 'boolean'].includes(typeof value);
}

/** Positional parameters carried by a link, none when absent, or null when they are not a JSON array of scalars. */
export function parseQueryParams(raw: unknown): readonly QueryParam[] | null {
  if (raw === undefined) return [];
  let parsed = raw;
  if (typeof raw === 'string') {
    try {
      parsed = JSON.parse(raw);
    } catch {
      return null;
    }
  }
  return Array.isArray(parsed) && parsed.every(isQueryParam) ? parsed : null;
}

export function parseQuerySearch(raw: RawSearch): SearchResult<RawSearch> {
  return checked(raw, () => {
    range(raw);
    oneOf(raw, 'tab', QUERY_TABS);
    const sql = rawText(raw, 'sql');
    const asset = uuid(raw, 'asset');
    if (sql !== undefined && asset !== undefined) refuse('sql', 'and `asset` cannot both be given.');
    if (integer(raw, 'revision', 1) !== undefined && asset === undefined) refuse('revision', 'needs `asset`.');
    if (parseQueryParams(raw.params) === null) refuse('params', 'must be a JSON array of scalar values.');
  });
}

/* ── Gateway ───────────────────────────────────────────────────────────── */

export const GATEWAY_TABS = ['overview', 'deployments', 'controls', 'pricing'] as const;
export type GatewayTab = (typeof GATEWAY_TABS)[number];
export const GATEWAY_SECTIONS = ['limits', 'budgets', 'fallback', 'capture'] as const;
export type GatewaySection = (typeof GATEWAY_SECTIONS)[number];

const HOUR_MS = 3_600_000;
/** The windows Gateway usage is read over, and the bucket each is drawn in. */
export const GATEWAY_WINDOWS = [
  { value: '24h', label: '24h', spanMs: 24 * HOUR_MS, bucketMs: HOUR_MS },
  { value: '7d', label: '7d', spanMs: 7 * 24 * HOUR_MS, bucketMs: 6 * HOUR_MS },
  { value: '30d', label: '30d', spanMs: 30 * 24 * HOUR_MS, bucketMs: 24 * HOUR_MS },
] as const;
export type GatewayWindow = (typeof GATEWAY_WINDOWS)[number];

export interface GatewaySearch extends Partial<UtcRange> {
  tab?: GatewayTab;
  /** Overview: the usage shown. Deployments: the deployment open beside the list. */
  deployment?: string;
  /** Overview: a page of deployment models. */
  cursor?: string;
  /** Controls: the open section. */
  section?: GatewaySection;
  /** Pricing: the model whose price history is open. */
  model?: string;
  /** Pricing: a page of models, after this one. */
  after?: string;
  /** Pricing: a page of price history, before this instant. */
  before?: string;
}

/** The usage window ending at the close of the bucket `nowMs` falls in. */
export function gatewayWindowRange({ spanMs, bucketMs }: GatewayWindow, nowMs = Date.now()): UtcRange {
  const to = Math.ceil(nowMs / bucketMs) * bucketMs;
  return { from: new Date(to - spanMs).toISOString(), to: new Date(to).toISOString() };
}

export function gatewayWindowOf({ from, to }: UtcRange): GatewayWindow | undefined {
  const span = Date.parse(to) - Date.parse(from);
  return GATEWAY_WINDOWS.find(({ spanMs }) => spanMs === span);
}

export function parseGatewaySearch(raw: RawSearch): SearchResult<GatewaySearch> {
  return attempt(() => {
    const tab = oneOf(raw, 'tab', GATEWAY_TABS);
    if (tab === 'deployments') return closed<GatewaySearch>(raw, { tab, deployment: text(raw, 'deployment') });
    if (tab === 'controls') return closed<GatewaySearch>(raw, { tab, section: oneOf(raw, 'section', GATEWAY_SECTIONS) });
    if (tab === 'pricing') {
      const model = text(raw, 'model');
      const before = text(raw, 'before');
      if (before !== undefined && model === undefined) refuse('before', 'needs `model`.');
      if (before !== undefined && parseInstantNanos(before) === null) refuse('before', 'must be an RFC 3339 timestamp.');
      return closed<GatewaySearch>(raw, { tab, model, before, after: text(raw, 'after') });
    }
    const window = range(raw);
    if (window.from !== undefined && !gatewayWindowOf(window as UtcRange)) {
      refuse('to', 'must be exactly 24 hours, 7 days or 30 days after `from`.');
    }
    return closed<GatewaySearch>(raw, { tab, ...window, deployment: text(raw, 'deployment'), cursor: cursor(raw, 'cursor') });
  });
}

export function parseDashboardSearch(params: RawSearch, raw: RawSearch): SearchResult<RawSearch> {
  return checked(raw, () => {
    uuid(params, 'dashboardId');
    range(raw);
    integer(raw, 'revision', 1);
  });
}

export const CARD_KINDS = [
  'Data',
  'Model',
  'Artifact',
  'Experiment',
  'Prompt',
  'Agent',
  'Mcp',
  'Service',
  'Verifier',
  'Repository',
] as const satisfies readonly CardKind[];
export const CARD_STATUSES = [
  'active',
  'pending',
  'deprecated',
  'failed',
  'expired',
] as const satisfies readonly CardLifecycleStatus[];

export interface CardsSearch {
  readonly q?: string;
  readonly kind?: CardKind;
  readonly status?: (typeof CARD_STATUSES)[number];
  readonly prerelease?: 1;
}

export function parseCardsSearch(raw: RawSearch): SearchResult<CardsSearch> {
  return attempt(() =>
    closed<CardsSearch>(raw, {
      q: rawText(raw, 'q')?.trim() || undefined,
      kind: oneOf(raw, 'kind', CARD_KINDS),
      status: oneOf(raw, 'status', CARD_STATUSES),
      prerelease: setFlag(raw, 'prerelease'),
    }),
  );
}

/** The metadata query for search text: one plain word finds names containing it, anything else is a query as written. */
export function cardFilter(q: string | undefined): string | undefined {
  if (!q || !/^[\w.-]+$/.test(q)) return q;
  return `name =~ "(?i)${q.replaceAll('.', '[.]')}"`;
}

export const CARD_TABS = ['runs', 'overview', 'charts', 'versions', 'files', 'yaml'] as const;
export type CardTab = (typeof CARD_TABS)[number];

/** The views of one Run besides its overview, which an absent `view` opens. */
export const RUN_VIEWS = ['metrics', 'parameters', 'artifacts', 'plots', 'hardware', 'lineage'] as const;
export type RunView = (typeof RUN_VIEWS)[number];

export const RUN_STATUSES = ['running', 'finished', 'failed', 'killed'] as const satisfies readonly RunStatus[];

/** The fewest and most Runs one comparison shows. */
export const MIN_COMPARED = 2;
export const MAX_COMPARED = 3;

/** An Experiment's recorded Runs: the listing, one Run or a comparison. */
export interface RunsSearch {
  /** The Run on screen; the listing or the comparison when absent. */
  readonly run?: string;
  /** What to show of the Run, or `compare` for the selected Runs side by side. */
  readonly view?: RunView | 'compare';
  /** The Runs selected for comparison, in the order they were chosen. */
  readonly runs?: readonly string[];
  readonly status?: RunStatus;
  /** The listing's order: `asc` or `desc`, then `started_at` or `metric:` and a metric's name. */
  readonly sort?: string;
  /** Continues the listing. */
  readonly after?: string;
  readonly metric?: string;
  /** Curves by time since the Run started; by step when absent. */
  readonly axis?: 'elapsed';
  readonly show?: 'table';
  /** The Run output opened in Artifacts. */
  readonly path?: string;
  /** Text a listed file's path contains. */
  readonly find?: string;
  /** Continues the file or plot listing. */
  readonly page?: string;
}

function runsSearch(raw: RawSearch): RunsSearch {
  const runs = orderedList(raw, 'runs');
  if (runs?.some((run) => !UUID.test(run))) refuse('runs', 'must be Run UUIDs.');
  if (runs && runs.length > MAX_COMPARED) refuse('runs', `must name at most ${MAX_COMPARED} Runs.`);
  const run = uuid(raw, 'run');
  const view = oneOf(raw, 'view', [...RUN_VIEWS, 'compare'] as const);
  if (view === 'compare') {
    if (run) refuse('view', 'compares selected Runs, so it takes no `run`.');
    if ((runs?.length ?? 0) < MIN_COMPARED) refuse('runs', `must name at least ${MIN_COMPARED} Runs to compare.`);
  } else if (view && !run) {
    refuse('view', 'needs `run`.');
  }
  return {
    run,
    view,
    runs: runs?.length ? runs : undefined,
    status: oneOf(raw, 'status', RUN_STATUSES),
    sort: matching(raw, 'sort', /^(?:asc|desc):(?:started_at|metric:[^]+)$/, 'a Run order such as desc:started_at'),
    after: cursor(raw, 'after'),
    metric: rawText(raw, 'metric') || undefined,
    axis: oneOf(raw, 'axis', ['elapsed'] as const),
    show: oneOf(raw, 'show', ['table'] as const),
    path: text(raw, 'path'),
    find: rawText(raw, 'find')?.trim() || undefined,
    page: cursor(raw, 'page'),
  };
}

/** One Card version as a link names it: by UID, or by name and version. */
export interface ExactCard {
  readonly kind: CardKind;
  readonly name?: string;
  readonly version?: string;
  readonly uid?: string;
}

export interface CardSearch extends ExactCard, Partial<UtcRange>, RunsSearch {
  readonly tab?: CardTab;
  /** What a Service's Overview lists; its components when absent. An open binding implies `verification`. */
  readonly list?: 'verification';
  /** The binding opened in the version's declaration, by its place there. */
  readonly binding?: string;
  readonly file?: string;
  /** The version compared with this one. */
  readonly compare?: string;
}

export function parseCardSearch(raw: RawSearch): SearchResult<CardSearch> {
  return attempt(() => {
    const search = closed<CardSearch>(raw, {
      kind: required('kind', oneOf(raw, 'kind', CARD_KINDS)),
      name: text(raw, 'name'),
      version: text(raw, 'version'),
      uid: uuid(raw, 'uid'),
      tab: oneOf(raw, 'tab', CARD_TABS),
      list: oneOf(raw, 'list', ['verification'] as const),
      binding: text(raw, 'binding'),
      file: text(raw, 'file'),
      compare: text(raw, 'compare'),
      ...runsSearch(raw),
      from: undefined,
      to: undefined,
      ...range(raw),
    });
    if (!search.uid) {
      required('name', search.name);
      required('version', search.version);
    }
    return search;
  });
}

export function parseHomeSearch(raw: RawSearch): SearchResult<RawSearch> {
  return checked(raw, () => {
    range(raw);
    const dashboard = uuid(raw, 'dashboard');
    if (integer(raw, 'revision', 1) !== undefined && dashboard === undefined) refuse('revision', 'needs `dashboard`.');
  });
}

/** The month a Usage page shows, the current one when absent, and how it shows its days. */
export interface UsageSearch {
  readonly month?: string;
  readonly view?: 'chart' | 'table';
  /** The billing portal sent the browser here; it says nothing about payment. */
  readonly billing?: 'returned';
}

export function parseUsageSearch(raw: RawSearch): SearchResult<UsageSearch> {
  return attempt(() =>
    closed(raw, {
      month: matching(raw, 'month', /^20\d\d-(?:0[1-9]|1[0-2])$/, 'a month such as 2026-11'),
      view: oneOf(raw, 'view', ['chart', 'table']),
      billing: oneOf(raw, 'billing', ['returned']),
    }),
  );
}

export function parseShortLinkRoute(params: RawSearch, raw: RawSearch): SearchResult<RawSearch> {
  return checked(raw, () => {
    matching(params, 'linkId', LINK_ID, 'a link identifier created by Wyrd');
  });
}

/* ── Reviews ───────────────────────────────────────────────────────────── */

export const PULLS_DEFAULT_RANGE_MS = 30 * 24 * 60 * 60_000;

/** The Review list: one window of pull request reviews. */
export interface PullsSearch extends Partial<UtcRange> {
  cursor?: string;
}

export function parsePullsSearch(raw: RawSearch): SearchResult<PullsSearch> {
  return attempt(() => closed<PullsSearch>(raw, { from: undefined, to: undefined, ...range(raw), cursor: cursor(raw, 'cursor') }));
}

/** The pull request a review page's path names. */
export interface PullRoute {
  readonly host: string;
  readonly repositoryId: string;
  readonly number: number;
}

/**
 * What one pull request's page shows; without `generation` it follows the
 * latest review. A choice made inside a review names that review, as
 * `generation` or, while following, as `latest`: it means nothing in another.
 */
export interface PullSearch {
  generation?: string;
  latest?: string;
  history?: string;
  /** The page of Verifiers after this cursor. */
  members?: string;
  /** The page of Verifiers holding this execution. */
  around?: string;
  execution?: string;
  report?: 1;
  finding?: string;
  feedbackCursor?: string;
}

export function parsePullRoute(params: RawSearch): SearchResult<PullRoute> {
  return attempt(() => ({
    host: required('host', matching(params, 'host', /^[a-z0-9.:-]{1,253}$/i, 'a provider host')),
    repositoryId: required('repositoryId', matching(params, 'repositoryId', /^[1-9]\d{0,19}$/, 'a repository ID')),
    number: required('number', integer(params, 'number', 1)),
  }));
}

export function parsePullSearch(raw: RawSearch): SearchResult<PullSearch> {
  return attempt(() => {
    const search = closed<PullSearch>(raw, {
      generation: text(raw, 'generation'),
      latest: text(raw, 'latest'),
      history: cursor(raw, 'history'),
      members: cursor(raw, 'members'),
      around: uuid(raw, 'around'),
      execution: uuid(raw, 'execution'),
      report: setFlag(raw, 'report'),
      finding: text(raw, 'finding'),
      feedbackCursor: cursor(raw, 'feedbackCursor'),
    });
    // The latest review is on the first page, so an older page keeps the review it was opened beside.
    if (search.history !== undefined && search.generation === undefined) refuse('history', 'needs `generation`.');
    if (search.generation !== undefined && search.latest !== undefined) refuse('latest', 'excludes `generation`.');
    if (search.members !== undefined && search.around !== undefined) refuse('around', 'excludes `members`.');
    const reviewed = search.generation ?? search.latest;
    for (const field of ['members', 'around', 'execution'] as const) {
      if (search[field] !== undefined && reviewed === undefined) refuse(field, 'needs `generation` or `latest`.');
    }
    if (search.report !== undefined && search.execution === undefined) refuse('report', 'needs `execution`.');
    if (search.finding !== undefined && search.report === undefined) refuse('finding', 'needs `report=1`.');
    if (search.feedbackCursor !== undefined && search.finding === undefined) refuse('feedbackCursor', 'needs `finding`.');
    return search;
  });
}

/* ── Repositories ──────────────────────────────────────────────────────── */

export const REPOSITORY_SHOWS = ['ready', 'inactive', 'undeclared'] as const;

export interface RepositoriesSearch {
  q?: string;
  show?: (typeof REPOSITORY_SHOWS)[number];
}

export function parseRepositoriesSearch(raw: RawSearch): SearchResult<RepositoriesSearch> {
  return attempt(() =>
    closed<RepositoriesSearch>(raw, {
      q: rawText(raw, 'q')?.trim() || undefined,
      show: oneOf(raw, 'show', REPOSITORY_SHOWS),
    }),
  );
}

/** Rows on one page of an investigation list. */
export const LIST_PAGE_ROWS = 50;

/** Where the page sits in the results → "51–81 of 81"; a page linked partway through has no known position. */
export function pageRange(shown: number, pagesBefore: number | undefined, total?: number | null): string {
  let range = `${shown} rows`;
  if (shown === 0) range = '0';
  else if (pagesBefore !== undefined) {
    const before = pagesBefore * LIST_PAGE_ROWS;
    range = `${fmtNumber(before + 1)}–${fmtNumber(before + shown)}`;
  }
  return typeof total === 'number' ? `${range} of ${fmtNumber(total)}` : range;
}

/** `value` once it has stopped changing for 300ms, so typing sends one search. */
export function useSettled(value: string): string {
  const [settled, setSettled] = useState(value);
  useEffect(() => {
    const handle = window.setTimeout(() => setSettled(value), 300);
    return () => window.clearTimeout(handle);
  }, [value]);
  return settled;
}

/**
 * Text typed into a search box whose applied value lives in the URL: `apply`
 * runs once typing pauses, and a navigation elsewhere replaces what was typed.
 */
export function useSearchText(applied: string | undefined, apply: (q: string | undefined) => void) {
  const [text, setText] = useState(applied ?? '');
  const [shown, setShown] = useState(applied);
  if (applied !== shown) {
    setShown(applied);
    if ((applied ?? '') !== text.trim()) setText(applied ?? '');
  }
  const settled = useSettled(text);
  useEffect(() => {
    if (settled === text && settled.trim() !== (applied ?? '')) apply(settled.trim() || undefined);
  }, [settled]);
  return [text, setText] as const;
}

/* ── Lifecycle ─────────────────────────────────────────────────────────── */

const LIVE_INTERVAL_MS = 10_000;

/** What the reader is looking at while an edit is unapplied, in flight, or refused. */
export type InvestigationPhase<TSearch> =
  | { readonly status: 'applied'; readonly applied: TSearch }
  | { readonly status: 'applying'; readonly applied: TSearch; readonly candidate: TSearch }
  | { readonly status: 'rejected'; readonly applied: TSearch; readonly problem: ShownProblem };

export type LiveState<TRow> =
  | { readonly status: 'paused' }
  | { readonly status: 'following' }
  | { readonly status: 'held'; readonly rows: readonly TRow[]; readonly arrivals: ReadonlySet<string> };

export type HoldSource = 'hover' | 'focus' | 'scroll' | 'detail';

/** The key and reader of any Query options; result types stay with the page's own observers. */
export type InvestigationRead = Pick<FetchQueryOptions<any, any, any, any>, 'queryKey' | 'queryFn'>;

export interface InvestigationReads {
  /** The page that proves a candidate valid, or null when nothing on the page depends on one read. */
  readonly population: InvestigationRead | null;
  readonly support: readonly InvestigationRead[];
}

type InvestigationSearch = UtcRange & { readonly where?: string; readonly cursor?: string };

interface PopulationPage<TRow> {
  readonly items: readonly TRow[];
}

export interface InvestigationOptions<TSearch extends InvestigationSearch, TRow> {
  readonly applied: TSearch;
  readonly path: string;
  readonly parse: (raw: object) => SearchResult<TSearch>;
  /** Built from the same Query options the page observes, so committing a candidate repeats no request. */
  readonly reads: (search: TSearch) => InvestigationReads;
  readonly rowIdentity: (row: TRow) => string;
}

type Pending<TSearch> =
  | { readonly status: 'applying'; readonly candidate: TSearch }
  | { readonly status: 'rejected'; readonly problem: ShownProblem };

/** Stop unobserved reads; one still on screen belongs to its observer. */
function cancelReads(client: QueryClient, keys: readonly QueryKey[]): void {
  for (const queryKey of keys) void client.cancelQueries({ queryKey, exact: true, type: 'inactive' });
}

/** A page cursor continues one window, so no list keeps its place in a different one. */
function withoutCursors(search: object): object {
  return Object.fromEntries(Object.entries(search).filter(([name]) => !/cursor$/i.test(name)));
}

function readKeys({ population, support }: InvestigationReads): QueryKey[] {
  return [...(population ? [population] : []), ...support].map((read) => read.queryKey);
}

/** Cursors of the pages passed on the way here, kept on the history entry so Back and reload restore them. */
function cursorTrail(state: unknown): readonly (string | null)[] {
  const trail = isRecord(state) ? state.cursorTrail : undefined;
  return Array.isArray(trail) ? trail.filter((each) => each === null || typeof each === 'string') : [];
}

/**
 * Own how one investigation page changes what it shows.
 *
 * An edit becomes a candidate that is read while the applied result stays on
 * screen; only a successful population read commits it to the URL. Live slides
 * one window for every affected read and never moves rows a reader is using.
 * Mount it once per tenant and viewer (`key` the page): unmounting cancels
 * everything it started.
 */
export function useInvestigationLifecycle<TSearch extends InvestigationSearch, TRow>(
  options: InvestigationOptions<TSearch, TRow>,
) {
  const { applied } = options;
  const client = useQueryClient();
  const navigate = useNavigate();
  const entry = useLocation({ select: (location) => location.state });
  const trail = cursorTrail(entry);

  const [pending, setPendingState] = useState<Pending<TSearch> | null>(null);
  const [live, setLiveState] = useState<LiveState<TRow>>({ status: 'paused' });
  const [liveWindow, setLiveWindow] = useState<UtcRange | null>(null);
  const [draft, setDraftState] = useState(applied.where ?? '');
  const [zoomStack, setZoomStack] = useState<readonly UtcRange[]>([]);

  const signature = JSON.stringify(applied);
  const [seen, setSeen] = useState(signature);
  /** The URL this hook last asked for; any other URL came from Back, Forward, or a link. */
  const own = useRef({ search: applied, signature, keepsWindow: false });

  const view: TSearch = liveWindow ? { ...applied, ...liveWindow, cursor: undefined } : applied;

  // Callbacks and timers read the latest committed state through this ref.
  const latest = useRef({ options, view, pending, live, draft });
  latest.current = { options, view, pending, live, draft };

  const candidateWork = useRef<{ controller: AbortController; keys: readonly QueryKey[] } | null>(null);
  const holds = useRef(new Set<HoldSource>());
  const cycle = useRef<{ keys: readonly QueryKey[] } | null>(null);
  const heldWindow = useRef<UtcRange | null>(null);

  function setPending(next: Pending<TSearch> | null) {
    latest.current.pending = next;
    setPendingState(next);
  }
  function setLive(next: LiveState<TRow>) {
    latest.current.live = next;
    setLiveState(next);
  }

  // Adjusted during render, so no observer ever reads the new URL through the old window.
  if (seen !== signature) {
    setSeen(signature);
    const mine = own.current.signature === signature;
    if (!mine || !own.current.keepsWindow) setLiveWindow(null);
    if (!mine) {
      setPendingState(null);
      setLiveState({ status: 'paused' });
      setDraftState(applied.where ?? '');
      setZoomStack([]);
    } else if (pending?.status === 'applying' && JSON.stringify(pending.candidate) === signature) {
      setPendingState(null);
    }
  }

  function cancelCandidate() {
    const work = candidateWork.current;
    candidateWork.current = null;
    if (!work) return;
    work.controller.abort();
    cancelReads(client, work.keys);
  }

  function cancelCycle() {
    const running = cycle.current;
    cycle.current = null;
    heldWindow.current = null;
    if (running) cancelReads(client, running.keys);
  }

  // A navigation this hook did not ask for makes all of its running work obsolete.
  useEffect(() => {
    if (own.current.signature === signature) return;
    own.current = { search: applied, signature, keepsWindow: false };
    cancelCandidate();
    cancelCycle();
  }, [signature]);

  useEffect(
    () => () => {
      cancelCandidate();
      cancelCycle();
    },
    [client],
  );

  function go(
    search: TSearch,
    { replace = false, keepsWindow = false, nextTrail }: {
      replace?: boolean;
      keepsWindow?: boolean;
      nextTrail?: readonly (string | null)[];
    } = {},
  ) {
    own.current = { search, signature: JSON.stringify(search), keepsWindow };
    void navigate({
      to: latest.current.options.path as never,
      search: search as never,
      replace,
      resetScroll: false,
      state: { cursorTrail: nextTrail ?? trail } as never,
    });
  }

  /** Read `patch` over the view on screen, then commit it only if its population can be read. */
  async function apply(
    patch: Partial<TSearch>,
    nextTrail: readonly (string | null)[] = [],
    {
      fresh = false,
      nextZoomStack,
    }: { readonly fresh?: boolean; readonly nextZoomStack?: readonly UtcRange[] } = {},
  ): Promise<void> {
    const now = latest.current;
    const base = now.pending?.status === 'applying' ? now.pending.candidate : now.view;
    cancelCandidate();
    if (patch.from !== undefined || patch.cursor !== undefined) pause();
    const parsed = now.options.parse({
      ...(patch.from !== undefined ? withoutCursors(base) : base),
      cursor: undefined,
      ...patch,
    });
    if (!parsed.ok) {
      setPending({ status: 'rejected', problem: parsed.problem });
      return;
    }

    const reads = now.options.reads(parsed.value);
    const shown = new Set(readKeys(now.options.reads(now.view)).map(hashKey));
    // Support that does not depend on this edit is already on screen and is not read again.
    const support = reads.support.filter((read) => !shown.has(hashKey(read.queryKey)));
    const controller = new AbortController();
    candidateWork.current = { controller, keys: readKeys({ ...reads, support }) };
    setPending({ status: 'applying', candidate: parsed.value });
    if (reads.population) {
      for (const read of support) void client.prefetchQuery(read);
      try {
        await client.fetchQuery(fresh ? { ...reads.population, staleTime: 0 } : reads.population);
      } catch (cause) {
        if (controller.signal.aborted) return;
        cancelCandidate();
        setPending({ status: 'rejected', problem: shownProblem(cause) });
        return;
      }
      if (controller.signal.aborted) return;
    }

    candidateWork.current = null;
    const committed = latest.current.pending;
    const next = committed?.status === 'applying' ? committed.candidate : parsed.value;
    if (latest.current.live.status !== 'paused') {
      cancelCycle();
      holds.current.clear();
      setLive({ status: 'following' });
    }
    if (nextZoomStack !== undefined) {
      setZoomStack(nextZoomStack);
    }
    if (JSON.stringify(next) === JSON.stringify(latest.current.options.applied)) {
      setLiveWindow(null);
      setPending(null);
      return;
    }
    go(next, { nextTrail });
  }

  /** Record a presentation choice in the URL. It changes no population, so rows and holds stay put. */
  function show(patch: Partial<TSearch>): void {
    const { options: current, pending: candidate } = latest.current;
    // A choice made before the previous one reached the URL builds on it rather than undoing it.
    const parsed = current.parse({ ...own.current.search, ...patch });
    if (!parsed.ok) {
      setPending({ status: 'rejected', problem: parsed.problem });
      return;
    }
    if (candidate?.status === 'applying') {
      const merged = current.parse({ ...candidate.candidate, ...patch });
      if (merged.ok) setPending({ status: 'applying', candidate: merged.value });
    }
    go(parsed.value, { keepsWindow: true });
  }

  /** Move to another body of evidence, such as another signal, which loads on its own page. */
  function visit(patch: Partial<TSearch>): void {
    const { options: current, view: shown } = latest.current;
    const parsed = current.parse({ ...shown, cursor: undefined, ...patch });
    if (!parsed.ok) {
      setPending({ status: 'rejected', problem: parsed.problem });
      return;
    }
    cancelCandidate();
    setPending(null);
    pause();
    go(parsed.value, { nextTrail: [] });
  }

  function displayedRows(): readonly TRow[] {
    const { options: current, view: shown } = latest.current;
    const { population } = current.reads(shown);
    if (!population) return [];
    return client.getQueryData<PopulationPage<TRow>>(population.queryKey)?.items ?? [];
  }

  function hold(source: HoldSource, on: boolean): void {
    if (on) holds.current.add(source);
    else holds.current.delete(source);
    const state = latest.current.live;
    if (state.status === 'following' && on) {
      setLive({ status: 'held', rows: displayedRows(), arrivals: new Set() });
    } else if (state.status === 'held' && holds.current.size === 0 && state.arrivals.size === 0) {
      follow();
    }
  }

  /** Reveal the newest page read while rows were held. */
  function follow(): void {
    if (heldWindow.current) setLiveWindow(heldWindow.current);
    heldWindow.current = null;
    setLive({ status: 'following' });
  }

  function resume(): void {
    holds.current.clear();
    follow();
  }

  function pause(): void {
    if (latest.current.live.status === 'paused') return;
    cancelCycle();
    setLive({ status: 'paused' });
  }

  function toggleLive(on: boolean): void {
    if (on) {
      setLive(
        holds.current.size > 0
          ? { status: 'held', rows: displayedRows(), arrivals: new Set() }
          : { status: 'following' },
      );
      if (latest.current.view.cursor !== undefined) void apply({}, [], { fresh: true });
      return;
    }
    pause();
    // The window on screen becomes the linked window, so pausing reads nothing.
    if (liveWindow) go(present({ ...applied, ...liveWindow, cursor: undefined }), { replace: true, nextTrail: [] });
  }

  // One window per cycle, shared by the page and its support reads, and never two cycles at once.
  const running = live.status !== 'paused';
  useEffect(() => {
    if (!running) return;
    const tick = async () => {
      const now = latest.current;
      if (cycle.current || now.pending?.status === 'applying' || document.visibilityState === 'hidden') return;
      // Sliding the window forward reports distinct new row identities not present in the held page.
      const next = slideRangeToNow(heldWindow.current ?? now.view);
      const { population, support } = now.options.reads({ ...now.view, ...next, cursor: undefined });
      if (!population) return;
      const work = { keys: readKeys({ population, support }) };
      cycle.current = work;
      const [page] = await Promise.allSettled([
        client.fetchQuery({ ...population, staleTime: 0 }) as Promise<PopulationPage<TRow>>,
        ...support.map((read) => client.fetchQuery({ ...read, staleTime: 0 })),
      ]);
      if (cycle.current !== work) return;
      cycle.current = null;
      // A failed refresh leaves the last good page; the next cycle tries again.
      if (page.status === 'rejected') return;
      const state = latest.current.live;
      if (state.status === 'following') {
        setLiveWindow({ from: next.from, to: next.to });
      } else if (state.status === 'held') {
        heldWindow.current = { from: next.from, to: next.to };
        const identity = latest.current.options.rowIdentity;
        const known = new Set(state.rows.map(identity));
        const arrivals = new Set(state.arrivals);
        for (const row of page.value.items) if (!known.has(identity(row))) arrivals.add(identity(row));
        if (arrivals.size > state.arrivals.size) setLive({ ...state, arrivals });
      }
    };
    const timer = window.setInterval(() => void tick(), LIVE_INTERVAL_MS);
    return () => window.clearInterval(timer);
  }, [client, running]);

  const phase: InvestigationPhase<TSearch> = pending
    ? { ...pending, applied: view }
    : { status: 'applied', applied: view };

  return {
    phase,
    live,
    /** The committed search with the live window laid over it: what every observer reads. */
    view,
    draft,
    /** Names the browser history entry on screen, which Back and reload return to. */
    entryKey: entry.__TSR_key ?? '',
    /** Names the rows on screen by the read behind them, however the URL spells it. */
    listKey: hashKey(options.reads(view).population?.queryKey ?? []),
    /** Track an edited predicate; whatever was being applied no longer matches the editor. */
    setDraft(value: string) {
      // The editor echoes programmatic updates, which are not edits.
      if (value === latest.current.draft) return;
      latest.current.draft = value;
      setDraftState(value);
      cancelCandidate();
      if (latest.current.pending) setPending(null);
    },
    applyDraft(value: string) {
      latest.current.draft = value;
      setDraftState(value);
      void apply({ where: value } as Partial<TSearch>);
    },
    apply: (patch: Partial<TSearch>) => void apply(patch),
    show,
    visit,
    /** Narrow to a brushed range that `resetZoom` can undo. */
    brush(from: string, to: string) {
      const { from: previousFrom, to: previousTo } = latest.current.view;
      void apply({ from, to } as Partial<TSearch>, [], {
        nextZoomStack: [...zoomStack, { from: previousFrom, to: previousTo }],
      });
    },
    canResetZoom: zoomStack.length > 0,
    resetZoom() {
      const previous = zoomStack.at(-1);
      if (!previous) return;
      void apply({ ...previous } as Partial<TSearch>, [], {
        nextZoomStack: zoomStack.slice(0, -1),
      });
    },
    older(next: string) {
      void apply({ cursor: next } as Partial<TSearch>, [...trail, view.cursor ?? null]);
    },
    newer() {
      const previous = trail.at(-1) ?? undefined;
      pause();
      void apply({ cursor: previous } as Partial<TSearch>, trail.slice(0, -1));
    },
    canGoNewer: view.cursor !== undefined,
    /** Pages before the one on screen, or `undefined` when a link opened partway through. */
    pagesBefore: view.cursor === undefined ? 0 : trail[0] === null ? trail.length : undefined,
    setLive: toggleLive,
    hold,
    resume,
  };
}

export type InvestigationLifecycle<TSearch extends InvestigationSearch, TRow> = ReturnType<
  typeof useInvestigationLifecycle<TSearch, TRow>
>;
