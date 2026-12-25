/**
 * Choosing one role and the scope it applies at, shared by invitations, role
 * assignment and Service account creation. The preview is worked out from the
 * loaded role and catalog, so changing the choice sends nothing, and a choice
 * that would grant nothing cannot be submitted.
 */
import { useState } from 'react';
import { useInfiniteQuery, useQuery } from '@tanstack/react-query';
import { CircleCheck, CircleX } from 'lucide-react';
import { NextPageButton, SearchInput } from '@spa/components/library';
import { ReadFailed } from '@spa/components/settings/controls';
import { Field, Input, SelectMenu } from '@spa/components/ui/core';
import type { RoleView } from '@spa/generated/contracts';
import {
  assignmentOf,
  blankScope,
  CARD_KINDS,
  previewGrant,
  SCOPE_TYPES,
  scopeFields,
  type GrantPreview,
  type PreviewedOperation,
} from '@spa/lib/access';
import { useSettled } from '@spa/lib/investigation';
import { currentData } from '@spa/lib/query';
import { permissionCatalogQueryOptions, roleChoicesQueryOptions } from '@spa/lib/queries';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';

const KIND_OPTIONS = CARD_KINDS.map((kind) => ({ value: kind, label: kind }));
const CHOICE = 'w-full justify-between';

/** One role-and-scope choice; `assignment` is `null` until it is complete and grants something. */
export function useGrantChoice() {
  const { tenant, principal_id: viewer } = useTenantSession();
  const [role, setRole] = useState<RoleView>();
  const [scope, setScope] = useState(() => blankScope('all'));
  const catalog = useQuery(permissionCatalogQueryOptions(tenant, viewer));
  const permissions = currentData(catalog)?.permissions;
  const preview = role && permissions ? previewGrant(role, scope, permissions) : null;
  return { role, setRole, scope, setScope, catalog, preview, assignment: assignmentOf(role, scope, preview) };
}

/** The roles read so far whose names start with `q`, and the button for the next page of them. */
export function useRoleChoices(q?: string) {
  const { tenant, principal_id: viewer } = useTenantSession();
  const read = useInfiniteQuery(roleChoicesQueryOptions(tenant, viewer, q));
  // A next page that fails leaves the earlier ones standing, and its button retries.
  const failed = read.isError && !read.isFetchNextPageError;
  return {
    read,
    failed,
    roles: failed ? [] : (read.data?.pages.flatMap((page) => page.roles) ?? []),
    more: (
      <div className="p-1 empty:hidden">
        <NextPageButton query={read}>More roles</NextPageButton>
      </div>
    ),
  };
}

export function GrantFields({ choice }: { choice: ReturnType<typeof useGrantChoice> }) {
  const { role, setRole, scope, setScope, catalog, preview } = choice;
  const [find, setFind] = useState('');
  const q = useSettled(find.trim());
  const { read: listed, failed, roles, more } = useRoleChoices(q || undefined);
  const pick = (name: string) => setRole(roles.find((one) => one.name === name) ?? role);
  const edit = (key: string, text: string) => setScope({ ...scope, text: { ...scope.text, [key]: text } });

  return (
    <div className="grid gap-4">
      <div className="grid gap-1.5">
        <span className="text-[13px] font-medium">Role</span>
        {failed ? (
          <ReadFailed read={listed} title="Roles could not be read" />
        ) : (
          <>
            {(q || find || listed.hasNextPage) && <SearchInput label="Find a role" placeholder="Name starts with…" value={find} onChange={setFind} />}
            <SelectMenu
              ariaLabel="Role"
              triggerClassName={CHOICE}
              placeholder={role?.name ?? (listed.data ? (roles.length ? 'Choose a role' : 'No role starts with that') : 'Reading roles…')}
              options={roles.map(({ name }) => ({ value: name, label: name }))}
              value={role?.name ?? ''}
              onChange={pick}
              more={more}
            />
          </>
        )}
        {role?.description && <p className="m-0 text-[13px] text-[var(--muted)]">{role.description}</p>}
      </div>
      <div className="grid gap-1.5">
        <span className="text-[13px] font-medium">Applies to</span>
        <SelectMenu ariaLabel="Applies to" triggerClassName={CHOICE} options={SCOPE_TYPES} value={scope.type} onChange={(type) => setScope(blankScope(type, scope.kind))} />
      </div>
      {(scope.type === 'card_family' || scope.type === 'card_version') && (
        <div className="grid gap-1.5">
          <span className="text-[13px] font-medium">Card kind</span>
          <SelectMenu ariaLabel="Card kind" triggerClassName={CHOICE} options={KIND_OPTIONS} value={scope.kind} onChange={(kind) => setScope({ ...scope, kind })} />
        </div>
      )}
      {scopeFields(scope.type).map(({ key, label, hint, choices }) =>
        choices ? (
          <div key={key} className="grid gap-1.5">
            <span className="text-[13px] font-medium">{label}</span>
            <SelectMenu
              ariaLabel={label}
              triggerClassName={CHOICE}
              options={choices.map((value) => ({ value, label: value }))}
              value={scope.text[key] ?? ''}
              onChange={(value) => edit(key, value)}
            />
          </div>
        ) : (
          <Field key={`${scope.type}:${key}`} label={label} hint={hint}>
            <Input required autoComplete="off" value={scope.text[key] ?? ''} onChange={(event) => edit(key, event.currentTarget.value)} />
          </Field>
        ),
      )}
      {catalog.error && <ReadFailed read={catalog} title="Permissions could not be read, so this role cannot be assigned" />}
      {preview && <Preview preview={preview} />}
    </div>
  );
}

function Operations({ title, operations }: { title: string; operations: readonly PreviewedOperation[] }) {
  return (
    <section aria-label={title}>
      <h3 className="m-0 mb-2 text-[13px] font-semibold">
        {title} · {operations.length}
      </h3>
      <ul className="m-0 grid list-none gap-2 p-0 text-[13px]">
        {operations.map(({ name, label, reason }) => (
          <li key={name} className="flex items-start gap-2">
            {reason ? (
              <CircleX size={15} aria-hidden="true" className="mt-0.5 shrink-0 text-[var(--muted)]" />
            ) : (
              <CircleCheck size={15} aria-hidden="true" className="mt-0.5 shrink-0 text-[var(--ok-text)]" />
            )}
            <span className="min-w-0 flex-1">
              {label}
              {reason && <span className="block text-[var(--muted)]">{reason}</span>}
            </span>
            <code className="shrink-0 font-mono text-[12px]">{name}</code>
          </li>
        ))}
      </ul>
    </section>
  );
}

/** Which of the role's operations this assignment grants, and why it leaves the others out. */
function Preview({ preview: { granted, excluded } }: { preview: GrantPreview }) {
  return (
    <div aria-live="polite" className="grid max-h-[260px] gap-4 overflow-y-auto rounded-md bg-[var(--surface-2)] p-3">
      <Operations title="Granted by this assignment" operations={granted} />
      {granted.length === 0 && <p className="m-0 text-[13px] text-[var(--warn-text)]">No permissions apply here. Choose a different role or scope.</p>}
      {excluded.length > 0 && <Operations title="Excluded at this scope" operations={excluded} />}
      <p className="m-0 text-[13px] text-[var(--muted)]">Other assignments and key restrictions can affect access.</p>
    </div>
  );
}
