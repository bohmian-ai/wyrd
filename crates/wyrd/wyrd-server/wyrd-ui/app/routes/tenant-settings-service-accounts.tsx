import { Link, useFetcher, useLoaderData, useLocation, useNavigate, type LoaderFunctionArgs } from 'react-router';
import { isHttpError } from '$lib/server/http';
import { Plus } from 'lucide-react';
import type { CardTypes } from 'wyrd-ai';
import { read } from '$lib/server/admin';
import { safeProblem } from '$lib/server/problem';
import { UrlDrawer, type ShownProblem } from '~/components/observe/Console';
import { BODY, CONTROL, DataTable, LINK, TD } from '~/components/repositories/parts';
import { AccountDrawer, familyOf, labelOf } from '~/components/settings/AccountDrawer';
import { Outcome, useAccepted } from '~/components/settings/Outcome';
import { Refusal } from '~/components/settings/Refusal';
import { HINT, PRIMARY, Pill, Refused } from '~/components/settings/parts';
import { Badge, Button, EmptyState, Field, Input, MetricCard, PageHeader, Section, cn } from '~/components/ui/primitives';
import { exceptParams } from '~/lib/revalidate';
import { accessAction, account, type AccessActed } from '~/server/access';
import { requireTenantSession } from '~/server/session';

/** The New service account drawer shows what is already read. */
export const shouldRevalidate = exceptParams('drawer');

/**
 * Service accounts as the server answers them to this session: one page with
 * status counts across every page and, for `?person=`, that account's access
 * at the `?grants=` page and its keys. Role pickers read their own Role pages.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session, url } = await requireTenantSession(params.tenantKey ?? '', request);
  const after = url.searchParams.get('after');
  const person = url.searchParams.get('person');
  try {
    const [page, selected] = await Promise.all([
      read<CardTypes.PrincipalPage>(session, `/principals?kind=service&limit=100${after ? `&after=${encodeURIComponent(after)}` : ''}`),
      person ? account(session, person, url.searchParams.get('grants')) : null,
    ]);
    return { tenant: session.tenantName, viewer: session.principalId, services: { ...page, selected }, problem: null };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { tenant: session.tenantName, viewer: session.principalId, services: null, problem: safeProblem(cause) as ShownProblem };
  }
}

export const action = accessAction;

const NONE = <span className="text-[var(--muted)]">None</span>;

/**
 * Settings → Service accounts: non-human accounts that sign in with an API
 * key. Counts and rows are the server's; a row opens the account's drawer.
 */
export default function TenantSettingsServiceAccounts() {
  const { tenant, services, problem } = useLoaderData<typeof loader>();
  const fetcher = useFetcher<AccessActed>();
  const location = useLocation();
  const navigate = useNavigate();
  const base = location.pathname;
  const params = new URLSearchParams(location.search);
  const summary = services?.principals.find((one) => one.principal_id === params.get('person'));
  // The first key shows once, beside the closed drawer.
  const created = useAccepted(fetcher, () => void navigate(base, { replace: true, preventScrollReset: true }));

  return (
    <>
      <title>{`Service accounts · ${tenant} · Wyrd`}</title>
      <PageHeader
        title="Service accounts"
        description="Non-human accounts for CI, schedulers and agents. Each signs in with an API key."
        actions={
          services && (
            <Link className={PRIMARY} to={`${base}?drawer=new`} preventScrollReset>
              <Plus className="h-4 w-4" aria-hidden="true" />
              New service account
            </Link>
          )
        }
      />
      <div className={BODY}>
        <Outcome form={fetcher.data} />

        {!services ? (
          <Refusal problem={problem} action="Administer service accounts" />
        ) : (
          <>
            <div className="grid grid-cols-[repeat(auto-fill,minmax(180px,1fr))] gap-3">
              <MetricCard label="Accounts" value={services.counts.active + services.counts.suspended} />
              <MetricCard label="Suspended" value={services.counts.suspended} />
            </div>
            <Section padded={false}>
              {services.principals.length ? (
                <DataTable label="Service accounts" columns={['Name', 'Restriction', 'Roles', 'Status']}>
                  {services.principals.map((one) => (
                    <tr key={one.principal_id} className="hover:bg-[var(--surface-hover)]">
                      <td className={TD}>
                        <Link className={cn(LINK, 'text-[var(--text)]')} to={`${base}?person=${encodeURIComponent(one.principal_id)}`} preventScrollReset>
                          {labelOf(one)}
                        </Link>
                      </td>
                      <td className={TD}>{familyOf(one.workload_restriction) ? <Badge>{familyOf(one.workload_restriction)}</Badge> : NONE}</td>
                      <td className={TD}>
                        {one.roles.length ? (
                          <span className="flex flex-wrap gap-1">
                            {one.roles.map((grant) => (
                              <Badge key={grant.role + JSON.stringify(grant.scope)}>{grant.role}</Badge>
                            ))}
                          </span>
                        ) : (
                          NONE
                        )}
                      </td>
                      <td className={TD}>{one.status === 'active' ? <Pill label="Active" /> : <Pill tone="off" label="Suspended" />}</td>
                    </tr>
                  ))}
                </DataTable>
              ) : (
                <EmptyState title="No service accounts yet" description="Create one for each piece of automation, so each has its own key and access." />
              )}
            </Section>
            {services.next && (
              <p className="m-0">
                <Link className={LINK} to={`${base}?after=${encodeURIComponent(services.next)}`}>
                  More service accounts
                </Link>
              </p>
            )}

            {params.get('drawer') === 'new' ? (
              <UrlDrawer
                title="New service account"
                close={base}
                footer={
                  <>
                    <Link className={CONTROL} to={base} preventScrollReset>
                      Cancel
                    </Link>
                    <Button type="submit" variant="primary" form="new-service">
                      Create service account
                    </Button>
                  </>
                }
              >
                <fetcher.Form id="new-service" className="grid gap-4" method="post" aria-label="Create a Service account" onSubmit={created}>
                  <input type="hidden" name="intent" value="createService" />
                  <Field label="Name">
                    <Input className="font-mono" name="name" required maxLength={128} autoComplete="off" />
                  </Field>
                  <Field label="Description">
                    <Input name="description" maxLength={256} autoComplete="off" />
                  </Field>
                  <Field label="Runtime family" hint="Optional. The Service Card family this account runs as, not a release: the same account and key serve every release.">
                    <Input className="font-mono" name="family" autoComplete="off" placeholder="Service Card name, e.g. checkout" />
                  </Field>
                  <p className={HINT}>The account starts with no roles. Its first key is shown once after you create it.</p>
                </fetcher.Form>
                {fetcher.data?.problem && (
                  <div className="mt-4">
                    <Refused problem={fetcher.data.problem} />
                  </div>
                )}
              </UrlDrawer>
            ) : (
              services.selected && <AccountDrawer summary={summary} selected={services.selected} close={base} fetcher={fetcher} />
            )}
          </>
        )}
      </div>
    </>
  );
}
