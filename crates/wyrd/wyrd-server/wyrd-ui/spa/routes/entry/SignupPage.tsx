/** Start workspace creation (`/signup`) using only methods advertised by Rust. */
import { useRef, useState, type FormEvent } from 'react';
import { useQuery } from '@tanstack/react-query';
import { PROBLEMS, PROVIDERS, auth, emailError, openProof, refusal } from '$lib/onboarding';
import { CheckEmail, Entry, EntryLink, Links, NOTE, Or, WIDE } from '../../components/EntryLayout';
import { Button, Field, Input, Mark } from '../../components/primitives';
import { SpaHttpError, type ShownProblem } from '../../lib/problems';
import { methodsQueryOptions } from '../../lib/queries';
import type { SocialProvider } from '../../lib/session';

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
    const answer = await auth('/auth/signup', { method: 'email', email: email.trim() });
    setBusy(false);
    setIssue(answer.status === 202 ? null : refusal(answer));
    setSent(answer.status === 202);
  }

  async function byProvider(provider: SocialProvider) {
    setBusy(true);
    const answer = await auth('/auth/signup', { method: 'social', provider });
    const target = answer.body?.authorization_url;
    if (answer.status === 200 && typeof target === 'string') {
      window.location.assign(target);
      return;
    }
    setBusy(false);
    setIssue(refusal(answer));
  }

  return (
    <Entry heading={sent ? 'Check your email' : 'Create a workspace'} issue={issue ?? loadProblem}>
      {methodsQuery.isPending ? (
        <p role="status" aria-busy="true" className={NOTE}>
          Checking available sign-up methods…
        </p>
      ) : !signup ? (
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
