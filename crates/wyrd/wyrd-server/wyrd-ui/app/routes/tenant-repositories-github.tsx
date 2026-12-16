/** A reachable GitHub repository with no Repository Card: how to declare one. Nothing here registers anything. */
import { useLoaderData } from 'react-router';
import type { LoaderFunctionArgs } from 'react-router';
import { loadPanel, type Problem, type RepositoryDeclareProps } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { readBack } from '$lib/repositories-host';
import { Crumbs } from '~/components/Crumbs';
import { BODY, ProblemNotice } from '~/components/repositories/parts';
import { RepositoryDeclare } from '~/components/repositories/RepositoryDeclare';
import { requireTenantSession } from '~/server/session';

/**
 * One reachable GitHub repository without a Repository Card, as this
 * tenant's browser session. An id the tenant's connection does not reach is
 * not found and names no repository.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const { session, url } = await requireTenantSession(tenantKey, request);
  const context = { executor: nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)), signal: request.signal };
  const declare = (await loadPanel('RepositoryDeclare', { repositoryId: params.repositoryId }, context)) as RepositoryDeclareProps | Problem;
  return { tenantKey, viewer: session.principalId, back: readBack(url.searchParams), declare };
}

const nameOf = (declare: RepositoryDeclareProps | Problem | undefined) => (declare && !('code' in declare) && declare.result.state === 'populated' ? declare.result.data.fullName : 'GitHub repository');

export const meta = ({ data }: { data?: { declare: RepositoryDeclareProps | Problem } }) => [{ title: `${nameOf(data?.declare)} · Repositories · Wyrd` }];

export default function TenantRepositoriesGithub() {
  const data = useLoaderData<typeof loader>();
  const base = `/t/${encodeURIComponent(data.tenantKey)}`;
  return (
    <>
      <Crumbs items={[{ label: data.tenantKey }, { label: 'Repositories', href: `${base}/repositories${data.back}` }, { label: nameOf(data.declare) }]} />
      {'code' in data.declare ? (
        <div className={BODY}>
          <ProblemNotice problem={data.declare} />
        </div>
      ) : (
        <RepositoryDeclare {...data.declare} />
      )}
    </>
  );
}
