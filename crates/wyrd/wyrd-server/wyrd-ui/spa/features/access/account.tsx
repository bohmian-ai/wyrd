/**
 * One person or Service account beside its directory: status, grants, keys and
 * suspension. Its access and key metadata are read only while it is selected,
 * together, and each change rereads only what it made stale.
 */
import { useState, type ReactNode } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { KeyRound, Plus, type LucideIcon } from 'lucide-react';
import { ChangeDialog, IssuedKey, ReadFailed } from '@spa/components/settings/controls';
import { Facts, InspectorHeading, InspectorNote, InspectorSection } from '@spa/components/settings/inspector';
import { Button, Field, Input, LINK, StatusBadge, cn } from '@spa/components/ui/core';
import type { AccessGrant, CredentialMetadata, PrincipalKindTag, PrincipalStatus, PrincipalSummary, ScopedRoleAssignment } from '@spa/generated/contracts';
import { accountLabel, runtimeFamily, scopeLabel, SIGN_IN_LABEL, sourceLabel } from '@spa/lib/access';
import { formatAccountTimestamp, holdsPermission, keyState } from '@spa/lib/account';
import { deleteRoleBinding, deleteUserCredential, postRoleBinding, postServiceCredential, postSuspendPrincipal } from '@spa/lib/http';
import { currentData } from '@spa/lib/query';
import {
  invalidateAccess,
  invalidateAuthority,
  invalidateViewerCredentials,
  principalAccessQueryOptions,
  principalKeysQueryOptions,
  profileQueryOptions,
  type AccessRead,
} from '@spa/lib/queries';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { GrantFields, useGrantChoice } from './grant';

/** What the viewer may do here. Rust decides again on every request. */
export function useAccessRights() {
  const { tenant, principal_id: viewer } = useTenantSession();
  const profile = useQuery(profileQueryOptions(tenant, viewer));
  const held = currentData(profile)?.permissions ?? [];
  return {
    profile,
    /** Assign roles, define them and invite people. */
    administers: holdsPermission(held, 'wildcard:wildcard'),
    /** Create Service accounts, manage keys and suspend accounts. */
    managesAccounts: holdsPermission(held, 'service_accounts:write'),
  };
}

/** Rereads what a change to one account made stale; a change to the viewer's own account reaches everything they have read. */
function useAccountChanged(principalId: string) {
  const { tenant, principal_id: viewer } = useTenantSession();
  const queryClient = useQueryClient();
  return (reads: readonly AccessRead[]) =>
    void (principalId === viewer ? invalidateAuthority(queryClient, tenant, viewer) : invalidateAccess(queryClient, tenant, viewer, reads));
}

export function AccountStatus({ status }: { status: PrincipalStatus }) {
  return <StatusBadge tone={status === 'active' ? 'ok' : 'neutral'}>{status === 'active' ? 'Active' : 'Suspended'}</StatusBadge>;
}

/** The first role an account holds, and how many others. */
export function RoleSummary({ roles }: { roles: readonly ScopedRoleAssignment[] }) {
  const names = [...new Set(roles.map(({ role }) => role))];
  if (!names.length) return <span className="text-[var(--muted)]">None</span>;
  return (
    <>
      {names[0]}
      {names.length > 1 && (
        <span title={names.slice(1).join(', ')} className="ml-1.5 rounded-sm bg-[var(--surface-2)] px-1.5 py-0.5 text-[12px]">
          +{names.length - 1}
        </span>
      )}
    </>
  );
}

function AddRoleDialog({ id, kind, name, onDone, onClose }: { id: string; kind: PrincipalKindTag; name: string; onDone: () => void; onClose: () => void }) {
  const { tenant } = useTenantSession();
  const choice = useGrantChoice();
  const add = useMutation({
    mutationFn: async () => {
      if (choice.assignment) await postRoleBinding(tenant, { subject: { principal: { id, kind } }, ...choice.assignment });
    },
    onSuccess: onDone,
  });
  return (
    <ChangeDialog
      title={`Add role to ${name}`}
      action="Add role"
      className="w-[560px]"
      ready={choice.assignment !== null}
      pending={add.isPending}
      error={add.error}
      onSubmit={() => add.mutate()}
      onClose={onClose}
    >
      <GrantFields choice={choice} />
    </ChangeDialog>
  );
}

function RemoveRoleDialog({ grant, name, onDone, onClose }: { grant: AccessGrant; name: string; onDone: () => void; onClose: () => void }) {
  const { tenant } = useTenantSession();
  const remove = useMutation({ mutationFn: () => deleteRoleBinding(tenant, grant.binding_id), onSuccess: onDone });
  return (
    <ChangeDialog title={`Remove ${grant.role}?`} action="Remove role" danger pending={remove.isPending} error={remove.error} onSubmit={() => remove.mutate()} onClose={onClose}>
      <p className="m-0">
        {name} will lose this direct assignment for {scopeLabel(grant.scope)}. Other assignments stay in place.
      </p>
    </ChangeDialog>
  );
}

function RevokeKeyDialog({ id, credential, onDone, onClose }: { id: string; credential: CredentialMetadata; onDone: () => void; onClose: () => void }) {
  const { tenant } = useTenantSession();
  const revoke = useMutation({ mutationFn: () => deleteUserCredential(tenant, id, credential.id), onSuccess: onDone });
  return (
    <ChangeDialog title={`Revoke ${credential.prefix}…?`} action="Revoke key" danger pending={revoke.isPending} error={revoke.error} onSubmit={() => revoke.mutate()} onClose={onClose}>
      <p className="m-0">Anything still using this key stops working. A revoked key cannot be restored.</p>
    </ChangeDialog>
  );
}

function SuspendDialog({ id, kind, name, onDone, onClose }: { id: string; kind: PrincipalKindTag; name: string; onDone: () => void; onClose: () => void }) {
  const { tenant } = useTenantSession();
  const suspend = useMutation({
    mutationFn: (form: FormData) => postSuspendPrincipal(tenant, id, { principal_kind: kind, reason: String(form.get('reason')).trim() }),
    onSuccess: onDone,
  });
  return (
    <ChangeDialog title={`Suspend ${name}?`} action="Suspend" danger pending={suspend.isPending} error={suspend.error} onSubmit={(form) => suspend.mutate(form)} onClose={onClose}>
      <p className="m-0">
        This ends its sessions and key access and cancels its unfinished Verifier executions. Its roles are kept. A suspended account cannot be resumed here.
      </p>
      <Field label="Reason" hint="Recorded in the audit log. Do not include credentials.">
        <Input name="reason" required maxLength={1024} pattern=".*\S.*" autoComplete="off" />
      </Field>
    </ChangeDialog>
  );
}

const ITEM = 'flex items-center justify-between gap-3 border-b border-[var(--border)] px-4 py-3 text-[13px]';

function Empty({ children }: { children: ReactNode }) {
  return <p className="m-0 border-b border-[var(--border)] px-4 py-3 text-[13px] text-[var(--muted)]">{children}</p>;
}

/** Moves between the server's pages of 50. */
function Pages({ noun, paged, next, onPage }: { noun: string; paged: boolean; next: string | null | undefined; onPage: (after: string | null) => void }) {
  if (!paged && !next) return null;
  return (
    <div className={cn(ITEM, 'justify-start')}>
      {paged && (
        <button type="button" className={LINK} onClick={() => onPage(null)}>
          First {noun}
        </button>
      )}
      {next && (
        <button type="button" className={LINK} onClick={() => onPage(next)}>
          More {noun}
        </button>
      )}
    </div>
  );
}

type Dialog = 'add' | 'suspend' | { remove: AccessGrant } | { revoke: CredentialMetadata } | null;

/** The caller keys it by `id`, so nothing about one account, a new key least of all, carries over to the next. */
export function AccountInspector({ id, account, icon, onClose }: { id: string; account: PrincipalSummary | undefined; icon?: LucideIcon; onClose: () => void }) {
  const { tenant, principal_id: viewer } = useTenantSession();
  const queryClient = useQueryClient();
  const { administers, managesAccounts } = useAccessRights();
  const [grantsAfter, setGrantsAfter] = useState<string | null>(null);
  const [keysAfter, setKeysAfter] = useState<string | null>(null);
  const [dialog, setDialog] = useState<Dialog>(null);
  const read = useQuery(principalAccessQueryOptions(tenant, viewer, id, grantsAfter));
  const keysRead = useQuery(principalKeysQueryOptions(tenant, viewer, id, keysAfter));
  const changed = useAccountChanged(id);

  const access = currentData(read);
  const keys = currentData(keysRead);
  const name = account ? accountLabel(account) : 'Account';
  const service = (access?.kind ?? account?.kind) === 'service';
  const status = access?.status ?? account?.status;
  const family = runtimeFamily(access?.workload_restriction ?? account?.workload_restriction);

  const keysChanged = () => {
    setKeysAfter(null);
    void invalidateAccess(queryClient, tenant, viewer, ['keys']);
    if (id === viewer) void invalidateViewerCredentials(queryClient, tenant, viewer);
  };
  const issue = useMutation({ gcTime: 0, mutationFn: () => postServiceCredential(tenant, id), onSuccess: keysChanged });
  const close = () => setDialog(null);
  const done = (reads: readonly AccessRead[]) => () => {
    setGrantsAfter(null);
    changed(reads);
    close();
  };

  return (
    <>
      <InspectorHeading title={name} icon={icon} onClose={onClose}>
        {status ? <AccountStatus status={status} /> : <span />}
        {service ? 'Service account' : account?.authentication && SIGN_IN_LABEL[account.authentication]}
      </InspectorHeading>
      {account?.email && account.email !== name && <Facts items={[['Email', account.email]]} />}
      {service && access && (
        <InspectorSection title="Runtime restriction">
          <div className={cn(ITEM, 'block')}>
            <b className="font-semibold">{family ? `Service / ${family}` : 'Unrestricted'}</b>
            <p className="m-0 mt-1 text-[var(--muted)]">{family ? 'Every release · Grants no permissions' : 'Any Service · Grants no permissions'}</p>
          </div>
        </InspectorSection>
      )}

      <InspectorSection
        title="Roles"
        action={
          access &&
          administers && (
            <Button type="button" size="xs" onClick={() => setDialog('add')}>
              <Plus size={14} aria-hidden="true" />
              Add role
            </Button>
          )
        }
      >
        {read.error ? (
          <div className="p-4">
            <ReadFailed read={read} title="This account’s access could not be read" />
          </div>
        ) : !access ? (
          <Empty>Reading…</Empty>
        ) : (
          <>
            {access.grants.length === 0 && <Empty>No roles assigned.</Empty>}
            {access.grants.map((grant) => (
              <div key={grant.binding_id} className={ITEM}>
                <div className="min-w-0 [overflow-wrap:anywhere]">
                  <b className="font-semibold">{grant.role}</b>
                  <p className="m-0 mt-1 text-[var(--muted)]">{scopeLabel(grant.scope)}</p>
                  <p className="m-0 mt-0.5 text-[var(--muted)]">{sourceLabel(grant.source)}</p>
                </div>
                {administers && grant.source.kind === 'direct' && (
                  <button type="button" className={cn(LINK, 'shrink-0 text-[13px]')} aria-label={`Remove ${grant.role} at ${scopeLabel(grant.scope)}`} onClick={() => setDialog({ remove: grant })}>
                    Remove
                  </button>
                )}
              </div>
            ))}
            <Pages noun="roles" paged={grantsAfter !== null} next={access.next_cursor} onPage={setGrantsAfter} />
          </>
        )}
      </InspectorSection>

      {/* A refused key read leaves the section out: this viewer manages access without seeing keys. */}
      {!(keysRead.error && 'status' in keysRead.error && keysRead.error.status === 403) && (
        <InspectorSection
          title="API keys"
          action={
            service &&
            managesAccounts &&
            access?.status === 'active' && (
              <Button type="button" size="xs" disabled={issue.isPending} onClick={() => issue.mutate()}>
                <Plus size={14} aria-hidden="true" />
                {issue.isPending ? 'Issuing…' : 'Issue key'}
              </Button>
            )
          }
        >
          {issue.data && (
            <div className="border-b border-[var(--border)] p-4">
              <IssuedKey credential={issue.data.credential} onDismiss={issue.reset} />
            </div>
          )}
          {issue.error && (
            <div className="p-4">
              <ReadFailed read={{ error: issue.error, refetch: () => issue.mutate() }} title="No key was issued" />
            </div>
          )}
          {keysRead.error ? (
            <div className="p-4">
              <ReadFailed read={keysRead} title="Keys could not be read" />
            </div>
          ) : !keys ? (
            <Empty>Reading…</Empty>
          ) : (
            <>
              {keys.credentials.length === 0 && <Empty>No API keys.</Empty>}
              {keys.credentials.map((credential) => {
                const state = keyState(credential);
                return (
                  <div key={credential.id} className={ITEM}>
                    <div className="min-w-0">
                      <span className="font-mono">{credential.prefix}…</span>
                      {state !== 'active' && <span className="ml-2 text-[var(--muted)]">{state === 'revoked' ? 'Revoked' : 'Expired'}</span>}
                      <p className="m-0 mt-1 text-[var(--muted)]">
                        Created {formatAccountTimestamp(credential.created_at)} · {credential.last_used_at ? `Used ${formatAccountTimestamp(credential.last_used_at)}` : 'Never used'}
                      </p>
                    </div>
                    {managesAccounts && state !== 'revoked' && (
                      <button type="button" className={cn(LINK, 'shrink-0 text-[13px]')} aria-label={`Revoke key ${credential.prefix}`} onClick={() => setDialog({ revoke: credential })}>
                        Revoke
                      </button>
                    )}
                  </div>
                );
              })}
              <Pages noun="keys" paged={keysAfter !== null} next={keys.next_cursor} onPage={setKeysAfter} />
            </>
          )}
          {service && status === 'active' && <InspectorNote icon={KeyRound}>To rotate a key, deploy its replacement and verify it works before revoking the old key.</InspectorNote>}
        </InspectorSection>
      )}

      {access && (
        <InspectorSection
          title="Account access"
          action={
            managesAccounts &&
            access.status === 'active' && (
              <Button type="button" size="xs" variant="danger" onClick={() => setDialog('suspend')}>
                Suspend
              </Button>
            )
          }
        >
          {access.status !== 'active' && <Empty>{service ? 'Its keys are refused and no key can be issued.' : 'This person cannot sign in or use their keys.'} Its roles are kept.</Empty>}
        </InspectorSection>
      )}

      {access && dialog === 'add' && <AddRoleDialog id={id} kind={access.kind} name={name} onDone={done(['accounts', 'grants', 'roles'])} onClose={close} />}
      {access && dialog === 'suspend' && <SuspendDialog id={id} kind={access.kind} name={name} onDone={done(['accounts', 'grants', 'counts'])} onClose={close} />}
      {dialog && typeof dialog === 'object' && 'remove' in dialog && (
        <RemoveRoleDialog grant={dialog.remove} name={name} onDone={done(['accounts', 'grants', 'roles'])} onClose={close} />
      )}
      {dialog && typeof dialog === 'object' && 'revoke' in dialog && (
        <RevokeKeyDialog
          id={id}
          credential={dialog.revoke}
          onDone={() => {
            keysChanged();
            close();
          }}
          onClose={close}
        />
      )}
    </>
  );
}
