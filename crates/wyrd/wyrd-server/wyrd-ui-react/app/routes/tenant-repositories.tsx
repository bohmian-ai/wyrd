/**
 * Repositories: Repository Cards beside the GitHub repositories the tenant
 * can reach. Search and Show live in the URL and travel with every row a
 * reader opens, so the way back restores the same rows.
 */
import { useState } from 'react';
import { useLoaderData, useNavigate } from 'react-router';
import type { LoaderFunctionArgs } from 'react-router';
import type { ActionIntent, ActionState, CardRef } from 'wyrd-ai-ui/contract';
import { loadPanel, validateIntent, type Problem, type RepositoryIndexInput, type RepositoryIndexProps } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { readIndex, repositoryHref, undeclaredHref, writeIndex } from '$lib/repositories-host';
import { Crumbs } from '~/components/Crumbs';
import { BODY, ProblemNotice } from '~/components/repositories/parts';
import { RepositoryIndex } from '~/components/repositories/RepositoryIndex';
import { requireTenantSession } from '~/server/session';

/**
 * The Repositories index as this tenant's browser session: Repository Cards
 * joined to the GitHub connection's reachable repositories. The URL's search
 * and Show choice pass the catalog schema first; an invalid one issues no read.
 * `search` is the state every opened row carries so the way back restores it.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const { session, url } = await requireTenantSession(tenantKey, request);
  const context = { executor: nodeExecutor(session.client(), (path) => session.api('GET', path)), signal: request.signal };
  const index = (await loadPanel('RepositoryIndex', readIndex(url.searchParams), context)) as RepositoryIndexProps | Problem;
  return { tenantKey, tenantName: session.context().tenant.name, search: url.search, index };
}

export const meta = ({ data }: { data?: { tenantName: string } }) => [{ title: `Repositories · ${data?.tenantName ?? ''} · Wyrd` }];

export default function TenantRepositories() {
  const data = useLoaderData<typeof loader>();
  const navigate = useNavigate();
  const base = `/t/${encodeURIComponent(data.tenantKey)}`;
  const [actions, setActions] = useState<Record<string, ActionState>>({});

  function onaction(intent: ActionIntent) {
    const valid = validateIntent('RepositoryIndex', intent);
    if ('code' in valid) return setActions({ [intent.name]: { state: 'error', problem: valid } });
    const back = data.search || undefined;
    setActions({});
    // Settings is not a route of this app, so the tenant's GitHub connection page loads as a document.
    if (valid.name === 'connection.open') window.location.assign(`${base}/settings/integrations/github`);
    else if (valid.name === 'card.open') void navigate(repositoryHref(base, (valid.input as { card_ref: CardRef }).card_ref, { back }));
    else if (valid.name === 'repository.declare') void navigate(undeclaredHref(base, (valid.input as { repository_id: string }).repository_id, back));
    else void navigate(`${base}/repositories${writeIndex(valid.input as RepositoryIndexInput)}`, { preventScrollReset: true });
  }

  return (
    <>
      <Crumbs items={[{ label: data.tenantKey }, { label: 'Repositories' }]} />
      {'code' in data.index ? (
        <div className={BODY}>
          <ProblemNotice problem={data.index} />
        </div>
      ) : (
        <RepositoryIndex {...data.index} actions={actions} onaction={onaction} />
      )}
    </>
  );
}
