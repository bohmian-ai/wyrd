import { Form, Link, redirect, useActionData, useLoaderData, useNavigate, useSearchParams, type ActionFunctionArgs, type LoaderFunctionArgs } from 'react-router';
import { isHttpError } from '$lib/server/http';
import { fmtInstant } from 'wyrd-ai-ui/format';
import { call, read } from '$lib/server/admin';
import { browserSessions, type BrowserSession, type LoginMethods } from '$lib/server/auth/browser-sessions';
import { reject } from '$lib/server/auth/session';
import { safeProblem } from '$lib/server/problem';
import type { ShownProblem } from '~/components/observe/Console';
import { BODY, CONTROL, LINK } from '~/components/repositories/parts';
import { Refusal } from '~/components/settings/Refusal';
import { DANGER, HINT, Mark, PRIMARY, Pill, ROWS, Refused, Row, UrlModal } from '~/components/settings/parts';
import { Button, Checkbox, Field, Input, KeyValueList, Notice, PageHeader, Section, Select, Textarea, cn } from '~/components/ui/primitives';
import { CopyButton } from '~/components/verify/parts';
import { exceptParams } from '~/lib/revalidate';
import { requireTenantSession, tenantAction } from '~/server/session';

/** Redacted connection projection of `GET /v1/tenants/{tenantKey}/identity/oidc/connections`. */
type ConnectionView = {
  id: string;
  revision: number;
  state: 'Candidate' | 'Active' | 'Inactive';
  issuer: string;
  client_id: string;
  client_auth: 'SecretBasic' | 'SecretPost' | 'Public';
  claim_mapping: { subject: string; email?: string; groups?: string };
  group_role_map: Record<string, string[]>;
  tested_revision: number | null;
  tested_until: string | null;
  updated_at: string;
};
type Connections = { active: ConnectionView | null; candidate: ConnectionView | null; callback_url: string | null };
/** `GET /v1/tenants/{tenantKey}/identity/login-policy`: whether company SSO is the only human sign-in method. */
type LoginPolicy = {
  require_company_sso: boolean;
  revision: number;
  connection: { id: string; revision: number } | null;
  ready: boolean;
  users_without_company_identity: number;
};

/** The setup step and the confirmations show what is already read. */
export const shouldRevalidate = exceptParams('setup', 'confirm');

/**
 * The connections and login policy as this session may read them, beside the
 * sign-in methods the tenant's login page offers; methods that cannot be read
 * leave their tiles unstated.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session, url } = await requireTenantSession(params.tenantKey ?? '', request);
  const tenant = { key: session.tenantKey, name: session.tenantName };
  const methods = browserSessions.methods(session.tenantKey, url).catch((): LoginMethods | null => null);
  try {
    const [connections, policy] = await Promise.all([read<Connections>(session, '/identity/oidc/connections'), read<LoginPolicy>(session, '/identity/login-policy')]);
    return { tenant, viewer: session.principalId, connections, policy, methods: await methods, problem: null };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { tenant, viewer: session.principalId, connections: null, policy: null, methods: await methods, problem: safeProblem(cause) as ShownProblem };
  }
}

function revision(form: FormData): number {
  const value = Number(form.get('revision'));
  if (!Number.isSafeInteger(value) || value < 0) reject('validation');
  return value;
}

function text(form: FormData, name: string): string {
  const value = form.get(name);
  if (typeof value !== 'string' || value.length > 4096) reject('validation');
  return value.trim();
}

/** A connection id as the server issues it. */
function connectionId(form: FormData, name: string): string {
  const value = text(form, name);
  if (!/^[0-9a-f-]{36}$/i.test(value)) reject('validation');
  return value;
}

/** Parse `group = role, role` lines into the server's group-to-role map. */
function roleMap(source: string): Record<string, string[]> {
  const map: Record<string, string[]> = {};
  for (const line of source.split('\n').filter((value) => value.trim())) {
    const [group, roles] = line.split('=');
    if (!group?.trim() || roles === undefined) reject('validation');
    map[group.trim()] = roles
      .split(',')
      .map((role) => role.trim())
      .filter(Boolean);
  }
  return map;
}

/** Every sign-in mutation, by the `intent` its form posts. */
const INTENTS: Readonly<Record<string, (form: FormData, session: BrowserSession) => Promise<unknown>>> = {
  async stage(form, session) {
    const clientAuth = text(form, 'clientAuth');
    if (!['SecretBasic', 'SecretPost', 'Public'].includes(clientAuth)) reject('validation');
    const secret = text(form, 'clientSecret');
    const email = text(form, 'emailClaim');
    const groups = text(form, 'groupsClaim');
    await call(session, 'PUT', '/identity/oidc/candidate', {
      issuer: text(form, 'issuer'),
      client_id: text(form, 'clientId'),
      client_auth: clientAuth,
      ...(secret ? { client_secret: secret } : {}),
      claim_mapping: { subject: 'sub', ...(email ? { email } : {}), ...(groups ? { groups } : {}) },
      group_role_map: roleMap(text(form, 'groupRoles')),
      ...(text(form, 'revision') ? { expected_revision: revision(form) } : {}),
    });
  },
  /**
   * Begin the server's real test sign-in for this candidate revision and send
   * the browser to the provider; the server callback marks the revision
   * tested when that sign-in completes.
   */
  async test(form, session) {
    const response = await call(session, 'POST', '/identity/oidc/candidate/test', { expected_revision: revision(form) });
    throw redirect(((await response.json()) as { authorization_url: string }).authorization_url, 303);
  },
  activate: (form, session) => call(session, 'POST', '/identity/oidc/candidate/activate', { expected_revision: revision(form), recovery_api_key: text(form, 'recoveryApiKey') }),
  /**
   * Require or stop requiring company SSO at the policy and connection
   * revisions the page showed. The server checks the fresh company sign-in; an
   * unconfirmed form changes nothing.
   */
  async policy(form, session) {
    if (form.get('confirm') !== 'on') reject('validation');
    const connectionRevision = Number(form.get('connectionRevision'));
    if (!Number.isSafeInteger(connectionRevision) || connectionRevision < 0) reject('validation');
    await call(session, 'PUT', '/identity/login-policy', {
      require_company_sso: text(form, 'require') === 'true',
      expected_revision: revision(form),
      expected_connection: { id: connectionId(form, 'connectionId'), revision: connectionRevision },
    });
  },
  deactivate: (_, session) => call(session, 'POST', '/identity/oidc/active/deactivate'),
  remove: (form, session) => call(session, 'DELETE', `/identity/oidc/connections/${connectionId(form, 'id')}`),
};

/** Run the sign-in mutation the form's `intent` names, as the tenant's session and from this origin only. */
export function action({ params, request }: ActionFunctionArgs) {
  return tenantAction(params.tenantKey, request, async (form, session) => {
    const intent = form.get('intent');
    if (typeof intent !== 'string' || !Object.hasOwn(INTENTS, intent)) reject('validation');
    await INTENTS[intent](form, session);
    return { done: true as const };
  });
}

const STEPS = ['Register Wyrd with your provider', 'Enter the client details', 'Test sign-in', 'Turn it on'];
const TILES = [
  ['google', 'Google', 'Offered by this deployment.'],
  ['github', 'GitHub', 'Offered by this deployment.'],
  ['password', 'Password', 'Username and password.'],
] as const;
const people = (count: number) => `${count} ${count === 1 ? 'person' : 'people'}`;
const host = (issuer: string) => issuer.replace(/^https?:\/\//, '').replace(/\/.*$/, '');
const roles = (map: Record<string, string[]>) =>
  Object.entries(map)
    .map(([group, names]) => `${group} = ${names.join(', ')}`)
    .join('\n');

const TILE = 'grid content-start gap-1.5 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-4 py-3';
const TILE_TOP = 'flex items-center gap-2 text-[13px] font-medium text-[var(--text)]';
const STEP_BODY = 'grid max-w-[560px] gap-3 p-4';
const BUTTONS = 'flex flex-wrap items-center gap-2';
const IMPACT = 'm-0 grid list-disc gap-1.5 pl-5 text-[13px]';

/**
 * Settings → Sign-in: the methods people use first, company SSO as a guided
 * setup over the server's candidate lifecycle, and Require company SSO as a
 * switch whose change is confirmed against the server's own impact count. The
 * setup step follows the server's state; only the first two steps, before any
 * candidate exists, live in the URL.
 */
export default function TenantSettingsSignIn() {
  const data = useLoaderData<typeof loader>();
  const failed = (useActionData<typeof action>() as { problem?: ShownProblem } | undefined)?.problem;
  const [search] = useSearchParams();
  const navigate = useNavigate();
  const tenantPath = `/t/${encodeURIComponent(data.tenant.key)}`;
  const base = `${tenantPath}/settings/sign-in`;
  const { connections, policy } = data;
  const active = connections?.active ?? null;
  const candidate = connections?.candidate ?? null;
  const required = !!policy?.require_company_sso;
  const tested = !!candidate?.tested_until && candidate.tested_revision === candidate.revision && Date.parse(candidate.tested_until) > Date.now();
  const asked = Number(search.get('setup') ?? 0);
  /** The server's lifecycle decides the step once a candidate exists; `?setup=2` reopens its details. */
  const step = candidate ? (asked === 2 ? 2 : tested ? 4 : 3) : asked === 1 || asked === 2 ? asked : 0;
  const wanted = search.get('confirm');
  /** The confirmation opens only for the change the policy can take next. */
  const confirming = policy?.connection && wanted === (required ? 'allow' : 'require') ? policy.connection : null;
  /** Deactivate and Remove confirm their impact first; Deactivate waits until company SSO is no longer required. */
  const ending = active && (wanted === 'remove' || (wanted === 'deactivate' && !required)) ? wanted : null;
  const locked = policy?.users_without_company_identity ?? 0;
  const offered = (method: 'google' | 'github' | 'password') => (method === 'password' ? data.methods?.password : data.methods?.providers.includes(method));
  const cancel = (
    <Link className={CONTROL} to={base} preventScrollReset>
      Cancel
    </Link>
  );

  return (
    <>
      <title>{`Sign-in · ${data.tenant.name} · Wyrd`}</title>
      <PageHeader
        title="Sign-in"
        description={`How people get into ${data.tenant.name}.`}
        actions={
          connections &&
          !active &&
          !step && (
            <Link className={PRIMARY} to={`${base}?setup=1`}>
              Set up company SSO
            </Link>
          )
        }
      />
      <div className={BODY}>
        {failed && (
          <Refused problem={failed}>
            {failed.code === 'WYRD_AUTH_403_RECENT_LOGIN_REQUIRED' ? (
              <>
                <a className={LINK} href={`${tenantPath}/login`}>
                  Sign in through your company again
                </a>
                , then return here and confirm. Nothing was changed.
              </>
            ) : failed.status === 409 ? (
              'Sign-in settings changed since this page was opened. The page now shows the current settings; review them and try again. Nothing was changed.'
            ) : undefined}
          </Refused>
        )}

        {data.problem || !connections || !policy ? (
          <Refusal problem={data.problem} action="Manage sign-in" />
        ) : (
          <>
            {required && <Notice tone="ok" title="Company SSO is required" detail={`Password, Google and GitHub sign-in are off for ${data.tenant.name}. Their sessions were ended.`} />}

            <div className="grid grid-cols-[repeat(auto-fill,minmax(210px,1fr))] gap-3">
              {TILES.map(([method, label, detail]) => {
                const on = !required && !!offered(method);
                return (
                  <div className={TILE} key={method}>
                    <div className={TILE_TOP}>
                      <Mark method={method} size={18} />
                      <span className="flex-1">{label}</span>
                      <Pill tone={on ? 'ok' : 'off'} label={on ? 'On' : 'Off'} />
                    </div>
                    <p className={HINT}>{required ? 'Turned off by Require company SSO.' : on ? detail : 'Not offered by this deployment.'}</p>
                  </div>
                );
              })}
              <div className={cn(TILE, 'border-[var(--selected-border)]')}>
                <div className={TILE_TOP}>
                  <Mark method="sso" size={18} />
                  <span className="flex-1">Company SSO</span>
                  {active ? <Pill tone="ok" label="Active" /> : candidate ? <Pill tone={tested ? 'info' : 'warn'} label={tested ? 'Tested' : 'Not tested'} /> : <Pill tone="off" label="Not set up" />}
                </div>
                <p className={HINT}>{active ? host(active.issuer) : candidate ? `${host(candidate.issuer)} · not on yet` : 'Your identity provider, such as Okta, Entra ID or Google Workspace.'}</p>
              </div>
            </div>

            {step > 0 && (
              <Section
                title="Set up company SSO"
                padded={false}
                aria-label="Set up company SSO"
                actions={
                  candidate ? (
                    <Form method="post" action={base}>
                      <input type="hidden" name="intent" value="remove" />
                      <input type="hidden" name="id" value={candidate.id} />
                      <Button type="submit" size="xs">
                        Remove candidate
                      </Button>
                    </Form>
                  ) : (
                    <Link className={cn(CONTROL, 'h-7 px-2.5 text-[12px]')} to={base}>
                      Cancel
                    </Link>
                  )
                }
              >
                <ol className="m-0 flex list-none flex-wrap gap-x-6 gap-y-2 border-b border-[var(--border-soft)] px-4 py-3">
                  {STEPS.map((label, index) => {
                    const done = index + 1 < step;
                    const now = index + 1 === step;
                    return (
                      <li key={label} aria-current={now ? 'step' : undefined} className={cn('flex items-center gap-2 text-[12.5px]', now ? 'font-semibold text-[var(--text)]' : 'text-[var(--muted)]')}>
                        <span
                          className={cn(
                            'grid h-5 w-5 shrink-0 place-items-center rounded-full border font-mono text-[11px]',
                            done ? 'border-[var(--ok)]/40 bg-[var(--ok-soft)] text-[var(--ok-text)]' : now ? 'border-transparent bg-[var(--declare-fill)] text-[var(--declare-ink)]' : 'border-[var(--border)]'
                          )}
                        >
                          {done ? '✓' : index + 1}
                        </span>
                        {label}
                      </li>
                    );
                  })}
                </ol>
                {step === 1 ? (
                  <div className={STEP_BODY}>
                    <p className="m-0 text-[13px]">
                      In your identity provider, create a <b>Web application</b> and paste this as its redirect URI.
                    </p>
                    <Field label="Redirect URI">
                      <span className="flex gap-1.5">
                        <Input className="min-w-0 flex-1 font-mono" readOnly value={connections.callback_url ?? ''} />
                        <CopyButton className={CONTROL} text={connections.callback_url ?? ''} />
                      </span>
                    </Field>
                    <div className={BUTTONS}>
                      <Link className={PRIMARY} to={`${base}?setup=2`}>
                        I've registered it
                      </Link>
                    </div>
                  </div>
                ) : step === 2 ? (
                  <Form className={STEP_BODY} method="post" action={base}>
                    <input type="hidden" name="intent" value="stage" />
                    <input type="hidden" name="revision" value={candidate?.revision ?? ''} />
                    <Field label="Issuer URL" hint="Wyrd reads the provider's settings from this address.">
                      <Input className="font-mono" name="issuer" type="url" required defaultValue={candidate?.issuer ?? ''} />
                    </Field>
                    <Field label="Client ID">
                      <Input className="font-mono" name="clientId" required defaultValue={candidate?.client_id ?? ''} />
                    </Field>
                    <Field label="Client secret" hint="Stored encrypted. Wyrd never shows it again.">
                      <Input className="font-mono" type="password" name="clientSecret" autoComplete="off" />
                    </Field>
                    <details className="rounded-[2px] border border-[var(--border-soft)] px-3 py-2">
                      <summary className="cursor-pointer text-[12.5px] font-medium text-[var(--muted)] hover:text-[var(--text)]">Advanced</summary>
                      <div className="grid gap-3 pt-3 pb-1">
                        <Field label="Client authentication">
                          <Select name="clientAuth" defaultValue={candidate?.client_auth ?? 'SecretBasic'}>
                            {['SecretBasic', 'SecretPost', 'Public'].map((method) => (
                              <option key={method} value={method}>
                                {method}
                              </option>
                            ))}
                          </Select>
                        </Field>
                        <Field label="Email claim">
                          <Input className="font-mono" name="emailClaim" defaultValue={candidate?.claim_mapping.email ?? 'email'} />
                        </Field>
                        <Field label="Groups claim">
                          <Input className="font-mono" name="groupsClaim" defaultValue={candidate?.claim_mapping.groups ?? ''} />
                        </Field>
                        <Field
                          label="Group to role mapping"
                          hint={
                            <>
                              One <code className="font-mono">group = role, role</code> per line.
                            </>
                          }
                        >
                          <Textarea className="font-mono" name="groupRoles" rows={4} defaultValue={candidate ? roles(candidate.group_role_map) : ''} />
                        </Field>
                      </div>
                    </details>
                    <div className={BUTTONS}>
                      <Link className={CONTROL} to={candidate ? base : `${base}?setup=1`}>
                        Back
                      </Link>
                      <Button type="submit" variant="primary">
                        Save client details
                      </Button>
                    </div>
                  </Form>
                ) : (
                  candidate && (
                    <div className={STEP_BODY}>
                      <KeyValueList
                        items={[
                          { label: 'Issuer', value: candidate.issuer, mono: true },
                          { label: 'Client ID', value: candidate.client_id, mono: true },
                          {
                            label: 'Test',
                            value: tested ? (
                              <>
                                <Pill tone="ok" label="Passed" /> <span className="text-[var(--muted)]">until {fmtInstant(Date.parse(candidate.tested_until ?? ''))}</span>
                              </>
                            ) : (
                              <Pill tone="warn" label="Not tested" />
                            ),
                          },
                        ]}
                      />
                      {step === 3 ? (
                        <>
                          <p className="m-0 text-[13px]">Sign in once at your provider to test these details. No session is created.</p>
                          <div className={BUTTONS}>
                            <Link className={CONTROL} to={`${base}?setup=2`}>
                              Edit details
                            </Link>
                            <Form method="post" action={base}>
                              <input type="hidden" name="intent" value="test" />
                              <input type="hidden" name="revision" value={candidate.revision} />
                              <Button type="submit" variant="primary">
                                Test sign-in
                              </Button>
                            </Form>
                          </div>
                        </>
                      ) : (
                        <Form className="grid gap-3" method="post" action={base}>
                          <input type="hidden" name="intent" value="activate" />
                          <input type="hidden" name="revision" value={candidate.revision} />
                          <Field label="Recovery API key" hint={`A key for a service account of ${data.tenant.name} that may manage sign-in. Wyrd checks it and discards it.`}>
                            <Input className="font-mono" type="password" name="recoveryApiKey" required autoComplete="off" />
                          </Field>
                          <div className={BUTTONS}>
                            <Link className={CONTROL} to={`${base}?setup=2`}>
                              Edit details
                            </Link>
                            <Button type="submit" variant="primary">
                              Turn on company SSO
                            </Button>
                          </div>
                        </Form>
                      )}
                    </div>
                  )
                )}
              </Section>
            )}

            <Section title="Require company SSO" padded={false}>
              <div className={ROWS}>
                <Row
                  title="Only allow sign-in through your company"
                  detail={active ? `Turns off password, Google and GitHub sign-in for ${data.tenant.name} and ends those sessions.` : 'Available once company SSO is active.'}
                >
                  {/* The switch never changes on its own: it asks for confirmation, and the server's answer sets it. */}
                  <Checkbox
                    role="switch"
                    checked={required}
                    disabled={!policy.connection || (!policy.ready && !required)}
                    onChange={() => void navigate(`${base}?confirm=${required ? 'allow' : 'require'}`, { preventScrollReset: true })}
                    label={required ? 'On' : 'Off'}
                  />
                </Row>
                {active && !required && (
                  <div className="p-4">
                    <Notice
                      tone="warn"
                      title={`${people(locked)} ${locked === 1 ? 'has' : 'have'} no company sign-in yet and would be locked out.`}
                      detail={
                        <Link className={LINK} to={`${tenantPath}/settings/people`}>
                          See who
                        </Link>
                      }
                    />
                  </div>
                )}
              </div>
            </Section>

            {active && (
              <Section title="Danger zone" padded={false} className="border-[var(--danger)]/40">
                <div className={ROWS}>
                  <Row title="Deactivate company SSO" detail={`People who sign in through ${host(active.issuer)} can no longer get in, and their sessions end. Turn off Require company SSO first.`}>
                    {required ? (
                      <Button type="button" variant="danger" disabled>
                        Deactivate
                      </Button>
                    ) : (
                      <Link className={DANGER} to={`${base}?confirm=deactivate`} preventScrollReset>
                        Deactivate
                      </Link>
                    )}
                  </Row>
                  <Row title="Remove company SSO" detail="Deletes this connection. Setting up company SSO again starts from the first step.">
                    <Link className={DANGER} to={`${base}?confirm=remove`} preventScrollReset>
                      Remove
                    </Link>
                  </Row>
                </div>
              </Section>
            )}

            {ending && active && (
              <UrlModal
                title={ending === 'remove' ? 'Remove company SSO?' : 'Deactivate company SSO?'}
                close={base}
                footer={
                  <>
                    {cancel}
                    <Button type="submit" variant="danger" form="ending">
                      {ending === 'remove' ? 'Remove company SSO' : 'Deactivate company SSO'}
                    </Button>
                  </>
                }
              >
                <Form id="ending" className="grid gap-3" method="post" action={base}>
                  <input type="hidden" name="intent" value={ending} />
                  {ending === 'remove' && <input type="hidden" name="id" value={active.id} />}
                  <p className="m-0 text-[13px]">This takes effect immediately:</p>
                  <ul className={IMPACT}>
                    <li>
                      People who sign in through {host(active.issuer)} can no longer get in to {data.tenant.name}, and their sessions end.
                    </li>
                    {ending === 'remove' && <li>The connection and its client secret are deleted. Setting up company SSO again starts from the first step.</li>}
                  </ul>
                </Form>
              </UrlModal>
            )}

            {confirming && (
              <UrlModal
                title={required ? 'Allow other sign-in methods?' : 'Require company SSO?'}
                close={base}
                footer={
                  <>
                    {cancel}
                    <Button type="submit" variant={required ? 'primary' : 'danger'} form="policy">
                      {required ? 'Allow other methods' : 'Require company SSO'}
                    </Button>
                  </>
                }
              >
                <Form id="policy" className="grid gap-3" method="post" action={base}>
                  <input type="hidden" name="intent" value="policy" />
                  <input type="hidden" name="require" value={String(!required)} />
                  <input type="hidden" name="revision" value={policy.revision} />
                  <input type="hidden" name="connectionId" value={confirming.id} />
                  <input type="hidden" name="connectionRevision" value={confirming.revision} />
                  <p className="m-0 text-[13px]">This takes effect immediately:</p>
                  <ul className={IMPACT}>
                    {required ? (
                      <li>Password, Google and GitHub sign-in work again for {data.tenant.name}, wherever this deployment offers them.</li>
                    ) : (
                      <>
                        <li>Password, Google and GitHub sign-in stop for {data.tenant.name}.</li>
                        <li>
                          <b>{people(locked)}</b> without a company account {locked === 1 ? 'is' : 'are'} locked out until they sign in through your company. Matching email does not link accounts.
                        </li>
                      </>
                    )}
                  </ul>
                  <p className={HINT}>Confirms that you signed in with your company in the last 5 minutes.</p>
                  <Checkbox name="confirm" required label={required ? 'I understand other sign-in methods turn back on' : `I understand ${people(locked)} will lose access`} />
                </Form>
              </UrlModal>
            )}
          </>
        )}
      </div>
    </>
  );
}
