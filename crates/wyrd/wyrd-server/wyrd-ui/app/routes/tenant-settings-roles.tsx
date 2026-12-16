import { Form, Link, useFetcher, useLoaderData, useLocation, useNavigate, type LoaderFunctionArgs } from 'react-router';
import { isHttpError } from '$lib/server/http';
import { Plus } from 'lucide-react';
import type { CardTypes } from 'wyrd-ai';
import { OPERATIONS, operationName } from '$lib/access';
import { safeProblem } from '$lib/server/problem';
import { UrlDrawer, type ShownProblem } from '~/components/observe/Console';
import { BODY, CONTROL, DataTable, LINK, MONO, NUM, TD } from '~/components/repositories/parts';
import { Outcome, useAccepted, type AccessFetcher } from '~/components/settings/Outcome';
import { Refusal } from '~/components/settings/Refusal';
import { HINT, PRIMARY, Refused, UrlModal } from '~/components/settings/parts';
import { Badge, Button, Checkbox, Field, Input, Notice, PageHeader, Section, cn } from '~/components/ui/primitives';
import { exceptParams } from '~/lib/revalidate';
import { accessAction, rolePage, type AccessActed } from '~/server/access';
import { requireTenantSession } from '~/server/session';

type Role = CardTypes.RoleView;

/** The New role drawer and a row's operations show what is already read; Edit and Delete read their Role by name. */
export const shouldRevalidate = exceptParams('drawer', 'open');

/**
 * One server page of the tenant's Roles for the URL's name search `q` and
 * continuation `after`, each with its description and member count. The Role
 * named by `?edit=` or `?delete=` is read by its exact name alongside, so its
 * overlay opens whichever page lists it.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session, url } = await requireTenantSession(params.tenantKey ?? '', request);
  const shown = { tenant: { key: session.tenantKey, name: session.tenantName }, viewer: session.principalId };
  const q = url.searchParams.get('q')?.trim() || null;
  const target = url.searchParams.get('edit') ?? url.searchParams.get('delete');
  try {
    const [listed, exact] = await Promise.all([rolePage(session, { q, after: url.searchParams.get('after') }), target ? rolePage(session, { name: target }) : null]);
    return { ...shown, roles: listed.roles, next: listed.next_cursor ?? null, target: exact?.roles[0] ?? null, problem: null };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { ...shown, roles: null, next: null, target: null, problem: safeProblem(cause) as ShownProblem };
  }
}

export const action = accessAction;

const held = (role: Role) => role.operations.map(operationName);
const count = (role: Role) => (held(role).includes('*') ? 'All operations' : `${role.operations.length} operation${role.operations.length === 1 ? '' : 's'}`);

/** The create-or-replace form of one custom Role; `role` is the Role being edited. */
function RoleForm({ id, role, fetcher, onSubmit }: { id: string; role?: Role; fetcher: AccessFetcher; onSubmit: () => void }) {
  return (
    <fetcher.Form id={id} className="grid gap-4" method="post" aria-label={role ? `Edit role ${role.name}` : 'Create a custom role'} onSubmit={onSubmit}>
      <input type="hidden" name="intent" value="putRole" />
      {role ? (
        <>
          <input type="hidden" name="role" value={role.name} />
          {role.member_count > 0 && <Notice tone="warn" title={`Saving changes what ${role.member_count} ${role.member_count === 1 ? 'account' : 'accounts'} can do.`} />}
        </>
      ) : (
        <Field label="Name" hint="Lowercase letters, digits and underscores.">
          <Input className="font-mono" name="role" required maxLength={64} pattern="[a-z0-9_]+" title="Lowercase letters, digits and underscores" autoComplete="off" />
        </Field>
      )}
      <Field label="Description" hint="One line saying what the role is for. Optional.">
        <Input name="description" maxLength={200} autoComplete="off" defaultValue={role?.description ?? ''} />
      </Field>
      <div className="grid gap-2">
        <span className="text-[12.5px] font-medium text-[var(--text)]">Operations</span>
        <div className="grid grid-cols-2 gap-2">
          {Object.entries(OPERATIONS).map(([resource, actions]) => (
            <fieldset key={resource} className="m-0 grid min-w-0 content-start gap-1 rounded-[2px] border border-[var(--border-soft)] px-2.5 pt-1 pb-2">
              <legend className={cn(MONO, 'px-1 text-[var(--muted)]')}>{resource}</legend>
              {actions.map((act) => (
                <Checkbox key={act} name="operation" value={`${resource}:${act}`} defaultChecked={role ? held(role).includes(`${resource}:${act}`) : false} label={act} />
              ))}
            </fieldset>
          ))}
        </div>
        <p className={HINT}>A role needs at least one operation. It applies only at the scope where it is granted.</p>
      </div>
    </fetcher.Form>
  );
}

/**
 * Settings → Roles: one server page of Roles, 50 at a time, searched by name
 * prefix, with what each allows, its description and member count. Built-in
 * roles are read-only; custom roles are created, edited and deleted through
 * the role actions, from any page.
 */
export default function TenantSettingsRoles() {
  const data = useLoaderData<typeof loader>();
  const fetcher = useFetcher<AccessActed>();
  const location = useLocation();
  const navigate = useNavigate();
  const base = location.pathname;
  const params = new URLSearchParams(location.search);
  const open = params.get('open');
  const q = params.get('q') ?? '';
  const custom = data.target && !data.target.builtin ? data.target : undefined;
  const editing = custom?.name === params.get('edit') ? custom : undefined;
  const deleting = custom?.name === params.get('delete') ? custom : undefined;
  /** This page's search and continuation with `changes` applied; overlays never carry over. */
  function href(changes: Record<string, string | null>) {
    const next = new URLSearchParams();
    if (q) next.set('q', q);
    const after = params.get('after');
    if (after) next.set('after', after);
    for (const [key, value] of Object.entries(changes)) {
      if (value === null) next.delete(key);
      else next.set(key, value);
    }
    return `${base}${next.size ? `?${next}` : ''}`;
  }
  const people = `/t/${encodeURIComponent(data.tenant.key)}/settings/people`;
  const closing = useAccepted(fetcher, () => void navigate(href({}), { replace: true, preventScrollReset: true }));
  // The page's own Outcome sits behind an open overlay, so each overlay repeats a refusal above its submit.
  const refused = fetcher.data?.problem && (
    <div className="mt-4">
      <Refused problem={fetcher.data.problem} />
    </div>
  );
  const cancel = (
    <Link className={CONTROL} to={href({})} preventScrollReset>
      Cancel
    </Link>
  );

  return (
    <>
      <title>{`Roles · ${data.tenant.name} · Wyrd`}</title>
      <PageHeader
        title="Roles"
        description="What each role allows. A role applies wherever it is granted: the whole workspace, or one Card or repository."
        actions={
          data.roles && (
            <Link className={PRIMARY} to={href({ drawer: 'new' })} preventScrollReset>
              <Plus className="h-4 w-4" aria-hidden="true" />
              New role
            </Link>
          )
        }
      />
      <div className={BODY}>
        <Outcome form={fetcher.data} />

        {!data.roles ? (
          <Refusal problem={data.problem} action="Administer roles" />
        ) : (
          <>
            <Form className="w-[280px] max-w-full" method="get" role="search">
              <Input type="search" name="q" defaultValue={q} placeholder="Name starts with" aria-label="Find roles by name" autoComplete="off" />
            </Form>
            <Section padded={false}>
              <DataTable label="Roles" columns={['Role', 'Allows', 'Members', '']} right={['Members']}>
                {data.roles.map((role) => (
                  <tr key={role.name} data-role={role.name}>
                    <td className={cn(TD, 'whitespace-nowrap')}>
                      <b className="mr-2 font-medium">{role.name}</b>
                      <Badge tone={role.builtin ? 'neutral' : 'declare'}>{role.builtin ? 'built-in' : 'custom'}</Badge>
                    </td>
                    <td className={TD}>
                      {role.description}
                      {open === role.name && (
                        <div className="mt-2 flex flex-wrap gap-1">
                          {held(role).map((op) => (
                            <Badge key={op}>{op}</Badge>
                          ))}
                        </div>
                      )}
                    </td>
                    <td className={NUM}>
                      {role.member_count ? (
                        <Link className={LINK} to={`${people}?role=${encodeURIComponent(role.name)}`} aria-label={`${role.member_count} members with ${role.name}`}>
                          {role.member_count}
                        </Link>
                      ) : (
                        <span className="text-[var(--muted)]">0</span>
                      )}
                    </td>
                    <td className={TD}>
                      <span className="flex justify-end gap-2">
                        <Link className={cn(CONTROL, 'h-7 px-2.5 text-[12px]')} to={href({ open: open === role.name ? null : role.name })} aria-expanded={open === role.name} preventScrollReset>
                          {open === role.name ? 'Hide' : count(role)}
                        </Link>
                        {!role.builtin && (
                          <>
                            <Link className={cn(CONTROL, 'h-7 px-2.5 text-[12px]')} to={href({ edit: role.name })} aria-label={`Edit ${role.name}`} preventScrollReset>
                              Edit
                            </Link>
                            <Link className={cn(CONTROL, 'h-7 px-2.5 text-[12px]')} to={href({ delete: role.name })} aria-label={`Delete ${role.name}`} preventScrollReset>
                              Delete
                            </Link>
                          </>
                        )}
                      </span>
                    </td>
                  </tr>
                ))}
                {!data.roles.length && (
                  <tr>
                    <td colSpan={4} className={cn(TD, 'text-[var(--muted)]')}>
                      {q ? `No role name starts with ${q}.` : 'No roles.'}
                    </td>
                  </tr>
                )}
              </DataTable>
            </Section>
            {(data.next || params.get('after')) && (
              <p className="m-0 flex gap-4">
                {params.get('after') && (
                  <Link className={LINK} to={href({ after: null })}>
                    First roles
                  </Link>
                )}
                {data.next && (
                  <Link className={LINK} to={href({ after: data.next })}>
                    Next 50 roles
                  </Link>
                )}
              </p>
            )}

            {params.get('drawer') === 'new' ? (
              <UrlDrawer
                title="New role"
                close={href({})}
                footer={
                  <>
                    {cancel}
                    <Button type="submit" variant="primary" form="new-role">
                      Create role
                    </Button>
                  </>
                }
              >
                <RoleForm id="new-role" fetcher={fetcher} onSubmit={closing} />
                {refused}
              </UrlDrawer>
            ) : editing ? (
              <UrlDrawer
                title={`Edit ${editing.name}`}
                close={href({})}
                footer={
                  <>
                    {cancel}
                    <Button type="submit" variant="primary" form="edit-role">
                      Save {editing.name}
                    </Button>
                  </>
                }
              >
                <RoleForm id="edit-role" role={editing} fetcher={fetcher} onSubmit={closing} />
                {refused}
              </UrlDrawer>
            ) : (
              deleting && (
                <UrlModal
                  title={`Delete ${deleting.name}?`}
                  close={href({})}
                  footer={
                    <>
                      {cancel}
                      <fetcher.Form method="post" onSubmit={closing}>
                        <input type="hidden" name="intent" value="deleteRole" />
                        <input type="hidden" name="role" value={deleting.name} />
                        <Button type="submit" variant="danger" disabled={deleting.member_count > 0}>
                          Delete role
                        </Button>
                      </fetcher.Form>
                    </>
                  }
                >
                  <p className="m-0 text-[13px]">
                    {deleting.member_count
                      ? `${deleting.member_count} ${deleting.member_count === 1 ? 'account holds' : 'accounts hold'} this role. Remove it from them first, then delete it.`
                      : 'No one holds this role. Deleting it cannot be undone.'}
                  </p>
                  {refused}
                </UrlModal>
              )
            )}
          </>
        )}
      </div>
    </>
  );
}
