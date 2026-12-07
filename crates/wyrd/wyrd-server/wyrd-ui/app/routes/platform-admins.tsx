import { useEffect, useState } from 'react';
import { Link, useLoaderData, type ActionFunctionArgs, type LoaderFunctionArgs } from 'react-router';
import { field } from '$lib/server/form';
import { Crumbs } from '~/components/Crumbs';
import { Outcome, useConsoleChange } from '~/components/platform/console';
import { BODY, CONTROL, DataTable, TD } from '~/components/repositories/parts';
import { PasswordInput, Pill } from '~/components/settings/parts';
import { Button, Drawer, EmptyState, Field, Input, Modal, PageHeader, Section } from '~/components/ui/primitives';
import { consoleIntents, consoleRead, consoleSession } from '~/server/platform';

/** One platform principal as `GET /platform/admins` lists it. */
type Admin = { principal_id: string; principal_kind: 'global_admin' | 'user'; name: string; status: string; match_claim: string | null; subject: string | null };

/** One bounded page of live administrators, newest first, resumed from `?after=`, and which of them is this session. */
export function loader(args: LoaderFunctionArgs) {
  return consoleRead(args, async (session, url) => {
    const after = url.searchParams.get('after');
    const { principals, next } = await session.json<{ principals: Admin[]; next?: string | null }>('GET', `/admins?limit=100&include_deleted=false${after ? `&after=${encodeURIComponent(after)}` : ''}`);
    return { admins: principals, next: next ?? null, paged: after !== null, you: consoleSession(args).view.principal_id };
  });
}

export function action(args: ActionFunctionArgs) {
  return consoleIntents(args, {
    /** Register a new human platform administrator with an initial platform-user password. */
    async register(form, session) {
      const [name, password] = [field(form, 'name', 128), field(form, 'password', 128)];
      const created = await session.json<{ principal_id: string }>('POST', '/admins', { name });
      await session.change('PUT', `/admins/${encodeURIComponent(created.principal_id)}/password`, { password });
      return { notice: `Added platform admin ${name}.` };
    },
    /** Set or replace a human platform administrator's password; ends earlier sessions for that user. */
    async password(form, session) {
      const [id, name, password] = [field(form, 'id', 64), field(form, 'name', 128), field(form, 'password', 128)];
      await session.change('PUT', `/admins/${encodeURIComponent(id)}/password`, { password });
      return { notice: `Updated password for ${name}.` };
    },
    /** Suspend or restore a platform administrator. */
    async status(form, session) {
      const [id, name, status] = [field(form, 'id', 64), field(form, 'name', 128), field(form, 'status', 16)];
      await session.change('PUT', `/admins/${encodeURIComponent(id)}/status`, { status });
      return { notice: `${name} is ${status}.` };
    },
  });
}

/** How this principal proves itself: the root key, the platform identity provider, or a platform password. */
const method = (admin: Admin) => (admin.principal_kind === 'global_admin' ? 'Root key' : admin.match_claim ? (admin.subject ? 'Platform SSO' : 'Platform SSO · not signed in yet') : 'Password');

/** Console → Admins: who administers this deployment, added, given a password, suspended and restored. */
export default function PlatformAdmins() {
  const data = useLoaderData<typeof loader>();
  const { fetcher, guard, acted, round, busy } = useConsoleChange();
  const [adding, setAdding] = useState(false);
  const [resetting, setResetting] = useState<Admin | null>(null);
  /** The answer already on the page when a form opened; the form shows only a refusal of its own. */
  const [before, setBefore] = useState(acted);
  const refusal = acted?.problem && acted !== before ? acted : undefined;
  const add = () => {
    setBefore(acted);
    setAdding(true);
  };
  const reset = (admin: Admin) => {
    setBefore(acted);
    setResetting(admin);
  };
  // An accepted change closes the form that made it; a refused one keeps it open with what was typed.
  useEffect(() => {
    setAdding(false);
    setResetting(null);
  }, [round]);
  return (
    <>
      <title>Admins · Platform admin · Wyrd</title>
      <Crumbs items={[{ label: 'Platform', href: '/platform/ui' }, { label: 'Admins' }]} />
      <PageHeader
        title="Admins"
        description="People who can administer this Wyrd deployment."
        actions={
          <Button variant="primary" onClick={add}>
            Add admin
          </Button>
        }
      />
      <div className={BODY}>
        {!adding && !resetting && <Outcome acted={acted} />}
        <Section padded={false}>
          {data.admins.length ? (
            <DataTable label="Admins" columns={['Name', 'Signs in with', 'Status', 'Actions']} right={['Actions']}>
              {data.admins.map((admin) => {
                const you = admin.principal_id === data.you;
                const active = admin.status === 'active';
                return (
                  <tr key={admin.principal_id}>
                    <td className={TD}>
                      <b className="font-medium">{admin.name}</b>
                      {you && <span className="text-[var(--muted)]"> (you)</span>}
                    </td>
                    <td className={TD}>{method(admin)}</td>
                    <td className={TD}>
                      <Pill tone={active ? 'ok' : 'off'} label={active ? 'Active' : 'Suspended'} />
                    </td>
                    <td className={TD}>
                      <span className="flex items-center justify-end gap-1.5">
                        {admin.principal_kind === 'user' && (
                          <Button size="xs" onClick={() => reset(admin)} aria-label={`Set password for ${admin.name}`}>
                            Set password
                          </Button>
                        )}
                        {you ? (
                          <form method="post" action="/platform/ui/logout">
                            <Button type="submit" size="xs">
                              Sign out
                            </Button>
                          </form>
                        ) : (
                          <fetcher.Form method="post" onSubmit={guard(`${active ? 'Suspending' : 'Restoring'} ${admin.name}`)}>
                            <input type="hidden" name="intent" value="status" />
                            <input type="hidden" name="id" value={admin.principal_id} />
                            <input type="hidden" name="name" value={admin.name} />
                            <input type="hidden" name="status" value={active ? 'suspended' : 'active'} />
                            <Button type="submit" size="xs" variant={active ? 'danger' : 'default'} disabled={busy} aria-label={`${active ? 'Suspend' : 'Restore'} ${admin.name}`}>
                              {active ? 'Suspend' : 'Restore'}
                            </Button>
                          </fetcher.Form>
                        )}
                      </span>
                    </td>
                  </tr>
                );
              })}
            </DataTable>
          ) : (
            <EmptyState title="No admins on this page" />
          )}
        </Section>
        {(data.paged || data.next) && (
          <nav className="flex gap-2" aria-label="Admin pages">
            {data.paged && (
              <Link className={CONTROL} to="/platform/ui/admins">
                Newest admins
              </Link>
            )}
            {data.next && (
              <Link className={CONTROL} to={`/platform/ui/admins?after=${encodeURIComponent(data.next)}`}>
                More admins
              </Link>
            )}
          </nav>
        )}
      </div>

      <Drawer open={adding} onOpenChange={setAdding} title="Add platform admin" subtitle="A person who signs in here with a platform password.">
        <fetcher.Form method="post" className="grid gap-4" onSubmit={guard('Adding a platform admin')}>
          <input type="hidden" name="intent" value="register" />
          {adding && <Outcome acted={refusal} />}
          <Field label="Username" required>
            <Input name="name" required maxLength={128} autoComplete="off" placeholder="alice" />
          </Field>
          <Field label="Initial password" required hint="15 or more characters. Share it with them out of band; they can change it after signing in.">
            <PasswordInput name="password" required minLength={15} maxLength={128} autoComplete="new-password" />
          </Field>
          <div className="flex justify-end gap-2">
            <Button type="button" onClick={() => setAdding(false)}>
              Cancel
            </Button>
            <Button type="submit" variant="primary" disabled={busy} aria-busy={busy || undefined}>
              {busy ? 'Creating…' : 'Create admin'}
            </Button>
          </div>
        </fetcher.Form>
      </Drawer>

      <Modal open={resetting !== null} onOpenChange={(open) => !open && setResetting(null)} title={`Set password for ${resetting?.name ?? ''}`}>
        <fetcher.Form method="post" className="grid gap-4" onSubmit={guard(`Setting the password for ${resetting?.name ?? ''}`)}>
          <input type="hidden" name="intent" value="password" />
          <input type="hidden" name="id" value={resetting?.principal_id ?? ''} />
          <input type="hidden" name="name" value={resetting?.name ?? ''} />
          {resetting && <Outcome acted={refusal} />}
          <Field label="New password" required hint="15 or more characters. Saving ends this admin's earlier sessions.">
            <PasswordInput name="password" required minLength={15} maxLength={128} autoComplete="new-password" />
          </Field>
          <div className="flex justify-end gap-2">
            <Button type="button" onClick={() => setResetting(null)}>
              Cancel
            </Button>
            <Button type="submit" variant="primary" disabled={busy} aria-busy={busy || undefined}>
              {busy ? 'Saving…' : 'Save password'}
            </Button>
          </div>
        </fetcher.Form>
      </Modal>
    </>
  );
}
