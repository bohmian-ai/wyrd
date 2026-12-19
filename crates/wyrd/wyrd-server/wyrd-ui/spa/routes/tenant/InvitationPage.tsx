/** Invitation acceptance page (`/t/$tenantKey/signup`). Reads invitation code from URL fragment only. */
import { useEffect, useState, type FormEvent } from 'react';
import { useParams } from '@tanstack/react-router';
import { useQuery } from '@tanstack/react-query';
import { PROVIDERS } from '$lib/onboarding';
import { Entry, EntryLink, Links } from '~/components/onboarding';
import { Mark, PasswordInput } from '~/components/settings/controls';
import { Button, Field, Input } from '~/components/ui/core';
import { SpaHttpError, type ShownProblem } from '../../lib/problems';
import { methodsQueryOptions } from '../../lib/queries';
import { clearPendingProviderLogin, isValidTenantKey, markPendingProviderLogin, sameOriginJson, type SessionController, type SocialProvider } from '../../lib/session';

export default function InvitationPage({ controller }: { controller: SessionController }) {
  const { tenantKey } = useParams({ strict: false }) as { tenantKey: string };
  const validTenant = isValidTenantKey(tenantKey);
  const base = `/t/${encodeURIComponent(tenantKey)}`;
  const [code, setCode] = useState('');
  const [username, setUsername] = useState('');
  const [password, setPassword] = useState('');
  const [busy, setBusy] = useState(false);
  const [issue, setIssue] = useState<ShownProblem | null>(null);

  const methodsQuery = useQuery({ ...methodsQueryOptions(tenantKey), enabled: validTenant });
  const methods = methodsQuery.data;
  const passwordAllowed = methods?.password === true;
  const providers = methods?.providers ?? [];
  const noneAllowed = Boolean(methods) && !passwordAllowed && providers.length === 0;
  const loadProblem = methodsQuery.error instanceof SpaHttpError ? methodsQuery.error.problem : null;

  // Clear any abandoned or failed provider-login marker on returning to invitation signup.
  useEffect(() => {
    clearPendingProviderLogin(tenantKey);
  }, [tenantKey]);

  useEffect(() => {
    function readHash() {
      const fragment = new URLSearchParams(window.location.hash.slice(1)).get('invitation');
      if (fragment) {
        setCode(fragment);
        setIssue(null);
        window.history.replaceState(window.history.state, '', window.location.pathname + window.location.search);
      }
    }
    readHash();
    window.addEventListener('hashchange', readHash);
    return () => window.removeEventListener('hashchange', readHash);
  }, []);

  async function acceptPassword(event: FormEvent) {
    event.preventDefault();
    setBusy(true);
    setIssue(null);
    try {
      await sameOriginJson<unknown>('/auth/browser/password/signup', {
        method: 'POST',
        body: { tenant: tenantKey, invitation_code: code.trim(), username: username.trim(), password },
      });
      controller.resetForIdentityChange({ tenant: tenantKey, event: 'login', broadcast: true });
      window.location.assign(base);
    } catch (cause) {
      setBusy(false);
      setIssue(cause instanceof SpaHttpError ? cause.problem : { status: 503, title: 'Sign-up unavailable', remediation: 'Please try again later.' });
    }
  }

  async function acceptProvider(provider: SocialProvider) {
    setBusy(true);
    setIssue(null);
    try {
      const begun = await sameOriginJson<{ authorization_url: string }>('/auth/browser/login', {
        method: 'POST',
        body: { tenant: tenantKey, provider, invitation_code: code.trim() },
      });
      markPendingProviderLogin(tenantKey);
      window.location.assign(begun.authorization_url);
    } catch (cause) {
      setBusy(false);
      setIssue(cause instanceof SpaHttpError ? cause.problem : { status: 503, title: 'Sign-up unavailable', remediation: 'Please try again later.' });
    }
  }

  return (
    <Entry
      heading={`Join ${tenantKey}`}
      eyebrow={`tenant · ${tenantKey}`}
      issue={issue ?? loadProblem}
      recovery={
        methodsQuery.isError ? (
          <Button type="button" size="md" className="w-full" onClick={() => void methodsQuery.refetch()}>
            Retry
          </Button>
        ) : undefined
      }
    >
      {methodsQuery.isPending ? (
        <p role="status" aria-busy="true" className="m-0 text-[12.5px] text-[var(--muted)]">
          Checking available sign-up methods…
        </p>
      ) : methodsQuery.isError ? null : noneAllowed ? (
        <p role="status" className="m-0 text-[12.5px] text-[var(--muted)]">
          Invitation sign-up is not available under this workspace’s sign-in policy. Ask an administrator for help.
        </p>
      ) : (
        <>
          {!passwordAllowed && providers.length > 0 && (
            <p role="status" className="m-0 text-[12.5px] text-[var(--muted)]">
              This workspace requires a sign-in provider. Enter your invitation code below to continue.
            </p>
          )}
          {!passwordAllowed && providers.length > 0 && (
            <Field label="Invitation code">
              <Input
                className="h-9 font-mono"
                type="password"
                name="invitationCode"
                required
                autoComplete="off"
                value={code}
                onChange={(event) => setCode(event.currentTarget.value)}
              />
            </Field>
          )}
          {passwordAllowed && (
            <form onSubmit={acceptPassword} className="grid gap-3">
              <Field label="Invitation code">
                <Input
                  className="h-9 font-mono"
                  type="password"
                  name="invitationCode"
                  required
                  autoComplete="off"
                  value={code}
                  onChange={(event) => setCode(event.currentTarget.value)}
                />
              </Field>
              <Field label="Username" hint="3–64 characters: letters, digits, dot, underscore or hyphen. Stored in lowercase.">
                <Input
                  className="h-9"
                  name="username"
                  required
                  minLength={3}
                  maxLength={64}
                  autoComplete="username"
                  value={username}
                  onChange={(event) => setUsername(event.currentTarget.value)}
                />
              </Field>
              <Field label="Password" hint="15–128 characters. A passphrase works well; common passwords are refused.">
                <PasswordInput
                  name="password"
                  required
                  autoComplete="new-password"
                  value={password}
                  onChange={(event) => setPassword(event.currentTarget.value)}
                />
              </Field>
              <Button type="submit" variant="primary" size="md" className="w-full" disabled={busy}>
                {busy ? 'Creating account…' : 'Create account'}
              </Button>
            </form>
          )}
          {providers.map((provider) => (
            <Button key={provider} type="button" size="md" className="w-full" disabled={!code || busy} onClick={() => void acceptProvider(provider)}>
              <Mark method={provider} size={16} />
              Join with {PROVIDERS[provider]}
            </Button>
          ))}
        </>
      )}
      <Links>
        <EntryLink href={`${base}/login`}>Back to sign-in</EntryLink>
      </Links>
    </Entry>
  );
}
