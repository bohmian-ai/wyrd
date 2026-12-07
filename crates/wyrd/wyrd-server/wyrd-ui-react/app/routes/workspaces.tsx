import { useRef, useState, type FormEvent } from 'react';
import { redirect, useLoaderData, type LoaderFunctionArgs } from 'react-router';
import { PROBLEMS, auth, emailError, openProof, refusal } from '$lib/onboarding';
import { browserSessions } from '$lib/server/auth/browser-sessions';
import { localAuthEnabled } from '$lib/server/development';
import { safeProblem } from '$lib/server/problem';
import { CheckEmail, Entry, EntryLink, Links, NOTE, WIDE_PRIMARY } from '~/components/onboarding';
import type { ShownProblem } from '~/components/observe/Console';
import { Button, Field, Input } from '~/components/ui/primitives';
import { isHttpError } from '~/server/shims/sveltekit';

export const meta = () => [{ title: 'Find your workspaces · Wyrd' }];

/** Whether Rust offers discovery by email; without a relay the page says so instead of asking. */
export async function loader({ request }: LoaderFunctionArgs) {
  if (localAuthEnabled()) return redirect('/');
  try {
    return { discovery: (await browserSessions.methods(null, new URL(request.url))).email_discovery, problem: null as ShownProblem | null };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { discovery: false, problem: safeProblem(cause) as ShownProblem | null };
  }
}

/** Ask for a link listing the workspaces an address may sign in to. Every address gets the same answer. */
export default function Workspaces() {
  const data = useLoaderData<typeof loader>();
  const input = useRef<HTMLInputElement>(null);
  const [issue, setIssue] = useState<ShownProblem | null>(data.problem ?? (data.discovery ? null : PROBLEMS.discoveryOff));
  const [email, setEmail] = useState('');
  const [checked, setChecked] = useState(false);
  const [sent, setSent] = useState(false);
  const [busy, setBusy] = useState(false);
  const error = checked ? emailError(email) : '';

  async function request(event: FormEvent) {
    event.preventDefault();
    setChecked(true);
    if (emailError(email)) return input.current?.focus();
    setBusy(true);
    const answer = await auth('/auth/browser/workspaces/request', { email: email.trim() });
    setBusy(false);
    setSent(answer.status === 202);
    setIssue(answer.status === 202 ? null : refusal(answer, { WYRD_AUTH_403_METHOD_UNAVAILABLE: PROBLEMS.discoveryOff }));
  }

  return (
    <Entry heading={sent ? 'Check your email' : 'Find your workspaces'} issue={issue}>
      {sent ? (
        <CheckEmail address={email.trim()} onVerify={(code) => openProof('/workspaces/verify', code)} again="/workspaces" />
      ) : issue === PROBLEMS.discoveryOff ? (
        <a className={WIDE_PRIMARY} href="/">
          Enter a workspace URL
        </a>
      ) : (
        <>
          <p className={NOTE}>We email a link that lists the workspaces where this address is a verified recovery email. The message itself names no workspace.</p>
          <form className="grid gap-3" noValidate onSubmit={request}>
            <Field label="Email" error={error || undefined}>
              <Input className="h-9" type="email" name="email" autoComplete="email" readOnly={busy} ref={input} value={email} onChange={(event) => setEmail(event.currentTarget.value)} />
            </Field>
            <Button type="submit" variant="primary" size="md" className="w-full" disabled={busy}>
              Email me a link
            </Button>
          </form>
          <Links>
            <EntryLink href="/">Enter a workspace URL</EntryLink>
          </Links>
        </>
      )}
    </Entry>
  );
}
