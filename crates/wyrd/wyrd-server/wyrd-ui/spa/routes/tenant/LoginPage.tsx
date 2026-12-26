/**
 * Workspace sign-in page (`/t/$tenantKey/login`).
 * Renders only methods advertised by Rust in server order. No browser API-key
 * login is offered. Same-origin `?next=` validation prevents open redirects.
 */
import { useEffect, useState, type FormEvent } from 'react';
import { useParams, useSearch } from '@tanstack/react-router';
import { useQuery } from '@tanstack/react-query';
import type { SocialProvider } from '@spa/generated/contracts';
import { postBrowserLogin, postPasswordLogin } from '@spa/lib/http';
import { PROVIDERS } from '@spa/lib/onboarding';
import { EntryLink, NOTE } from '@spa/components/onboarding';
import { Mark, PasswordInput } from '@spa/components/settings/controls';
import { Button, Field, Input, Notice, WyrdLogo } from '@spa/components/ui/core';
import { SpaHttpError, problemGuidance, shownProblem, type ShownProblem } from '@spa/lib/problems';
import { methodsQueryOptions, selectedSessionQueryOptions } from '@spa/lib/queries';
import { clearPendingProviderLogin, markPendingProviderLogin, type SessionController } from '@spa/lib/session';
import { isValidTenantKey } from '@spa/lib/tenant';
import { safeNextPath } from '@spa/lib/tenant-navigation';

export default function LoginPage({ controller }: { controller: SessionController }) {
  const { tenantKey } = useParams({ strict: false }) as { tenantKey: string };
  const search = useSearch({ strict: false }) as { next?: string; login?: string; reset?: string };
  const base = `/t/${encodeURIComponent(tenantKey)}`;
  const guides = `${base}/getting-started`;
  const validTenant = isValidTenantKey(tenantKey);
  const next = typeof window !== 'undefined' ? safeNextPath(search.next, tenantKey, window.location.origin) : null;
  const loginStatus = search.login === 'no_account' || search.login === 'account_exists' || search.login === 'failed' ? search.login : null;
  const resetDone = search.reset === 'done';

  const [username, setUsername] = useState('');
  const [password, setPassword] = useState('');
  const [busy, setBusy] = useState(false);
  const [actionProblem, setActionProblem] = useState<ShownProblem | null>(null);

  // Any return to sign-in clears an abandoned or failed provider-login marker.
  useEffect(() => {
    clearPendingProviderLogin(tenantKey);
  }, [tenantKey]);

  const methodsQuery = useQuery({
    ...methodsQueryOptions(tenantKey),
    enabled: validTenant && !controller.redirecting,
  });

  // Only check an existing session when `?next=` does not request re-authentication.
  const sessionQuery = useQuery({
    ...selectedSessionQueryOptions(tenantKey),
    enabled: validTenant && !next && !controller.redirecting,
    retry: false,
  });

  if (validTenant && !next && sessionQuery.data && typeof window !== 'undefined') {
    window.location.replace(base);
    return null;
  }

  const methods = methodsQuery.data;
  const loadProblem: ShownProblem | null =
    !validTenant
      ? { title: 'Workspace not found', remediation: 'Check the workspace key and try again.' }
      : methodsQuery.error instanceof SpaHttpError
        ? methodsQuery.error.problem
        : loginStatus === 'failed'
          ? { title: 'Sign-in was not accepted', remediation: 'Try again or contact your administrator.' }
          : null;

  const issue = actionProblem ?? loadProblem;
  const down =
    methodsQuery.error instanceof SpaHttpError &&
    (methodsQuery.error.kind === 'unavailable' ||
      methodsQuery.error.kind === 'network' ||
      methodsQuery.error.kind === 'malformed');

  async function submitPassword(event: FormEvent) {
    event.preventDefault();
    setBusy(true);
    setActionProblem(null);
    try {
      await postPasswordLogin({ tenant: tenantKey, username, password });
      // Prevent re-fetching login methods on the fresh QueryClient while navigating away.
      controller.markRedirecting();
      // Dispose any prior session cache/Recent before entering the new session.
      controller.resetForIdentityChange({ tenant: tenantKey, event: 'login', broadcast: true });
      window.location.assign(next ?? base);
    } catch (cause) {
      setBusy(false);
      setActionProblem(shownProblem(cause));
    }
  }

  async function beginProvider(provider?: SocialProvider) {
    setBusy(true);
    setActionProblem(null);
    try {
      const begun = await postBrowserLogin(provider ? { tenant: tenantKey, provider } : { tenant: tenantKey });
      markPendingProviderLogin(tenantKey, next);
      window.location.assign(begun.authorization_url);
    } catch (cause) {
      setBusy(false);
      setActionProblem(shownProblem(cause));
    }
  }

  return (
    <main className="wyrd-sign-in grid min-h-screen place-items-center bg-[var(--bg)] px-6 py-10 text-[var(--text)]">
      <div className="grid w-full max-w-[340px] gap-3.5">
        <p className="m-0 flex items-center gap-2">
          <WyrdLogo size={20} />
          <span className="font-[family-name:var(--font-wordmark)] text-[17px]" aria-hidden="true">
            Wyrd
          </span>
        </p>
        <header>
          <h1 className="m-0 text-[18px] font-semibold tracking-[-0.02em] [overflow-wrap:anywhere]">Sign in to {tenantKey}</h1>
          <p className="m-0 mt-[3px] font-mono text-[11px] text-[var(--muted)]">tenant · {tenantKey}</p>
        </header>

        {issue && (
          <Notice
            tone={down ? 'danger' : 'warn'}
            title={down ? 'Sign-in unavailable' : issue.title}
            detail={down ? 'Please try again later.' : problemGuidance(issue)}
            code={issue.code || undefined}
          />
        )}

        {methodsQuery.isError && !actionProblem && validTenant && (
          <Button type="button" size="md" className="w-full" onClick={() => void methodsQuery.refetch()}>
            Retry
          </Button>
        )}

        {!down && validTenant && (
          <>
            {resetDone && (
              <p role="status" className="m-0 flex gap-2 border-l-2 border-[var(--ok)] bg-[var(--surface-2)] px-2.5 py-2 text-[12.5px] leading-[1.5]">
                <span className="text-[var(--ok-text)]" aria-hidden="true">
                  ✓
                </span>
                Password set. Sign in with your new password.
              </p>
            )}
            {loginStatus === 'no_account' && (
              <p role="status" className={NOTE}>
                No account in {tenantKey} uses that sign-in. Open your invitation link, or ask an administrator to invite you.
              </p>
            )}
            {loginStatus === 'account_exists' && (
              <p role="status" className={NOTE}>
                That sign-in already has an account in {tenantKey}. Sign in with it below, or ask an administrator for more access.
              </p>
            )}
            {next?.startsWith(guides) && (
              <p role="status" className={NOTE}>
                Sign in to open Getting started.
              </p>
            )}
            {methods?.password && (
              <form onSubmit={submitPassword} className="grid gap-2.5">
                <Field label="Username">
                  <Input
                    name="username"
                    required
                    autoComplete="username"
                    value={username}
                    onChange={(event) => setUsername(event.currentTarget.value)}
                  />
                </Field>
                <Field label="Password">
                  <PasswordInput
                    name="password"
                    required
                    autoComplete="current-password"
                    value={password}
                    onChange={(event) => setPassword(event.currentTarget.value)}
                  />
                </Field>
                <Button type="submit" variant="primary" disabled={busy} className="w-full">
                  {busy ? 'Signing in…' : 'Sign in'}
                </Button>
              </form>
            )}
            {methods?.company_sso && (
              <Button type="button" className="w-full" disabled={busy} onClick={() => void beginProvider()}>
                <Mark method="sso" size={14} />
                Sign in with SSO
              </Button>
            )}
            {methods?.providers.map((provider) => (
              <Button key={provider} type="button" className="w-full" disabled={busy} onClick={() => void beginProvider(provider)}>
                <Mark method={provider} size={14} />
                Continue with {PROVIDERS[provider]}
              </Button>
            ))}
            {methods && (
              <nav aria-labelledby="other-sign-in" className="grid gap-1.5 border-t border-[var(--border-soft)] pt-3 [&_a]:w-fit">
                <h2 id="other-sign-in" className="m-0 text-[11.5px] font-medium text-[var(--muted)]">
                  Other sign-in
                </h2>
                {!next && <EntryLink href={guides}>Getting started</EntryLink>}
                <EntryLink href={`${base}/signup`}>Sign up with an invitation</EntryLink>
                {methods.password && <EntryLink href={`${base}/reset`}>Forgot password</EntryLink>}
              </nav>
            )}
          </>
        )}
      </div>
    </main>
  );
}
