import { Link, useSearchParams } from 'react-router';
import type { CardTypes } from 'wyrd-ai';
import { adapterLabel, credentialOf, modelPath } from '$lib/gateway';
import { CONTROL, DataTable, LINK, MONO, TD } from '~/components/repositories/parts';
import { FOOT, Pill, SELECTED, SMALL } from '~/components/settings/parts';
import { Refusal } from '~/components/settings/Refusal';
import { Badge, EmptyState, KeyValueList, Notice, Section, cn } from '~/components/ui/primitives';
import type { GatewayData } from '~/routes/tenant-settings-gateway';

type Data = Extract<GatewayData, { tab: 'deployments' }>;
type Row = NonNullable<Data['view']['value']>['deployments'][number];

const ACCESS = { open: 'Open', granted: 'Granted only' } as const;
const MUTED = 'text-[var(--muted)]';

/**
 * Whether new calls are refused, and why, from the state of the credential the deployment names and this
 * server's cooldown; a missing or revoked key refuses.
 */
function state(row: Row) {
  const credential = credentialOf(row.deployment as CardTypes.ProviderDeployment);
  if (credential && row.credential_state !== 'active')
    return ['danger', 'Refusing calls', `${row.credential_state === 'revoked' ? 'Its credential was revoked' : 'Its credential does not exist'}. New calls are refused until the deployment uses an active key.`] as const;
  if (row.cooling_down)
    return ['warn', 'Cooling down', 'Its provider failed recently. Until the cooldown ends this server tries its other candidates first and calls it only when none answers; other servers keep their own.'] as const;
  return ['ok', 'Admitting calls', null] as const;
}

const scopeText = (scope: CardTypes.GatewayFallbackPolicy['rules'][number]['scope']) => (scope === 'global' ? 'all calls' : 'operation' in scope ? scope.operation.operation : modelPath(scope.model.model));

/**
 * Gateway → Deployments: each configured route with its adapter, model
 * allowlist, access and the named credential it uses. Open admits anyone
 * holding a covering gateway invoke grant; Granted admits only grants scoped
 * to the deployment or its models, which Roles manages. The credential links
 * to Secrets, which owns it.
 */
export function Deployments({ data, here, to }: { data: Data; here: (change: Record<string, string | null>) => string; to: (path: string, params?: Record<string, string>) => string }) {
  const [search] = useSearchParams();
  const view = data.view.value;
  if (data.view.problem || !view) return <Refusal problem={data.view.problem} action="Manage the LLM Gateway" />;
  const rows = view.deployments;
  const open = rows.find((row) => row.deployment.name === search.get('d')) ?? null;
  const naming = (name: string) =>
    view.fallback.rules.filter((rule) => (typeof rule.scope !== 'string' && 'model' in rule.scope && rule.scope.model.model.deployment === name) || rule.candidates.some((c) => c.deployment === name));
  const secret = (credential: string) => (
    <Link className={cn(LINK, MONO)} to={to('secrets', { key: credential })}>
      {credential}
    </Link>
  );
  const chips = (names: readonly string[]) => (
    <span className="flex flex-wrap gap-1">
      {names.map((name) => (
        <Badge key={name}>{name}</Badge>
      ))}
    </span>
  );

  return (
    <>
      <Section padded={false}>
        {rows.length ? (
          <DataTable label="Deployments" columns={['Deployment', 'Adapter', 'Allowed models', 'Access', 'Credential', 'Status']}>
            {rows.map((row) => {
              const d = row.deployment;
              const [tone, label] = state(row);
              const credential = credentialOf(d as CardTypes.ProviderDeployment);
              const shown = open?.deployment.name === d.name;
              return (
                <tr key={d.name} className={shown ? SELECTED : undefined}>
                  <td className={cn(TD, 'whitespace-nowrap')}>
                    <Link className={cn(LINK, 'font-semibold')} to={here({ d: shown ? null : d.name })} aria-expanded={shown} preventScrollReset>
                      {d.name}
                    </Link>
                  </td>
                  <td className={cn(TD, 'whitespace-nowrap')}>{adapterLabel(d.adapter as CardTypes.ProviderAdapter)}</td>
                  <td className={TD}>{d.models?.length ? chips(d.models) : <span className={MUTED}>Any model</span>}</td>
                  <td className={cn(TD, 'whitespace-nowrap')}>{ACCESS[d.access ?? 'open']}</td>
                  <td className={cn(TD, 'whitespace-nowrap')}>{credential ? secret(credential) : <span className={MUTED}>None</span>}</td>
                  <td className={TD}>
                    <Pill tone={tone} label={label} />
                  </td>
                </tr>
              );
            })}
          </DataTable>
        ) : (
          <EmptyState title="No deployments" description="Callers have nowhere to send model calls." />
        )}
      </Section>
      {view.next && (
        <p className="m-0">
          <Link className={CONTROL} to={here({ after: view.next, d: null })}>
            More deployments
          </Link>
        </p>
      )}

      {open &&
        (() => {
          const [tone, label, reason] = state(open);
          const d = open.deployment;
          const credential = credentialOf(d as CardTypes.ProviderDeployment);
          const rules = naming(d.name);
          return (
            <Section
              padded={false}
              title={d.name}
              actions={
                <Link className={cn(CONTROL, SMALL)} to={here({ d: null })} preventScrollReset>
                  Close
                </Link>
              }
              data-testid="deployment-detail"
            >
              <div className="grid gap-4 p-4">
                {reason && (
                  <div data-testid="deployment-state">
                    <Notice tone={tone === 'danger' ? 'danger' : 'warn'} title={label} detail={reason}>
                      {tone === 'danger' && credential && (
                        <Link className={LINK} to={to('secrets', { key: credential })}>
                          Open {credential} in Secrets
                        </Link>
                      )}
                    </Notice>
                  </div>
                )}
                <KeyValueList
                  items={[
                    { label: 'Adapter', value: adapterLabel(d.adapter as CardTypes.ProviderAdapter) },
                    { label: 'Callers address', value: chips(d.models?.length ? d.models.map((m) => `${d.name}/${m}`) : [`${d.name}/<model>`]) },
                    {
                      label: 'Access',
                      value: (
                        <>
                          {(d.access ?? 'open') === 'open' ? 'Open: anyone with a gateway invoke grant that covers it.' : 'Granted only: grants scoped to this deployment or its models.'}{' '}
                          <Link className={LINK} to={to('roles')}>
                            Grants are in Roles
                          </Link>
                        </>
                      ),
                    },
                    {
                      label: 'Credential',
                      value: credential ? (
                        <>
                          {secret(credential)} <span className={cn(MUTED, 'text-[12px]')}>Replace, revoke or renew it in Secrets.</span>
                        </>
                      ) : (
                        <span className={MUTED}>None: the provider needs no key.</span>
                      ),
                    },
                    {
                      label: 'Fallback rules',
                      value: (
                        <span className="flex flex-wrap items-center gap-2">
                          {rules.length ? chips(rules.map((rule) => `${scopeText(rule.scope)} → ${rule.candidates.map(modelPath).join(', ')}`)) : <span className={MUTED}>None name this deployment.</span>}
                          <Link className={LINK} to={to('gateway', { tab: 'controls' })}>
                            Controls
                          </Link>
                        </span>
                      ),
                    },
                  ]}
                />
              </div>
              <div className={FOOT}>
                <span>Calls through this deployment</span>
                <Link className={LINK} to={to('/observe', { signal: 'traces', where: JSON.stringify([{ column: 'service_name', value: 'wyrd.gateway' }]) })}>
                  Open calls in Observe
                </Link>
              </div>
            </Section>
          );
        })()}
    </>
  );
}
