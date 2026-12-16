import { useLoaderData, useLocation } from 'react-router';
import type { LoaderFunctionArgs } from 'react-router';
import type { AnalyticsAssetQuery } from 'wyrd-ai';
import type { Problem } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { upstreamProblem } from '$lib/server/problem';
import { loadWorkbench, rangeBinds, readQuery, reopened, type QueryState, type Reopened } from '$lib/query-host';
import { requireTenantSession } from '~/server/session';
import { Workbench } from '~/components/query/Workbench';

/**
 * Open the workbench as this tenant's browser session: the authorized tables,
 * the queried table's columns and, when the URL names one, the retained
 * profile, in one concurrent batch. The SQL itself never runs here. A URL
 * naming a saved query or chart reads it alongside that batch and opens its
 * SQL, binds and chart, unless the URL already carries edited SQL; only the
 * describe of the restored SQL's table waits for it.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const { session, url } = await requireTenantSession(tenantKey, request);
  const state = readQuery(url);
  const saving: Promise<Reopened | { problem: Problem }> | undefined = state.asset
    ? session.api('GET', `/analytics/assets/${encodeURIComponent(state.asset)}/query`, undefined, request.signal).then(async (response) => {
        if (!response.ok) return { problem: await upstreamProblem(response) };
        const saved = (await response.json()) as AnalyticsAssetQuery;
        return reopened(saved.asset, saved.query);
      })
    : undefined;
  const opening: Promise<QueryState> | undefined =
    saving && !url.searchParams.has('sql')
      ? saving.then((saved) =>
          'problem' in saved ? state : { ...state, sql: saved.sql, example: undefined, params: saved.ranged ? rangeBinds(saved.sql, saved.params, state.range) : saved.params, ranged: saved.ranged }
        )
      : undefined;
  const executor = nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body));
  const [saved, opened, workbench] = await Promise.all([saving, opening ?? state, loadWorkbench(executor, state, request.signal, opening)]);
  return { tenant: { key: tenantKey, name: session.context().tenant.name }, viewer: session.principalId, state: opened, saved, ...workbench };
}

export const meta = ({ data }: { data?: { tenant: { name: string } } }) => [{ title: `Query · ${data?.tenant.name ?? ''} · Wyrd` }];

export default function TenantQuery() {
  const data = useLoaderData<typeof loader>();
  // A navigation to another query starts the working state again from its URL.
  return <Workbench key={useLocation().key} data={data} base={`/t/${encodeURIComponent(data.tenant.key)}/query`} />;
}
