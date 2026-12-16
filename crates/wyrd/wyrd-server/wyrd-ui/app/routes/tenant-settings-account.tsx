import { useEffect, useState } from 'react';
import { Form, Link, Navigate, redirect, useActionData, useFetcher, useLoaderData, useLocation, useNavigation, useRevalidator, type ActionFunctionArgs, type LoaderFunctionArgs } from 'react-router';
import { isHttpError } from '$lib/server/http';
import type { CredentialList } from 'wyrd-ai';
import { call, id, read, settle } from '$lib/server/admin';
import { browserSessions, type BrowserSession } from '$lib/server/auth/browser-sessions';
import { reject } from '$lib/server/auth/session';
import { field } from '$lib/server/form';
import { currentProfile } from '$lib/server/profile';
import { safeProblem } from '$lib/server/problem';
import { ProblemNotice, type ShownProblem } from '~/components/observe/Console';
import { BODY, DataTable, LINK, MONO, TD } from '~/components/repositories/parts';
import { IssuedKey } from '~/components/settings/Outcome';
import { RecoveryEmail } from '~/components/settings/RecoveryEmail';
import { HINT, PasswordInput, Pill, ROWS, Row, keyState } from '~/components/settings/parts';
import { Button, Checkbox, EmptyState, Field, Input, Notice, PageHeader, Section, cn } from '~/components/ui/primitives';
import { exceptParams } from '~/lib/revalidate';
import { requireTenantSession, tenantAction } from '~/server/session';

/** The longest User key lifetime the server accepts, in days. */
const MAX_DAYS = 365;

/** One page of the session principal's own key metadata, from `after` or the newest. */
const keysPath = (session: BrowserSession, after: string | null) => `/principals/${id(session.principalId)}/credentials?limit=50${after ? `&cursor=${id(after)}` : ''}`;

/** The search param that asks the loader for one key page alone. */
const KEYS_ONLY = 'only';

/**
 * The calling User's profile and one page of their own key metadata, both for
 * the principal the server-resolved session names; the target principal is
 * never taken from the page. No key secret is ever part of this page load.
 * The Recovery email section shows only when the server offers email
 * discovery, which needs a mail relay. `tenants` are the workspaces this
 * browser is signed in to. With `only=keys` it reads just the key page
 * `after` names, for the page's Older and Newest links, answering the tenant,
 * principal and cursor it read so the page shows it only for that URL and
 * that User.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session, url, jar } = await requireTenantSession(params.tenantKey ?? '', request);
  const tenant = { key: session.tenantKey, name: session.tenantName };
  const principal = session.principalId;
  const after = url.searchParams.get('after');
  if (url.searchParams.get(KEYS_ONLY) === 'keys') return { page: { tenant: tenant.key, principal, after, keys: await settle(read<CredentialList>(session, keysPath(session, after))) } };
  const tenants = browserSessions.metadata(session, url, jar.cookies).then(
    (metadata) => metadata.tenants,
    () => [tenant],
  );
  try {
    // The session already names its principal, so the key page does not wait for the profile.
    const [profile, keys, methods] = await Promise.all([
      currentProfile(session).then((read) => (read.ok ? read.profile : reject(read.problem))),
      read<CredentialList>(session, keysPath(session, after)),
      browserSessions.methods(session.tenantKey, url),
    ]);
    return { tenant, viewer: principal, principal, after, tenants: await tenants, profile, keys, recovery: methods.email_discovery, problem: null };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { tenant, viewer: principal, principal, after, tenants: await tenants, profile: null, keys: null, recovery: false, problem: safeProblem(cause) as ShownProblem };
  }
}

/**
 * Older and Newest keys change only `after`: the page keeps its profile,
 * methods and workspaces, and reads that key page alone through `only=keys`.
 * Every other navigation and every submission reads the page again.
 */
export const shouldRevalidate = exceptParams('after');

/** What one account action answers; a key's secret exists only in this answer. */
type Acted = { issued?: { id: string; credential: string }; revoked?: string; problem?: ShownProblem };

/**
 * The account's own actions, by the `intent` its form posts. A changed
 * password, a sign-out and a workspace switch each leave the page, relaying
 * the cookies the server answered.
 */
export function action({ params, request }: ActionFunctionArgs) {
  return tenantAction(params.tenantKey, request, async (form, session: BrowserSession, url, jar): Promise<Acted> => {
    const own = `/principals/${id(session.principalId)}/credentials`;
    const leave = (to: string) => redirect(to, 303);
    const login = `/t/${encodeURIComponent(session.tenantKey)}/login`;
    switch (form.get('intent')) {
      case 'create': {
        const days = Number(field(form, 'days', 4));
        if (!Number.isSafeInteger(days) || days < 1 || days > MAX_DAYS) reject('validation');
        const ceiling = form.getAll('permission').filter((value): value is string => typeof value === 'string');
        if (!ceiling.length) reject('validation');
        const response = await call(session, 'POST', own, { name: field(form, 'name', 256).trim(), permission_ceiling: ceiling, expires_in: days * 86_400 });
        const issued = (await response.json()) as { id: string; credential: string };
        return { issued: { id: issued.id, credential: issued.credential } };
      }
      case 'revoke': {
        const key = field(form, 'id', 64);
        await call(session, 'DELETE', `${own}/${id(key)}`);
        return { revoked: key };
      }
      case 'password':
        // The server ends every local session, so sign in again.
        await browserSessions.changePassword(session.tenantKey, field(form, 'currentPassword'), field(form, 'newPassword'), url, jar.cookies);
        throw leave(login);
      case 'logout':
        await browserSessions.logout(session.tenantKey, url, jar.cookies);
        throw leave(login);
      case 'switch':
        throw leave(await browserSessions.switch(field(form, 'tenantKey', 64), url, jar.cookies));
      default:
        return reject('validation');
    }
  });
}

const when = (value: string | null | undefined) => (value ? new Date(value).toISOString().slice(0, 16).replace('T', ' ') : '—');
const KEY_PILL = { active: { tone: 'ok', label: 'Active' }, expired: { tone: 'off', label: 'Expired' }, revoked: { tone: 'off', label: 'Revoked' } } as const;
/** The word for how the account signs in, as the server names it. */
const PROVIDER = { google: 'Google', github: 'GitHub', sso: 'Single sign-on', password: 'Password' } as const;
const FROM = { google: 'Google', github: 'GitHub', sso: 'your company' } as const;
const STAMP = cn(TD, 'whitespace-nowrap font-mono text-[12px] text-[var(--muted)]');

/** Your account: how you sign in, your password, recovery email and own API keys, and this browser's session. */
export default function TenantSettingsAccount() {
  const loaded = useLoaderData<typeof loader>();
  const { pathname, search } = useLocation();
  if ('page' in loaded) {
    // A link or reload naming the keys-only read lands on the whole account at the same key page.
    const query = new URLSearchParams(search);
    query.delete(KEYS_ONLY);
    return <Navigate replace to={`${pathname}${query.size ? `?${query}` : ''}`} />;
  }
  // Another User's account starts fresh: no key page, issued key or dismissal of the previous User carries over.
  return <Account key={`${loaded.tenant.key}/${loaded.principal}`} data={loaded} />;
}

/** The whole account page, from the route's own load. */
function Account({ data }: { data: Exclude<ReturnType<typeof useLoaderData<typeof loader>>, { page: unknown }> }) {
  const form = useActionData<typeof action>() as Acted | undefined;
  const { pathname, search } = useLocation();
  const navigation = useNavigation();
  const after = new URLSearchParams(search).get('after');
  // A submission from this page drops any key page read beside it, before the page reads its own again.
  const submitting = navigation.state === 'submitting' && new URL(navigation.formAction ?? pathname, 'http://page').pathname === pathname;
  const pager = useFetcher<typeof loader>(submitting ? undefined : { key: `account-keys:${data.tenant.key}:${data.principal}` });
  const revalidator = useRevalidator();
  /** Whether the page's own read is of the URL's key page; otherwise the keys-only read supplies it. */
  const own = data.after === after;
  useEffect(() => {
    if (!own && data.profile) void pager.load(`${pathname}?${new URLSearchParams({ [KEYS_ONLY]: 'keys', ...(after ? { after } : {}) })}`);
  }, [own, after, data.tenant.key]);
  const answered = pager.data && 'page' in pager.data ? pager.data.page : undefined;
  const page = answered?.tenant === data.tenant.key && answered.principal === data.principal && answered.after === after ? answered : undefined;
  /** The session now names another User or workspace (a sign-in in another tab): read the whole account again for it. */
  const moved = !!answered && (answered.tenant !== data.tenant.key || answered.principal !== data.principal);
  useEffect(() => {
    if (moved && revalidator.state === 'idle') void revalidator.revalidate();
  }, [moved]);
  const [dismissed, setDismissed] = useState<string>();
  const issued = form?.issued && form.issued.id !== dismissed ? form.issued : undefined;
  const { profile } = data;
  /** The URL's key page: the page's own, or the one read beside it; absent while that is read. */
  const keys = own ? data.keys : page && !('problem' in page.keys) ? page.keys : null;
  const keysProblem = !own && page && 'problem' in page.keys ? (page.keys.problem as ShownProblem) : null;

  return (
    <>
      <title>{`Your account · ${data.tenant.name} · Wyrd`}</title>
      <PageHeader title="Your account" description={`How you sign in to ${data.tenant.name}.`} />
      <div className={cn(BODY, 'max-w-[920px]')}>
        {form?.problem && <ProblemNotice problem={form.problem} />}

        {data.problem?.status === 403 ? (
          <Notice tone="warn" title="Account settings are for Users" detail="This session belongs to a Service account; manage its keys from tenant administration." code={data.problem.code} />
        ) : data.problem || !profile || !data.keys ? (
          <Notice tone="danger" title="Account settings are unavailable" detail={data.problem?.remediation ?? 'Please try again later.'} code={data.problem?.code} />
        ) : (
          <>
            <Section title="Profile" padded={false} aria-label="Profile" data-testid="profile">
              <div className={ROWS}>
                <Row title="Name" detail={profile.authentication === 'password' ? 'Your username.' : `From ${FROM[profile.authentication]}; updates each time you sign in.`}>
                  {profile.display_name ?? profile.username ?? profile.email ?? '—'}
                </Row>
                {profile.email && <Row title="Email">{profile.email}</Row>}
                <Row title="Signs in with" detail={profile.authentication !== 'password' ? 'Wyrd never links accounts by matching email.' : undefined}>
                  <Pill tone="ok" label={PROVIDER[profile.authentication]} />
                </Row>
              </div>
            </Section>

            {profile.authentication === 'password' && (
              <Section title="Password">
                <Form className="grid max-w-[480px] gap-3" method="post">
                  <input type="hidden" name="intent" value="password" />
                  <Field label="Current password">
                    <PasswordInput name="currentPassword" required autoComplete="current-password" />
                  </Field>
                  <Field label="New password" hint="Changing it signs you out everywhere you use this password.">
                    <PasswordInput name="newPassword" required autoComplete="new-password" />
                  </Field>
                  <div>
                    <Button type="submit">Change password</Button>
                  </div>
                </Form>
              </Section>
            )}

            {data.recovery && <RecoveryEmail tenant={profile.tenant} />}

            <Section title="API keys" padded={false}>
              {(issued || form?.revoked) && (
                <div className="grid gap-3 border-b border-[var(--border-soft)] p-4">
                  {issued && <IssuedKey credential={issued.credential} onDismiss={() => setDismissed(issued.id)} />}
                  {form?.revoked && <Notice tone="ok" title="Key revoked" />}
                </div>
              )}
              <Form className="grid max-w-[560px] gap-3 p-4" method="post">
                <input type="hidden" name="intent" value="create" />
                <Field label="Name">
                  <Input name="name" required maxLength={64} autoComplete="off" />
                </Field>
                <Field label="Expires after (days)">
                  <Input className="w-24" type="number" name="days" required min={1} max={MAX_DAYS} defaultValue={30} />
                </Field>
                <fieldset className="m-0 grid min-w-0 gap-1.5 border-0 p-0">
                  <legend className="mb-1.5 p-0 text-[12.5px] font-medium text-[var(--text)]">Permissions this key may use</legend>
                  <div className="grid grid-cols-[repeat(auto-fill,minmax(220px,1fr))] gap-x-4 gap-y-1.5">
                    {profile.permissions.map((permission) => (
                      <Checkbox key={permission} name="permission" value={permission} label={<span className={MONO}>{permission}</span>} />
                    ))}
                  </div>
                </fieldset>
                <p className={HINT}>A key acts as you, limited to the permissions you choose and to what you hold when it is used. Creating one needs a sign-in in the last five minutes.</p>
                <div>
                  <Button type="submit" variant="primary">
                    Create key
                  </Button>
                </div>
              </Form>
              <div className="border-t border-[var(--border-soft)]">
                {keysProblem ? (
                  <div className="p-4">
                    <ProblemNotice problem={keysProblem} />
                  </div>
                ) : !keys ? (
                  <EmptyState title="Reading keys…" />
                ) : keys.credentials.length ? (
                  <DataTable label="API keys" columns={['Name', 'Prefix', 'Permissions', 'Created', 'Expires', 'Last used', 'Status', '']} className="min-w-[860px]">
                    {keys.credentials.map((key) => (
                      <tr key={key.id}>
                        <td className={cn(TD, 'font-medium')}>{key.name ?? '—'}</td>
                        <td className={cn(TD, MONO)}>{key.prefix}</td>
                        <td className={cn(TD, MONO, '[overflow-wrap:anywhere]')}>{key.permission_ceiling?.join(', ') ?? '—'}</td>
                        <td className={STAMP}>{when(key.created_at)}</td>
                        <td className={STAMP}>{when(key.expires_at)}</td>
                        <td className={STAMP}>{when(key.last_used_at)}</td>
                        <td className={TD}>
                          <Pill {...KEY_PILL[keyState(key)]} />
                        </td>
                        <td className={cn(TD, 'text-right')}>
                          {!key.revoked_at && (
                            <Form method="post">
                              <input type="hidden" name="intent" value="revoke" />
                              <input type="hidden" name="id" value={key.id} />
                              <Button type="submit" size="xs" aria-label={`Revoke ${key.name ?? key.prefix}`}>
                                Revoke
                              </Button>
                            </Form>
                          )}
                        </td>
                      </tr>
                    ))}
                  </DataTable>
                ) : (
                  <EmptyState title="No keys yet" />
                )}
              </div>
              {(after !== null || keys?.next_cursor) && (
                <div className="flex gap-4 border-t border-[var(--border-soft)] px-4 py-3">
                  {after !== null && (
                    <Link className={LINK} to="?">
                      Newest keys
                    </Link>
                  )}
                  {keys?.next_cursor && (
                    <Link className={LINK} to={`?after=${encodeURIComponent(keys.next_cursor)}`}>
                      Older keys
                    </Link>
                  )}
                </div>
              )}
            </Section>
          </>
        )}

        <Section title="Session" padded={false}>
          <div className={ROWS}>
            {data.tenants.length > 1 && (
              <Form method="post">
                <input type="hidden" name="intent" value="switch" />
                <Row title="Switch workspace" detail={`You are signed in to ${data.tenants.length} workspaces.`}>
                  {data.tenants.map((tenant) => {
                    const current = tenant.key === data.tenant.key;
                    return (
                      <Button type="submit" name="tenantKey" value={tenant.key} key={tenant.key} aria-current={current ? 'true' : undefined} className={current ? 'border-[var(--selected-border)] bg-[var(--selected)]' : undefined}>
                        {tenant.name}
                      </Button>
                    );
                  })}
                </Row>
              </Form>
            )}
            <Form method="post">
              <input type="hidden" name="intent" value="logout" />
              <Row title="Sign out" detail={`Ends this session in ${data.tenant.name}.`}>
                <Button type="submit">Sign out</Button>
              </Row>
            </Form>
          </div>
        </Section>
      </div>
    </>
  );
}
