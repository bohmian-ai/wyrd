/**
 * Settings › Sign-in (`/t/$tenantKey/settings/sign-in`), matching
 * `design/new_style/sign-in`: the methods people use, the workspace policy, and
 * the guided company SSO setup over the server's candidate lifecycle. Three
 * reads start in one wave and fail on their own: the redacted connections, the
 * login policy with its lockout count, and the methods the login page offers.
 * Only an action that needs a missing answer is held back. Every change is
 * confirmed against the revisions on screen; a refused one rereads them.
 */
import { useState, type FormEvent, type ReactNode } from 'react';
import { Link, useNavigate, useSearch } from '@tanstack/react-router';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { ShieldCheck } from 'lucide-react';
import { HINT, Mark, PasswordInput, ROWS, ReadFailed, Refused, type Method } from '@spa/components/settings/controls';
import {
  Button,
  CONTROL,
  Checkbox,
  CopyButton,
  Field,
  Input,
  KeyValueList,
  LINK,
  Modal,
  Notice,
  Section,
  SelectMenu,
  StatusBadge,
  Textarea,
  cn,
} from '@spa/components/ui/core';
import type {
  ConnectionInput,
  HumanClientAuth,
  HumanConnectionView,
  HumanConnectionsResponse,
  LoginMethodsResponse,
  LoginPolicyView,
} from '@spa/generated/contracts';
import { issuerHost } from '@spa/lib/account';
import { fmtInstant } from '@spa/lib/format';
import {
  deleteHumanConnection,
  postConnectionActivate,
  postConnectionTest,
  postDeactivateConnection,
  putConnectionCandidate,
  putLoginPolicy,
} from '@spa/lib/http';
import { SpaHttpError, shownProblem } from '@spa/lib/problems';
import { currentData } from '@spa/lib/query';
import { humanConnectionsQueryOptions, invalidateSignIn, loginPolicyQueryOptions, methodsQueryOptions, queryKeys } from '@spa/lib/queries';
import { changeStep, type Setup } from '@spa/lib/sign-in';
import { useTenantSession } from './TenantLayout';

type Ending = 'deactivate' | 'remove';

const STEPS = ['Register', 'Connection', 'Test sign-in', 'Activate'];
const CLIENT_AUTH: readonly { value: HumanClientAuth; label: string }[] = [
  { value: 'SecretBasic', label: 'Secret in header (Basic)' },
  { value: 'SecretPost', label: 'Secret in request body' },
  { value: 'Public', label: 'Public client, no secret' },
];
const POLICY_UNKNOWN = 'Needs the workspace policy, which has not been read.';
const HEADED = '[&>header]:bg-[var(--surface-2)]';

const people = (count: number) => `${count} ${count === 1 ? 'person' : 'people'}`;
const isTested = (view: HumanConnectionView) =>
  view.tested_revision === view.revision && !!view.tested_until && Date.parse(view.tested_until) > Date.now();
const formatRoles = (map: HumanConnectionView['group_role_map']) =>
  Object.entries(map)
    .map(([group, roles]) => `${group} = ${roles.join(', ')}`)
    .join('\n');

/** Parse `group = role, role` lines, or `null` when a line names no group or no role. */
function parseRoles(source: string): Record<string, string[]> | null {
  const map: Record<string, string[]> = {};
  for (const line of source.split('\n').filter((each) => each.trim())) {
    const at = line.lastIndexOf('=');
    const group = line.slice(0, Math.max(at, 0)).trim();
    const roles = line
      .slice(at + 1)
      .split(',')
      .map((role) => role.trim())
      .filter(Boolean);
    if (!group || !roles.length) return null;
    map[group] = roles;
  }
  return map;
}

/** Reread the sign-in settings after a change, or after a conflict shows the page was out of date. */
function useSignInChanged() {
  const { tenant, principal_id: viewer } = useTenantSession();
  const queryClient = useQueryClient();
  const reread = () => invalidateSignIn(queryClient, tenant, viewer);
  const onError = (error: unknown) => {
    if (error instanceof SpaHttpError && error.status === 409) void reread();
  };
  return { reread, onError };
}

/** Why a sign-in change was refused, and what to do about the two refusals this page can explain. */
function ChangeRefused({ error }: { error: unknown }) {
  const { tenant } = useTenantSession();
  if (error == null) return null;
  const problem = shownProblem(error);
  const base = `/t/${encodeURIComponent(tenant)}`;
  return (
    <Refused problem={problem}>
      {problem.code === 'WYRD_AUTH_403_RECENT_LOGIN_REQUIRED' ? (
        <>
          <a className={LINK} href={`${base}/login?next=${encodeURIComponent(`${base}/settings/sign-in`)}`}>
            Sign in through company SSO
          </a>
          , then confirm again. Nothing was changed.
        </>
      ) : problem.code === 'WYRD_AUTH_409_CONNECTION_CONFLICT' ? (
        `${problem.detail || problem.title}. The page now shows the current settings; review them and try again. Nothing was changed.`
      ) : undefined}
    </Refused>
  );
}

function SettingRow({ mark, title, detail, children }: { mark: ReactNode; title: string; detail: ReactNode; children?: ReactNode }) {
  return (
    <div className="flex min-h-[67px] flex-wrap items-center gap-x-4 gap-y-2 px-[17px] py-3">
      <span className="w-4 shrink-0 text-[var(--muted)]">{mark}</span>
      <div className="min-w-0 flex-1 basis-[180px]">
        <h3 className="m-0 text-[14px] font-semibold text-[var(--text)]">{title}</h3>
        <p className="m-0 mt-0.5 text-[13px] text-[var(--muted)]">{detail}</p>
      </div>
      {children && <div className="flex flex-wrap items-center gap-3.5 text-[13px]">{children}</div>}
    </div>
  );
}

/** What stands in for one read's answer: its failure with its own Retry, or that it is still being read. */
function ReadState({ read, title, className }: { read: { data?: unknown; error: unknown; refetch: () => unknown }; title: string; className?: string }) {
  if (read.error) {
    return (
      <div className={className}>
        <ReadFailed read={read} title={title} />
      </div>
    );
  }
  return read.data ? null : (
    <p role="status" aria-busy="true" className={cn(HINT, className)}>
      Reading…
    </p>
  );
}

/** Password, Google and GitHub as the login page offers them. Methods that could not be read are unknown, not off. */
function MethodRows({ methods, required, failed }: { methods?: LoginMethodsResponse; required: boolean; failed: boolean }) {
  const rows: readonly (readonly [Method, string, string])[] = [
    ['password', 'Password', 'Username and password'],
    ['google', 'Google', 'Google account'],
    ['github', 'GitHub', 'GitHub account'],
  ];
  return rows.map(([method, title, detail]) => {
    const on = method === 'password' ? methods?.password : methods?.providers.some((provider) => provider === method);
    // A provider this deployment does not offer has no row, unless the policy or a failed read hides the answer.
    if (!on && method !== 'password' && !required && !failed) return null;
    const [tone, status] = required ? (['neutral', 'Off'] as const) : failed ? (['warn', 'Unknown'] as const) : on ? (['ok', 'Available'] as const) : (['neutral', methods ? 'Off' : 'Reading…'] as const);
    return (
      <SettingRow
        key={method}
        mark={<Mark method={method} />}
        title={title}
        detail={required ? 'Blocked by workspace policy' : failed ? 'The available methods could not be read' : detail}
      >
        <StatusBadge tone={tone}>{status}</StatusBadge>
      </SettingRow>
    );
  });
}

function ConnectionForm({ from, candidate, onSaved, onBack }: { from: HumanConnectionView | null; candidate: HumanConnectionView | null; onSaved: () => void; onBack: () => void }) {
  const { tenant, principal_id: viewer } = useTenantSession();
  const queryClient = useQueryClient();
  const { onError } = useSignInChanged();
  const [auth, setAuth] = useState<HumanClientAuth>(from?.client_auth ?? 'SecretBasic');
  const [rolesProblem, setRolesProblem] = useState<string>();
  const save = useMutation({
    // The submitted secret is dropped with this form rather than kept in the mutation cache.
    gcTime: 0,
    mutationFn: (input: ConnectionInput) => putConnectionCandidate(tenant, input),
    onSuccess: (staged) => {
      queryClient.setQueryData<HumanConnectionsResponse>(queryKeys.humanConnections(tenant, viewer), (held) => held && { ...held, candidate: staged });
      onSaved();
    },
    onError,
  });

  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (save.isPending) return;
    const form = new FormData(event.currentTarget);
    const text = (name: string) => String(form.get(name) ?? '').trim();
    const roles = parseRoles(text('groupRoles'));
    setRolesProblem(roles ? undefined : 'Write each line as group = role, role.');
    if (!roles) return;
    save.mutate({
      issuer: text('issuer'),
      client_id: text('clientId'),
      client_auth: auth,
      ...(auth === 'Public' ? {} : { client_secret: String(form.get('clientSecret')) }),
      claim_mapping: { subject: 'sub', email: text('emailClaim') || null, groups: text('groupsClaim') || null },
      group_role_map: roles,
      ...(candidate ? { expected_revision: candidate.revision } : {}),
    });
  }

  return (
    <form onSubmit={submit} className="grid gap-4">
      <ChangeRefused error={save.error} />
      <Field label="Issuer URL">
        <Input name="issuer" type="url" required defaultValue={from?.issuer} />
      </Field>
      <Field label="Client ID">
        <Input name="clientId" required defaultValue={from?.client_id} />
      </Field>
      {auth !== 'Public' && (
        <Field label="Client secret" hint="Wyrd encrypts the value and never shows it again.">
          <PasswordInput name="clientSecret" required autoComplete="off" />
        </Field>
      )}
      <div className="grid justify-items-start gap-1.5">
        <span className="text-[13px] font-medium">Client authentication</span>
        <SelectMenu ariaLabel="Client authentication" options={CLIENT_AUTH} value={auth} onChange={setAuth} />
      </div>
      <Field label="Email claim">
        <Input name="emailClaim" defaultValue={from ? (from.claim_mapping.email ?? '') : 'email'} />
      </Field>
      <Field label="Groups claim">
        <Input name="groupsClaim" defaultValue={from?.claim_mapping.groups ?? ''} />
      </Field>
      <Field label="Group roles" hint="One group = role, role per line." error={rolesProblem}>
        <Textarea name="groupRoles" rows={3} className="font-mono" defaultValue={from ? formatRoles(from.group_role_map) : ''} />
      </Field>
      <div className="flex justify-end gap-2">
        <Button type="button" onClick={onBack}>
          Back
        </Button>
        <Button type="submit" variant="primary" disabled={save.isPending}>
          {save.isPending ? 'Saving…' : 'Save details'}
        </Button>
      </div>
    </form>
  );
}

/** Proves the staged revision with one real provider sign-in, which opens in its own tab and starts no Wyrd session. */
function TestStep({ candidate, onEdit }: { candidate: HumanConnectionView; onEdit: () => void }) {
  const { tenant } = useTenantSession();
  const { reread, onError } = useSignInChanged();
  const [started, setStarted] = useState(false);
  const [checking, setChecking] = useState(false);
  const test = useMutation({
    mutationFn: async () => {
      // Opened during the press, before the request, so the browser does not block it.
      const tab = window.open('', '_blank');
      if (tab) tab.opener = null;
      try {
        const { authorization_url } = await postConnectionTest(tenant, { expected_revision: candidate.revision });
        (tab ?? window).location.assign(authorization_url);
      } catch (cause) {
        tab?.close();
        throw cause;
      }
    },
    onSuccess: () => setStarted(true),
    onError,
  });

  async function check() {
    setChecking(true);
    await reread();
    setChecking(false);
  }

  return (
    <>
      <ChangeRefused error={test.error} />
      <p className="m-0">Sign in at your provider to verify these details. The test does not create a Wyrd session.</p>
      {started && <Notice title="Finish signing in at your provider" detail="Return here when the provider reports that the test is complete." />}
      <div className="flex flex-wrap justify-end gap-2">
        <Button type="button" onClick={onEdit}>
          Edit details
        </Button>
        <Button type="button" disabled={checking} onClick={() => void check()}>
          {checking ? 'Checking…' : 'Check result'}
        </Button>
        <Button type="button" variant="primary" disabled={test.isPending} onClick={() => test.mutate()}>
          {test.isPending ? 'Starting…' : 'Test sign-in'}
        </Button>
      </div>
    </>
  );
}

function ActivateStep({ candidate, replacing, onEdit, onActivated }: { candidate: HumanConnectionView; replacing: boolean; onEdit: () => void; onActivated: () => void }) {
  const { tenant, tenant_name: name } = useTenantSession();
  const { reread, onError } = useSignInChanged();
  const activate = useMutation({
    // The recovery key is dropped with this form rather than kept in the mutation cache.
    gcTime: 0,
    mutationFn: (recovery_api_key: string) => postConnectionActivate(tenant, { expected_revision: candidate.revision, recovery_api_key }),
    onSuccess: () => {
      onActivated();
      void reread();
    },
    onError,
  });

  function submit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (!activate.isPending) activate.mutate(String(new FormData(event.currentTarget).get('recoveryApiKey')));
  }

  return (
    <form onSubmit={submit} className="grid gap-4">
      <ChangeRefused error={activate.error} />
      <Field label="Recovery API key" hint={`Use a ${name} service account key with permission to manage sign-in. Wyrd checks it and discards it.`}>
        <PasswordInput name="recoveryApiKey" required autoComplete="off" />
      </Field>
      <p className="m-0">
        {replacing
          ? 'Activation replaces the current connection. Sessions that signed in through it end immediately.'
          : 'Activation adds company SSO. Other sign-in methods stay available.'}
      </p>
      <div className="flex justify-end gap-2">
        <Button type="button" onClick={onEdit}>
          Edit details
        </Button>
        <Button type="submit" variant="primary" disabled={activate.isPending}>
          {activate.isPending ? 'Activating…' : 'Activate company SSO'}
        </Button>
      </div>
    </form>
  );
}

function SetupWizard({ connections, current, setup, go }: { connections: HumanConnectionsResponse; current: boolean; setup: Setup; go: (setup?: Setup) => void }) {
  const { tenant } = useTenantSession();
  const { reread, onError } = useSignInChanged();
  const active = connections.active ?? null;
  const candidate = connections.candidate ?? null;
  const callback = connections.callback_url;
  const step = setup === 'connection' ? 2 : candidate && setup === 'candidate' ? (isTested(candidate) ? 4 : 3) : 1;
  const discard = useMutation({
    mutationFn: (id: string) => deleteHumanConnection(tenant, id),
    onSuccess: async () => {
      await reread();
      go();
    },
    onError,
  });

  return (
    <Section
      title="Set up company SSO"
      padded={false}
      aria-label="Set up company SSO"
      className={HEADED}
      actions={
        <>
          {candidate && (
            <Button type="button" size="xs" disabled={discard.isPending || !current} onClick={() => discard.mutate(candidate.id)}>
              Discard candidate
            </Button>
          )}
          <Button type="button" size="xs" onClick={() => go()}>
            Close
          </Button>
        </>
      }
    >
      <ol className="m-0 flex list-none flex-wrap gap-x-7 gap-y-2 border-b border-[var(--border)] px-[17px] py-3 text-[13px]">
        {STEPS.map((label, index) => (
          <li key={label} aria-current={index + 1 === step ? 'step' : undefined} className={index + 1 === step ? 'font-semibold text-[var(--declare)]' : 'text-[var(--muted)]'}>
            {index + 1} {label}
          </li>
        ))}
      </ol>
      <div className="grid max-w-[620px] gap-4 p-[17px] text-[14px]">
        <ChangeRefused error={discard.error} />
        {step === 1 && (
          <>
            <p className="m-0">Register Wyrd as an OpenID Connect application with your identity provider. Use the redirect URI supplied by this deployment.</p>
            {callback ? (
              <Field label="Redirect URI">
                <span className="flex gap-2">
                  <Input readOnly value={callback} className="min-w-0 flex-1 font-mono" />
                  <CopyButton text={callback} className={CONTROL} />
                </span>
              </Field>
            ) : (
              <Notice tone="warn" title="No public address is configured" detail="The deployment operator must set Wyrd’s public URL before company SSO can be set up." />
            )}
            <div className="flex justify-end">
              <Button type="button" variant="primary" disabled={!callback} onClick={() => go('connection')}>
                I’ve registered it
              </Button>
            </div>
          </>
        )}
        {step === 2 && (
          <ConnectionForm
            key={candidate?.revision ?? 'new'}
            from={candidate ?? active}
            candidate={candidate}
            onSaved={() => go('candidate')}
            onBack={() => go(candidate ? 'candidate' : 'register')}
          />
        )}
        {candidate && step > 2 && (
          <>
            <KeyValueList
              items={[
                { label: 'Issuer', value: candidate.issuer, mono: true },
                { label: 'Client ID', value: candidate.client_id, mono: true },
                {
                  label: 'Test',
                  value:
                    step === 4 ? (
                      <StatusBadge tone="ok">Test passed · activate before {fmtInstant(Date.parse(candidate.tested_until ?? ''))}</StatusBadge>
                    ) : (
                      <StatusBadge tone="warn">Not tested</StatusBadge>
                    ),
                },
              ]}
            />
            {step === 3 ? (
              <TestStep key={candidate.revision} candidate={candidate} onEdit={() => go('connection')} />
            ) : (
              <ActivateStep key={candidate.revision} candidate={candidate} replacing={!!active} onEdit={() => go('connection')} onActivated={() => go()} />
            )}
          </>
        )}
      </div>
    </Section>
  );
}

/** Confirms requiring company SSO, or allowing other methods again, against the policy and connection on screen. */
function PolicyDialog({ policy, onClose }: { policy: LoginPolicyView; onClose: () => void }) {
  const { tenant, tenant_name: name, principal_id: viewer } = useTenantSession();
  const queryClient = useQueryClient();
  const { reread, onError } = useSignInChanged();
  // The acknowledgement covers one lockout count at one revision, so a reread policy must be acknowledged again.
  const shown = `${policy.revision}:${policy.connection?.revision}:${policy.users_without_company_identity}`;
  const [acknowledged, setAcknowledged] = useState<string>();
  const required = policy.require_company_sso;
  const locked = policy.users_without_company_identity;
  const change = useMutation({
    mutationFn: () =>
      putLoginPolicy(tenant, { require_company_sso: !required, expected_revision: policy.revision, expected_connection: policy.connection ?? null }),
    onSuccess: (next) => {
      queryClient.setQueryData(queryKeys.loginPolicy(tenant, viewer), next);
      onClose();
      void reread();
    },
    onError,
  });

  return (
    <Modal
      open
      onOpenChange={(open) => !open && !change.isPending && onClose()}
      title={required ? 'Allow other sign-in methods?' : 'Require company SSO?'}
      footer={
        <>
          <Button type="button" disabled={change.isPending} onClick={onClose}>
            Cancel
          </Button>
          <Button type="button" variant={required ? 'primary' : 'danger'} disabled={acknowledged !== shown || change.isPending} onClick={() => change.mutate()}>
            {change.isPending ? 'Saving…' : required ? 'Allow other methods' : 'Require company SSO'}
          </Button>
        </>
      }
    >
      <div className="grid gap-3.5 text-[14px]">
        <ChangeRefused error={change.error} />
        {required ? (
          <p className="m-0">Available password and social methods will work again. Previously ended sessions stay closed.</p>
        ) : (
          <>
            {locked > 0 && <Notice tone="warn" title={`${people(locked)} will lose access to ${name}.`} />}
            <p className="m-0">Password, Google and GitHub sign-in will stop. Existing sessions using these methods will end. API keys are unaffected.</p>
            <p className="m-0">If the provider goes offline, other methods stay blocked.</p>
          </>
        )}
        <p className="m-0">You must have signed in through company SSO within the last five minutes.</p>
        <Checkbox
          checked={acknowledged === shown}
          onChange={(event) => setAcknowledged(event.currentTarget.checked ? shown : undefined)}
          label={
            required
              ? 'I understand other methods will be available.'
              : locked > 0
                ? `I understand that ${people(locked)} will lose access.`
                : 'I understand other sign-in methods will stop.'
          }
        />
      </div>
    </Modal>
  );
}

function EndingDialog({ ending, active, required, settled, onClose }: { ending: Ending; active: HumanConnectionView; required: boolean; settled: boolean; onClose: () => void }) {
  const { tenant } = useTenantSession();
  const { reread, onError } = useSignInChanged();
  const end = useMutation({
    mutationFn: () => (ending === 'remove' ? deleteHumanConnection(tenant, active.id) : postDeactivateConnection(tenant)),
    onSuccess: () => {
      onClose();
      void reread();
    },
    onError,
  });
  const action = ending === 'remove' ? 'Remove company SSO' : 'Deactivate company SSO';
  return (
    <Modal
      open
      onOpenChange={(open) => !open && !end.isPending && onClose()}
      title={`${action}?`}
      footer={
        <>
          <Button type="button" disabled={end.isPending} onClick={onClose}>
            Cancel
          </Button>
          <Button type="button" variant="danger" disabled={end.isPending || !settled} onClick={() => end.mutate()}>
            {end.isPending ? 'Saving…' : action}
          </Button>
        </>
      }
    >
      <div className="grid gap-3.5 text-[14px]">
        <ChangeRefused error={end.error} />
        <p className="m-0">
          People can no longer sign in through {issuerHost(active.issuer)}. Company sessions end immediately.
          {ending === 'remove' && ' The connection and its client secret will be deleted.'}
        </p>
        {required && <Notice tone="warn" title="Company SSO remains required" detail="Members will be unable to sign in." />}
      </div>
    </Modal>
  );
}

function DetailsDialog({ active, onReplace, onClose }: { active: HumanConnectionView; onReplace: (() => void) | null; onClose: () => void }) {
  const roles = formatRoles(active.group_role_map);
  return (
    <Modal
      open
      onOpenChange={(open) => !open && onClose()}
      title="Company SSO"
      footer={
        <>
          {onReplace && (
            <Button type="button" onClick={onReplace}>
              Replace connection
            </Button>
          )}
          <Button type="button" onClick={onClose}>
            Done
          </Button>
        </>
      }
    >
      <KeyValueList
        items={[
          { label: 'Issuer', value: active.issuer, mono: true },
          { label: 'Client ID', value: active.client_id, mono: true },
          { label: 'Client secret', value: active.client_auth === 'Public' ? 'None, public client' : 'Stored, never shown' },
          { label: 'Group roles', value: roles ? <span className="whitespace-pre-line">{roles}</span> : 'None', mono: !!roles },
          { label: 'Updated', value: fmtInstant(Date.parse(active.updated_at)) },
        ]}
      />
    </Modal>
  );
}

export default function SignInPage() {
  const { tenant, tenant_name: name, principal_id: viewer } = useTenantSession();
  const navigate = useNavigate();
  const { setup } = useSearch({ strict: false }) as { setup?: Setup };
  const [dialog, setDialog] = useState<'details' | 'policy' | Ending | null>(null);
  const connections = useQuery(humanConnectionsQueryOptions(tenant, viewer));
  const policyRead = useQuery(loginPolicyQueryOptions(tenant, viewer));
  const methods = useQuery(methodsQueryOptions(tenant));

  const go = (next?: Setup) => {
    setDialog(null);
    void navigate({ to: `/t/${encodeURIComponent(tenant)}/settings/sign-in`, search: { setup: next } as never, resetScroll: false });
  };
  const close = () => setDialog(null);
  const policy = currentData(policyRead);
  const known = currentData(connections);
  const active = known?.active ?? null;
  const candidate = known?.candidate ?? null;
  // Ending company sign-in carries no revision for the server to check, so it waits for any reread to settle.
  const settled = !!policy && !!known && policyRead.fetchStatus === 'idle' && connections.fetchStatus === 'idle';
  // A confirmation closes with the answer it was made against, and does not reopen by itself.
  if ((dialog === 'policy' && !policy) || (dialog === 'details' && !active) || ((dialog === 'deactivate' || dialog === 'remove') && !(policy && active))) setDialog(null);
  const replace = active && known ? changeStep(known, active) : null;
  const required = policy?.require_company_sso ?? false;
  const locked = policy?.users_without_company_identity ?? 0;
  const [tone, status] = policy ? (policy.ready ? (['ok', 'Active'] as const) : (['warn', 'Unavailable'] as const)) : (['neutral', policyRead.error ? 'Unknown' : 'Reading…'] as const);

  return (
    <div className="mx-auto grid max-w-[1008px] gap-4 px-6 pt-7 pb-10">
      <header className="mb-1">
        <h1 className="m-0 text-[21px] font-semibold tracking-[-0.03em] text-[var(--text)]">Sign-in</h1>
        <p className="m-0 mt-1.5 text-[13px] text-[var(--muted)]">{required ? `${name} requires company SSO.` : `Manage how people sign in to ${name}.`}</p>
      </header>
      {setup ? (
        <>
          <ReadState read={connections} title="The company connection could not be read" />
          {connections.data && <SetupWizard connections={connections.data} current={!connections.isError && connections.fetchStatus === 'idle'} setup={setup} go={go} />}
        </>
      ) : (
        <>
          <Section title="Sign-in methods" padded={false} aria-label="Sign-in methods" className={HEADED} actions={<span className={HINT}>{name}</span>}>
            <div className={ROWS}>
              <ReadState read={connections} title="The company connection could not be read" className="px-[17px] py-3" />
              {known && (
                <SettingRow
                  mark={<Mark method="sso" />}
                  title="Company SSO"
                  detail={active ? `${issuerHost(active.issuer)} · OpenID Connect` : candidate ? 'Setup in progress' : 'Connect your identity provider'}
                >
                  {active ? (
                    <>
                      <StatusBadge tone={tone}>{status}</StatusBadge>
                      <Button type="button" onClick={() => setDialog('details')}>
                        Details
                      </Button>
                    </>
                  ) : (
                    !candidate && (
                      <Button type="button" variant="primary" onClick={() => go('register')}>
                        Set up
                      </Button>
                    )
                  )}
                </SettingRow>
              )}
              {candidate && (
                <SettingRow mark={null} title={active ? 'Replacement connection' : 'Staged connection'} detail={`${issuerHost(candidate.issuer)} · Client ID ${candidate.client_id}`}>
                  <StatusBadge tone={isTested(candidate) ? 'ok' : 'warn'}>{isTested(candidate) ? 'Test passed' : 'Not tested'}</StatusBadge>
                  <Button type="button" variant="primary" onClick={() => go('candidate')}>
                    Continue
                  </Button>
                </SettingRow>
              )}
              {methods.error && (
                <div className="px-[17px] py-3">
                  <ReadFailed read={methods} title="The other sign-in methods could not be read" />
                </div>
              )}
              <MethodRows methods={methods.data} required={required} failed={methods.isError} />
            </div>
          </Section>

          <Section title="Workspace policy" padded={false} aria-label="Workspace policy" className={HEADED}>
            <ReadState read={policyRead} title="The workspace policy could not be read" className="px-[17px] py-3" />
            {policy && (
              <SettingRow
                mark={<ShieldCheck size={16} aria-hidden="true" />}
                title="Require company SSO"
                detail={
                  required
                    ? 'Members must sign in through your company.'
                    : policy.connection
                      ? 'Optional · Members can use any available method.'
                      : 'Set up and test a company connection first.'
                }
              >
                {policy.connection && (required || policy.ready) ? (
                  <Button type="button" onClick={() => setDialog('policy')}>
                    {required ? 'Allow other methods' : 'Require SSO'}
                  </Button>
                ) : (
                  <span className="text-[var(--muted)]">Requires active SSO</span>
                )}
              </SettingRow>
            )}
            {policy?.connection && !required && locked > 0 && (
              <Notice
                tone="warn"
                title={`${people(locked)} could lose access`}
                detail="They haven’t linked a company identity. A matching email address won’t link their accounts."
                className="rounded-none border-x-0 border-b-0 px-[17px]"
              >
                <Link to={`/t/${encodeURIComponent(tenant)}/settings/people`} className={LINK}>
                  Review people
                </Link>
              </Notice>
            )}
          </Section>

          {active && (
            <details>
              <summary className={cn(LINK, 'w-fit text-[var(--muted)]')}>Connection management</summary>
              <div className={cn(ROWS, 'mt-3 rounded-md border border-[var(--border)]')}>
                {/* Both consequences depend on whether company SSO is required, so neither is offered until that is known. */}
                <SettingRow mark={null} title="Deactivate company SSO" detail={!policy ? POLICY_UNKNOWN : required ? 'Turn off the requirement first.' : 'Ends existing company sessions.'}>
                  <Button type="button" variant="danger" disabled={!settled || required} onClick={() => setDialog('deactivate')}>
                    Deactivate
                  </Button>
                </SettingRow>
                <SettingRow mark={null} title="Remove connection" detail={policy ? 'Deletes the connection and its client secret.' : POLICY_UNKNOWN}>
                  <Button type="button" variant="danger" disabled={!settled} onClick={() => setDialog('remove')}>
                    Remove
                  </Button>
                </SettingRow>
              </div>
            </details>
          )}
        </>
      )}
      {policy && dialog === 'policy' && <PolicyDialog policy={policy} onClose={close} />}
      {active && dialog === 'details' && <DetailsDialog active={active} onReplace={replace && (() => go(replace))} onClose={close} />}
      {active && policy && (dialog === 'deactivate' || dialog === 'remove') && <EndingDialog ending={dialog} active={active} required={required} settled={settled} onClose={close} />}
    </div>
  );
}
