/**
 * Settings → Integrations (`/t/$tenantKey/settings/integrations`): the GitHub
 * App installation this workspace verifies pull requests through, and the
 * repositories it reaches with the Card each one belongs to. GitHub owns which
 * repositories are reachable; Wyrd owns only the association.
 */
import { useState } from 'react';
import { Link } from '@tanstack/react-router';
import { useInfiniteQuery, useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { ArrowUpRight, RefreshCw } from 'lucide-react';
import { CardLink } from '@spa/components/CardLink';
import { ReadState } from '@spa/components/FacetRail';
import { CELL, PagedRead, WIDE } from '@spa/components/library';
import { DANGER, Mark, PRIMARY, Refused } from '@spa/components/settings/controls';
import { Facts, PageBand } from '@spa/components/settings/inspector';
import { Button, CONTROL, LINK, Modal, Notice, StatusBadge, TableHead, TableRow, cn } from '@spa/components/ui/core';
import type { GithubConnectionView } from '@spa/generated/contracts';
import { READINESS } from '@spa/features/repositories/readiness';
import { formatAccountTimestamp, holdsPermission } from '@spa/lib/account';
import { deleteGithubConnection, postGithubConnect } from '@spa/lib/http';
import { shownProblem } from '@spa/lib/problems';
import { githubConnectionQueryOptions, queryKeys, repositoriesQueryOptions } from '@spa/lib/queries';
import { useTenantSession } from './TenantLayout';

const STATES = {
  active: { tone: 'ok', label: 'Connected' },
  suspended: { tone: 'warn', label: 'Suspended on GitHub' },
  not_connected: { tone: 'neutral', label: 'Not connected' },
} as const;

export default function IntegrationsPage() {
  const { tenant, principal_id, permissions } = useTenantSession();
  const client = useQueryClient();
  const connection = useQuery(githubConnectionQueryOptions(tenant, principal_id));
  // GitHub changes the installation in its own tab, and with it which repositories are reachable.
  const refresh = async () => {
    await connection.refetch();
    await client.invalidateQueries({ queryKey: queryKeys.repositoriesPrefix(tenant, principal_id) });
  };
  const manages = holdsPermission(permissions, 'github_connections:write');
  return (
    <div className="flex h-full min-h-0 flex-col">
      <PageBand title="GitHub" detail="Pull request verification">
        {connection.data && <StatusBadge {...STATES[connection.data.state]}>{STATES[connection.data.state].label}</StatusBadge>}
        <Button type="button" size="xs" disabled={connection.isFetching} onClick={() => void refresh()}>
          <RefreshCw size={14} aria-hidden="true" />
          Refresh
        </Button>
      </PageBand>
      <div className="min-h-0 flex-1 overflow-y-auto">
        <ReadState query={connection} loading="Loading the GitHub connection…">
          {(view) => (view.state === 'not_connected' ? <Connect view={view} manages={manages} /> : <Connected view={view} manages={manages} />)}
        </ReadState>
      </div>
    </div>
  );
}

/** Begin an installation. GitHub finishes it in its own tab, and Refresh reads what it left. */
function Connect({ view, manages }: { readonly view: GithubConnectionView; readonly manages: boolean }) {
  const { tenant } = useTenantSession();
  const connect = useMutation({ mutationFn: () => postGithubConnect(tenant) });
  return (
    <section className="grid max-w-[640px] justify-items-start gap-4 p-5" aria-label="Connect GitHub">
      <p className="m-0 text-[14px]">
        Install the <b className="font-semibold">{view.app.slug}</b> GitHub App and choose the repositories it may read. Wyrd then reviews
        their pull requests under each repository's selected Card.
      </p>
      {connect.data ? (
        <>
          <a href={connect.data.authorization_url} target="_blank" rel="noreferrer" className={PRIMARY}>
            <Mark method="github" />
            Continue on GitHub
            <ArrowUpRight size={14} aria-hidden="true" />
          </a>
          <p className="m-0 text-[13px] text-[var(--muted)]">
            GitHub opens in a new tab. Finish before {formatAccountTimestamp(connect.data.expires_at)} UTC, then come back and refresh.
          </p>
        </>
      ) : manages ? (
        <Button type="button" variant="primary" disabled={connect.isPending} onClick={() => connect.mutate()}>
          <Mark method="github" />
          {connect.isPending ? 'Preparing…' : 'Connect GitHub'}
        </Button>
      ) : (
        <Notice title="An administrator must connect GitHub" detail="Your access can read this connection but not change it." />
      )}
      {connect.error && <Refused problem={shownProblem(connect.error)} />}
    </section>
  );
}

function Connected({ view, manages }: { readonly view: GithubConnectionView; readonly manages: boolean }) {
  const { tenant, principal_id } = useTenantSession();
  const client = useQueryClient();
  const [confirming, setConfirming] = useState(false);
  const repositories = useInfiniteQuery(repositoriesQueryOptions(tenant, principal_id, { reachable: true, limit: 200 }));
  const disconnect = useMutation({
    mutationFn: () => deleteGithubConnection(tenant),
    onSuccess: (left) => {
      setConfirming(false);
      client.setQueryData(githubConnectionQueryOptions(tenant, principal_id).queryKey, left);
      // Readiness and reachability both follow the connection.
      void client.invalidateQueries({ queryKey: queryKeys.repositoriesPrefix(tenant, principal_id) });
    },
  });
  const base = `/t/${encodeURIComponent(tenant)}`;
  return (
    <>
      {view.state === 'suspended' && (
        <div className="p-5 pb-0">
          <Notice tone="warn" title="GitHub suspended this installation" detail="Pull requests do not start verification until it is resumed on GitHub." />
        </div>
      )}
      <Facts
        items={[
          ['Host', view.host],
          ['App', `${view.app.slug} (${view.app.id})`],
          ['Installation ID', view.installation_id ?? '—'],
          ['Connected', `${formatAccountTimestamp(view.connected_at)} UTC`],
        ]}
      />
      <div className="flex flex-wrap items-center gap-4 border-b border-[var(--border)] px-4 py-3">
        <a href={`https://${view.host}/apps/${encodeURIComponent(view.app.slug)}/installations/new`} target="_blank" rel="noreferrer" className={CONTROL}>
          Manage access on GitHub
          <ArrowUpRight size={14} aria-hidden="true" />
        </a>
        <p className="m-0 min-w-0 flex-1 basis-[260px] text-[13px] text-[var(--muted)]">
          GitHub controls repository access. Automatic reviews also need a selected Repository Card with Verifier bindings.
        </p>
      </div>
      <PagedRead query={repositories} loading="Loading repositories…" more="More repositories">
        {(pages) => (
          <table aria-label="Reachable repositories" className="w-full table-fixed border-collapse text-left">
            <TableHead>
              <tr>
                <th scope="col" className={CELL}>
                  GitHub repository
                </th>
                <th scope="col" className={cn(CELL, WIDE, 'w-[18%]')}>
                  Repository ID
                </th>
                <th scope="col" className={cn(CELL, 'w-[28%]')}>
                  Repository Card
                </th>
                <th scope="col" className={cn(CELL, WIDE, 'w-[20%]')}>
                  Auto-verification
                </th>
              </tr>
            </TableHead>
            <tbody>
              {pages.flatMap(({ items }) =>
                items.map((each) => (
                  <TableRow key={`${each.repository_id}:${each.name ?? ''}`} className="h-10 border-[var(--border-soft)]">
                    <td className={cn(CELL, 'font-medium')}>{each.full_name}</td>
                    <td className={cn(CELL, WIDE, 'font-mono text-[12.5px]')}>{each.repository_id}</td>
                    <td className={CELL}>
                      {each.name && each.opens ? (
                        <CardLink card={{ kind: 'Repository', name: each.name, version: each.opens }} />
                      ) : (
                        <Link to={`${base}/repositories/declare/${encodeURIComponent(each.repository_id ?? '')}` as never} className={cn(LINK, 'text-[13px]')}>
                          No Card. How to declare
                        </Link>
                      )}
                    </td>
                    <td className={cn(CELL, WIDE)}>
                      <StatusBadge tone={READINESS[each.readiness].tone} className="text-[13px]">
                        {READINESS[each.readiness].label}
                      </StatusBadge>
                    </td>
                  </TableRow>
                )),
              )}
            </tbody>
          </table>
        )}
      </PagedRead>
      {manages && (
        <section aria-label="Disconnect" className="flex flex-wrap items-center gap-4 border-t border-[var(--border)] px-4 py-4">
          <p className="m-0 min-w-0 flex-1 basis-[260px] text-[13px] text-[var(--muted)]">
            Disconnecting stops pull request verification. Cards, bindings and past reviews stay.
          </p>
          <button type="button" className={DANGER} onClick={() => setConfirming(true)}>
            Disconnect GitHub
          </button>
        </section>
      )}
      <Modal
        open={confirming}
        onOpenChange={setConfirming}
        title="Disconnect GitHub?"
        subtitle="New pull request changes will not be verified until GitHub is connected again."
        footer={
          <>
            <Button type="button" onClick={() => setConfirming(false)}>
              Cancel
            </Button>
            <Button type="button" variant="danger" disabled={disconnect.isPending} onClick={() => disconnect.mutate()}>
              {disconnect.isPending ? 'Disconnecting…' : 'Disconnect'}
            </Button>
          </>
        }
      >
        {disconnect.error ? <Refused problem={shownProblem(disconnect.error)} /> : null}
      </Modal>
    </>
  );
}
