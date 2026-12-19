/**
 * Recovery email section for Account. Calls `/auth/browser/email/request`
 * directly from the browser because Rust binds that cookie to `/auth/browser/email`.
 */
import { useRef, useState, type FormEvent } from 'react';
import { PROBLEMS, auth, emailError, openProof, refusal } from '$lib/onboarding';
import type { ShownProblem } from '../lib/problems';
import { CheckEmail } from './EntryLayout';
import { Button, Field, HINT, Input, Modal, Notice, ProblemNotice, Section } from './primitives';

export function RecoveryEmail({
  tenant,
  onUnauthenticated,
}: {
  tenant: string;
  onUnauthenticated?: () => void;
}) {
  const input = useRef<HTMLInputElement>(null);
  const [open, setOpen] = useState(false);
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
    if (answer.status === 401 && onUnauthenticated) {
      onUnauthenticated();
      return;
    }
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
      description="Password reset codes and workspace discovery use your verified recovery email. No current address is displayed."
      actions={
        <Button type="button" onClick={() => setOpen(true)}>
          Update recovery email
        </Button>
      }
    >
      <p className={HINT}>Verifying a replacement address notifies the previous address. Requires a human sign-in from the last five minutes.</p>

      <Modal
        open={open}
        onOpenChange={(next) => {
          setOpen(next);
          if (!next) {
            setIssue(null);
            setSent(false);
            setChecked(false);
            setEmail('');
          }
        }}
        title="Recovery email"
        description="Open the emailed link in this browser within fifteen minutes, or paste its code here."
      >
        <div className="grid gap-3">
          {issue && <ProblemNotice problem={issue} />}
          {issue === PROBLEMS.recent ? (
            <div>
              <a
                href={`${tenantPath}/login?next=${encodeURIComponent(`${tenantPath}/settings/account`)}`}
                className="inline-flex h-8 items-center justify-center rounded-[2px] border border-transparent bg-[var(--declare-fill)] px-3 text-[13px] font-semibold text-[var(--declare-ink)] no-underline hover:opacity-90"
              >
                Sign in again
              </a>
            </div>
          ) : sent ? (
            <div className="grid gap-3">
              <CheckEmail
                address={email.trim()}
                onVerify={(code) => openProof(`${tenantPath}/contact/verify`, code)}
              />
              <Button type="button" size="xs" onClick={() => setSent(false)}>
                Use a different address
              </Button>
            </div>
          ) : (
            issue !== PROBLEMS.contactOff && (
              <form className="grid gap-3" noValidate onSubmit={request}>
                <Field label="Email" error={error || undefined}>
                  <Input
                    type="email"
                    name="email"
                    autoComplete="email"
                    readOnly={busy}
                    ref={input}
                    value={email}
                    onChange={(event) => setEmail(event.currentTarget.value)}
                  />
                </Field>
                <Notice tone="info" title="Initiating browser required" detail="The verification link works only in this browser for this workspace." />
                <div className="flex justify-end gap-2">
                  <Button type="button" onClick={() => setOpen(false)}>
                    Cancel
                  </Button>
                  <Button type="submit" variant="primary" disabled={busy}>
                    {busy ? 'Sending…' : 'Send verification link'}
                  </Button>
                </div>
              </form>
            )
          )}
        </div>
      </Modal>
    </Section>
  );
}
