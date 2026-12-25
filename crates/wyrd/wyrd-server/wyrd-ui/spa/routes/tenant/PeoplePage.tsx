/**
 * Settings › People (`/t/$tenantKey/settings/people`), matching
 * `design/new_style/people`. One directory page, the pending invitations and
 * the role names start together and fail on their own. Selecting a person reads
 * only that person. An invitation link is shown once, in the dialog that
 * issued it.
 */
import { useState } from 'react';
import { Link, useNavigate, useSearch } from '@tanstack/react-router';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Plus, TriangleAlert } from 'lucide-react';
import { SearchInput } from '@spa/components/library';
import { ChangeDialog, HINT, ReadFailed, SECRET } from '@spa/components/settings/controls';
import { InspectorLayout, PageBand } from '@spa/components/settings/inspector';
import {
  Button,
  CopyButton,
  EmptyState,
  Field,
  LINK,
  Modal,
  SelectMenu,
  Table,
  TableCell,
  TableHead,
  TableHeaderCell,
  TableRow,
  Tabs,
  Textarea,
  cn,
} from '@spa/components/ui/core';
import { AccountInspector, AccountStatus, RoleSummary, useAccessRights } from '@spa/features/access/account';
import { GrantFields, useGrantChoice } from '@spa/features/access/grant';
import type { InvitationDelivery, IssuedUserInvitation, UserInvitationView } from '@spa/generated/contracts';
import { accountLabel, scopeLabel, SIGN_IN_LABEL } from '@spa/lib/access';
import { formatAccountTimestamp } from '@spa/lib/account';
import { deleteInvitation, postInvitations, postResendInvitation } from '@spa/lib/http';
import { useSearchText } from '@spa/lib/investigation';
import { currentData } from '@spa/lib/query';
import { invalidateAccess, invitationsQueryOptions, principalsQueryOptions, rolesQueryOptions } from '@spa/lib/queries';
import { useTenantSession } from './TenantLayout';

type Search = { tab?: 'invitations'; q?: string; role?: string; after?: string; person?: string };

const DELIVERY: Record<InvitationDelivery, string> = { accepted: 'Emailed', failed: 'Not delivered', not_emailed: 'Not emailed' };
/** Most recipients one submission accepts. */
const RECIPIENTS_MAX = 100;

const recipientsIn = (text: string) => [...new Set(text.split(/[\s,;]+/).filter(Boolean))];

/** Up to two initials of a name. */
function initials(name: string): string {
  const words = name.trim().split(/[\s._@-]+/);
  return (words.length > 1 ? `${words[0]?.[0] ?? ''}${words[1]?.[0] ?? ''}` : name.slice(0, 2)).toUpperCase();
}

/** New links, each shown once, with whether Wyrd emailed it. */
function IssuedLinks({ issued, onClose }: { issued: readonly IssuedUserInvitation[]; onClose: () => void }) {
  return (
    <Modal open onOpenChange={(open) => !open && onClose()} title={issued.length === 1 ? 'Invitation ready' : `${issued.length} invitations ready`} className="w-[560px]">
      <p className={HINT}>Each link works once, for 24 hours. It is not shown again.</p>
      <ul className="m-0 mt-3 grid list-none gap-4 p-0">
        {issued.map(({ invitation, invitation_link: link }) => (
          <li key={invitation.id} className="grid gap-1.5 text-[14px]">
            <span className="flex flex-wrap justify-between gap-x-3">
              <b className="font-semibold">{invitation.recipient}</b>
              <Delivery delivery={invitation.delivery} />
            </span>
            <code className={SECRET} data-secret>
              {link}
            </code>
            <span>
              <CopyButton text={link} label="Copy link" />
            </span>
          </li>
        ))}
      </ul>
      <div className="mt-4 flex justify-end">
        <Button type="button" variant="primary" onClick={onClose}>
          Done
        </Button>
      </div>
    </Modal>
  );
}

function Delivery({ delivery }: { delivery: InvitationDelivery }) {
  return <span className={cn(delivery === 'failed' && 'text-[var(--warn-text)]')}>{DELIVERY[delivery]}</span>;
}

function InviteDialog({ onIssued, onClose }: { onIssued: () => void; onClose: () => void }) {
  const { tenant } = useTenantSession();
  const [text, setText] = useState('');
  const choice = useGrantChoice();
  const recipients = recipientsIn(text);
  const invite = useMutation({
    gcTime: 0,
    mutationFn: () => postInvitations(tenant, { recipients, assignments: choice.assignment ? [choice.assignment] : [] }),
    onSuccess: onIssued,
  });
  if (invite.data) return <IssuedLinks issued={invite.data.invitations} onClose={onClose} />;
  const tooMany = recipients.length > RECIPIENTS_MAX;
  return (
    <ChangeDialog
      title="Invite people"
      action={recipients.length > 1 ? `Send ${recipients.length} invitations` : 'Send invitation'}
      className="w-[560px]"
      ready={recipients.length > 0 && !tooMany && choice.assignment !== null}
      pending={invite.isPending}
      error={invite.error}
      onSubmit={() => invite.mutate()}
      onClose={onClose}
    >
      <Field label="Email addresses" hint="Separate addresses with commas or new lines." error={tooMany ? `Invite up to ${RECIPIENTS_MAX} people at a time.` : undefined}>
        <Textarea required value={text} onChange={(event) => setText(event.currentTarget.value)} />
      </Field>
      <GrantFields choice={choice} />
    </ChangeDialog>
  );
}

function RevokeDialog({ invitation, onDone, onClose }: { invitation: UserInvitationView; onDone: () => void; onClose: () => void }) {
  const { tenant } = useTenantSession();
  const revoke = useMutation({ mutationFn: () => deleteInvitation(tenant, invitation.id), onSuccess: onDone });
  return (
    <ChangeDialog
      title={`Revoke the invitation for ${invitation.recipient}?`}
      action="Revoke invitation"
      danger
      pending={revoke.isPending}
      error={revoke.error}
      onSubmit={() => revoke.mutate()}
      onClose={onClose}
    >
      <p className="m-0">Its link stops working. You can invite this person again.</p>
    </ChangeDialog>
  );
}

function ResendDialog({ invitation, onIssued, onClose }: { invitation: UserInvitationView; onIssued: () => void; onClose: () => void }) {
  const { tenant } = useTenantSession();
  const resend = useMutation({ gcTime: 0, mutationFn: () => postResendInvitation(tenant, invitation.id), onSuccess: onIssued });
  if (resend.data) return <IssuedLinks issued={[resend.data]} onClose={onClose} />;
  return (
    <ChangeDialog title={`Resend to ${invitation.recipient}?`} action="Resend" pending={resend.isPending} error={resend.error} onSubmit={() => resend.mutate()} onClose={onClose}>
      <p className="m-0">A new link replaces the current one and lasts 24 hours.</p>
    </ChangeDialog>
  );
}

function Invitations({ invitations, onChange }: { invitations: readonly UserInvitationView[]; onChange: (dialog: { resend: UserInvitationView } | { revoke: UserInvitationView }) => void }) {
  if (!invitations.length) return <EmptyState title="No pending invitations" description="Invitations appear here until they are accepted, revoked or expire." />;
  return (
    <Table aria-label="Invitations" className="min-w-[760px]">
      <TableHead>
        <tr>
          {['Email', 'Role', 'Delivery', 'Expires · UTC'].map((column) => (
            <TableHeaderCell key={column}>{column}</TableHeaderCell>
          ))}
          <TableHeaderCell>
            <span className="sr-only">Actions</span>
          </TableHeaderCell>
        </tr>
      </TableHead>
      <tbody>
        {invitations.map((invitation) => (
          <TableRow key={invitation.id} className="h-[54px]">
            <TableCell className="font-semibold">{invitation.recipient}</TableCell>
            <TableCell>
              {invitation.assignments.map(({ role, scope }) => (
                <span key={`${role}:${scopeLabel(scope)}`} className="block">
                  {role}
                  {scope !== 'all' && <span className="block text-[13px] text-[var(--muted)]">{scopeLabel(scope)}</span>}
                </span>
              ))}
            </TableCell>
            <TableCell>
              <Delivery delivery={invitation.delivery} />
            </TableCell>
            <TableCell className="whitespace-nowrap">{formatAccountTimestamp(invitation.expires_at)}</TableCell>
            <TableCell>
              <span className="flex items-center justify-end gap-3">
                <Button type="button" size="xs" aria-label={`Resend to ${invitation.recipient}`} onClick={() => onChange({ resend: invitation })}>
                  Resend
                </Button>
                <button type="button" aria-label={`Revoke ${invitation.recipient}`} className={cn(LINK, 'text-[13px] text-[var(--danger-text)]')} onClick={() => onChange({ revoke: invitation })}>
                  Revoke
                </button>
              </span>
            </TableCell>
          </TableRow>
        ))}
      </tbody>
    </Table>
  );
}

const count = (value: number | undefined) =>
  value !== undefined && <span className="rounded-sm bg-[var(--surface-2)] px-1.5 py-0.5 text-[12px] text-[var(--muted)]">{value}</span>;

export default function PeoplePage() {
  const { tenant, principal_id: viewer } = useTenantSession();
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const search = useSearch({ strict: false }) as Search;
  const [dialog, setDialog] = useState<'invite' | { resend: UserInvitationView } | { revoke: UserInvitationView } | null>(null);
  const { profile, administers } = useAccessRights();
  const base = `/t/${encodeURIComponent(tenant)}/settings/people`;

  // The directory matches a whole username or a whole email address.
  const page = useQuery(
    principalsQueryOptions(tenant, viewer, { kind: 'user', [search.q?.includes('@') ? 'email' : 'name']: search.q, role: search.role, after: search.after }),
  );
  const invitationsRead = useQuery(invitationsQueryOptions(tenant, viewer));
  const rolesRead = useQuery(rolesQueryOptions(tenant, viewer, {}));

  const go = (next: Search, replace = true) => void navigate({ to: base, search: next as never, replace, resetScroll: false });
  const [find, setFind] = useSearchText(search.q, (q) => go({ ...search, q, after: undefined, person: undefined }));

  const listed = currentData(page);
  const people = listed?.principals;
  const invitations = currentData(invitationsRead)?.invitations;
  const undelivered = invitations?.filter(({ delivery }) => delivery === 'failed').length ?? 0;
  const filtered = Boolean(search.q || search.role);
  const roleNames = currentData(rolesRead)?.roles.map(({ name }) => name) ?? [];
  // A linked role beyond the first page still shows as chosen.
  const roleOptions = [...new Set([...roleNames, ...(search.role ? [search.role] : [])])].map((name) => ({ value: name, label: name }));

  const close = () => setDialog(null);
  const invitationsChanged = () => void invalidateAccess(queryClient, tenant, viewer, ['invitations']);
  const total = listed ? listed.counts.active + listed.counts.suspended : undefined;

  return (
    <div className="flex min-h-full flex-col">
      <PageBand title="People" detail="">
        {administers && (
          <Button type="button" variant="primary" onClick={() => setDialog('invite')}>
            <Plus size={14} aria-hidden="true" />
            Invite people
          </Button>
        )}
      </PageBand>
      <div className="flex flex-wrap items-center justify-between gap-x-4 border-b border-[var(--border)] px-[19px]">
        <Tabs
          aria-label="People views"
          className="border-b-0"
          value={search.tab ?? 'members'}
          onChange={(tab) => go(tab === 'invitations' ? { tab } : {}, false)}
          tabs={[
            { id: 'members', label: <>Members {!filtered && count(total)}</> },
            { id: 'invitations', label: <>Invitations {count(invitations?.length)}</> },
          ]}
        />
        {undelivered > 0 && (
          <Link to={base} search={{ tab: 'invitations' } as never} className={cn(LINK, 'inline-flex items-center gap-1.5 text-[var(--warn-text)]')}>
            <TriangleAlert size={14} aria-hidden="true" />
            {undelivered} not delivered
          </Link>
        )}
      </div>
      {profile.error && (
        <div className="p-4">
          <ReadFailed read={profile} title="Your permissions could not be read, so access cannot be changed" />
        </div>
      )}
      {search.tab === 'invitations' ? (
        invitationsRead.error ? (
          <div className="p-4">
            <ReadFailed read={invitationsRead} title="Invitations could not be read" />
          </div>
        ) : invitations ? (
          <Invitations invitations={invitations} onChange={setDialog} />
        ) : (
          <EmptyState title="Reading invitations…" />
        )
      ) : page.error ? (
        <div className="p-4">
          <ReadFailed read={page} title="People could not be read" />
        </div>
      ) : (
        <InspectorLayout
          label="Person details"
          inspector={
            search.person && (
              <AccountInspector
                key={search.person}
                id={search.person}
                account={people?.find((one) => one.principal_id === search.person)}
                onClose={() => go({ ...search, person: undefined })}
              />
            )
          }
        >
          <div className="flex flex-wrap items-center gap-2 px-[19px] py-3">
            <SearchInput label="Search by name or email" placeholder="Exact username or email" value={find} onChange={setFind} className="max-w-[265px]" />
            <SelectMenu
              ariaLabel="Role"
              options={[{ value: '', label: 'All roles' }, ...roleOptions]}
              value={search.role ?? ''}
              onChange={(role) => go({ ...search, role: role || undefined, after: undefined, person: undefined })}
            />
            {listed && (
              <span className="ml-auto text-[13px] text-[var(--muted)]">
                {listed.counts.active} active · {listed.counts.suspended} suspended
              </span>
            )}
          </div>
          {!people ? (
            <EmptyState title="Reading people…" />
          ) : people.length === 0 ? (
            <EmptyState title={filtered ? 'No one matches' : 'No people yet'} description={filtered ? 'Search needs the whole username or email address.' : undefined} />
          ) : (
            <Table aria-label="People" className="min-w-[640px]">
              <TableHead>
                <tr>
                  {['Person', 'Sign-in', 'Roles', 'Status'].map((column) => (
                    <TableHeaderCell key={column}>{column}</TableHeaderCell>
                  ))}
                </tr>
              </TableHead>
              <tbody>
                {people.map((person) => {
                  const name = accountLabel(person);
                  return (
                    <TableRow
                      key={person.principal_id}
                      selected={person.principal_id === search.person}
                      onClick={() => go({ ...search, person: person.principal_id })}
                      className="h-[54px] cursor-pointer"
                    >
                      <TableCell>
                        <span className="flex items-center gap-2.5">
                          <span
                            aria-hidden="true"
                            className="flex h-[30px] w-[30px] shrink-0 items-center justify-center rounded-full bg-[var(--declare-soft)] text-[12px] font-semibold text-[var(--declare)]"
                          >
                            {initials(name)}
                          </span>
                          <span className="min-w-0">
                            <button type="button" className={cn(LINK, 'font-semibold text-[var(--text)]')}>
                              {name}
                            </button>
                            {person.email && person.email !== name && <span className="block text-[13px] text-[var(--muted)]">{person.email}</span>}
                          </span>
                        </span>
                      </TableCell>
                      <TableCell>{person.authentication ? SIGN_IN_LABEL[person.authentication] : '—'}</TableCell>
                      <TableCell>
                        <RoleSummary roles={person.roles} />
                      </TableCell>
                      <TableCell>
                        <AccountStatus status={person.status} />
                      </TableCell>
                    </TableRow>
                  );
                })}
              </tbody>
            </Table>
          )}
          {(search.after || listed?.next) && (
            <nav aria-label="Pages" className="flex gap-4 px-4 py-3">
              {search.after && (
                <Link to={base} search={{ ...search, after: undefined, person: undefined } as never} className={LINK}>
                  First page
                </Link>
              )}
              {listed?.next && (
                <Link to={base} search={{ ...search, after: listed.next, person: undefined } as never} className={LINK}>
                  More people
                </Link>
              )}
            </nav>
          )}
        </InspectorLayout>
      )}
      {dialog === 'invite' && <InviteDialog onIssued={invitationsChanged} onClose={close} />}
      {dialog && typeof dialog === 'object' && 'resend' in dialog && <ResendDialog invitation={dialog.resend} onIssued={invitationsChanged} onClose={close} />}
      {dialog && typeof dialog === 'object' && 'revoke' in dialog && (
        <RevokeDialog
          invitation={dialog.revoke}
          onDone={() => {
            invitationsChanged();
            close();
          }}
          onClose={close}
        />
      )}
    </div>
  );
}
