import { Form, Link, useFetcher, useLoaderData, useLocation, useNavigate, type LoaderFunctionArgs } from 'react-router';
import { isHttpError } from '$lib/server/http';
import { Plus } from 'lucide-react';
import type { CardTypes } from 'wyrd-ai';
import { fmtInstant } from 'wyrd-ai-ui/format';
import { scopeLabel } from '$lib/access';
import { read } from '$lib/server/admin';
import { safeProblem } from '$lib/server/problem';
import { Seg, UrlDrawer, type ShownProblem } from '~/components/observe/Console';
import { BODY, CONTROL, DataTable, LINK, SUB, TD } from '~/components/repositories/parts';
import { AccountDrawer, METHODS, initialsOf, labelOf } from '~/components/settings/AccountDrawer';
import { GrantFields } from '~/components/settings/GrantFields';
import { Outcome, useAccepted } from '~/components/settings/Outcome';
import { Refusal } from '~/components/settings/Refusal';
import { HINT, Mark, PRIMARY, Pill, Refused } from '~/components/settings/parts';
import { Badge, Button, EmptyState, Field, Input, MetricCard, PageHeader, Section, Textarea, cn } from '~/components/ui/primitives';
import { exceptParams } from '~/lib/revalidate';
import { accessAction, account, type AccessActed, type Invitation } from '~/server/access';
import { requireTenantSession } from '~/server/session';

/** The invitation drawer and the Members/Invited filter show what is already read. */
export const shouldRevalidate = exceptParams('drawer', 'filter');

/**
 * People as the server answers them to this session: one page of Users for
 * the URL's exact filters with their status counts across every page, the
 * pending invitations and, for `?person=`, that account's access at the
 * `?grants=` page and its keys. Role pickers read their own Role pages. A
 * refusal is the page's whole content.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session, url } = await requireTenantSession(params.tenantKey ?? '', request);
  const shown = { tenant: session.tenantName, viewer: session.principalId };
  const q = url.searchParams.get('q')?.trim() ?? '';
  const role = url.searchParams.get('role');
  const after = url.searchParams.get('after');
  const person = url.searchParams.get('person');
  const query = new URLSearchParams({ kind: 'user', limit: '100' });
  if (q) query.set(q.includes('@') ? 'email' : 'name', q);
  if (role) query.set('role', role);
  if (after) query.set('after', after);
  try {
    const [page, invitations, selected] = await Promise.all([
      read<CardTypes.PrincipalPage>(session, `/principals?${query}`),
      read<{ invitations: Invitation[] }>(session, '/principals/users/invitations'),
      person ? account(session, person, url.searchParams.get('grants')) : null,
    ]);
    return { ...shown, people: { ...page, invitations: invitations.invitations, selected }, problem: null };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { ...shown, people: null, problem: safeProblem(cause) as ShownProblem };
  }
}

export const action = accessAction;

const scoped = (assignment: { role: string; scope: CardTypes.PermissionScope }) => assignment.role + (assignment.scope === 'all' ? '' : ' · scoped');

/** One role chip per grant; the title names its scope. */
function Roles({ grants }: { grants: readonly { role: string; scope: CardTypes.PermissionScope }[] }) {
  if (!grants.length) return <span className="text-[var(--muted)]">None</span>;
  return (
    <span className="flex flex-wrap gap-1">
      {grants.map((grant) => (
        <span key={grant.role + JSON.stringify(grant.scope)} title={scopeLabel(grant.scope)}>
          <Badge>{scoped(grant)}</Badge>
        </span>
      ))}
    </span>
  );
}

/**
 * Settings → People: who can sign in to the workspace, how they sign in and
 * what they can do. Counts, rows and invitations are the server's; the page
 * words them, keeps filters and drawers in the URL and posts access actions.
 */
export default function TenantSettingsPeople() {
  const { tenant, viewer, people, problem } = useLoaderData<typeof loader>();
  const fetcher = useFetcher<AccessActed>();
  const location = useLocation();
  const navigate = useNavigate();
  const params = new URLSearchParams(location.search);
  const filter = params.get('filter') === 'invited' ? 'invited' : 'members';
  const role = params.get('role');
  const invited = people?.invitations.length ?? 0;
  const undelivered = people?.invitations.filter((one) => one.delivery === 'failed').length ?? 0;
  const summary = people?.principals.find((one) => one.principal_id === params.get('person'));

  /** This page with `changes` applied to its query; `null` removes a key. Drawers and paging never carry over. */
  function href(changes: Record<string, string | null>) {
    const next = new URLSearchParams(params);
    for (const key of ['drawer', 'person', 'after', 'grants']) next.delete(key);
    for (const [key, value] of Object.entries(changes)) {
      if (value === null) next.delete(key);
      else next.set(key, value);
    }
    return `${location.pathname}${next.size ? `?${next}` : ''}`;
  }
  // The links show once, beside the closed drawer; a reload never brings them back.
  const invitedThem = useAccepted(fetcher, () => void navigate(href({}), { replace: true, preventScrollReset: true }));

  return (
    <>
      <title>{`People · ${tenant} · Wyrd`}</title>
      <PageHeader
        title="People"
        description={`Who can sign in to ${tenant}, how they sign in, and what they can do.`}
        actions={
          people && (
            <Link className={PRIMARY} to={href({ drawer: 'invite' })} preventScrollReset>
              <Plus className="h-4 w-4" aria-hidden="true" />
              Invite people
            </Link>
          )
        }
      />
      <div className={BODY}>
        <Outcome form={fetcher.data} />

        {!people ? (
          <Refusal problem={problem} action="Administer people" />
        ) : (
          <>
            <div className="grid grid-cols-[repeat(auto-fill,minmax(180px,1fr))] gap-3">
              <Link className="no-underline" to={href({ filter: null })}>
                <MetricCard label="Active" value={people.counts.active} className="hover:bg-[var(--surface-hover)]" />
              </Link>
              <Link className="no-underline" to={href({ filter: 'invited' })}>
                <MetricCard label="Invited · pending" value={invited} className="hover:bg-[var(--surface-hover)]" />
              </Link>
              {undelivered > 0 && (
                <Link className="no-underline" to={href({ filter: 'invited' })}>
                  <MetricCard label="Invitation not delivered" value={undelivered} tone="warn" className="hover:bg-[var(--surface-hover)]" />
                </Link>
              )}
              <MetricCard label="Suspended" value={people.counts.suspended} />
            </div>

            <div className="flex flex-wrap items-center gap-2">
              <Seg
                label="Filter"
                items={[
                  { key: 'members', label: 'Members', current: filter === 'members', to: href({ filter: null }) },
                  { key: 'invited', label: `Invited (${invited})`, current: filter === 'invited', to: href({ filter: 'invited' }) },
                ]}
              />
              {role && (
                <Link className={CONTROL} to={href({ role: null })} aria-label={`Stop filtering by role ${role}`}>
                  Role: {role} ✕
                </Link>
              )}
              <Form className="ml-auto w-[280px] max-w-full" method="get" role="search">
                {filter === 'invited' && <input type="hidden" name="filter" value="invited" />}
                {role && <input type="hidden" name="role" value={role} />}
                <Input name="q" defaultValue={params.get('q') ?? ''} placeholder="Exact email or username" aria-label="Find people by exact email or username" />
              </Form>
            </div>

            <Section padded={false}>
              {filter === 'invited' ? (
                people.invitations.length ? (
                  <DataTable label="Pending invitations" columns={['Email', 'Will get', 'Delivery', 'Expires', '']}>
                    {people.invitations.map((one) => (
                      <tr key={one.id}>
                        <td className={TD}>{one.recipient}</td>
                        <td className={TD}>
                          <Roles grants={one.assignments} />
                        </td>
                        <td className={TD}>{one.delivery === 'failed' ? <Pill tone="warn" label="Not delivered" /> : one.delivery === 'accepted' ? <Pill tone="info" label="Emailed" /> : <Pill tone="off" label="Not emailed" />}</td>
                        <td className={cn(TD, 'whitespace-nowrap text-[var(--muted)]')}>{fmtInstant(Date.parse(one.expires_at))}</td>
                        <td className={TD}>
                          <span className="flex justify-end gap-2">
                            {(['resendInvitation', 'revokeInvitation'] as const).map((intent) => (
                              <fetcher.Form method="post" key={intent}>
                                <input type="hidden" name="intent" value={intent} />
                                <input type="hidden" name="invitationId" value={one.id} />
                                <Button type="submit" size="xs" aria-label={`${intent === 'resendInvitation' ? 'Resend' : 'Revoke'} invitation to ${one.recipient}`}>
                                  {intent === 'resendInvitation' ? 'Resend' : 'Revoke'}
                                </Button>
                              </fetcher.Form>
                            ))}
                          </span>
                        </td>
                      </tr>
                    ))}
                  </DataTable>
                ) : (
                  <EmptyState title="No pending invitations" description="Invite people to send each one a single-use link." />
                )
              ) : people.principals.length ? (
                <DataTable label="People" columns={['Person', 'Signs in with', 'Roles', 'Status']}>
                  {people.principals.map((person) => (
                    <tr key={person.principal_id} className="hover:bg-[var(--surface-hover)]">
                      <td className={TD}>
                        <Link className="flex items-center gap-2.5 text-[var(--text)] no-underline" to={href({ person: person.principal_id })} preventScrollReset>
                          <span aria-hidden="true" className="grid h-7 w-7 shrink-0 place-items-center rounded-full bg-[var(--declare-soft)] text-[11px] font-semibold">
                            {initialsOf(person)}
                          </span>
                          <span className="min-w-0">
                            <b className="block font-medium">
                              {labelOf(person)}
                              {person.principal_id === viewer ? ' (you)' : ''}
                            </b>
                            {person.email && <span className={SUB}>{person.email}</span>}
                          </span>
                        </Link>
                      </td>
                      <td className={TD}>
                        {person.authentication && (
                          <span className="inline-flex items-center gap-1.5">
                            <Mark method={person.authentication} />
                            {METHODS[person.authentication]}
                          </span>
                        )}
                      </td>
                      <td className={TD}>
                        <Roles grants={person.roles} />
                      </td>
                      <td className={TD}>{person.status === 'active' ? <Pill label="Active" /> : <Pill tone="off" label="Suspended" />}</td>
                    </tr>
                  ))}
                </DataTable>
              ) : (
                <EmptyState title="No one matches" description={params.get('q') || role ? 'Clear the filter to see everyone.' : 'Invite people to give them access.'} />
              )}
            </Section>
            {people.next && filter === 'members' && (
              <p className="m-0">
                <Link className={LINK} to={href({ after: people.next })}>
                  More people
                </Link>
              </p>
            )}

            {params.get('drawer') === 'invite' ? (
              <UrlDrawer
                title="Invite people"
                close={href({})}
                footer={
                  <>
                    <Link className={CONTROL} to={href({})} preventScrollReset>
                      Cancel
                    </Link>
                    <Button type="submit" variant="primary" form="invite">
                      Send invitations
                    </Button>
                  </>
                }
              >
                <fetcher.Form id="invite" className="grid gap-4" method="post" aria-label="Invite people" onSubmit={invitedThem}>
                  <input type="hidden" name="intent" value="invite" />
                  <Field label="Email addresses" hint="Separate with commas or new lines. Each person gets their own link, valid for 24 hours.">
                    <Textarea name="recipients" rows={4} required autoComplete="off" placeholder="dana@example.test, omar@example.test" />
                  </Field>
                  <GrantFields pick="choices" exclude={['workload']} initial="viewer" />
                  <p className={HINT}>They choose how to sign in when they accept. Add more roles from their profile later.</p>
                </fetcher.Form>
                {fetcher.data?.problem && (
                  <div className="mt-4">
                    <Refused problem={fetcher.data.problem} />
                  </div>
                )}
              </UrlDrawer>
            ) : (
              people.selected && <AccountDrawer summary={summary} selected={people.selected} close={href({})} fetcher={fetcher} />
            )}
          </>
        )}
      </div>
    </>
  );
}
