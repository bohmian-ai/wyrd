import { Link, useLoaderData, type ActionFunctionArgs, type LoaderFunctionArgs } from 'react-router';
import { field } from '$lib/server/form';
import { Crumbs } from '~/components/Crumbs';
import { Outcome, useConsoleChange } from '~/components/platform/console';
import { BODY, CONTROL, DataTable, MONO, NOTE, TD } from '~/components/repositories/parts';
import { Pill } from '~/components/settings/parts';
import { Button, EmptyState, PageHeader, Section, cn } from '~/components/ui/primitives';
import { consoleAction, consoleRead } from '~/server/platform';

/** One workspace as `GET /platform/tenants` lists it. */
type Tenant = { id: string; slug: string; display_name: string; status: string };

/** One bounded page of workspaces, newest first, resumed from `?after=`. */
export function loader(args: LoaderFunctionArgs) {
  return consoleRead(args, async (session, url) => {
    const after = url.searchParams.get('after');
    const { tenants, next } = await session.json<{ tenants: Tenant[]; next?: string | null }>('GET', `/tenants?limit=100${after ? `&after=${encodeURIComponent(after)}` : ''}`);
    return { tenants, next: next ?? null, paged: after !== null };
  });
}

/** Suspend or resume one workspace; Rust demands fresh proof and keeps every row, grant and credential. */
export function action(args: ActionFunctionArgs) {
  return consoleAction(args, async (form, session) => {
    const [id, slug, status] = [field(form, 'id', 64), field(form, 'slug', 128), field(form, 'status', 16)];
    await session.change('PUT', `/tenants/${encodeURIComponent(id)}/status`, { status });
    return { notice: `${slug} is ${status}.` };
  });
}

const TONES = { active: 'ok', suspended: 'off', provisioning: 'info', failed: 'danger' } as const;

/** Console → Workspaces: every tenant on this deployment, suspended or resumed in place. */
export default function PlatformWorkspaces() {
  const data = useLoaderData<typeof loader>();
  const { fetcher, guard, acted, busy } = useConsoleChange();
  return (
    <>
      <title>Workspaces · Platform admin · Wyrd</title>
      <Crumbs items={[{ label: 'Platform', href: '/platform/ui' }, { label: 'Workspaces' }]} />
      <PageHeader title="Workspaces" description="Every tenant on this deployment." />
      <div className={BODY}>
        <Outcome acted={acted} />
        <Section padded={false}>
          {data.tenants.length ? (
            <DataTable label="Workspaces" columns={['Workspace', 'Key', 'Status', 'Change']} right={['Change']}>
              {data.tenants.map((tenant) => {
                const next = tenant.status === 'active' ? 'suspended' : 'active';
                return (
                  <tr key={tenant.id}>
                    <td className={cn(TD, 'font-medium')}>{tenant.display_name}</td>
                    <td className={cn(TD, MONO)}>{tenant.slug}</td>
                    <td className={TD} data-testid={`status-${tenant.slug}`}>
                      <Pill tone={TONES[tenant.status as keyof typeof TONES] ?? 'off'} label={tenant.status.charAt(0).toUpperCase() + tenant.status.slice(1)} />
                    </td>
                    <td className={cn(TD, 'text-right')}>
                      {tenant.slug !== 'wyrd-system' && (tenant.status === 'active' || tenant.status === 'suspended') && (
                        <fetcher.Form method="post" className="inline-flex" onSubmit={guard(`${next === 'suspended' ? 'Suspending' : 'Resuming'} ${tenant.slug}`)}>
                          <input type="hidden" name="id" value={tenant.id} />
                          <input type="hidden" name="slug" value={tenant.slug} />
                          <input type="hidden" name="status" value={next} />
                          <Button type="submit" size="xs" disabled={busy} aria-label={`${next === 'suspended' ? 'Suspend' : 'Resume'} ${tenant.slug}`}>
                            {next === 'suspended' ? 'Suspend' : 'Resume'}
                          </Button>
                        </fetcher.Form>
                      )}
                    </td>
                  </tr>
                );
              })}
            </DataTable>
          ) : (
            <EmptyState title="No workspaces on this page" />
          )}
        </Section>
        {(data.paged || data.next) && (
          <nav className="flex gap-2" aria-label="Workspace pages">
            {data.paged && (
              <Link className={CONTROL} to="/platform/ui/workspaces">
                Newest workspaces
              </Link>
            )}
            {data.next && (
              <Link className={CONTROL} to={`/platform/ui/workspaces?after=${encodeURIComponent(data.next)}`}>
                More workspaces
              </Link>
            )}
          </nav>
        )}
        <p className={NOTE}>
          Suspending keeps every row, grant and credential; resuming restores them. The platform's own <span className={MONO}>wyrd-system</span> workspace never suspends.
        </p>
      </div>
    </>
  );
}
