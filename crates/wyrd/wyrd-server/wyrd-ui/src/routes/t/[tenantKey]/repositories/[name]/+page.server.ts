import { loadPanel, resolveRange, verifierLabels, type Problem, type RecordTableProps, type RepositoryPolicyProps } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { reject } from '$lib/server/auth/session';
import { ACTIVITY_LAST, activityWhere, readBack } from '$lib/repositories-host';
import type { PageServerLoad } from './$types';

/** How many of the Repository's newest executions the page lists; Verify reads the rest. */
const ACTIVITY_ROWS = 25;

/**
 * One exact Repository Card version as this tenant's browser session. The
 * path names the Card and the URL its exact version; the catalog schema
 * refuses anything else before a read. The Card's read gates the page, so a
 * denied or missing Card issues no other read. Activity is one list read of
 * the shared executions population, on its own: its refusal leaves policy
 * and access readable, and no execution's detail is read here. The Verifiers
 * its rows ran are then named by one UID lookup.
 */
export const load: PageServerLoad = async ({ locals, params, url, request }) => {
  const session = locals.browserSession ?? reject('unauthenticated');
  const back = readBack(url.searchParams);
  const executor = nodeExecutor(session.client(), (path) => session.api('GET', path));
  const input = {
    cardRef: { kind: 'Repository', name: params.name, version: url.searchParams.get('version') ?? '' },
    ...(url.searchParams.has('declaration') ? { declaration: url.searchParams.get('declaration') } : {}),
    // An open version chooser: empty for its first page, else the page cursor.
    ...(url.searchParams.has('chooser') ? { chooser: { ...(url.searchParams.get('chooser') ? { cursor: url.searchParams.get('chooser') } : {}) } } : {})
  };
  const policy = (await loadPanel('RepositoryPolicy', input, { executor, signal: request.signal })) as RepositoryPolicyProps | Problem;
  if ('code' in policy || policy.result.state !== 'populated') return { back, policy };
  const activity = (await loadPanel(
    'RecordTable',
    { signal: 'executions', where: activityWhere(params.name), columns: ['recorded_at', 'pull_request', 'head', 'verifier_card_uid', 'policy', 'status', 'verdict'], limit: ACTIVITY_ROWS },
    { executor, range: resolveRange({ last: ACTIVITY_LAST }), signal: request.signal }
  )) as RecordTableProps | Problem;
  // Only the Verifiers the listed rows ran are named, by one UID lookup.
  const listed = 'code' in activity || activity.result.state !== 'populated' ? undefined : activity.result.data.rows;
  const verifier = listed?.columns.findIndex((column) => column.name === 'verifier_card_uid') ?? -1;
  const labels = await verifierLabels(
    (listed?.rows ?? []).map((row) => row[verifier]),
    { executor, signal: request.signal }
  );
  return { back, policy, activity, labels };
};
