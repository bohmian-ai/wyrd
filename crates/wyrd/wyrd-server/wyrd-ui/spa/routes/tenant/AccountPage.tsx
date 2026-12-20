/**
 * Account page (`/t/$tenantKey/settings/account`) matching `design/new_style/account/review.md`.
 * Cold-load budget: once the selected session resolves `principal_id`, launches
 * all 4 reads in parallel in ONE wave (0 Bifrost, 0 `/access/counts`):
 *   1. profile (`GET /v1/tenants/{tenantKey}/principals/me`) — shared with WorkspaceShell
 *   2. credentials page (`GET /v1/tenants/{tenantKey}/principals/{principalId}/credentials?limit=50`)
 *   3. auth methods (`GET /auth/browser/methods?tenant={tenantKey}`)
 *   4. live session enumeration (`GET /auth/browser/session`)
 * Changing `?after=<cursor>` re-fetches ONLY the credentials page.
 */
import { useEffect, useState, type FormEvent } from 'react';
import { Link, useSearch } from '@tanstack/react-router';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import {
  DEFAULT_KEY_LIFETIME_DAYS,
  IDENTITY_SOURCE_LABEL,
  KEY_PILL,
  MAX_KEY_LIFETIME_DAYS,
  PROVIDER_LABEL,
  formatAccountTimestamp,
  isValidKeyLifetimeDays,
  keyLifetimeSeconds,
  keyState,
} from '$lib/account';
import type { CredentialMetadata, IssuedCredential } from '$lib/browser-contracts';
import { RecoveryEmail } from '~/components/settings/RecoveryEmail';
import { HINT, IssuedKey, PasswordInput, Pill, ROWS, Row } from '~/components/settings/controls';
import {
  Button,
  Checkbox,
  EmptyState,
  Field,
  Input,
  LINK,
  MONO,
  Modal,
  Notice,
  PageHeader,
  ProblemNotice,
  Section,
  TD,
  cn,
} from '~/components/ui/core';
import { SpaHttpError, type ShownProblem } from '../../lib/problems';
import {
  credentialsQueryOptions,
  methodsQueryOptions,
  profileQueryOptions,
  selectedSessionQueryOptions,
  sessionListQueryOptions,
} from '../../lib/queries';
import { sameOriginJson, type SessionController } from '../../lib/session';
import { useTenantLogout, useTenantSession } from './TenantLayout';

const STAMP = cn(TD, 'whitespace-nowrap font-mono text-[12px] text-[var(--muted)]');

export default function AccountPage({ controller }: { controller: SessionController }) {
  const session = useTenantSession();
  const logout = useTenantLogout();
  const queryClient = useQueryClient();
  const search = useSearch({ strict: false }) as { after?: string };
  const after = typeof search.after === 'string' && search.after ? search.after : null;
  const tenantKey = session.tenant;
  const principalId = session.principal_id;
  const base = `/t/${encodeURIComponent(tenantKey)}`;

  // All 4 Account reads start concurrently in ONE parallel wave after session resolves.
  const profileQuery = useQuery(profileQueryOptions(tenantKey, principalId));
  const credentialsQuery = useQuery(credentialsQueryOptions(tenantKey, principalId, after));
  const methodsQuery = useQuery(methodsQueryOptions(tenantKey));
  const sessionsQuery = useQuery(sessionListQueryOptions(tenantKey, principalId));

  // Dialog & transient one-time secret state (never stored in cache, URL, storage, or history).
  const [issuedSecret, setIssuedSecret] = useState<IssuedCredential | null>(null);
  const [createOpen, setCreateOpen] = useState(false);
  const [keyName, setKeyName] = useState('');
  const [keyDays, setKeyDays] = useState(String(DEFAULT_KEY_LIFETIME_DAYS));
  const [selectedScopes, setSelectedScopes] = useState<string[]>([]);
  const [createBusy, setCreateBusy] = useState(false);
  const [createProblem, setCreateProblem] = useState<ShownProblem | null>(null);

  const [revokeTarget, setRevokeTarget] = useState<CredentialMetadata | null>(null);
  const [revokeBusy, setRevokeBusy] = useState(false);
  const [revokeNotice, setRevokeNotice] = useState<string | null>(null);

  const [passwordOpen, setPasswordOpen] = useState(false);
  const [currentPassword, setCurrentPassword] = useState('');
  const [newPassword, setNewPassword] = useState('');
  const [passwordBusy, setPasswordBusy] = useState(false);
  const [passwordProblem, setPasswordProblem] = useState<ShownProblem | null>(null);

  const [actionProblem, setActionProblem] = useState<ShownProblem | null>(null);
  const [switchBusy, setSwitchBusy] = useState<string | null>(null);

  // Clear sensitive one-time secret whenever identity or controller version changes.
  useEffect(() => {
    setIssuedSecret(null);
    setCreateOpen(false);
    setRevokeTarget(null);
    setPasswordOpen(false);
    setCurrentPassword('');
    setNewPassword('');
  }, [tenantKey, principalId]);

  // Confirmed 401 on Account-owned reads triggers session expiry; 403/404 evicts ONLY that resource.
  // Shared `profileQuery` expiry/refusal is owned exclusively by `TenantLayout`.
  useEffect(() => {
    const errors = [
      { error: credentialsQuery.error, key: credentialsQueryOptions(tenantKey, principalId, after).queryKey },
      { error: methodsQuery.error, key: methodsQueryOptions(tenantKey).queryKey },
      { error: sessionsQuery.error, key: sessionListQueryOptions(tenantKey, principalId).queryKey },
    ];
    for (const item of errors) {
      if (!(item.error instanceof SpaHttpError)) continue;
      if (item.error.kind === 'unauthenticated') {
        if (!controller.hidden) {
          controller.resetForIdentityChange({ tenant: tenantKey, event: 'expired', broadcast: true });
          window.location.replace(`${base}/login?next=${encodeURIComponent(`${base}/settings/account`)}`);
        }
        return;
      }
      if (item.error.kind === 'refused') {
        controller.evictQuery(item.key);
      }
    }
  }, [after, base, controller, credentialsQuery.error, methodsQuery.error, principalId, sessionsQuery.error, tenantKey]);

  function handleExpired() {
    setIssuedSecret(null);
    setCreateOpen(false);
    setRevokeTarget(null);
    setPasswordOpen(false);
    setCurrentPassword('');
    setNewPassword('');
    controller.resetForIdentityChange({ tenant: tenantKey, event: 'expired', broadcast: true });
    window.location.replace(`${base}/login?next=${encodeURIComponent(`${base}/settings/account`)}`);
  }

  const profile = profileQuery.data;
  const profileProblem = profileQuery.error instanceof SpaHttpError ? profileQuery.error.problem : null;
  const keys = credentialsQuery.data;
  const keysProblem = credentialsQuery.error instanceof SpaHttpError ? credentialsQuery.error.problem : null;
  const methodsProblem = methodsQuery.error instanceof SpaHttpError ? methodsQuery.error.problem : null;
  const sessionsProblem = sessionsQuery.error instanceof SpaHttpError ? sessionsQuery.error.problem : null;
  const recoveryEnabled = methodsQuery.data?.email_discovery ?? false;
  const liveSessions = sessionsQuery.data ?? [session];

  function toggleScope(scope: string) {
    setSelectedScopes((prev) => (prev.includes(scope) ? prev.filter((item) => item !== scope) : [...prev, scope]));
  }

  async function submitCreateKey(event: FormEvent) {
    event.preventDefault();
    const days = Number(keyDays);
    if (!isValidKeyLifetimeDays(days)) {
      setCreateProblem({
        status: 400,
        code: 'WYRD_SPEC_400_VALIDATION',
        title: 'Invalid lifetime',
        remediation: `Enter a whole number of days from 1 to ${MAX_KEY_LIFETIME_DAYS}.`,
      });
      return;
    }
    if (selectedScopes.length === 0) {
      setCreateProblem({
        status: 400,
        code: 'WYRD_SPEC_400_VALIDATION',
        title: 'Select at least one permission',
        remediation: 'Choose the explicit permissions this personal key may use.',
      });
      return;
    }
    setCreateBusy(true);
    setCreateProblem(null);
    setRevokeNotice(null);
    try {
      const issued = await sameOriginJson<IssuedCredential>(
        `/v1/tenants/${encodeURIComponent(tenantKey)}/principals/${encodeURIComponent(principalId)}/credentials`,
        {
          method: 'POST',
          body: {
            name: keyName.trim(),
            permission_ceiling: selectedScopes,
            expires_in: keyLifetimeSeconds(days),
          },
        },
      );
      setIssuedSecret({ id: issued.id, credential: issued.credential });
      setCreateOpen(false);
      setKeyName('');
      setKeyDays(String(DEFAULT_KEY_LIFETIME_DAYS));
      setSelectedScopes([]);
      await queryClient.invalidateQueries({ queryKey: ['tenant', tenantKey, principalId, 'credentials'] });
    } catch (cause) {
      if (cause instanceof SpaHttpError && cause.kind === 'unauthenticated') {
        handleExpired();
        return;
      }
      setCreateProblem(cause instanceof SpaHttpError ? cause.problem : { status: 503, title: 'Unable to create key', remediation: 'Try again later.' });
    } finally {
      setCreateBusy(false);
    }
  }

  async function confirmRevoke() {
    if (!revokeTarget) return;
    setRevokeBusy(true);
    setActionProblem(null);
    try {
      await sameOriginJson<void>(
        `/v1/tenants/${encodeURIComponent(tenantKey)}/principals/${encodeURIComponent(principalId)}/credentials/${encodeURIComponent(revokeTarget.id)}`,
        { method: 'DELETE' },
      );
      setRevokeNotice(revokeTarget.name ?? revokeTarget.prefix);
      setRevokeTarget(null);
      await queryClient.invalidateQueries({ queryKey: ['tenant', tenantKey, principalId, 'credentials'] });
    } catch (cause) {
      if (cause instanceof SpaHttpError && cause.kind === 'unauthenticated') {
        handleExpired();
        return;
      }
      setActionProblem(cause instanceof SpaHttpError ? cause.problem : { status: 503, title: 'Unable to revoke key', remediation: 'Try again later.' });
      setRevokeTarget(null);
    } finally {
      setRevokeBusy(false);
    }
  }

  async function submitPasswordChange(event: FormEvent) {
    event.preventDefault();
    setPasswordBusy(true);
    setPasswordProblem(null);
    try {
      await sameOriginJson<void>('/auth/browser/password/change', {
        method: 'POST',
        body: { tenant: tenantKey, current_password: currentPassword, new_password: newPassword },
      });
      setCurrentPassword('');
      setNewPassword('');
      setIssuedSecret(null);
      controller.resetForIdentityChange({ tenant: tenantKey, event: 'password-changed', broadcast: true });
      window.location.replace(`${base}/login`);
    } catch (cause) {
      if (cause instanceof SpaHttpError && cause.kind === 'unauthenticated') {
        handleExpired();
        return;
      }
      setPasswordBusy(false);
      setPasswordProblem(cause instanceof SpaHttpError ? cause.problem : { status: 503, title: 'Unable to change password', remediation: 'Try again later.' });
    }
  }

  async function handleSwitchWorkspace(targetTenant: string) {
    if (targetTenant === tenantKey) return;
    setSwitchBusy(targetTenant);
    setActionProblem(null);
    try {
      const targetSession = await controller.queryClient.fetchQuery(selectedSessionQueryOptions(targetTenant));
      // Workspace navigation stays local to this tab so independent tabs in the source workspace keep their work.
      setIssuedSecret(null);
      controller.resetForIdentityChange({ tenant: tenantKey, event: 'switch', broadcast: false });
      const dest = targetSession ? `/t/${encodeURIComponent(targetTenant)}` : `/t/${encodeURIComponent(targetTenant)}/login`;
      window.location.assign(dest);
    } catch (cause) {
      setSwitchBusy(null);
      if (cause instanceof SpaHttpError && cause.kind === 'unauthenticated') {
        setIssuedSecret(null);
        controller.resetForIdentityChange({ tenant: tenantKey, event: 'switch', broadcast: false });
        window.location.assign(`/t/${encodeURIComponent(targetTenant)}/login`);
        return;
      }
      setActionProblem(cause instanceof SpaHttpError ? cause.problem : { status: 503, title: 'Unable to switch workspace', remediation: 'Try again later.' });
    }
  }

  async function handleSignOut() {
    setActionProblem(null);
    const result = await logout();
    if (!result.ok) {
      setActionProblem(result.problem);
      return;
    }
    setIssuedSecret(null);
  }

  return (
    <>
      <PageHeader title="Your account" description={`How you sign in to ${session.tenant_name}.`} />
      <div className="grid max-w-[1120px] gap-4 p-6">
        {actionProblem && <ProblemNotice problem={actionProblem} />}

        {profileProblem?.status === 403 ? (
          <Notice
            tone="warn"
            title="Account settings are for Users"
            detail="This session does not have access to personal profile settings."
            code={profileProblem.code}
          />
        ) : profileProblem ? (
          <Section title="Profile" aria-label="Profile" data-testid="profile">
            <div className="grid gap-3">
              <ProblemNotice problem={profileProblem} />
              <div>
                <Button type="button" size="xs" onClick={() => void profileQuery.refetch()}>
                  Retry
                </Button>
              </div>
            </div>
          </Section>
        ) : !profile ? (
          <Section title="Profile" aria-label="Profile" data-testid="profile">
            <p role="status" aria-busy="true" className="m-0 text-[13px] text-[var(--muted)]">
              Loading profile…
            </p>
          </Section>
        ) : (
          <Section title="Profile" padded={false} aria-label="Profile" data-testid="profile">
            <div className={ROWS}>
              <Row
                title="Name"
                detail={profile.authentication === 'password' ? 'Your username.' : `From ${IDENTITY_SOURCE_LABEL[profile.authentication]}; updates each time you sign in.`}
              >
                {profile.display_name ?? profile.username ?? profile.email ?? '—'}
              </Row>
              {profile.email && <Row title="Email">{profile.email}</Row>}
              <Row
                title="Signs in with"
                detail={profile.authentication !== 'password' ? 'Wyrd never links accounts by matching email.' : undefined}
              >
                <Pill tone="ok" label={PROVIDER_LABEL[profile.authentication]} />
              </Row>
            </div>
          </Section>
        )}

        {profile?.authentication === 'password' && (
          <Section
            title="Password"
            description="Changing your password signs you out everywhere you use it."
            actions={
              <Button type="button" onClick={() => setPasswordOpen(true)}>
                Change password
              </Button>
            }
          >
            <p className={HINT}>Requires your current password. API keys keep working.</p>
            <Modal
              open={passwordOpen}
              onOpenChange={(open) => {
                setPasswordOpen(open);
                if (!open) {
                  setPasswordProblem(null);
                  setCurrentPassword('');
                  setNewPassword('');
                }
              }}
              title="Change password"
              subtitle="All active local sessions will be signed out after saving."
            >
              <form onSubmit={submitPasswordChange} className="grid gap-3">
                {passwordProblem && <ProblemNotice problem={passwordProblem} />}
                <Field label="Current password">
                  <PasswordInput
                    name="currentPassword"
                    required
                    autoComplete="current-password"
                    value={currentPassword}
                    onChange={(event) => setCurrentPassword(event.currentTarget.value)}
                  />
                </Field>
                <Field label="New password" hint="15 to 128 characters.">
                  <PasswordInput
                    name="newPassword"
                    required
                    autoComplete="new-password"
                    value={newPassword}
                    onChange={(event) => setNewPassword(event.currentTarget.value)}
                  />
                </Field>
                <div className="flex justify-end gap-2">
                  <Button type="button" onClick={() => setPasswordOpen(false)}>
                    Cancel
                  </Button>
                  <Button type="submit" variant="primary" disabled={passwordBusy}>
                    {passwordBusy ? 'Saving…' : 'Change password'}
                  </Button>
                </div>
              </form>
            </Modal>
          </Section>
        )}

        {recoveryEnabled ? (
          <RecoveryEmail tenant={tenantKey} modal onUnauthenticated={handleExpired} />
        ) : methodsProblem ? (
          <Section title="Recovery email" aria-label="Recovery email">
            <div className="grid gap-3">
              <ProblemNotice problem={methodsProblem} />
              <div>
                <Button type="button" size="xs" onClick={() => void methodsQuery.refetch()}>
                  Retry
                </Button>
              </div>
            </div>
          </Section>
        ) : null}

        <Section
          title="API keys"
          description={`Personal keys for ${session.tenant_name}, limited to the permissions you select.`}
          padded={false}
          actions={
            <Button
              type="button"
              variant="primary"
              disabled={!profile || profile.permissions.length === 0}
              onClick={() => {
                setCreateProblem(null);
                setCreateOpen(true);
              }}
            >
              Create key
            </Button>
          }
        >
          {(issuedSecret || revokeNotice) && (
            <div className="grid gap-3 border-b border-[var(--border-soft)] p-4">
              {issuedSecret && <IssuedKey credential={issuedSecret.credential} onDismiss={() => setIssuedSecret(null)} />}
              {revokeNotice && <Notice tone="ok" title="Key revoked" detail={`Revoked ${revokeNotice}.`} />}
            </div>
          )}

          <div className="overflow-x-auto">
            {keysProblem ? (
              <div className="grid gap-3 p-4">
                <ProblemNotice problem={keysProblem} />
                <div>
                  <Button type="button" size="xs" onClick={() => void credentialsQuery.refetch()}>
                    Retry
                  </Button>
                </div>
              </div>
            ) : !keys ? (
              <EmptyState title="Reading keys…" />
            ) : keys.credentials.length > 0 ? (
              <table aria-label="API keys" className="w-full min-w-[780px] border-collapse">
                <thead>
                  <tr>
                    {['Name / prefix', 'Permissions', 'Created', 'Expires', 'Last used', 'Status', ''].map((col) => (
                      <th key={col} className="px-3 font-medium">
                        {col}
                      </th>
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {keys.credentials.map((key) => (
                    <tr key={key.id}>
                      <td className={TD}>
                        <div data-testid="credential-name" className="font-medium text-[var(--text)]">
                          {key.name ?? '—'}
                        </div>
                        <div title={key.prefix} className={cn(MONO, 'max-w-[220px] truncate text-[11px] text-[var(--muted)]')}>
                          {key.prefix}
                        </div>
                      </td>
                      <td className={cn(TD, MONO, 'whitespace-nowrap')}>
                        {key.permission_ceiling && key.permission_ceiling.length > 0
                          ? key.permission_ceiling.map((scope) => <div key={scope}>{scope}</div>)
                          : '—'}
                      </td>
                      <td className={STAMP}>{formatAccountTimestamp(key.created_at)}</td>
                      <td className={STAMP}>{formatAccountTimestamp(key.expires_at)}</td>
                      <td className={STAMP}>{formatAccountTimestamp(key.last_used_at)}</td>
                      <td className={TD}>
                        <Pill {...KEY_PILL[keyState(key)]} />
                      </td>
                      <td className={cn(TD, 'text-right')}>
                        {!key.revoked_at && (
                          <Button
                            type="button"
                            size="xs"
                            aria-label={`Revoke ${key.name ?? key.prefix}`}
                            onClick={() => setRevokeTarget(key)}
                          >
                            Revoke
                          </Button>
                        )}
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            ) : (
              <EmptyState title="No keys yet" description="Create a personal API key to call Wyrd from scripts or the CLI." />
            )}
          </div>

          {(after !== null || keys?.next_cursor) && (
            <div className="flex gap-4 border-t border-[var(--border-soft)] px-4 py-3">
              {after !== null && (
                <Link to={`${base}/settings/account`} search={{}} className={LINK}>
                  Newest keys
                </Link>
              )}
              {keys?.next_cursor && (
                <Link
                  to={`${base}/settings/account`}
                  search={{ after: keys.next_cursor }}
                  className={LINK}
                >
                  Older keys
                </Link>
              )}
            </div>
          )}

          <Modal
            open={createOpen}
            onOpenChange={(open) => {
              setCreateOpen(open);
              if (!open) {
                setCreateProblem(null);
              }
            }}
            title="Create personal API key"
            subtitle={`Scoped to ${session.tenant_name}. Creating a key requires a human sign-in within the last five minutes.`}
          >
            <form onSubmit={submitCreateKey} className="grid gap-3">
              {createProblem && <ProblemNotice problem={createProblem} />}
              <Field label="Name">
                <Input
                  name="name"
                  required
                  maxLength={64}
                  autoComplete="off"
                  value={keyName}
                  onChange={(event) => setKeyName(event.currentTarget.value)}
                />
              </Field>
              <Field label="Expires after (days)" hint={`1 to ${MAX_KEY_LIFETIME_DAYS} days (default ${DEFAULT_KEY_LIFETIME_DAYS}).`}>
                <Input
                  className="w-28"
                  type="number"
                  name="days"
                  required
                  min={1}
                  max={MAX_KEY_LIFETIME_DAYS}
                  value={keyDays}
                  onChange={(event) => setKeyDays(event.currentTarget.value)}
                />
              </Field>
              <fieldset className="m-0 grid min-w-0 gap-1.5 border-0 p-0">
                <legend className="mb-1 p-0 text-[12.5px] font-medium text-[var(--text)]">Permissions this key may use</legend>
                <div className="grid grid-cols-[repeat(auto-fill,minmax(200px,1fr))] gap-x-4 gap-y-1.5">
                  {(profile?.permissions ?? []).map((permission) => (
                    <Checkbox
                      key={permission}
                      name="permission"
                      value={permission}
                      checked={selectedScopes.includes(permission)}
                      onChange={() => toggleScope(permission)}
                      label={<span className={MONO}>{permission}</span>}
                    />
                  ))}
                </div>
              </fieldset>
              <p className={HINT}>The secret is displayed once and never stored in browser caches, URLs, or storage.</p>
              <div className="flex justify-end gap-2">
                <Button type="button" onClick={() => setCreateOpen(false)}>
                  Cancel
                </Button>
                <Button type="submit" variant="primary" disabled={createBusy}>
                  {createBusy ? 'Creating…' : 'Create key'}
                </Button>
              </div>
            </form>
          </Modal>

          <Modal
            open={Boolean(revokeTarget)}
            onOpenChange={(open) => {
              if (!open) setRevokeTarget(null);
            }}
            title="Revoke API key?"
            subtitle={revokeTarget ? `Revoke ${revokeTarget.name ?? revokeTarget.prefix} (${revokeTarget.prefix}). Clients using it stop working immediately.` : undefined}
          >
            <div className="flex justify-end gap-2">
              <Button type="button" onClick={() => setRevokeTarget(null)}>
                Cancel
              </Button>
              <Button type="button" variant="danger" disabled={revokeBusy} onClick={() => void confirmRevoke()}>
                {revokeBusy ? 'Revoking…' : 'Confirm revoke'}
              </Button>
            </div>
          </Modal>
        </Section>

        <Section title="Session" aria-label="Session" padded={false}>
          <div className={ROWS}>
            {sessionsProblem && (
              <div className="grid gap-3 px-4 py-3">
                <ProblemNotice problem={sessionsProblem} />
                <div>
                  <Button type="button" size="xs" onClick={() => void sessionsQuery.refetch()}>
                    Retry
                  </Button>
                </div>
              </div>
            )}
            {liveSessions.length > 1 && (
              <Row title="Switch workspace" detail={`You are signed in to ${liveSessions.length} workspaces.`}>
                {liveSessions.map((entry) => {
                  const current = entry.tenant === tenantKey;
                  return (
                    <Button
                      key={entry.tenant}
                      type="button"
                      disabled={switchBusy !== null}
                      aria-current={current ? 'true' : undefined}
                      onClick={() => void handleSwitchWorkspace(entry.tenant)}
                      className={current ? 'border-[var(--selected-border)] bg-[var(--declare-soft)]' : undefined}
                    >
                      {switchBusy === entry.tenant ? 'Switching…' : entry.tenant_name}
                    </Button>
                  );
                })}
              </Row>
            )}
            <Row title="Sign out" detail={`Ends this session in ${session.tenant_name}.`}>
              <Button type="button" onClick={() => void handleSignOut()}>
                Sign out
              </Button>
            </Row>
          </div>
        </Section>
      </div>
    </>
  );
}
