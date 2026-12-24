/** Platform sign-in: only the methods the server offers, and only for registered platform administrators. */
import { useState, type FormEvent } from 'react';
import { useSearch } from '@tanstack/react-router';
import { useQuery } from '@tanstack/react-query';
import { Mark, PasswordInput } from '@spa/components/settings/controls';
import { Or } from '@spa/components/onboarding';
import { Button, Field, Input, Notice, WyrdLogo } from '@spa/components/ui/core';
import { postPlatformOidcLogin, postPlatformPasswordLogin } from '@spa/lib/http';
import { PLATFORM_HOME, announcePlatform, platformMethodsOptions, rememberPlatformLogin } from '@spa/lib/platform';
import { SpaHttpError, problemGuidance, shownProblem, type ShownProblem } from '@spa/lib/problems';

const REFUSED: ShownProblem = {
  title: 'Sign-in failed',
  remediation: 'Check your platform credentials and try again.',
};

export default function LoginPage() {
  const search = useSearch({ strict: false }) as { ended?: boolean; refused?: boolean };
  const methods = useQuery(platformMethodsOptions);
  const [username, setUsername] = useState('');
  const [password, setPassword] = useState('');
  const [busy, setBusy] = useState(false);
  const [issue, setIssue] = useState<ShownProblem | null>(search.refused ? REFUSED : null);
  const offered = methods.data;

  function refuse(cause: unknown) {
    setBusy(false);
    setPassword('');
    setIssue(cause instanceof SpaHttpError && cause.kind === 'unauthenticated' ? REFUSED : shownProblem(cause));
  }

  async function signIn(event: FormEvent) {
    event.preventDefault();
    setBusy(true);
    setIssue(null);
    try {
      await postPlatformPasswordLogin({ username, password });
      announcePlatform({ kind: 'session-changed' });
      window.location.replace(PLATFORM_HOME);
    } catch (cause) {
      refuse(cause);
    }
  }

  async function signInWithSso() {
    setBusy(true);
    setIssue(null);
    try {
      const begun = await postPlatformOidcLogin();
      rememberPlatformLogin(begun.state);
      window.location.assign(begun.authorization_url);
    } catch (cause) {
      refuse(cause);
    }
  }

  return (
    <main className="grid min-h-dvh place-items-center bg-[var(--bg)] px-6 py-10 text-[var(--text)]">
      <div className="grid w-full max-w-[340px] gap-[18px]">
        <p className="m-0 flex items-center gap-2">
          <WyrdLogo size={20} />
          <span className="font-[family-name:var(--font-wordmark)] text-[17px]" aria-hidden="true">
            Wyrd
          </span>
        </p>
        <header>
          <h1 className="m-0 text-[18px] font-semibold tracking-[-0.02em]">
            Sign in to <span className="text-[var(--declare)]">Platform admin</span>
          </h1>
          <p className="m-0 mt-[7px] text-[13.5px] text-[var(--muted)]">Manage this Wyrd deployment.</p>
        </header>
        {search.ended && !issue && <Notice title="Your platform session ended" detail="Sign in again to continue." />}
        {issue && <Notice tone="warn" title={issue.title} detail={problemGuidance(issue)} code={issue.code || undefined} />}
        {methods.isPending && (
          <p role="status" className="m-0 text-[14px] text-[var(--muted)]">
            Loading sign-in methods…
          </p>
        )}
        {methods.isError && (
          <>
            <Notice tone="danger" title="Platform sign-in is unavailable" detail="Try again later." />
            <Button type="button" size="md" onClick={() => void methods.refetch()}>
              Try again
            </Button>
          </>
        )}
        {offered && !offered.password && !offered.oidc && (
          <Notice title="No browser sign-in is set up" detail="Register a platform administrator from the CLI, then sign in here." />
        )}
        {offered?.password && (
          <form onSubmit={signIn} className="grid gap-2.5">
            <Field label="Username">
              <Input
                className="h-9"
                name="username"
                required
                autoComplete="username"
                autoCapitalize="none"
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
            <Button type="submit" variant="primary" size="md" disabled={busy}>
              {busy ? 'Signing in…' : 'Sign in'}
            </Button>
          </form>
        )}
        {offered?.password && offered.oidc && <Or />}
        {offered?.oidc && (
          <Button type="button" size="md" variant={offered.password ? 'default' : 'primary'} disabled={busy} onClick={() => void signInWithSso()}>
            <Mark method="sso" size={15} />
            Sign in with platform SSO
          </Button>
        )}
      </div>
    </main>
  );
}
