/**
 * Settings › Roles (`/t/$tenantKey/settings/roles`), matching
 * `design/new_style/roles`. One page of roles by name prefix; opening, editing
 * and deleting a listed role read nothing more than the permission catalog,
 * once. Built-in roles are read-only.
 */
import { Fragment, useState, type FormEvent } from 'react';
import { Link, useNavigate, useSearch } from '@tanstack/react-router';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { ChevronDown, ChevronRight, Plus, TriangleAlert, X } from 'lucide-react';
import { SearchInput } from '@spa/components/library';
import { ChangeDialog, ReadFailed, Refused } from '@spa/components/settings/controls';
import { PageBand } from '@spa/components/settings/inspector';
import {
  Button,
  EmptyState,
  Field,
  Input,
  LINK,
  Modal,
  Table,
  TableCell,
  TableHead,
  TableHeaderCell,
  TableRow,
  cn,
} from '@spa/components/ui/core';
import { useAccessRights } from '@spa/features/access/account';
import type { PermissionCatalogEntry, RoleView } from '@spa/generated/contracts';
import { operationCount, operationName, permissionGroups } from '@spa/lib/access';
import { deleteRole, putRole } from '@spa/lib/http';
import { useSearchText } from '@spa/lib/investigation';
import { SpaHttpError, shownProblem } from '@spa/lib/problems';
import { currentData } from '@spa/lib/query';
import { invalidateAccess, invalidateAuthority, permissionCatalogQueryOptions, rolesQueryOptions } from '@spa/lib/queries';
import { useTenantSession } from './TenantLayout';

type Search = { q?: string; after?: string; open?: string };

const accounts = (count: number) => `${count} ${count === 1 ? 'account' : 'accounts'}`;

/** Whether a new role was refused because someone else has its name. */
const nameTaken = (error: Error) => error instanceof SpaHttpError && error.status === 409;

/** Creates a custom role, or replaces the operations and description of `role`. */
function RoleEditor({ role, onClose }: { role?: RoleView; onClose: () => void }) {
  const { tenant, principal_id: viewer } = useTenantSession();
  const queryClient = useQueryClient();
  const catalog = useQuery(permissionCatalogQueryOptions(tenant, viewer));
  const [name, setName] = useState('');
  const [taken, setTaken] = useState<string | null>(null);
  const [description, setDescription] = useState(role?.description ?? '');
  const [chosen, setChosen] = useState<ReadonlySet<string>>(() => new Set(role?.operations.map(operationName)));
  const [find, setFind] = useState('');
  const [selectedOnly, setSelectedOnly] = useState(false);

  const permissions = currentData(catalog)?.permissions ?? [];
  const selected = permissions.filter((entry) => chosen.has(operationName(entry)));
  const needle = find.trim().toLowerCase();
  const groups = permissionGroups(permissions).map((group) => ({
    ...group,
    shown: group.permissions.filter(
      (entry) =>
        (!selectedOnly || chosen.has(operationName(entry))) && `${group.name} ${operationName(entry)} ${entry.label} ${entry.description}`.toLowerCase().includes(needle),
    ),
  }));

  function toggle(entry: PermissionCatalogEntry) {
    const next = new Set(chosen);
    if (!next.delete(operationName(entry))) next.add(operationName(entry));
    setChosen(next);
  }

  const save = useMutation({
    mutationFn: async () => {
      const body = { description: description.trim() || null, operations: selected.map(({ resource, action }) => ({ resource, action })) };
      await putRole(tenant, role?.name ?? name, body, !role);
    },
    onError: (error) => {
      if (nameTaken(error)) setTaken(name);
    },
    onSuccess: () => {
      // Anyone may hold an edited role, the viewer included; a new one is held by no one.
      void (role ? invalidateAuthority(queryClient, tenant, viewer) : invalidateAccess(queryClient, tenant, viewer, ['roles', 'counts']));
      onClose();
    },
  });

  function submit(event: FormEvent) {
    event.preventDefault();
    if (selected.length && !save.isPending) save.mutate();
  }

  return (
    <Modal open onOpenChange={(open) => !open && !save.isPending && onClose()} title={role ? `Edit ${role.name}` : 'New role'} className="w-[1000px]">
      <form onSubmit={submit} className="grid gap-4 text-[14px]">
        {save.error && !nameTaken(save.error) && <Refused problem={shownProblem(save.error)} />}
        {role && role.member_count > 0 && (
          <p className="m-0 flex items-center gap-2 rounded-md bg-[var(--warn-soft)] px-3 py-2 text-[var(--warn-text)]">
            <TriangleAlert size={15} aria-hidden="true" />
            Changes will affect {accounts(role.member_count)}.
          </p>
        )}
        <div className={cn('grid items-start gap-4', !role && 'md:grid-cols-[300px_minmax(0,1fr)]')}>
          {!role && (
            <Field label="Name" hint="Lowercase letters, digits and underscores." error={taken !== null && taken === name ? `A role named ${taken} already exists.` : undefined}>
              <Input required maxLength={64} pattern="[a-z0-9_]+" autoComplete="off" value={name} onChange={(event) => setName(event.currentTarget.value)} />
            </Field>
          )}
          <Field label="Description">
            <Input maxLength={200} autoComplete="off" value={description} onChange={(event) => setDescription(event.currentTarget.value)} />
          </Field>
        </div>
        <div className="flex flex-wrap items-center gap-2">
          <SearchInput label="Search permissions" value={find} onChange={setFind} className="max-w-[265px]" />
          <Button type="button" aria-pressed={selectedOnly} onClick={() => setSelectedOnly(!selectedOnly)} className={cn(selectedOnly && 'bg-[var(--selected)]')}>
            Selected only
          </Button>
          <b className="ml-auto text-[13px] font-semibold">{selected.length} selected</b>
        </div>
        {catalog.error ? (
          <ReadFailed read={catalog} title="Permissions could not be read" />
        ) : (
          <div className="grid border border-[var(--border)] md:grid-cols-[minmax(0,1fr)_240px]">
            <div className="max-h-[42vh] overflow-y-auto">
              {!catalog.data && <EmptyState title="Reading permissions…" />}
              {catalog.data && !groups.some(({ shown }) => shown.length) && <EmptyState title="No matching permissions" />}
              {groups.map(
                ({ name: group, permissions: all, shown }) =>
                  shown.length > 0 && (
                    <fieldset key={group} className="m-0 min-w-0 border-0 p-0">
                      <legend className="sr-only">{group}</legend>
                      <div className="flex justify-between border-b border-[var(--border)] bg-[var(--surface-2)] px-4 py-2 text-[13px]">
                        <b className="font-semibold">{group}</b>
                        <span className="text-[var(--muted)]">
                          {all.filter((entry) => chosen.has(operationName(entry))).length} of {all.length} selected
                        </span>
                      </div>
                      {shown.map((entry) => {
                        const operation = operationName(entry);
                        return (
                          <label key={operation} className="flex cursor-pointer items-start gap-3 border-b border-[var(--border)] px-4 py-2.5 hover:bg-[var(--surface-hover)]">
                            <input type="checkbox" checked={chosen.has(operation)} onChange={() => toggle(entry)} className="mt-1 h-3.5 w-3.5 shrink-0 accent-[var(--declare)]" />
                            <span className="min-w-0 flex-1">
                              <b className={cn('font-medium', chosen.has(operation) && 'text-[var(--declare)]')}>{entry.label}</b>
                              <span className="block text-[13px] text-[var(--muted)]">{entry.description}</span>
                            </span>
                            <code className="mt-0.5 shrink-0 font-mono text-[12px] max-sm:hidden">{operation}</code>
                          </label>
                        );
                      })}
                    </fieldset>
                  ),
              )}
            </div>
            <section aria-label="Selected permissions" className="max-h-[42vh] overflow-y-auto border-[var(--border)] bg-[var(--surface-2)] p-4 max-md:hidden md:border-l">
              <h3 className="m-0 text-[13px] font-semibold">Selected permissions</h3>
              <ul className="m-0 list-none p-0">
                {selected.map((entry) => (
                  <li key={operationName(entry)} className="flex items-center justify-between gap-2 border-b border-[var(--border)] py-2.5 text-[13px]">
                    <span className="min-w-0">
                      {entry.label}
                      <code className="block font-mono text-[12px] text-[var(--muted)]">{operationName(entry)}</code>
                    </span>
                    <button type="button" aria-label={`Remove ${operationName(entry)}`} onClick={() => toggle(entry)} className={cn(LINK, 'shrink-0 text-[var(--muted)]')}>
                      <X size={14} aria-hidden="true" />
                    </button>
                  </li>
                ))}
              </ul>
            </section>
          </div>
        )}
        <div className="flex flex-wrap items-center justify-end gap-2">
          <span className="mr-auto text-[13px] text-[var(--muted)]">Choose the scope when assigning this role.</span>
          <Button type="button" disabled={save.isPending} onClick={onClose}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" disabled={!selected.length || save.isPending}>
            {save.isPending ? 'Saving…' : role ? 'Save changes' : 'Create role'}
          </Button>
        </div>
      </form>
    </Modal>
  );
}

function DeleteDialog({ role, onClose }: { role: RoleView; onClose: () => void }) {
  const { tenant, principal_id: viewer } = useTenantSession();
  const queryClient = useQueryClient();
  const remove = useMutation({
    mutationFn: () => deleteRole(tenant, role.name),
    onSuccess: () => {
      void invalidateAccess(queryClient, tenant, viewer, ['roles', 'counts']);
      onClose();
    },
  });
  const held = role.member_count > 0;
  return (
    <ChangeDialog
      title={`Delete ${role.name}?`}
      action="Delete role"
      danger
      ready={!held}
      pending={remove.isPending}
      error={remove.error}
      onSubmit={() => remove.mutate()}
      onClose={onClose}
    >
      <p className="m-0">
        {held
          ? `${accounts(role.member_count)} ${role.member_count === 1 ? 'holds' : 'hold'} this role. Remove it from them before deleting it.`
          : 'No one holds this role. Deleting it cannot be undone.'}
      </p>
    </ChangeDialog>
  );
}

export default function RolesPage() {
  const { tenant, principal_id: viewer } = useTenantSession();
  const navigate = useNavigate();
  const search = useSearch({ strict: false }) as Search;
  const [dialog, setDialog] = useState<'new' | { edit: RoleView } | { remove: RoleView } | null>(null);
  const { profile, administers } = useAccessRights();
  const page = useQuery(rolesQueryOptions(tenant, viewer, { q: search.q, after: search.after }));
  const listed = currentData(page);
  const settings = `/t/${encodeURIComponent(tenant)}/settings`;

  const go = (next: Search) => void navigate({ to: `${settings}/roles`, search: next as never, replace: true, resetScroll: false });
  const [find, setFind] = useSearchText(search.q, (q) => go({ q }));
  const close = () => setDialog(null);

  return (
    <div className="flex min-h-full flex-col">
      <PageBand title="Roles" detail="">
        {listed && administers && (
          <Button type="button" variant="primary" onClick={() => setDialog('new')}>
            <Plus size={14} aria-hidden="true" />
            New role
          </Button>
        )}
      </PageBand>
      <div className="flex flex-wrap items-center justify-between gap-2 border-b border-[var(--border)] px-[19px] py-3">
        <SearchInput label="Find roles by name" placeholder="Name starts with…" value={find} onChange={setFind} className="max-w-[265px]" />
        <span className="text-[13px] text-[var(--muted)]">Set scope when assigning a role.</span>
      </div>
      {profile.error && (
        <div className="p-4">
          <ReadFailed read={profile} title="Your permissions could not be read, so roles cannot be changed" />
        </div>
      )}
      {page.error ? (
        <div className="p-4">
          <ReadFailed read={page} title="Roles could not be read" />
        </div>
      ) : !listed ? (
        <EmptyState title="Reading roles…" />
      ) : listed.roles.length === 0 ? (
        <EmptyState title={search.q ? `No role starts with ${search.q}` : 'No roles'} />
      ) : (
        <Table aria-label="Roles" className="min-w-[860px]">
          <TableHead>
            <tr>
              {['Role', 'Type', 'Description', 'Permissions'].map((column) => (
                <TableHeaderCell key={column}>{column}</TableHeaderCell>
              ))}
              <TableHeaderCell className="text-right">Members</TableHeaderCell>
              <TableHeaderCell>
                <span className="sr-only">Actions</span>
              </TableHeaderCell>
            </tr>
          </TableHead>
          <tbody>
            {listed.roles.map((role) => {
              const open = role.name === search.open;
              const Chevron = open ? ChevronDown : ChevronRight;
              return (
                <Fragment key={role.id}>
                  <TableRow selected={open} className="h-[54px]">
                    <TableCell>
                      <button
                        type="button"
                        aria-expanded={open}
                        onClick={() => go({ ...search, open: open ? undefined : role.name })}
                        className={cn(LINK, 'inline-flex items-center gap-2.5 font-mono text-[13px] font-normal text-[var(--text)]')}
                      >
                        <Chevron size={14} aria-hidden="true" className="shrink-0" />
                        {role.name}
                      </button>
                    </TableCell>
                    <TableCell className={cn('whitespace-nowrap', !role.builtin && 'text-[var(--declare)]')}>{role.builtin ? 'Built-in' : 'Custom'}</TableCell>
                    <TableCell>{role.description}</TableCell>
                    <TableCell className="whitespace-nowrap">{operationCount(role)}</TableCell>
                    <TableCell className="text-right">
                      {role.member_count > 0 ? (
                        <Link to={`${settings}/people`} search={{ role: role.name } as never} aria-label={`${role.member_count} with ${role.name}`} className={cn(LINK, 'underline')}>
                          {role.member_count}
                        </Link>
                      ) : (
                        0
                      )}
                    </TableCell>
                    <TableCell>
                      {!role.builtin && administers && (
                        <span className="flex items-center justify-end gap-3">
                          <Button type="button" size="xs" aria-label={`Edit ${role.name}`} onClick={() => setDialog({ edit: role })}>
                            Edit
                          </Button>
                          <button type="button" aria-label={`Delete ${role.name}`} onClick={() => setDialog({ remove: role })} className={cn(LINK, 'text-[13px] text-[var(--danger-text)]')}>
                            Delete
                          </button>
                        </span>
                      )}
                    </TableCell>
                  </TableRow>
                  {open && (
                    <tr className="border-b border-[var(--border)] bg-[var(--surface-2)]">
                      <TableCell colSpan={6}>
                        <span className="flex flex-wrap gap-2 py-1.5">
                          {role.operations.map(operationName).map((operation) => (
                            <code key={operation} className="rounded-sm border border-[var(--border)] bg-[var(--bg)] px-2 py-0.5 font-mono text-[12px]">
                              {operation}
                            </code>
                          ))}
                        </span>
                      </TableCell>
                    </tr>
                  )}
                </Fragment>
              );
            })}
          </tbody>
        </Table>
      )}
      {(search.after || listed?.next_cursor) && (
        <nav aria-label="Pages" className="flex gap-4 px-4 py-3">
          {search.after && (
            <Link to={`${settings}/roles`} search={{ q: search.q } as never} className={LINK}>
              First page
            </Link>
          )}
          {listed?.next_cursor && (
            <Link to={`${settings}/roles`} search={{ q: search.q, after: listed.next_cursor } as never} className={LINK}>
              More roles
            </Link>
          )}
        </nav>
      )}
      {dialog === 'new' && <RoleEditor onClose={close} />}
      {dialog && typeof dialog === 'object' && 'edit' in dialog && <RoleEditor role={dialog.edit} onClose={close} />}
      {dialog && typeof dialog === 'object' && 'remove' in dialog && <DeleteDialog role={dialog.remove} onClose={close} />}
    </div>
  );
}
