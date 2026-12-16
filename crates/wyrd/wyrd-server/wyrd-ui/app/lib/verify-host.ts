/**
 * The Verify dashboard's loader inputs and intent steps over Observe's URL
 * state, and the execution page's URL state: the selected node, the exact invocation
 * attempt, the opened output, completed details and page cursors. Every field
 * round-trips through the URL, so reload, a copied link and Back restore the
 * same exact selection.
 */
import type { ActionIntent } from 'wyrd-ai-ui';
import type { ExecutionData } from 'wyrd-ai-ui/execution';
import { SIGNALS, executionWhereProblem, inputProblem, sortColumns, validatePanel, type ExecutionInput, type FacetRailInput, type Problem, type PullRequestRef } from 'wyrd-ai-ui/loaders';
import { observedTraceHref, step, type HostStep, type ObserveState } from './observe-host';
import { pullHref } from './repositories-host';

/** The columns the Verify rail counts, in rail order. */
export const VERIFY_FACETS = ['status', 'verdict', 'verifier_card_uid', 'repository', 'service_name', 'subject_name', 'run_id', 'group_id', 'pull_request'] as const;
/** The facets the rail counts as the page loads; every other facet is counted only once the reader opens it. */
export const VERIFY_OPEN = ['status', 'verdict'] as const;
/** The shown columns the Verify list may group by. Grouping only arranges rows; it is never a combined judgment. */
export const VERIFY_GROUPS = ['run_id', 'subject_name', 'service_name', 'group_id', 'pull_request'] as const;

/** The facets `names` asks for: Verify facets only, each once, in rail order. */
export function verifyFacets(names: readonly string[]): (typeof VERIFY_FACETS)[number][] {
  return VERIFY_FACETS.filter((facet) => names.includes(facet));
}

/**
 * The shared loader inputs of the Verify dashboard, read from the same URL
 * state Observe keeps: each facet, the charts and the list filter by the
 * typed WHERE clauses and the applied WHERE expression, so rows, counts and
 * charts describe one population. The expression is passed as the URL holds
 * it, so the catalog schemas check its raw length before anything trims it. `facets`
 * names the facets to count, one read each, so a refused facet stays its own.
 * The list reads one page of 50 after or before the URL's cursor.
 */
export function verifyInputs(state: ObserveState, facets: readonly string[] = VERIFY_OPEN) {
  const group = VERIFY_GROUPS.find((each) => each === state.group);
  const sort = state.sort && sortColumns('executions').includes(state.sort.column) ? state.sort : undefined;
  const columns = SIGNALS.executions.columns as readonly string[];
  const filter = { where: state.where, ...(state.where_sql ? { where_sql: state.where_sql } : {}) };
  return {
    filter,
    facets: verifyFacets(facets).map((facet) => ({ signal: 'executions', facets: [facet], ...filter })),
    list: {
      signal: 'executions',
      ...filter,
      ...(group && !columns.includes(group) ? { columns: [...columns, group] } : {}),
      ...(group ? { groupBy: group } : {}),
      ...(sort ? { sort } : {}),
      ...(sort || !state.sort ? (state.page ?? {}) : {}),
      ...(state.live ? { live: true } : {})
    }
  };
}

/**
 * The refusal of the URL's WHERE clauses, expression and absolute range
 * exactly as they arrived, before any state or filter could trim or drop
 * them, or `undefined` when they parse. `where`, when present, must be a JSON
 * array, and `from` and `to` come together: state reading drops anything
 * else, which would silently widen the read to every execution or to the
 * default window. Each Verify entry checks it before issuing any read.
 */
export function verifySearchProblem(search: URLSearchParams): Problem | undefined {
  const where = search.get('where');
  if (where !== null) {
    let clauses: unknown;
    try {
      clauses = JSON.parse(where);
    } catch {
      clauses = undefined;
    }
    if (!Array.isArray(clauses)) return inputProblem('Verify', { path: ['where'], message: 'must be a JSON array of filter clauses' });
  }
  const [from, to] = [search.has('from'), search.has('to')];
  if (from !== to) return inputProblem('Verify', { path: [from ? 'to' : 'from'], message: `is required with ${from ? 'from' : 'to'}: an absolute range names both bounds` });
  const message = executionWhereProblem(search.get('where_sql') ?? undefined);
  return message ? inputProblem('Verify', { path: ['where_sql'], message }) : undefined;
}

/**
 * The facet inputs `verifyInputs` names, each passed through its catalog
 * schema, or the first refusal. The population's WHERE clauses and expression
 * are validated first, whichever facets are asked for, so no facet list,
 * however empty or unknown, lets an unchecked filter reach a read.
 */
export function verifyRails(state: ObserveState, facets?: readonly string[]): FacetRailInput[] | Problem {
  const inputs = verifyInputs(state, facets);
  const checked = validatePanel('FacetRail', { signal: 'executions', facets: [VERIFY_OPEN[0]], ...inputs.filter });
  if ('code' in checked) return checked;
  const rails: FacetRailInput[] = [];
  for (const facet of inputs.facets) {
    const rail = validatePanel('FacetRail', facet);
    if ('code' in rail) return rail;
    rails.push(rail.input as FacetRailInput);
  }
  return rails;
}

/** Where a Verify intent leads: one exact execution's page, a pull request's review sets (a path under the tenant), or the step Observe's grammar gives the same intent. */
export function verifyStep(state: ObserveState, intent: ActionIntent, back: string): HostStep | { readonly open: string } | { readonly pull: string } {
  const input = intent.input as Record<string, unknown>;
  if (intent.name === 'pull_request.open') return { pull: pullHref('', input as unknown as PullRequestRef) };
  if (intent.name === 'record.open') return typeof input.execution_id === 'string' ? { open: input.execution_id } : { unavailable: 'Verify opens executions only' };
  // A pressed facet value is its filter's off switch: the rail is the only place a filter is added or removed.
  const applied = state.where.filter((clause) => clause.column !== input.column || clause.value !== input.value || clause.not);
  if (intent.name === 'facet.filter' && applied.length < state.where.length) return { state: { ...state, where: applied } };
  return step(state, intent, back);
}

/** How far back an execution's trace link reads: an execution records no times, so its trace is read over Observe's widest preset. */
const EXECUTION_TRACE_MS = 30 * 24 * 60 * 60 * 1000;

/**
 * The tenant trace page for a trace an execution names, selecting `span` when
 * given, over the 30 days ending `now`.
 */
// ponytail: fixed 30-day window; bound it by the execution's own times once its status records them.
export function executionTraceHref(base: string, traceId: string, now: number, span?: string): string {
  return observedTraceHref(base, traceId, { from: new Date(now - EXECUTION_TRACE_MS).toISOString(), to: new Date(now).toISOString() }, span);
}

const index = (value: string | null) => (value === null ? null : Number(value));

/** The execution input a URL names; the catalog schema validates it before any read. */
export function readExecution(executionId: string, params: URLSearchParams): Record<string, unknown> {
  const attempt = params.get('attempt');
  return Object.fromEntries(
    Object.entries({
      executionId,
      node: params.get('node') ?? undefined,
      producer: attempt === null ? undefined : { item_index: index(params.get('item')), iteration_index: index(params.get('iteration')), attempt: Number(attempt) },
      output: params.get('output') ?? undefined,
      details: params.get('details') === '1' ? true : params.get('details') === '0' ? false : undefined,
      finding: params.get('finding') ?? undefined,
      invocations: params.get('invocations') ?? undefined,
      publications: params.get('publications') ?? undefined,
      feedback: params.get('feedback') ?? undefined,
      members: params.get('members') === null ? undefined : Number(params.get('members'))
    }).filter(([, value]) => value !== undefined)
  );
}

/** The URL search for an execution selection, each value encoded on its own. */
export function writeExecution(input: Omit<ExecutionInput, 'executionId'>): string {
  const params = new URLSearchParams();
  if (input.node) params.set('node', input.node);
  if (input.producer) {
    if (input.producer.item_index != null) params.set('item', String(input.producer.item_index));
    if (input.producer.iteration_index != null) params.set('iteration', String(input.producer.iteration_index));
    params.set('attempt', String(input.producer.attempt));
  }
  if (input.output) params.set('output', input.output);
  if (input.details !== undefined) params.set('details', input.details ? '1' : '0');
  if (input.finding) params.set('finding', input.finding);
  if (input.invocations) params.set('invocations', input.invocations);
  if (input.publications) params.set('publications', input.publications);
  if (input.feedback) params.set('feedback', input.feedback);
  if (input.members) params.set('members', String(input.members));
  const search = params.toString();
  return search ? `?${search}` : '';
}

/**
 * What the execution page loads for a URL: its selection without the open
 * finding and feedback cursor, which the report reads on its own, and whether
 * a judged pull request execution may open on its report. `details=0` wins
 * over a conflicting `node=report`, an explicit tab other than Review
 * keeps the report closed, and the Artifacts tab reads the retained outputs.
 */
export function executionLoad(executionId: string, params: URLSearchParams): { input: Record<string, unknown>; report: boolean } {
  const { finding: _finding, feedback: _feedback, ...input } = readExecution(executionId, params);
  if (input.details === false && input.node === 'report') delete input.node;
  const tab = params.get('tab');
  // The Artifacts tab draws the retained outputs, so a link to it reads their page; a step's selection reads it already.
  if (tab === 'artifacts' && !String(input.node ?? '').startsWith('step:')) input.node = 'outputs';
  return { input, report: input.details !== false && (tab === null || tab === 'review') };
}

/**
 * `data` as a link shows it: `details=0` hides the completed details and
 * feedback the page read for an earlier link, which Back to it reads nothing
 * to replace.
 */
export function executionShown(data: ExecutionData, details: boolean | undefined): ExecutionData {
  if (details !== false) return data;
  const { details: _details, feedback: _feedback, ...shown } = data;
  return shown;
}

/** What one loaded execution says about the reads a selection of it makes. */
export interface ExecutionFacts {
  readonly executionId: string;
  readonly result: boolean;
  readonly defined: boolean;
  readonly pull: boolean;
  /** The first failed requirement, where a link without a node opens. */
  readonly failed?: string;
  readonly drift: readonly string[];
  readonly slots: readonly string[];
}

/** The facts of `data`, read from its compact status and definition alone. */
export function executionFacts(data: ExecutionData): ExecutionFacts {
  const requirements = data.status.result?.outcome.requirements ?? [];
  const failed = requirements.find((each) => each.outcome === 'failed')?.id;
  return {
    executionId: data.status.execution_id,
    result: Boolean(data.status.result),
    defined: data.definition.state === 'populated',
    pull: Boolean(data.status.pull_request),
    ...(failed ? { failed } : {}),
    drift: requirements.filter((each) => each.detail?.drift).map((each) => each.id),
    slots: Object.keys(data.status.group?.sources ?? {}),
  };
}

/**
 * The parts the shared execution loader reads for `input` beyond the status,
 * definition and review row, one key each with its cursor or exact selector.
 * Two selections with the same keys read the same data, so moving between
 * them reads nothing; a key the page has not read yet is its first missing part.
 */
export function executionReads(input: ExecutionInput, report: boolean, facts: ExecutionFacts): string[] {
  const node = input.node ?? (report && facts.pull && facts.result ? 'report' : facts.failed && `req:${facts.failed}`);
  const [type, id] = (node ?? '').split(/:(.*)/s);
  const reads: string[] = [];
  if (!facts.result || type === 'step' || input.invocations || !facts.defined) reads.push(`invocations:${input.invocations ?? ''}`);
  if (type === 'outputs' || type === 'step') reads.push(`publications:${input.publications ?? ''}`);
  if (facts.result && (input.details || type === 'report')) reads.push('details');
  if (type === 'step' && input.producer && input.output) {
    const { item_index, iteration_index, attempt } = input.producer;
    reads.push(`publication:${JSON.stringify([id, item_index ?? null, iteration_index ?? null, attempt, input.output])}`);
  }
  if (type === 'input') reads.push(facts.slots.includes(id) ? `members:${id}:${input.members ?? 0}` : `inputs:${id}`);
  if (type === 'req' && facts.drift.includes(id)) reads.push(`drift:${id}`);
  return reads;
}
