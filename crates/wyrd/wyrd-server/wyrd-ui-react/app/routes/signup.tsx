import { useRef, useState, type FormEvent } from 'react';
import { redirect, useLoaderData, type LoaderFunctionArgs } from 'react-router';
import { PROBLEMS, PROVIDERS, auth, emailError, openProof, refusal } from '$lib/onboarding';
import { browserSessions, type SocialProvider } from '$lib/server/auth/browser-sessions';
import { localAuthEnabled } from '$lib/server/development';
import { safeProblem } from '$lib/server/problem';
import { CheckEmail, Entry, EntryLink, Links, NOTE, Or, WIDE } from '~/components/onboarding';
import type { ShownProblem } from '~/components/observe/Console';
import { Mark } from '~/components/settings/parts';
import { Button, Field, Input } from '~/components/ui/primitives';
import { isHttpError } from '~/server/shims/sveltekit';

export const meta = () => [{ title: 'Create a workspace · Wyrd' }];

/** The creation methods Rust advertises; the page renders only those. */
export async function loader({ request }: LoaderFunctionArgs) {
  if (localAuthEnabled()) return redirect('/');
  const url = new URL(request.url);
  try {
    const methods = await browserSessions.methods(null, url);
    return {
      signup: methods.signup,
      local: methods.local_signup,
      providers: methods.signup_providers,
      failed: url.searchParams.get('signup') === 'failed',
      problem: null as ShownProblem | null,
    };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { signup: false, local: false, providers: [] as SocialProvider[], failed: false, problem: safeProblem(cause) as ShownProblem | null };
  }
}

/**
 * Start a workspace: confirm an email, or who you are with a provider. The
 * browser calls `/auth/signup` itself, because Rust scopes the flow's cookie
 * to that path.
 */
export default function Signup() {
  const data = useLoaderData<typeof loader>();
  const input = useRef<HTMLInputElement>(null);
  const [issue, setIssue] = useState<ShownProblem | null>(data.problem ?? (data.failed ? PROBLEMS.failed : null));
  const [email, setEmail] = useState('');
  const [checked, setChecked] = useState(false);
  const [sent, setSent] = useState(false);
  const [busy, setBusy] = useState(false);
  const error = checked ? emailError(email) : '';
  const names = data.providers.map((provider) => PROVIDERS[provider]).join(' or ');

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
    if (answer.status === 200 && typeof target === 'string') return location.assign(target);
    setBusy(false);
    setIssue(refusal(answer));
  }

  return (
    <Entry heading={sent ? 'Check your email' : 'Create a workspace'} issue={issue}>
      {!data.signup ? (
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
            Confirm {data.local ? `your email${data.providers.length ? `, or who you are with ${names},` : ''}` : `who you are with ${names},`} then name your workspace. You become its
            administrator.
          </p>
          {data.local && (
            <form className="grid gap-3" noValidate onSubmit={byEmail}>
              <Field label="Email" error={error || undefined}>
                <Input className="h-9" type="email" name="email" autoComplete="email" readOnly={busy} ref={input} value={email} onChange={(event) => setEmail(event.currentTarget.value)} />
              </Field>
              <Button type="submit" variant="primary" size="md" className="w-full" disabled={busy}>
                Continue with email
              </Button>
            </form>
          )}
          {data.local && data.providers.length > 0 && <Or />}
          {data.providers.map((provider) => (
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
