import { useRef, useState, type FormEvent } from 'react';
import { PROBLEMS, auth, emailError, openProof, refusal } from '$lib/onboarding';
import { guidance, type ShownProblem } from '~/components/observe/Console';
import { LINK } from '~/components/repositories/parts';
import { Button, Field, Input, Notice, Section } from '~/components/ui/primitives';
import { HINT, PRIMARY } from './parts';

/**
 * The answer to an email-proof request: identical whatever the address, with
 * a field to paste the message's code, which opens `verifyPage` exactly as the
 * message's link would.
 */
function CheckEmail({ address, verifyPage, again }: { address: string; verifyPage: string; again: string }) {
  const input = useRef<HTMLInputElement>(null);
  const [busy, setBusy] = useState(false);
  function submit(event: FormEvent) {
    event.preventDefault();
    const code = input.current?.value.trim();
    if (!code) return input.current?.focus();
    setBusy(true);
    openProof(verifyPage, code);
  }
  return (
    <div className="grid max-w-[480px] gap-3">
      <div data-testid="check-email">
        <Notice
          tone="ok"
          title="Check your email"
          detail={
            <>
              If mail reaches <b>{address}</b>, it holds a link. Open the link in this browser within fifteen minutes, or paste the code from the message here.
            </>
          }
        />
      </div>
      <form className="grid gap-3" noValidate onSubmit={submit}>
        <Field label="Code from the email">
          <Input className="font-mono" name="proof" autoComplete="one-time-code" autoCapitalize="none" spellCheck={false} readOnly={busy} ref={input} />
        </Field>
        <div className="flex items-center gap-3">
          <Button type="submit" variant="primary" disabled={busy} aria-busy={busy || undefined}>
            {busy ? 'Checking…' : 'Verify'}
          </Button>
          <a className={LINK} href={again}>
            Use a different address
          </a>
        </div>
      </form>
    </div>
  );
}

/**
 * The Account page's Recovery email section. The browser asks the server to
 * mail a proof to the new address, because the server scopes that flow's
 * cookie to `/auth/browser/email`; the message's link (or a pasted code) opens
 * the tenant's contact verify page. No current address is shown.
 */
export function RecoveryEmail({ tenant }: { tenant: string }) {
  const input = useRef<HTMLInputElement>(null);
  const [issue, setIssue] = useState<ShownProblem | null>(null);
  const [email, setEmail] = useState('');
  const [checked, setChecked] = useState(false);
  const [sent, setSent] = useState(false);
  const [busy, setBusy] = useState(false);
  const error = checked ? emailError(email) : '';
  const tenantPath = `/t/${encodeURIComponent(tenant)}`;

  async function request(event: FormEvent) {
    event.preventDefault();
    setChecked(true);
    if (emailError(email)) return input.current?.focus();
    setBusy(true);
    const answer = await auth('/auth/browser/email/request', { tenant, email: email.trim() });
    setBusy(false);
    setSent(answer.status === 202);
    setIssue(
      answer.status === 202
        ? null
        : refusal(answer, {
            WYRD_AUTH_403_RECENT_LOGIN_REQUIRED: PROBLEMS.recent,
            WYRD_AUTH_403_METHOD_UNAVAILABLE: PROBLEMS.contactOff,
            WYRD_AUTH_401_INVALID_TOKEN: PROBLEMS.signedOut,
          }),
    );
  }

  return (
    <Section
      title="Recovery email"
      aria-label="Recovery email"
      description="Wyrd sends password reset codes for this account to your verified recovery email, and lists this workspace when you ask which workspaces the address can sign in to. Verifying a new address replaces the old one, which is told of the change."
    >
      <div className="grid gap-3">
        {issue && <Notice tone={(issue.status ?? 0) >= 500 ? 'danger' : 'warn'} title={issue.title} detail={guidance(issue)} code={issue.code || undefined} />}
        {issue === PROBLEMS.recent ? (
          <div>
            <a className={PRIMARY} href={`${tenantPath}/login`}>
              Sign in again
            </a>
          </div>
        ) : sent ? (
          <CheckEmail address={email.trim()} verifyPage={`${tenantPath}/contact/verify`} again={`${tenantPath}/settings/account`} />
        ) : (
          issue !== PROBLEMS.contactOff && (
            <form className="grid max-w-[480px] gap-3" noValidate onSubmit={request}>
              <Field label="Email" error={error || undefined}>
                <Input type="email" name="email" autoComplete="email" readOnly={busy} ref={input} value={email} onChange={(event) => setEmail(event.currentTarget.value)} />
              </Field>
              <p className={HINT}>Needs a sign-in from the last five minutes. Your sign-in, password and access do not change.</p>
              <div>
                <Button type="submit" variant="primary" disabled={busy}>
                  Send verification link
                </Button>
              </div>
            </form>
          )
        )}
      </div>
    </Section>
  );
}
