import { useState } from 'react';
import { Link, useLoaderData, useNavigate, useRevalidator, useSearchParams, type LoaderFunctionArgs } from 'react-router';
import type { ActionState } from 'wyrd-ai-ui/contract';
import { loadPanel, type Problem } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';
import { READINESS_WORDS, type GithubIntegrationProps } from 'wyrd-ai-ui/repositories';
import { requestable } from '$lib/access';
import { repositoryHref, undeclaredHref } from '$lib/repositories-host';
import { AccessRequest } from '~/components/AccessRequest';
import { ActionNotice, BODY, CONTROL, DataTable, Fact, LINK, MONO, NOTE, SUB, TD } from '~/components/repositories/parts';
import { DANGER, Pill, UrlModal } from '~/components/settings/parts';
import { Badge, Button, EmptyState, KeyValueList, Notice, PageHeader, Section, cn } from '~/components/ui/primitives';
import { exceptParams } from '~/lib/revalidate';
import { requireTenantSession } from '~/server/session';

/** The disconnect confirmation shows what is already read. */
export const shouldRevalidate = exceptParams('confirm');

/**
 * The tenant's GitHub connection as this browser session: the server's
 * redacted view, then the Repository Cards its repositories are joined to.
 * A refused or unconfigured connection is that panel's state and reads no Card.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session } = await requireTenantSession(params.tenantKey ?? '', request);
  const context = { executor: nodeExecutor(session.client(), (method, path, body) => session.api(method, path, body)), signal: request.signal };
  return { tenant: { key: session.tenantKey, name: session.tenantName }, viewer: session.principalId, github: (await loadPanel('GithubIntegration', {}, context)) as GithubIntegrationProps | Problem };
}

type Send = 'github.connect' | 'github.disconnect';

const ACTIONS = 'flex flex-wrap items-center gap-2';
const DASH = <span className={cn(MONO, 'text-[var(--muted)]')}>—</span>;

/**
 * Settings → Integrations → GitHub: the tenant's one GitHub App connection,
 * its redacted state and the repositories it reaches beside their Repository
 * Cards. Connect asks the host for GitHub's URL and continues there in this
 * tab; disconnect is one confirmed host request. Each is sent once while
 * pending, and the page always shows the connection as the server reads it back.
 */
export default function TenantSettingsIntegrationsGithub() {
  const data = useLoaderData<typeof loader>();
  const navigate = useNavigate();
  const revalidator = useRevalidator();
  const [search] = useSearchParams();
  const [actions, setActions] = useState<Partial<Record<Send, ActionState>>>({});
  const base = `/t/${encodeURIComponent(data.tenant.key)}`;
  const here = `${base}/settings/integrations/github`;
  const result = 'code' in data.github ? null : data.github.result;
  /** The connection the server would not or could not read. */
  const problem = 'code' in data.github ? data.github : result?.state === 'denied' || result?.state === 'error' ? result.problem : null;
  const loaded = result?.state === 'populated' ? result.data : null;
  const connection = loaded?.connection;
  const join = loaded?.cards.state === 'populated' ? loaded.cards.data : undefined;
  const affected = join?.rows.flatMap((row) => (row.card && row.access === 'granted' ? [row.card.name] : [])) ?? [];
  const blocked = (name: Send) => actions[name]?.state === 'pending';
  const host = connection && { label: 'Host', value: <>{connection.host}<span className={cn(SUB, 'font-sans')}>Configured for this deployment</span></>, mono: true };

  /** One host request per press: pending until the server answers, then the connection is read back. */
  async function send(name: Send, method: 'POST' | 'DELETE') {
    if (blocked(name)) return;
    setActions((held) => ({ ...held, [name]: { state: 'pending' } }));
    const response = await fetch(`${here}/connection`, { method }).catch(() => undefined);
    const body = (await response?.json().catch(() => null)) as { authorization_url?: unknown; code?: unknown } | null;
    // GitHub's own pages finish the connection; the control stays pending while the tab leaves.
    if (response?.ok && name === 'github.connect' && typeof body?.authorization_url === 'string' && /^https?:\/\//.test(body.authorization_url)) return window.location.assign(body.authorization_url);
    await revalidator.revalidate();
    const answered: ActionState | undefined =
      response?.ok && name === 'github.disconnect'
        ? undefined
        : body && typeof body.code === 'string'
          ? { state: response?.status === 401 || response?.status === 403 ? 'denied' : 'error', problem: body as unknown as Problem }
          : { state: 'error', problem: { code: 'WYRD_SPEC_500_INTERNAL', title: 'The request did not reach the server.' } };
    setActions((held) => ({ ...held, [name]: answered }));
  }

  return (
    <>
      <title>{`GitHub · Settings · ${data.tenant.name} · Wyrd`}</title>
      <PageHeader
        eyebrow={
          <Link className="text-[var(--muted)] no-underline hover:text-[var(--text)]" to={`${base}/settings/integrations`}>
            ← Integrations
          </Link>
        }
        title="GitHub"
        description="One GitHub App connection for this tenant. Connecting gives Wyrd access to the repositories you select on GitHub; it does not register Repository Cards or start verification."
      />
      <div className={BODY}>
        <ActionNotice state={actions['github.connect'] ?? actions['github.disconnect']} />
        {problem ? (
          <Notice tone={requestable(data.github) ? 'warn' : 'danger'} title={problem.title} detail={problem.detail} code={problem.code} remediation={problem.remediation}>
            {requestable(data.github) && <AccessRequest action="Configure the GitHub connection" />}
          </Notice>
        ) : connection?.state === 'not_connected' && host ? (
          <Section title="Connection">
            <div className="grid max-w-[640px] gap-4">
              <KeyValueList items={[{ label: 'State', value: <Pill tone="off" label="Not connected" /> }, host]} />
              <p className={NOTE}>
                GitHub handles App installation, your authorization and which repositories Wyrd may read on {connection.host}. When you finish there, GitHub returns you to Wyrd and the connection is verified.
              </p>
              <div className={ACTIONS}>
                <Button type="button" variant="primary" disabled={blocked('github.connect')} aria-busy={blocked('github.connect') || undefined} onClick={() => void send('github.connect', 'POST')}>
                  {blocked('github.connect') ? 'Connecting…' : 'Connect GitHub'}
                </Button>
              </div>
            </div>
          </Section>
        ) : (
          connection &&
          loaded &&
          host && (
            <>
              <Section
                title="Connection"
                actions={
                  <>
                    <a className={CONTROL} href={`https://${connection.host}/apps/${connection.app.slug}/installations/new`} target="_blank" rel="noopener noreferrer">
                      Manage access on GitHub ↗
                    </a>
                    {blocked('github.disconnect') ? (
                      <Button type="button" variant="danger" disabled aria-busy="true">
                        Disconnect
                      </Button>
                    ) : (
                      <Link className={DANGER} to={`${here}?confirm=disconnect`} preventScrollReset>
                        Disconnect
                      </Link>
                    )}
                  </>
                }
              >
                <KeyValueList
                  className="max-w-[640px]"
                  items={[
                    {
                      label: 'State',
                      value:
                        connection.state === 'suspended' ? (
                          <>
                            <Pill tone="danger" label="Access lost" />
                            <span className={SUB}>GitHub reports the installation suspended or removed. New verification stopped; unfinished executions were cancelled.</span>
                          </>
                        ) : (
                          <Pill tone="ok" label="Connected" />
                        ),
                    },
                    { label: 'Installation', value: <>{connection.installation_id ?? '—'}<span className={SUB}>App {connection.app.slug}</span></>, mono: true },
                    host,
                  ]}
                />
              </Section>

              <Section title="Repository access granted on GitHub" padded={false}>
                {(loaded.cards.state !== 'populated' || join?.partial) && (
                  <div className="border-b border-[var(--border-soft)] p-4">
                    {loaded.cards.state !== 'populated' ? (
                      <Notice tone="warn" title="Repository Cards unavailable" detail={`${loaded.cards.problem.title}. Registration is not shown.`} code={loaded.cards.problem.code} />
                    ) : (
                      <Notice title={join?.partial} />
                    )}
                  </div>
                )}
                {connection.state === 'suspended' ? (
                  <EmptyState title="No repository access" description="The installation is suspended or removed. Registered Repository Cards and their history stay readable." />
                ) : !connection.repositories.length ? (
                  <EmptyState title="No repositories" description="The installation has no repository selected on GitHub." />
                ) : (
                  <DataTable label="Repository access" columns={['GitHub repository', 'repository_id', 'Repository Card (registration is separate)', 'Automatic verification']}>
                    {connection.repositories.map((repository) => {
                      /** The Repository Card of this reachable repository; undefined when it has none or the join cannot say. */
                      const row = join?.rows.find((one) => one.card && one.repositoryId === repository.repository_id);
                      const readiness = row ? row.readiness : join && !join.partial ? 'undeclared' : undefined;
                      const fact = readiness && READINESS_WORDS[readiness];
                      return (
                        <tr key={repository.repository_id}>
                          <td className={TD}>
                            <a className={cn(LINK, MONO)} href={`https://${connection.host}/${repository.full_name}`} target="_blank" rel="noopener noreferrer">
                              {repository.full_name} ↗
                            </a>
                          </td>
                          <td className={cn(TD, MONO)}>{repository.repository_id}</td>
                          <td className={TD}>
                            {row?.card ? (
                              <Link className={cn(LINK, MONO)} to={repositoryHref(base, { kind: 'Repository', name: row.card.name, version: row.card.opens })}>
                                Repository/{row.card.name}@{row.card.opens}
                              </Link>
                            ) : readiness === 'undeclared' ? (
                              <span className="inline-flex items-center gap-2">
                                <Badge>no Card</Badge>
                                <Link className={cn(LINK, 'text-[12px]')} to={undeclaredHref(base, repository.repository_id)}>
                                  How to declare
                                </Link>
                              </span>
                            ) : (
                              DASH
                            )}
                          </td>
                          <td className={TD}>{fact ? <Fact {...fact} /> : DASH}</td>
                        </tr>
                      );
                    })}
                  </DataTable>
                )}
                <p className={cn(NOTE, 'border-t border-[var(--border-soft)] px-4 py-3')}>
                  Adding access on GitHub never creates a Repository Card or bindings. Removing access stops new verification for that repository and cancels its unfinished executions; recorded evidence stays.
                </p>
              </Section>
            </>
          )
        )}
      </div>

      {search.get('confirm') === 'disconnect' && connection && connection.state !== 'not_connected' && (
        <UrlModal
          title="Disconnect GitHub?"
          close={here}
          footer={
            <>
              <Link className={CONTROL} to={here} preventScrollReset>
                Cancel
              </Link>
              <Button
                type="button"
                variant="danger"
                onClick={() => {
                  void navigate(here, { preventScrollReset: true });
                  void send('github.disconnect', 'DELETE');
                }}
              >
                Disconnect GitHub
              </Button>
            </>
          }
        >
          <ul className="m-0 grid list-disc gap-1.5 pl-5 text-[13px]">
            <li>{join ? `New verification stops for ${affected.length} Repository Card${affected.length === 1 ? '' : 's'} with access${affected.length ? ` (${affected.join(', ')})` : ''}.` : 'New verification stops for every Repository Card.'}</li>
            <li>Unfinished executions for those repositories are cancelled.</li>
            <li>Recorded executions, verdicts and evidence stay. Repository Cards and versions are unchanged.</li>
          </ul>
          <p className="m-0 mt-3 text-[12.5px] text-[var(--muted)]">Uninstalling the App stays on GitHub.</p>
        </UrlModal>
      )}
    </>
  );
}
