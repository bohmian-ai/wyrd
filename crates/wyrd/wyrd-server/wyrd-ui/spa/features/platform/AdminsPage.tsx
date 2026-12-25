/** Who administers the deployment. Platform administration never confers workspace access. */
import { useState, type FormEvent } from 'react';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { KeyRound, Plus } from 'lucide-react';
import type { PlatformPrincipalQuery, PlatformPrincipalSummary, RegisterPlatformAdminRequest } from '@spa/generated/contracts';
import { PasswordInput } from '@spa/components/settings/controls';
import { Button, Drawer, Field, Input, ProblemNotice, SelectMenu } from '@spa/components/ui/core';
import { initials } from '@spa/lib/format';
import { postPlatformAdmin, putPlatformAdminPassword, putPlatformAdminStatus } from '@spa/lib/http';
import { passwordError } from '@spa/lib/onboarding';
import { DIRECTORY_PAGE, platformAdminsOptions, platformKeys, platformMethodsOptions } from '@spa/lib/platform';
import { shownProblem, type ShownProblem } from '@spa/lib/problems';
import { useSend } from './confirm';
import { Access, DecisionDialog, Directory, Emblem, Facts, Lifecycle, useDirectorySearch, type Decision } from './directory';
import { PlatformPage, ReadProblem, useViewer } from './PlatformShell';

const STATUSES = ['active', 'suspended'] as const;

const isRoot = (admin: PlatformPrincipalSummary) => admin.principal_kind !== 'user';

function method(admin: PlatformPrincipalSummary): string {
  if (isRoot(admin)) return 'Root key';
  const ways = [admin.match_claim && 'Platform SSO', admin.has_password && 'Password'].filter(Boolean);
  return ways.join(' and ') || 'Not set up';
}

/** A platform SSO administrator nobody has signed in as yet. */
const awaitsLogin = (admin: PlatformPrincipalSummary) => Boolean(admin.match_claim) && !admin.subject;

export default function AdminsPage() {
  const [search] = useDirectorySearch();
  const { session, signOut } = useViewer();
  const client = useQueryClient();
  const query: PlatformPrincipalQuery = {
    limit: DIRECTORY_PAGE,
    include_deleted: false,
    after: search.after,
    q: search.q,
    status: STATUSES.find((status) => status === search.status),
  };
  const page = useQuery(platformAdminsOptions(query));
  const [adding, setAdding] = useState(false);
  const [resetting, setResetting] = useState<PlatformPrincipalSummary | null>(null);
  const [decision, setDecision] = useState<Decision | null>(null);
  const [notice, setNotice] = useState('');
  const refresh = () => client.invalidateQueries({ queryKey: platformKeys.admins });

  function status(admin: PlatformPrincipalSummary, to: 'active' | 'suspended') {
    const suspend = to === 'suspended';
    setNotice('');
    setDecision({
      title: `${suspend ? 'Suspend' : 'Restore'} ${admin.name}?`,
      effect: suspend ? 'This account will lose platform access.' : 'This account will regain platform access.',
      action: suspend ? 'Suspend' : 'Restore',
      danger: suspend,
      run: async () => {
        await putPlatformAdminStatus(admin.principal_id, { status: to });
        setNotice(`${admin.name} is now ${to}.`);
      },
      conflict: {
        title: 'Cannot suspend this administrator',
        remediation:
          'This change would leave the deployment without administrative access. Set up another working administrator first.',
      },
    });
  }

  return (
    <PlatformPage
      title="Admins"
      description="Manage who can administer this deployment."
      action={
        <Button
          type="button"
          variant="primary"
          onClick={() => {
            setNotice('');
            setAdding(true);
          }}
        >
          <Plus size={15} aria-hidden="true" />
          Add admin
        </Button>
      }
    >
      {notice && (
        <p role="status" className="m-0 mb-3.5 text-[14px] text-[var(--ok-text)]">
          {notice}
        </p>
      )}
      <Directory
        noun="admins"
        headings={['Administrator', 'Sign-in method']}
        statuses={STATUSES}
        read={page}
        next={page.data?.next}
        rows={page.data?.principals.map((admin) => ({
          id: admin.principal_id,
          name: admin.name,
          emblem: <Emblem round>{isRoot(admin) ? <KeyRound size={15} /> : initials(admin.name)}</Emblem>,
          mark: admin.principal_id === session.principal_id ? 'You' : undefined,
          note: awaitsLogin(admin) ? 'Awaiting first sign-in' : undefined,
          secondary: method(admin),
          status: admin.status,
        }))}
        inspector={(row) => {
          const admin = page.data?.principals.find((each) => each.principal_id === row.id);
          if (!admin) return null;
          const self = admin.principal_id === session.principal_id;
          const text = isRoot(admin)
            ? 'Emergency access for the CLI and API only. This key cannot sign in to the browser.'
            : self
              ? 'This is your current platform session. You can sign out here.'
              : admin.status === 'suspended'
                ? 'Restore this account to allow platform sign-in again.'
                : awaitsLogin(admin)
                  ? 'The first matching SSO sign-in will link this identity.'
                  : 'This account can administer the deployment. Workspace data access is separate.';
          return (
            <>
              <Facts
                facts={[
                  ['Status', <Lifecycle status={admin.status} />],
                  ['Sign-in method', method(admin)],
                  ...(admin.match_claim ? ([['Matching claim', admin.match_claim]] as const) : []),
                ]}
              />
              <Access title="Platform access" text={text}>
                {!isRoot(admin) && (
                  <Button
                    type="button"
                    onClick={() => {
                      setNotice('');
                      setResetting(admin);
                    }}
                  >
                    Set password
                  </Button>
                )}
                {self ? (
                  <Button type="button" onClick={signOut}>
                    Sign out
                  </Button>
                ) : admin.status === 'suspended' ? (
                  <Button type="button" onClick={() => status(admin, 'active')}>
                    Restore
                  </Button>
                ) : (
                  <Button type="button" variant="danger" onClick={() => status(admin, 'suspended')}>
                    Suspend
                  </Button>
                )}
              </Access>
            </>
          );
        }}
      />
      {decision && (
        <DecisionDialog
          decision={decision}
          onClose={() => setDecision(null)}
          onDone={() => {
            setDecision(null);
            void refresh();
          }}
        />
      )}
      {adding && (
        <AddDrawer
          onClose={() => setAdding(false)}
          onAdded={(name) => {
            setAdding(false);
            setNotice(`${name} can now administer this deployment.`);
            void refresh();
          }}
        />
      )}
      {resetting && (
        <PasswordDrawer
          admin={resetting}
          onClose={() => setResetting(null)}
          onSaved={() => {
            setResetting(null);
            setNotice(`The password of ${resetting.name} was replaced.`);
            void refresh();
          }}
        />
      )}
    </PlatformPage>
  );
}

function AddDrawer({ onClose, onAdded }: { onClose: () => void; onAdded: (name: string) => void }) {
  const send = useSend();
  const methods = useQuery(platformMethodsOptions);
  const [picked, setPicked] = useState<'sso' | 'password'>();
  const [name, setName] = useState('');
  const [claim, setClaim] = useState('');
  const [password, setPassword] = useState('');
  const [checked, setChecked] = useState(false);
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<ShownProblem | null>(null);
  // Registering a claim needs a connection to match it, so SSO is offered only once one exists.
  const sso = methods.data?.oidc === true;
  const by = picked ?? (sso ? 'sso' : 'password');
  const nameProblem = name.trim() ? '' : 'Enter a name.';
  const proofProblem = by === 'sso' ? (claim.trim() ? '' : 'Enter the matching claim value.') : passwordError(password);

  async function add(event: FormEvent) {
    event.preventDefault();
    setChecked(true);
    if (nameProblem || proofProblem) return;
    const body: RegisterPlatformAdminRequest = {
      name: name.trim(),
      ...(by === 'sso' ? { match_claim: claim.trim() } : { password }),
    };
    setBusy(true);
    setProblem(null);
    try {
      const done = await send(
        {
          title: 'Confirm and add admin',
          effect: (
            <>
              This lets <b>{body.name}</b> administer the whole deployment.
            </>
          ),
        },
        () => postPlatformAdmin(body),
      );
      if (done) onAdded(body.name);
    } catch (cause) {
      setProblem(shownProblem(cause));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Drawer open onOpenChange={(open) => !open && !busy && onClose()} title="Add platform admin" subtitle="This grants deployment-wide administration.">
      {methods.isPending ? (
        <p role="status" className="m-0 text-[14px] text-[var(--muted)]">
          Loading sign-in methods…
        </p>
      ) : methods.isError ? (
        <ReadProblem read={methods} />
      ) : (
        <form onSubmit={add} noValidate className="grid gap-4">
          <Field label="Name" hint={by === 'password' ? 'They sign in with this name.' : undefined} error={checked && nameProblem}>
            <Input autoFocus autoComplete="off" value={name} onChange={(event) => setName(event.currentTarget.value)} />
          </Field>
          <Field id="admin-method" label="Sign-in method">
            <SelectMenu
              id="admin-method"
              ariaLabel="Sign-in method"
              value={by}
              triggerClassName="w-full justify-between"
              options={[
                { value: 'sso', label: 'Platform SSO', disabled: !sso },
                { value: 'password', label: 'Password' },
              ]}
              onChange={setPicked}
            />
          </Field>
          {by === 'sso' ? (
            <Field
              label="Matching claim value"
              hint="Use the value expected by the platform identity provider. The first matching login links the account."
              error={checked && proofProblem}
            >
              <Input autoCapitalize="none" spellCheck={false} value={claim} onChange={(event) => setClaim(event.currentTarget.value)} />
            </Field>
          ) : (
            <Field
              label="Initial password"
              hint="15–128 characters. The account and password are saved together. Share the initial password securely."
              error={checked && proofProblem}
            >
              <PasswordInput autoComplete="new-password" value={password} onChange={(event) => setPassword(event.currentTarget.value)} />
            </Field>
          )}
          {problem && <ProblemNotice problem={problem} />}
          <div className="flex justify-end gap-2 border-t border-[var(--border)] pt-4">
            <Button type="button" onClick={onClose} disabled={busy}>
              Cancel
            </Button>
            <Button type="submit" variant="primary" disabled={busy}>
              {busy ? 'Saving…' : by === 'sso' ? 'Register admin' : 'Create admin'}
            </Button>
          </div>
        </form>
      )}
    </Drawer>
  );
}

function PasswordDrawer({ admin, onClose, onSaved }: { admin: PlatformPrincipalSummary; onClose: () => void; onSaved: () => void }) {
  const send = useSend();
  const [password, setPassword] = useState('');
  const [checked, setChecked] = useState(false);
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<ShownProblem | null>(null);

  async function save(event: FormEvent) {
    event.preventDefault();
    setChecked(true);
    if (passwordError(password)) return;
    setBusy(true);
    setProblem(null);
    try {
      const done = await send(
        { title: 'Confirm and set password', effect: `This replaces the platform password for ${admin.name} and ends the sessions it created.` },
        () => putPlatformAdminPassword(admin.principal_id, { password }),
      );
      if (done) onSaved();
    } catch (cause) {
      setProblem(shownProblem(cause));
    } finally {
      setBusy(false);
    }
  }

  return (
    <Drawer
      open
      onOpenChange={(open) => !open && !busy && onClose()}
      title="Set password"
      subtitle={`Replace the platform password for ${admin.name}. Sessions using the previous password will end.`}
    >
      <form onSubmit={save} noValidate className="grid gap-4">
        <Field label="New password" hint="15–128 characters. Share it securely." error={checked && passwordError(password)}>
          <PasswordInput autoFocus autoComplete="new-password" value={password} onChange={(event) => setPassword(event.currentTarget.value)} />
        </Field>
        {problem && <ProblemNotice problem={problem} />}
        <div className="flex justify-end gap-2 border-t border-[var(--border)] pt-4">
          <Button type="button" onClick={onClose} disabled={busy}>
            Cancel
          </Button>
          <Button type="submit" variant="primary" disabled={busy}>
            {busy ? 'Saving…' : 'Save password'}
          </Button>
        </div>
      </form>
    </Drawer>
  );
}
