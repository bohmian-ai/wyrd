/**
 * Every workspace of the deployment: who can use it, and the one-time
 * invitation that hands a new one to its first administrator. Creating a
 * workspace gives the operator neither a credential nor membership.
 */
import { useState, type FormEvent } from 'react';
import { Link } from '@tanstack/react-router';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { Building2, Clock, Plus, ShieldCheck } from 'lucide-react';
import type { ProvisionedTenant, ReservedTenant, TenantListQuery } from '@spa/generated/contracts';
import { Button, CONTROL, CopyButton, Drawer, Field, Input, ProblemNotice, cn } from '@spa/components/ui/core';
import { PRIMARY } from '@spa/components/settings/controls';
import { fmtTimestamp, readTimeZoneMode } from '@spa/lib/time';
import { deleteOwnerInvitation, postOwnerInvitation, postTenantReservation, putTenantStatus } from '@spa/lib/http';
import { emailError, slugError, slugify } from '@spa/lib/onboarding';
import { DIRECTORY_PAGE, PLATFORM_TENANTS, platformKeys, platformTenantsOptions } from '@spa/lib/platform';
import { shownProblem, type ShownProblem } from '@spa/lib/problems';
import { useSend } from './confirm';
import { Access, DecisionDialog, Directory, Emblem, Facts, Lifecycle, useDirectorySearch, type Decision } from './directory';
import { PlatformPage } from './PlatformShell';

const STATUSES = ['active', 'suspended', 'provisioning', 'failed'] as const;

/** An invitation just issued, with the workspace it belongs to. */
type Issued = { readonly name: string; readonly reserved: ReservedTenant };

export default function WorkspacesPage() {
  const [search] = useDirectorySearch();
  const client = useQueryClient();
  const send = useSend();
  const query: TenantListQuery = {
    limit: DIRECTORY_PAGE,
    after: search.after,
    q: search.q,
    status: STATUSES.find((status) => status === search.status),
  };
  const page = useQuery(platformTenantsOptions(query));
  const [creating, setCreating] = useState(false);
  const [issued, setIssued] = useState<Issued | null>(null);
  const [decision, setDecision] = useState<Decision | null>(null);
  const [notice, setNotice] = useState('');
  const refresh = () => {
    void client.invalidateQueries({ queryKey: platformKeys.tenants });
    void client.invalidateQueries({ queryKey: platformKeys.overview });
  };

  function status(tenant: ProvisionedTenant, to: 'active' | 'suspended') {
    const suspend = to === 'suspended';
    setNotice('');
    setDecision({
      title: `${suspend ? 'Suspend' : 'Resume'} ${tenant.display_name}?`,
      effect: suspend
        ? `This blocks access to ${tenant.slug}. Data, grants and credentials are preserved.`
        : `This restores access to ${tenant.slug} with the existing grants and credentials.`,
      action: suspend ? 'Suspend' : 'Resume',
      danger: suspend,
      run: async () => {
        await putTenantStatus(tenant.id, { status: to });
        setNotice(`${tenant.display_name} is now ${to}.`);
      },
    });
  }

  function revoke(tenant: ProvisionedTenant) {
    setNotice('');
    setDecision({
      title: `Revoke the invitation to ${tenant.display_name}?`,
      effect: `The setup link for ${tenant.slug} stops working and the workspace key becomes available again.`,
      action: 'Revoke invitation',
      danger: true,
      run: async () => {
        await deleteOwnerInvitation(tenant.id);
        setNotice(`The invitation to ${tenant.display_name} was revoked.`);
      },
      conflict: SETTLED,
    });
  }

  return (
    <PlatformPage
      title="Workspaces"
      description="Manage access across this deployment."
      action={
        <Button
          type="button"
          variant="primary"
          onClick={() => {
            setNotice('');
            setCreating(true);
          }}
        >
          <Plus size={15} aria-hidden="true" />
          Create workspace
        </Button>
      }
    >
      {notice && (
        <p role="status" className="m-0 mb-3.5 text-[14px] text-[var(--ok-text)]">
          {notice}
        </p>
      )}
      <Directory
        noun="workspaces"
        headings={['Workspace', 'Key']}
        statuses={STATUSES}
        read={page}
        next={page.data?.next}
        rows={page.data?.tenants.map((tenant) => ({
          id: tenant.id,
          name: tenant.display_name,
          emblem: <Emblem>{tenant.protected ? <ShieldCheck size={16} /> : <Building2 size={16} />}</Emblem>,
          note: tenant.owner_invitation ? 'Awaiting first administrator' : undefined,
          secondary: <code>{tenant.slug}</code>,
          status: tenant.status,
        }))}
        inspector={(row) => {
          const tenant = page.data?.tenants.find((each) => each.id === row.id);
          return (
            tenant && (
              <Inspector
                tenant={tenant}
                onStatus={(to) => status(tenant, to)}
                onRevoke={() => revoke(tenant)}
                onReplaced={(reserved) => {
                  setNotice('');
                  setIssued({ name: tenant.display_name, reserved });
                  refresh();
                }}
              />
            )
          );
        }}
      />
      {decision && (
        <DecisionDialog
          decision={decision}
          onClose={() => setDecision(null)}
          onDone={() => {
            setDecision(null);
            refresh();
          }}
        />
      )}
      {creating && (
        <CreateDrawer
          onClose={() => setCreating(false)}
          onReserved={(created) => {
            setCreating(false);
            setIssued(created);
            refresh();
          }}
        />
      )}
      {issued && (
        <InvitationDrawer
          issued={issued}
          onClose={() => setIssued(null)}
          onResend={async () => {
            const done = await send(replacement(issued.name), () => postOwnerInvitation(issued.reserved.id, {}));
            if (!done) return;
            setIssued({ ...issued, reserved: done.sent });
            refresh();
          }}
        />
      )}
    </PlatformPage>
  );
}

const SETTLED: ShownProblem = {
  title: 'This workspace is no longer waiting for its first administrator',
  remediation: 'Close this and reload the list to see its current state.',
};

const replacement = (name: string) => ({
  title: 'Confirm and issue a new link',
  effect: `This replaces the first administrator's setup link for ${name}. The earlier link stops working.`,
});

function accessText(tenant: ProvisionedTenant): string {
  if (tenant.protected) return 'Wyrd reserves this workspace for system operations. Suspension is unavailable.';
  if (tenant.owner_invitation) return 'The workspace activates when the invited person finishes setup.';
  if (tenant.status === 'active') return 'Suspending blocks workspace access and preserves data, grants and credentials.';
  if (tenant.status === 'suspended') return 'Resuming restores access under the existing grants and credentials.';
  if (tenant.status === 'failed') return 'Creation did not complete. This workspace cannot be resumed. Its key can be used again.';
  return 'Setup is in progress. Access changes are unavailable until the workspace is active.';
}

function Inspector({
  tenant,
  onStatus,
  onRevoke,
  onReplaced,
}: {
  tenant: ProvisionedTenant;
  onStatus: (to: 'active' | 'suspended') => void;
  onRevoke: () => void;
  onReplaced: (reserved: ReservedTenant) => void;
}) {
  const send = useSend();
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<ShownProblem | null>(null);
  const invitation = tenant.owner_invitation;

  async function replace() {
    setBusy(true);
    setProblem(null);
    try {
      const done = await send(replacement(tenant.display_name), () => postOwnerInvitation(tenant.id, {}));
      if (done) onReplaced(done.sent);
    } catch (cause) {
      const refused = shownProblem(cause);
      setProblem(refused.status === 409 ? SETTLED : refused);
    } finally {
      setBusy(false);
    }
  }

  return (
    <>
      <Facts
        facts={[
          ['Status', <Lifecycle status={tenant.status} />],
          ['Workspace key', <code>{tenant.slug}</code>],
          ...(invitation
            ? ([
                ['First administrator', invitation.recipient],
                ['Email', DELIVERY[invitation.delivery]],
                [new Date(invitation.expires_at) <= new Date() ? 'Link expired' : 'Link expires', fmtTimestamp(invitation.expires_at, readTimeZoneMode())],
              ] as const)
            : []),
        ]}
      />
      <Access title={invitation ? 'First administrator' : 'Workspace access'} text={accessText(tenant)}>
        {invitation && (
          <>
            <Button type="button" disabled={busy} onClick={() => void replace()}>
              Issue a new link
            </Button>
            <Button type="button" variant="danger" disabled={busy} onClick={onRevoke}>
              Revoke invitation
            </Button>
          </>
        )}
        {!tenant.protected && (tenant.status === 'active' || tenant.status === 'suspended') && (
          <Link to={`${PLATFORM_TENANTS}/${tenant.id}/resources`} className={CONTROL}>
            Resource limits
          </Link>
        )}
        {!tenant.protected && tenant.status === 'active' && (
          <Button type="button" variant="danger" onClick={() => onStatus('suspended')}>
            Suspend
          </Button>
        )}
        {!tenant.protected && tenant.status === 'suspended' && (
          <Button type="button" onClick={() => onStatus('active')}>
            Resume
          </Button>
        )}
      </Access>
      {problem && (
        <div className="px-[18px] pb-[18px]">
          <ProblemNotice problem={problem} />
        </div>
      )}
    </>
  );
}

const DELIVERY = { accepted: 'Accepted by the relay', failed: 'Declined by the relay', not_emailed: 'Not emailed' } as const;

function CreateDrawer({ onClose, onReserved }: { onClose: () => void; onReserved: (issued: Issued) => void }) {
  const send = useSend();
  const [name, setName] = useState('');
  const [slug, setSlug] = useState('');
  const [typedSlug, setTypedSlug] = useState(false);
  const [email, setEmail] = useState('');
  const [checked, setChecked] = useState(false);
  const [taken, setTaken] = useState('');
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<ShownProblem | null>(null);
  const nameProblem = name.trim() ? '' : 'Enter a workspace name.';

  async function create(event: FormEvent) {
    event.preventDefault();
    setChecked(true);
    if (nameProblem || slugError(slug) || emailError(email)) return;
    setBusy(true);
    setProblem(null);
    try {
      const done = await send(
        {
          title: 'Confirm and create workspace',
          effect: (
            <>
              This reserves <b>{slug}</b> and invites <b>{email.trim()}</b> to administer it.
            </>
          ),
        },
        () => postTenantReservation({ slug, display_name: name.trim(), owner_email: email.trim() }),
      );
      if (done) onReserved({ name: name.trim(), reserved: done.sent });
    } catch (cause) {
      const refused = shownProblem(cause);
      if (refused.status === 409) setTaken(slug);
      else setProblem(refused);
    } finally {
      setBusy(false);
    }
  }

  return (
    <Drawer open onOpenChange={(open) => !open && !busy && onClose()} title="Create workspace" subtitle="Invite the first administrator to finish setup.">
      <form onSubmit={create} noValidate className="grid gap-4">
        <Field label="Workspace name" error={checked && nameProblem}>
          <Input
            autoFocus
            maxLength={128}
            value={name}
            onChange={(event) => {
              setName(event.currentTarget.value);
              if (!typedSlug) setSlug(slugify(event.currentTarget.value));
            }}
          />
        </Field>
        <Field
          label="Workspace key"
          hint="3–63 characters: lowercase letters, digits and hyphens."
          error={(checked && slugError(slug)) || (taken && taken === slug && `${slug} is already in use. Choose another key.`)}
        >
          <Input
            className="font-mono"
            autoCapitalize="none"
            spellCheck={false}
            value={slug}
            onChange={(event) => {
              setTypedSlug(true);
              setSlug(event.currentTarget.value);
            }}
          />
        </Field>
        <Field
          label="First administrator’s email"
          hint="This person will administer only the new workspace. Your platform account stays separate."
          error={checked && emailError(email)}
        >
          <Input type="email" value={email} onChange={(event) => setEmail(event.currentTarget.value)} />
        </Field>
        {problem && <ProblemNotice problem={problem} />}
        <div className="flex justify-end gap-2 border-t border-[var(--border)] pt-4">
          <Button type="button" onClick={onClose} disabled={busy}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" disabled={busy}>
            {busy ? 'Creating…' : 'Create and invite'}
          </Button>
        </div>
      </form>
    </Drawer>
  );
}

const OUTCOME = {
  accepted: {
    title: 'Invitation accepted by mail relay',
    text: 'The workspace activates when the recipient finishes setup. Relay acceptance does not confirm inbox delivery.',
  },
  not_emailed: {
    title: 'Invitation ready',
    text: 'Mail is off. Share the one-time setup link securely with the intended recipient. It is not shown again.',
  },
  failed: {
    title: 'Mail relay declined the invitation',
    text: 'The invitation is still pending. Check the relay, then resend it, or share the one-time setup link securely. It is not shown again.',
  },
} as const;

/** The outcome of one issued invitation, and the only view of its link. */
function InvitationDrawer({ issued, onClose, onResend }: { issued: Issued; onClose: () => void; onResend: () => Promise<void> }) {
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<ShownProblem | null>(null);
  const { invitation, invitation_link: link, slug } = issued.reserved;
  const outcome = OUTCOME[invitation.delivery];

  async function resend() {
    setBusy(true);
    setProblem(null);
    try {
      await onResend();
    } catch (cause) {
      const refused = shownProblem(cause);
      setProblem(refused.status === 409 ? SETTLED : refused);
    } finally {
      setBusy(false);
    }
  }

  return (
    <Drawer open onOpenChange={(open) => !open && !busy && onClose()} title={outcome.title} subtitle={`${issued.name} · ${slug}`}>
      <div className="grid gap-4 text-[14px]">
        <p className="m-0 flex items-center gap-2 rounded-md bg-[var(--declare-soft)] px-3 py-2.5 font-medium text-[var(--declare)]">
          <Clock size={16} aria-hidden="true" />
          Awaiting first administrator
        </p>
        <b className="[overflow-wrap:anywhere]">{invitation.recipient}</b>
        <p className="m-0 text-[var(--muted)]">{outcome.text}</p>
        <p className="m-0 text-[13px] text-[var(--muted)]">Link expires {fmtTimestamp(invitation.expires_at, readTimeZoneMode())}.</p>
        {problem && <ProblemNotice problem={problem} />}
        <div className="flex flex-wrap gap-2">
          {invitation.delivery === 'failed' && (
            <Button type="button" variant="primary" disabled={busy} onClick={() => void resend()}>
              {busy ? 'Resending…' : 'Resend invitation'}
            </Button>
          )}
          {invitation.delivery !== 'accepted' && (
            <CopyButton
              text={link}
              label="Copy setup link"
              className={invitation.delivery === 'not_emailed' ? cn(PRIMARY) : CONTROL}
            />
          )}
          <Button type="button" onClick={onClose} disabled={busy}>
            Done
          </Button>
        </div>
      </div>
    </Drawer>
  );
}
