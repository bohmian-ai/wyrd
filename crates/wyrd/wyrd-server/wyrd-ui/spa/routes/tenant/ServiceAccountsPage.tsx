/**
 * Settings › Service accounts (`/t/$tenantKey/settings/service-accounts`),
 * matching `design/new_style/service-accounts`. The directory is one read that
 * carries its own counts. Creating an account commits it, its optional role and
 * its first key together, then rereads the directory once.
 */
import { useState, type FormEvent } from 'react';
import { Link, useNavigate, useSearch } from '@tanstack/react-router';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { KeyRound, Plus, Server } from 'lucide-react';
import { IssuedKey, ReadFailed, Refused } from '@spa/components/settings/controls';
import { InspectorLayout, PageBand } from '@spa/components/settings/inspector';
import {
  Button,
  Checkbox,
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
import { AccountInspector, AccountStatus, RoleSummary, useAccessRights } from '@spa/features/access/account';
import { GrantFields, useGrantChoice } from '@spa/features/access/grant';
import { accountLabel, runtimeFamily } from '@spa/lib/access';
import { postServiceAccount } from '@spa/lib/http';
import { shownProblem } from '@spa/lib/problems';
import { currentData } from '@spa/lib/query';
import { invalidateAccess, principalsQueryOptions, queryKeys } from '@spa/lib/queries';
import { useTenantSession } from './TenantLayout';

type Search = { after?: string; account?: string };

function CreateDialog({ administers, onClose }: { administers: boolean; onClose: (created?: string) => void }) {
  const { tenant, principal_id: viewer } = useTenantSession();
  const queryClient = useQueryClient();
  const [assign, setAssign] = useState(false);
  const choice = useGrantChoice();
  const create = useMutation({
    // The first key lives only in this dialog.
    gcTime: 0,
    mutationFn: (form: FormData) => {
      const text = (name: string) => String(form.get(name) ?? '').trim();
      return postServiceAccount(tenant, {
        name: text('name'),
        description: text('description') || null,
        workload_restriction: text('family') ? { mode: 'family', kind: 'Service', name: text('family') } : null,
        assignments: assign && choice.assignment ? [choice.assignment] : [],
      });
    },
    onSuccess: () => {
      void invalidateAccess(queryClient, tenant, viewer, ['accounts', 'counts']);
      // Only this closing form shows roles, so their new member count waits for the next page that does.
      void queryClient.invalidateQueries({ queryKey: queryKeys.access(tenant, viewer, 'roles'), refetchType: 'none' });
    },
  });
  const ready = !assign || choice.assignment !== null;

  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (ready && !create.isPending) create.mutate(new FormData(event.currentTarget));
  }

  const { data: created } = create;
  if (created) {
    return (
      <Modal open onOpenChange={(open) => !open && onClose(created.principal_id)} title="Service account created">
        <IssuedKey credential={created.credential} onDismiss={() => onClose(created.principal_id)} />
      </Modal>
    );
  }
  return (
    <Modal open onOpenChange={(open) => !open && !create.isPending && onClose()} title="New service account" className={administers ? 'w-[790px]' : undefined}>
      <form onSubmit={submit} className="grid gap-4 text-[14px]">
        {create.error && <Refused problem={shownProblem(create.error)} />}
        <div className={cn('grid gap-6', administers && 'md:grid-cols-2')}>
          <div className="grid content-start gap-4">
            <Field label="Name">
              <Input name="name" required autoComplete="off" />
            </Field>
            <Field label="Description (optional)">
              <Input name="description" autoComplete="off" />
            </Field>
            {administers && (
              <Field label="Runtime family (optional)" hint="Restricts the runtime to this Service across every release. It grants no permissions.">
                <Input name="family" autoComplete="off" />
              </Field>
            )}
          </div>
          {administers && (
            <div className="grid content-start gap-4 border-[var(--border)] md:border-l md:pl-6">
              <Checkbox label="Assign an initial role" checked={assign} onChange={(event) => setAssign(event.currentTarget.checked)} />
              {assign ? <GrantFields choice={choice} /> : <p className="m-0 text-[13px] text-[var(--muted)]">Without a role this account can do nothing. You can add one later.</p>}
            </div>
          )}
        </div>
        <p className="m-0 flex items-center gap-2 text-[13px] text-[var(--muted)]">
          <KeyRound size={15} aria-hidden="true" />
          The first API key is shown once after creation.
        </p>
        <div className="flex justify-end gap-2">
          <Button type="button" disabled={create.isPending} onClick={() => onClose()}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" disabled={!ready || create.isPending}>
            {create.isPending ? 'Creating…' : 'Create account'}
          </Button>
        </div>
      </form>
    </Modal>
  );
}

export default function ServiceAccountsPage() {
  const { tenant, principal_id: viewer } = useTenantSession();
  const navigate = useNavigate();
  const { after, account: selectedId } = useSearch({ strict: false }) as Search;
  const [creating, setCreating] = useState(false);
  const { profile, administers, managesAccounts } = useAccessRights();
  const page = useQuery(principalsQueryOptions(tenant, viewer, { kind: 'service', after }));
  const listed = currentData(page);
  const accounts = listed?.principals;
  const base = `/t/${encodeURIComponent(tenant)}/settings/service-accounts`;
  const select = (account?: string) => void navigate({ to: base, search: { after, account } as never, replace: true, resetScroll: false });
  const total = listed ? listed.counts.active + listed.counts.suspended : 0;

  return (
    <div className="flex min-h-full flex-col">
      <PageBand title="Service accounts" detail={listed ? `${total} ${total === 1 ? 'account' : 'accounts'} · ${listed.counts.suspended} suspended` : ''}>
        {listed && managesAccounts && (
          <Button type="button" variant="primary" onClick={() => setCreating(true)}>
            <Plus size={14} aria-hidden="true" />
            New service account
          </Button>
        )}
      </PageBand>
      {profile.error && (
        <div className="p-4">
          <ReadFailed read={profile} title="Your permissions could not be read, so accounts cannot be changed" />
        </div>
      )}
      {page.error ? (
        <div className="p-4">
          <ReadFailed read={page} title="Service accounts could not be read" />
        </div>
      ) : !accounts ? (
        <EmptyState title="Reading accounts…" />
      ) : (
        <InspectorLayout
          label="Service account details"
          inspector={
            selectedId && (
              <AccountInspector key={selectedId} id={selectedId} icon={Server} account={accounts.find((one) => one.principal_id === selectedId)} onClose={() => select()} />
            )
          }
        >
          {accounts.length === 0 ? (
            <EmptyState title="No service accounts" description="Create one to give a workload its own key." />
          ) : (
            <Table aria-label="Service accounts" className="min-w-[600px]">
              <TableHead>
                <tr>
                  {['Name', 'Runtime family', 'Roles', 'Status'].map((column) => (
                    <TableHeaderCell key={column}>{column}</TableHeaderCell>
                  ))}
                </tr>
              </TableHead>
              <tbody>
                {accounts.map((account) => (
                  <TableRow
                    key={account.principal_id}
                    selected={account.principal_id === selectedId}
                    onClick={() => select(account.principal_id)}
                    className="h-[48px] cursor-pointer"
                  >
                    <TableCell>
                      <button type="button" className={cn(LINK, 'inline-flex items-center gap-2 font-semibold text-[var(--text)]')}>
                        <Server size={15} aria-hidden="true" className="shrink-0 text-[var(--muted)]" />
                        {accountLabel(account)}
                      </button>
                    </TableCell>
                    <TableCell>{runtimeFamily(account.workload_restriction) ?? <span className="text-[var(--muted)]">Unrestricted</span>}</TableCell>
                    <TableCell>
                      <RoleSummary roles={account.roles} />
                    </TableCell>
                    <TableCell>
                      <AccountStatus status={account.status} />
                    </TableCell>
                  </TableRow>
                ))}
              </tbody>
            </Table>
          )}
          {(after || listed.next) && (
            <nav aria-label="Pages" className="flex gap-4 px-4 py-3">
              {after && (
                <Link to={base} search={{} as never} className={LINK}>
                  First page
                </Link>
              )}
              {listed.next && (
                <Link to={base} search={{ after: listed.next } as never} className={LINK}>
                  More accounts
                </Link>
              )}
            </nav>
          )}
        </InspectorLayout>
      )}
      {creating && (
        <CreateDialog
          administers={administers}
          onClose={(created) => {
            setCreating(false);
            if (created) select(created);
          }}
        />
      )}
    </div>
  );
}
