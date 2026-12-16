/**
 * The Verify dashboard's loader inputs and intent steps over Observe's URL
 * state, and the execution page's URL state: the selected node, the exact invocation
 * attempt, the opened output, completed details and page cursors. Every field
 * round-trips through the URL, so reload, a copied link and Back restore the
 * same exact selection.
 */
import type { ActionIntent } from 'wyrd-ai-ui';
import { SIGNALS, executionWhereProblem, inputProblem, sortColumns, validatePanel, type ExecutionInput, type FacetRailInput, type Problem, type PullRequestRef } from 'wyrd-ai-ui/loaders';
import { step, type HostStep, type ObserveState } from './observe-host';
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
 * The refusal of the URL's WHERE expression exactly as it arrived, before
 * any state or filter could trim it, or `undefined` when it parses. Each
 * Verify entry checks it before issuing any read.
 */
export function verifyWhereProblem(search: URLSearchParams): Problem | undefined {
  const message = executionWhereProblem(search.get('where_sql') ?? undefined);
  return message ? inputProblem('Verify', { path: ['where_sql'], message }) : undefined;
}

/** The facet inputs `verifyInputs` names, each passed through its catalog schema, or the first refusal. */
export function verifyRails(state: ObserveState, facets?: readonly string[]): FacetRailInput[] | Problem {
  const rails: FacetRailInput[] = [];
  for (const facet of verifyInputs(state, facets).facets) {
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
      details: params.get('details') === '1' ? true : undefined,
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
  if (input.details) params.set('details', '1');
  if (input.finding) params.set('finding', input.finding);
  if (input.invocations) params.set('invocations', input.invocations);
  if (input.publications) params.set('publications', input.publications);
  if (input.feedback) params.set('feedback', input.feedback);
  if (input.members) params.set('members', String(input.members));
  const search = params.toString();
  return search ? `?${search}` : '';
}
