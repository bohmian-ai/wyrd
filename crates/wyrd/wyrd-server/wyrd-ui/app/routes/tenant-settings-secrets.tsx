import { Form, Link, useActionData, useLoaderData, useSearchParams, type ActionFunctionArgs, type LoaderFunctionArgs } from 'react-router';
import { isHttpError } from '$lib/server/http';
import type { CardTypes } from 'wyrd-ai';
import { fmtInstant } from 'wyrd-ai-ui/format';
import { call, id, read } from '$lib/server/admin';
import type { BrowserSession } from '$lib/server/auth/browser-sessions';
import { reject } from '$lib/server/auth/session';
import { safeProblem } from '$lib/server/problem';
import { ProblemNotice, UrlDrawer, guidance, type ShownProblem } from '~/components/observe/Console';
import { BODY, CONTROL, DataTable, LINK, SUB, TD } from '~/components/repositories/parts';
import { Outcome } from '~/components/settings/Outcome';
import { DANGER, HINT, PRIMARY, Pill, SELECTED, SMALL, STATS, UrlModal } from '~/components/settings/parts';
import { Button, EmptyState, Field, Input, MetricCard, Notice, PageHeader, Section, Select, cn } from '~/components/ui/primitives';
import { exceptParams } from '~/lib/revalidate';
import type { AccessActed } from '~/server/access';
import { requireTenantSession, tenantAction } from '~/server/session';

/** The server that owns a secret, and so its lifecycle. */
type Owner = 'provider' | 'operator' | 'oidc' | 'issuer';
/** One stored secret, as its owner projects it; the value itself is never read. */
type Secret = {
  owner: Owner;
  /** The owner's own key: credential name, connection id, or issuer URL. */
  key: string;
  name: string;
  kind: string;
  usedBy: string;
  /** Gateway deployments that authenticate with this provider key; Gateway owns the binding. */
  deployments: string[];
  /** When the value was last replaced, where the owner records it. */
  rotated: string | null;
  state: 'active' | 'revoked' | 'disabled' | 'candidate';
  /** How the value is replaced: one value, a username and password, or a new sign-in candidate. */
  replace: 'value' | 'basic' | 'stage' | null;
  /** What the replacement value is called. */
  field: string;
  /** Owner fields the replacement sends back: the provider tag, the HTTP scheme and header. */
  detail: Record<string, string>;
  renew: boolean;
  revoke: boolean;
};
/** The secret-bearing part of `GET /v1/tenants/{tenantKey}/identity/oidc/connections`; the client secret is never returned. */
type OidcView = { id: string; state: 'Candidate' | 'Active' | 'Inactive'; issuer: string; client_auth: 'SecretBasic' | 'SecretPost' | 'Public' };
type Connections = { active: OidcView | null; candidate: OidcView | null };
/** `GET /v1/tenants/{tenantKey}/admin/trusted-issuers` item; the client secret is never returned. */
type TrustedIssuerView = { issuer: string; client_id: string; client_auth: string };
/** One page of an owner's redacted directory, with `next` for the page after it. */
type Page<K extends string, T> = Record<K, T[]> & { next?: string | null };
/** Rows per Operator connection or trusted issuer page; the server caps a page at 200. */
const PAGE = 100;
/** Where each paged owner resumes, by the query key that carries it: provider keys, Operator connections, trusted issuers. */
type Resume = { after: string | null; operators: string | null; issuers: string | null };

const OWNERS = { provider: 'Gateway provider keys', operator: 'Operator connections', oidc: 'Company SSO', issuer: 'Trusted issuers' } as const;
const OPERATOR = { slack: ['Slack', 'Bot token'], pager_duty: ['PagerDuty', 'Integration key'], http: ['HTTP', 'Bearer token'] } as const;
const host = (url: string) => url.replace(/^https?:\/\//, '').replace(/\/.*$/, '');

function providerRow(view: CardTypes.ProviderCredentialView, deployments: string[]): Secret {
  const managed = view.source === 'managed_secret';
  const live = view.state === 'active';
  const source = typeof view.source === 'string' ? '' : 'environment' in view.source ? ' · environment' : ' · external secret';
  return {
    owner: 'provider',
    key: view.name,
    name: view.name,
    kind: `Gateway provider key${source}`,
    usedBy: `Gateway · ${view.provider}`,
    deployments,
    rotated: view.rotated_at,
    state: view.state,
    replace: managed && live ? 'value' : null,
    field: 'API key',
    detail: { provider: view.provider },
    renew: managed && live,
    revoke: live,
  };
}

function operatorRow(view: CardTypes.OperatorConnectionView): Secret {
  const [label, field] = OPERATOR[view.provider];
  const auth = view.provider === 'http' ? view.auth : null;
  return {
    owner: 'operator',
    key: view.connection_id,
    name: view.name,
    kind: `Operator connection · ${label}`,
    usedBy: 'Operators',
    deployments: [],
    rotated: null,
    state: view.status === 'active' ? 'active' : 'disabled',
    replace: auth?.scheme === 'basic' ? 'basic' : 'value',
    field: auth?.scheme === 'header' ? `Value of ${auth.name}` : field,
    detail: { provider: view.provider, ...(auth ? { scheme: auth.scheme } : {}), ...(auth?.scheme === 'header' ? { header: auth.name } : {}) },
    renew: true,
    revoke: false,
  };
}

function oidcRows(connections: Connections): Secret[] {
  return [connections.active, connections.candidate].flatMap((view) =>
    view === null || view.client_auth === 'Public'
      ? []
      : [
          {
            owner: 'oidc',
            key: view.id,
            name: host(view.issuer),
            kind: 'Company SSO client secret',
            usedBy: view.state === 'Active' ? 'Sign-in' : 'Sign-in · not on yet',
            deployments: [],
            rotated: null,
            state: view.state === 'Active' ? 'active' : 'candidate',
            replace: 'stage',
            field: 'Client secret',
            detail: {},
            renew: true,
            revoke: false,
          } satisfies Secret,
        ],
  );
}

function issuerRow(view: TrustedIssuerView): Secret {
  return {
    owner: 'issuer',
    key: view.issuer,
    name: host(view.issuer),
    kind: 'Trusted issuer client secret',
    usedBy: `Workload sign-in · ${view.client_id}`,
    deployments: [],
    rotated: null,
    state: 'active',
    replace: 'value',
    field: 'Client secret',
    detail: {},
    renew: true,
    revoke: false,
  };
}

/** The drawers and the revoke confirmation show what is already read. */
export const shouldRevalidate = exceptParams('drawer', 'replace', 'confirm');

/**
 * One inventory composed from the four owners, each read on its own, with the
 * Gateway deployments that use each provider key: an owner that refuses or
 * fails shows its safe problem and lists nothing, never an empty success. No
 * owner returns a secret's value, so none reaches this page.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session, url } = await requireTenantSession(params.tenantKey ?? '', request);
  const paging: Resume = { after: null, operators: null, issuers: null };
  const resume = (key: keyof Resume) => {
    const after = url.searchParams.get(key);
    return after ? `&after=${encodeURIComponent(after)}` : '';
  };
  const owned = async (owner: Owner, rows: () => Promise<Secret[]>) => {
    try {
      return { owner, rows: await rows(), problem: null };
    } catch (cause) {
      if (!isHttpError(cause)) throw cause;
      return { owner, rows: [], problem: safeProblem(cause) as ShownProblem };
    }
  };
  const results = await Promise.all([
    // One page of keys after `?after=`, each with the deployments naming it, joined by the server; a selected `?key=`
    // beyond that page is read on its own, so a link from a deployment always shows its key.
    owned('provider', async () => {
      const after = url.searchParams.get('after');
      const page = await read<CardTypes.ProviderCredentialInventory>(session, `/admin/gateway/views/credentials${after ? `?after=${encodeURIComponent(after)}` : ''}`);
      paging.after = page.next ?? null;
      const key = url.searchParams.get('key');
      const uses = [...page.credentials];
      if (key && !uses.some((use) => use.credential.name === key))
        uses.push(...(await read<CardTypes.ProviderCredentialInventory>(session, `/admin/gateway/views/credentials?name=${encodeURIComponent(key)}`)).credentials);
      return uses.map((use) => providerRow(use.credential, [...use.deployments]));
    }),
    // Operator connections and secret-holding trusted issuers: one bounded page each, resumed from its own key.
    owned('operator', async () => {
      const page = await read<Page<'connections', CardTypes.OperatorConnectionView>>(session, `/operator-connections?limit=${PAGE}${resume('operators')}`);
      paging.operators = page.next ?? null;
      return page.connections.map(operatorRow);
    }),
    owned('oidc', async () => oidcRows(await read<Connections>(session, '/identity/oidc/connections'))),
    owned('issuer', async () => {
      const page = await read<Page<'issuers', TrustedIssuerView>>(session, `/admin/trusted-issuers?secret_only=true&limit=${PAGE}${resume('issuers')}`);
      paging.issuers = page.next ?? null;
      return page.issuers.map(issuerRow);
    }),
  ]);
  return {
    tenant: { key: session.tenantKey, name: session.tenantName },
    viewer: session.principalId,
    secrets: results.flatMap((result) => result.rows),
    next: paging,
    problems: results.flatMap(({ owner, problem }) => (problem ? [{ owner, label: OWNERS[owner], problem }] : [])),
  };
}

/** One required, bounded form field. */
function field(form: FormData, name: string): string {
  const value = form.get(name);
  if (typeof value !== 'string' || !value.trim() || value.length > 8192) reject('validation');
  return value.trim();
}

function owner(form: FormData): Owner {
  const value = field(form, 'owner');
  if (!Object.hasOwn(OWNERS, value)) reject('validation');
  return value as Owner;
}

/** The operator-connection patch that replaces only its secret. */
function operatorSecret(form: FormData) {
  const provider = field(form, 'provider');
  if (provider === 'slack') return { provider, bot_token: field(form, 'value') };
  if (provider === 'pager_duty') return { provider, integration_key: field(form, 'value') };
  if (provider !== 'http') reject('validation');
  const scheme = field(form, 'scheme');
  if (scheme === 'bearer') return { provider, auth: { scheme, token: field(form, 'value') } };
  if (scheme === 'basic') return { provider, auth: { scheme, username: field(form, 'username'), password: field(form, 'value') } };
  if (scheme === 'header') return { provider, auth: { scheme, name: field(form, 'header'), value: field(form, 'value') } };
  return reject('validation');
}

/** Every secret mutation, by the `intent` its form posts. A value goes to its owner once; no answer carries one back. */
const INTENTS: Readonly<Record<string, (form: FormData, session: BrowserSession) => Promise<AccessActed>>> = {
  /** Create a managed gateway provider key. */
  async add(form, session) {
    const name = field(form, 'name');
    await call(session, 'PUT', `/admin/gateway/provider-credentials/${id(name)}`, { name, provider: field(form, 'provider'), source: { managed_secret: { secret: field(form, 'value') } } });
    return { done: `${name} saved.` };
  },
  /** Replace one secret's value in place through its owner. */
  async replace(form, session) {
    const key = field(form, 'key');
    const which = owner(form);
    if (which === 'provider')
      await call(session, 'PUT', `/admin/gateway/provider-credentials/${id(key)}`, { name: key, provider: field(form, 'provider'), source: { managed_secret: { secret: field(form, 'value') } } });
    else if (which === 'operator') await call(session, 'PATCH', `/operator-connections/${id(key)}`, operatorSecret(form));
    else if (which === 'issuer') await call(session, 'PUT', `/admin/trusted-issuers/client-secret?issuer=${id(key)}`, { client_secret: field(form, 'value') });
    else reject('validation');
    return { done: 'Secret replaced. The new value is in use.' };
  },
  /** Reseal one secret under a fresh data key; the value is unchanged. */
  async renew(form, session) {
    const key = field(form, 'key');
    const path = {
      provider: `/admin/gateway/provider-credentials/${id(key)}/renew-encryption`,
      operator: `/operator-connections/${id(key)}/renew-encryption`,
      oidc: `/identity/oidc/connections/${id(key)}/renew-encryption`,
      issuer: `/admin/trusted-issuers/renew-encryption?issuer=${id(key)}`,
    }[owner(form)];
    await call(session, 'POST', path);
    return { done: 'Encryption renewed. The value is unchanged.' };
  },
  /** Revoke a gateway provider key; terminal. */
  async revoke(form, session) {
    const name = field(form, 'key');
    await call(session, 'POST', `/admin/gateway/provider-credentials/${id(name)}/revoke`);
    return { done: `${name} revoked.` };
  },
};

/** Run the secret mutation the form's `intent` names, as the tenant's session and from this origin only. */
export function action({ params, request }: ActionFunctionArgs) {
  return tenantAction(params.tenantKey, request, (form, session) => {
    const intent = form.get('intent');
    if (typeof intent !== 'string' || !Object.hasOwn(INTENTS, intent)) reject('validation');
    return INTENTS[intent](form, session);
  });
}

const STATE = { active: ['ok', 'Active'], revoked: ['off', 'Revoked'], disabled: ['off', 'Disabled'], candidate: ['info', 'Not on yet'] } as const;
const PROVIDERS = [
  ['openai', 'OpenAI'],
  ['anthropic', 'Anthropic'],
  ['gemini', 'Google Gemini'],
  ['vertex', 'Google Vertex'],
] as const;
const MORE: Record<keyof Resume, string> = { after: 'More provider keys', operators: 'More Operator connections', issuers: 'More trusted issuers' };
const rowId = (secret: Secret) => `${secret.owner}:${secret.key}`;

/**
 * Settings → Secrets: one inventory of the secrets this workspace stores, each
 * managed through the server that owns it. Values are write-only: a drawer
 * sends a new one and nothing ever reads one back. An owner that cannot be
 * read says so beside the inventory instead of looking empty.
 */
export default function TenantSettingsSecrets() {
  const data = useLoaderData<typeof loader>();
  const form = useActionData() as AccessActed | undefined;
  const [search] = useSearchParams();
  const tenantPath = `/t/${encodeURIComponent(data.tenant.key)}`;
  const base = `${tenantPath}/settings/secrets`;
  const find = (param: string) => data.secrets.find((secret) => rowId(secret) === search.get(param)) ?? null;
  const replacing = find('replace');
  const revoking = find('confirm');
  const denied = data.problems.length === 4 && data.problems.every(({ problem }) => problem.status === 403);
  /** This page's address with one owner resumed from `after`, every other owner's page kept. */
  const more = (key: keyof Resume, after: string) => {
    const query = new URLSearchParams(search);
    query.set(key, after);
    return `${base}?${query}`;
  };
  const partial = Object.values(data.next).some(Boolean) ? ' · this page' : '';
  const cancel = (
    <Link className={CONTROL} to={base} preventScrollReset>
      Cancel
    </Link>
  );

  return (
    <>
      <title>{`Secrets · ${data.tenant.name} · Wyrd`}</title>
      <PageHeader
        title="Secrets"
        description={`Credentials ${data.tenant.name} stores for providers, Operators and sign-in. Values are write-only and never shown.`}
        actions={
          !denied && (
            <Link className={PRIMARY} to={`${base}?drawer=add`}>
              Add provider key
            </Link>
          )
        }
      />
      <div className={BODY}>
        <Outcome form={form} />

        {denied ? (
          <Notice
            tone="warn"
            title="You can't manage secrets in this workspace"
            detail="This is for workspace administrators. Ask one to grant what you need."
            code={data.problems[0].problem.code}
          />
        ) : (
          <>
            {data.problems.map(({ owner, label, problem }) => (
              <ProblemNotice key={owner} problem={problem} title={`${label} are not listed`}>
                {problem.status === 403 ? 'You may not read these. Ask a workspace administrator if you need them.' : guidance(problem)}
              </ProblemNotice>
            ))}

            <div className={STATS}>
              <MetricCard label={`Active${partial}`} value={data.secrets.filter((secret) => secret.state === 'active').length} />
              <MetricCard label={`Revoked${partial}`} value={data.secrets.filter((secret) => secret.state === 'revoked').length} />
            </div>

            <Section padded={false}>
              {data.secrets.length ? (
                <DataTable label="Secrets" columns={['Name', 'Used by', 'Last rotated', 'Status', '']}>
                  {data.secrets.map((secret) => (
                    <tr key={rowId(secret)} className={secret.owner === 'provider' && secret.key === search.get('key') ? SELECTED : undefined} data-secret={secret.name}>
                      <td className={cn(TD, 'whitespace-nowrap')}>
                        <b className="font-medium">{secret.name}</b>
                        <span className={SUB}>{secret.kind}</span>
                      </td>
                      <td className={TD}>
                        {secret.deployments.length
                          ? secret.deployments.map((name) => (
                              <Link key={name} className={cn(LINK, 'block')} to={`${tenantPath}/settings/gateway?tab=deployments&d=${encodeURIComponent(name)}`}>
                                Gateway: {name}
                              </Link>
                            ))
                          : secret.usedBy}
                      </td>
                      <td className={cn(TD, 'text-[var(--muted)]')}>{secret.rotated ? fmtInstant(Date.parse(secret.rotated)) : '—'}</td>
                      <td className={TD}>
                        <Pill tone={STATE[secret.state][0]} label={STATE[secret.state][1]} />
                      </td>
                      <td className={TD}>
                        <span className="flex justify-end gap-2">
                          {secret.replace === 'stage' ? (
                            <Link className={cn(CONTROL, SMALL)} to={`${tenantPath}/settings/sign-in?setup=2`}>
                              Replace
                            </Link>
                          ) : (
                            secret.replace && (
                              <Link className={cn(CONTROL, SMALL)} to={`${base}?replace=${encodeURIComponent(rowId(secret))}`} aria-label={`Replace ${secret.name}`} preventScrollReset>
                                Replace
                              </Link>
                            )
                          )}
                          {secret.renew && (
                            <Form method="post" action={base}>
                              <input type="hidden" name="intent" value="renew" />
                              <input type="hidden" name="owner" value={secret.owner} />
                              <input type="hidden" name="key" value={secret.key} />
                              <Button type="submit" size="xs" title="New data key; the value is unchanged" aria-label={`Renew encryption for ${secret.name}`}>
                                Renew encryption
                              </Button>
                            </Form>
                          )}
                          {secret.revoke && (
                            <Link className={cn(DANGER, SMALL)} to={`${base}?confirm=${encodeURIComponent(rowId(secret))}`} aria-label={`Revoke ${secret.name}`} preventScrollReset>
                              Revoke…
                            </Link>
                          )}
                        </span>
                      </td>
                    </tr>
                  ))}
                </DataTable>
              ) : (
                <EmptyState title={`No secrets are stored${data.problems.length ? ' in the owners listed here' : ''}`} description="Add a provider key to let Gateway deployments authenticate." />
              )}
            </Section>
            {Object.values(data.next).some(Boolean) && (
              <p className="m-0 flex flex-wrap gap-4">
                {(Object.keys(MORE) as (keyof Resume)[]).map((key) => {
                  const after = data.next[key];
                  return (
                    after && (
                      <Link key={key} className={LINK} to={more(key, after)}>
                        {MORE[key]}
                      </Link>
                    )
                  );
                })}
              </p>
            )}
          </>
        )}
      </div>

      {search.get('drawer') === 'add' && (
        <UrlDrawer
          title="Add provider key"
          close={base}
          footer={
            <>
              {cancel}
              <Button type="submit" variant="primary" form="add">
                Save key
              </Button>
            </>
          }
        >
          <Form id="add" className="grid gap-4" method="post" action={base}>
            <input type="hidden" name="intent" value="add" />
            <Field label="Name" hint="Gateway deployments refer to the key by this name.">
              <Input className="font-mono" name="name" required autoComplete="off" />
            </Field>
            <Field label="Provider">
              <Select name="provider">
                {PROVIDERS.map(([value, label]) => (
                  <option key={value} value={value}>
                    {label}
                  </option>
                ))}
              </Select>
            </Field>
            <Field label="API key" hint="Encrypted before it is stored. Wyrd never shows it again.">
              <Input className="font-mono" type="password" name="value" required autoComplete="off" />
            </Field>
          </Form>
        </UrlDrawer>
      )}

      {replacing && replacing.replace && replacing.replace !== 'stage' && (
        <UrlDrawer
          title={`Replace ${replacing.name}`}
          close={base}
          footer={
            <>
              {cancel}
              <Button type="submit" variant="primary" form="replace">
                Replace
              </Button>
            </>
          }
        >
          <Form id="replace" className="grid gap-4" method="post" action={base}>
            <input type="hidden" name="intent" value="replace" />
            <input type="hidden" name="owner" value={replacing.owner} />
            <input type="hidden" name="key" value={replacing.key} />
            {Object.entries(replacing.detail).map(([name, value]) => (
              <input key={name} type="hidden" name={name} value={value} />
            ))}
            <p className={HINT}>
              {replacing.kind} · {replacing.usedBy}
            </p>
            {replacing.replace === 'basic' && (
              <Field label="Username">
                <Input className="font-mono" type="password" name="username" required autoComplete="off" />
              </Field>
            )}
            <Field label={replacing.replace === 'basic' ? 'Password' : replacing.field} hint="Replaces the stored value at once. Encrypted before it is stored; Wyrd never shows it again.">
              <Input className="font-mono" type="password" name="value" required autoComplete="off" />
            </Field>
          </Form>
        </UrlDrawer>
      )}

      {revoking?.revoke && (
        <UrlModal
          title={`Revoke ${revoking.name}?`}
          close={base}
          footer={
            <>
              {cancel}
              <Button type="submit" variant="danger" form="revoke">
                Revoke key
              </Button>
            </>
          }
        >
          <p className="m-0 text-[13px]">
            Gateway deployments that use {revoking.name} stop admitting new calls. Revoking cannot be undone: a revoked key cannot be replaced or turned back on.
          </p>
          <Form id="revoke" method="post" action={base}>
            <input type="hidden" name="intent" value="revoke" />
            <input type="hidden" name="key" value={revoking.key} />
          </Form>
        </UrlModal>
      )}
    </>
  );
}
