/** Start workspace creation (`/signup`) using only methods advertised by Rust. */
import { useRef, useState, type FormEvent } from 'react';
import { useQuery } from '@tanstack/react-query';
import { PROBLEMS, PROVIDERS, emailError, openProof, startEmailSignup, startSocialSignup } from '@spa/lib/onboarding';
import { CheckEmail, Entry, EntryLink, Links, NOTE, Or, WIDE } from '@spa/components/onboarding';
import { Mark } from '@spa/components/settings/controls';
import { Button, Field, Input } from '@spa/components/ui/core';
import { SpaHttpError, type ShownProblem } from '@spa/lib/problems';
import { methodsQueryOptions } from '@spa/lib/queries';
import type { SocialProvider } from '@spa/generated/contracts';

export default function SignupPage() {
  const input = useRef<HTMLInputElement>(null);
  const failed = typeof window !== 'undefined' && new URLSearchParams(window.location.search).get('signup') === 'failed';
  const methodsQuery = useQuery(methodsQueryOptions(null));
  const [issue, setIssue] = useState<ShownProblem | null>(failed ? PROBLEMS.failed : null);
  const [email, setEmail] = useState('');
  const [checked, setChecked] = useState(false);
  const [sent, setSent] = useState(false);
  const [busy, setBusy] = useState(false);

  const loadProblem = methodsQuery.error instanceof SpaHttpError ? methodsQuery.error.problem : null;
  const methods = methodsQuery.data;
  const signup = methods?.signup ?? false;
  const local = methods?.local_signup ?? false;
  const providers = methods?.signup_providers ?? [];
  const names = providers.map((provider) => PROVIDERS[provider]).join(' or ');
  const error = checked ? emailError(email) : '';

  async function byEmail(event: FormEvent) {
    event.preventDefault();
    setChecked(true);
    if (emailError(email)) return input.current?.focus();
    setBusy(true);
    const failed = await startEmailSignup(email);
    setBusy(false);
    setIssue(failed);
    setSent(!failed);
  }

  async function byProvider(provider: SocialProvider) {
    setBusy(true);
    const result = await startSocialSignup(provider);
    if ('url' in result) {
      window.location.assign(result.url);
      return;
    }
    setBusy(false);
    setIssue(result.problem);
  }

  return (
    <Entry
      heading={sent ? 'Check your email' : 'Create a workspace'}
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
        <p role="status" aria-busy="true" className={NOTE}>
          Checking available sign-up methods…
        </p>
      ) : methodsQuery.isError ? null : !signup ? (
        <>
          <p role="status" className={NOTE}>
            Creating a workspace is turned off on this deployment. To join an existing workspace, open your invitation link or ask its administrator to invite you.
          </p>
          <a className={WIDE} href="/">
            Sign in to an existing workspace
          </a>
        </>
      ) : sent ? (
        <CheckEmail address={email.trim()} onVerify={(code) => openProof('/signup/verify', code)} again="/signup" />
      ) : (
        <>
          <p className={NOTE}>
            Confirm {local ? `your email${providers.length ? `, or who you are with ${names},` : ''}` : `who you are with ${names},`} then name your workspace. You become its
            administrator.
          </p>
          {local && (
            <form className="grid gap-3" noValidate onSubmit={byEmail}>
              <Field label="Email" error={error || undefined}>
                <Input
                  className="h-9"
                  type="email"
                  name="email"
                  autoComplete="email"
                  readOnly={busy}
                  ref={input}
                  value={email}
                  onChange={(event) => setEmail(event.currentTarget.value)}
                />
              </Field>
              <Button type="submit" variant="primary" size="md" className="w-full" disabled={busy}>
                Continue with email
              </Button>
            </form>
          )}
          {local && providers.length > 0 && <Or />}
          {providers.map((provider) => (
            <Button key={provider} type="button" size="md" className="w-full" disabled={busy} onClick={() => byProvider(provider)}>
              <Mark method={provider} size={16} />
              Continue with {PROVIDERS[provider]}
            </Button>
          ))}
          <Links label="Existing workspace">
            <EntryLink href="/">Already have a workspace? Sign in</EntryLink>
          </Links>
        </>
      )}
    </Entry>
  );
}
