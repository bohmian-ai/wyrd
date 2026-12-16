import { Form, Link, redirect, useActionData, useLoaderData, useLocation, useNavigate, useSearchParams, type ActionFunctionArgs, type LoaderFunctionArgs, type ShouldRevalidateFunctionArgs } from 'react-router';
import { isHttpError } from '$lib/server/http';
import type { AnalyticsAsset, AnalyticsAssetList } from 'wyrd-ai';
import { fmtInstant } from 'wyrd-ai-ui/format';
import { call, read } from '$lib/server/admin';
import { safeProblem } from '$lib/server/problem';
import { ObserveTop, ProblemNotice, Seg, UrlDrawer, guidance, type ShownProblem } from '~/components/observe/Console';
import { BODY, CONTROL, DataTable, LINK, MONO, SUB, TD } from '~/components/repositories/parts';
import { Badge, Button, Field, Input, PageHeader, Section, cn } from '~/components/ui/primitives';
import { requireTenantSession, tenantAction } from '~/server/session';

/** Opening or closing the New dashboard drawer reads nothing; only the list's own parameters do. */
export function shouldRevalidate({ currentUrl, nextUrl, formMethod, defaultShouldRevalidate }: ShouldRevalidateFunctionArgs) {
  if (formMethod && formMethod !== 'GET') return defaultShouldRevalidate;
  if (currentUrl.pathname !== nextUrl.pathname) return defaultShouldRevalidate;
  return ['archived', 'after'].some((name) => currentUrl.searchParams.get(name) !== nextUrl.searchParams.get(name));
}

/**
 * Observe → Dashboards: one page of the dashboards this session may read,
 * most recently saved first, in one Postgres-backed list read; `after` names
 * where the page starts. Nothing here reads Bifrost.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session, url } = await requireTenantSession(params.tenantKey ?? '', request);
  const tenant = session.context().tenant;
  const archived = url.searchParams.get('archived') === '1';
  const after = url.searchParams.get('after');
  const query = new URLSearchParams({ kind: 'dashboard', ...(archived ? { include_archived: 'true' } : {}), ...(after ? { after } : {}) });
  const shown = { tenant: { key: tenant.key, name: tenant.name }, viewer: session.principalId, archived };
  try {
    const list = await read<AnalyticsAssetList>(session, `/analytics/assets?${query}`);
    return { ...shown, dashboards: list.assets, next: list.next_cursor, problem: undefined };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { ...shown, dashboards: [], next: undefined, problem: safeProblem(cause) as ShownProblem };
  }
}

/** Save an empty private dashboard at revision 1 and open it for editing. */
export function action({ params, request }: ActionFunctionArgs) {
  return tenantAction(params.tenantKey, request, async (form, session, url) => {
    const title = String(form.get('title') ?? '').trim();
    const created = (await (await call(session, 'POST', '/analytics/assets', { title, definition: { kind: 'dashboard', spec: { default_range: { last: '6h' }, panels: [] } } })).json()) as AnalyticsAsset;
    throw redirect(`${url.pathname}/${encodeURIComponent(created.summary.id)}?edit=1`, 303);
  });
}

export default function TenantObserveDashboards() {
  const data = useLoaderData<typeof loader>();
  const failed = (useActionData<typeof action>() as { problem?: ShownProblem } | undefined)?.problem;
  const base = useLocation().pathname;
  const navigate = useNavigate();
  const [search] = useSearchParams();
  const tenant = `/t/${encodeURIComponent(data.tenant.key)}`;

  return (
    <>
      <title>{`Observe · Dashboards · ${data.tenant.name} · Wyrd`}</title>
      <ObserveTop base={tenant} tenant={data.tenant.key} current="dashboards" trail={<strong>Dashboards</strong>} />
      <PageHeader
        title="Dashboards"
        description="Saved charts arranged on one grid and run with your own data access. Each panel pins an exact chart revision."
        actions={
          <Button variant="primary" onClick={() => void navigate(`${base}?drawer=new`, { preventScrollReset: true })}>
            + New dashboard
          </Button>
        }
      />
      <div className={BODY}>
        {failed && <ProblemNotice problem={failed}>{guidance(failed)} Nothing was saved.</ProblemNotice>}

        {data.problem ? (
          <ProblemNotice problem={data.problem} title="Dashboards are not listed" />
        ) : (
          <>
            <Seg
              label="Show"
              items={[
                { key: 'active', label: 'Active', to: base, current: !data.archived },
                { key: 'archived', label: 'With archived', to: `${base}?archived=1`, current: data.archived },
              ]}
            />
            <Section padded={false}>
              <DataTable label="Dashboards" columns={['Name', 'Association', 'Revision', 'Last saved', 'Your access']}>
                {data.dashboards.map((dashboard) => (
                  <tr key={dashboard.id} className="hover:bg-[var(--surface-hover)]">
                    <td className={TD}>
                      <Link className={cn(LINK, 'font-semibold')} to={`${base}/${encodeURIComponent(dashboard.id)}`}>
                        {dashboard.title}
                      </Link>
                      {dashboard.description && <span className={SUB}>{dashboard.description}</span>}
                    </td>
                    <td className={TD}>{dashboard.association ? <span className={MONO}>{dashboard.association.service_family.name}</span> : <span className="text-[var(--muted)]">Library</span>}</td>
                    <td className={cn(TD, MONO)}>r{dashboard.revision}</td>
                    <td className={cn(TD, 'whitespace-nowrap text-[var(--muted)]')}>{fmtInstant(Date.parse(dashboard.updated_at))}</td>
                    <td className={TD}>{dashboard.archived_at ? <Badge>Archived</Badge> : <Badge tone="declare">{dashboard.access.manage ? 'Manage' : dashboard.access.edit ? 'Edit' : 'Read'}</Badge>}</td>
                  </tr>
                ))}
                {data.dashboards.length === 0 && (
                  <tr>
                    <td colSpan={5} className={cn(TD, 'text-[var(--muted)]')}>
                      No dashboards yet. New dashboard starts one only you can see until you share it.
                    </td>
                  </tr>
                )}
              </DataTable>
            </Section>
            {data.next && (
              <div>
                <Link className={CONTROL} to={`${base}?${new URLSearchParams({ ...(data.archived ? { archived: '1' } : {}), after: data.next })}`}>
                  Older dashboards
                </Link>
              </div>
            )}
          </>
        )}
      </div>

      {search.get('drawer') === 'new' && (
        <UrlDrawer
          title="New dashboard"
          close={base}
          footer={
            <>
              <Link className={CONTROL} to={base} preventScrollReset>
                Cancel
              </Link>
              <Button variant="primary" type="submit" form="create">
                Create
              </Button>
            </>
          }
        >
          <Form id="create" method="post">
            <Field id="create-title" label="Name" hint="Private to you until you share it. Add charts once it opens.">
              <Input name="title" required maxLength={200} autoComplete="off" />
            </Field>
          </Form>
        </UrlDrawer>
      )}
    </>
  );
}
