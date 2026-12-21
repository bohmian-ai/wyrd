/**
 * Single authenticated Recovery email section and workflow owned by the SPA.
 * Calls `/auth/browser/email/request` through `@spa/lib/onboarding` so Rust's
 * `/auth/browser/email` flow cookie stays bound to the initiating browser.
 */
import { useRef, useState, type FormEvent } from 'react';
import { PROBLEMS, emailError, isProblem, openProof, requestContactVerification } from '@spa/lib/onboarding';
import { problemGuidance, type ShownProblem } from '@spa/lib/problems';
import { CheckEmail } from '@spa/components/onboarding';
import { HINT, PRIMARY } from '@spa/components/settings/controls';
import { Button, Field, Input, Modal, Notice, Section } from '@spa/components/ui/core';

export function RecoveryEmail({
  tenant,
  modal = false,
  onUnauthenticated,
}: {
  tenant: string;
  modal?: boolean;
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
  const loginHref = modal
    ? `${tenantPath}/login?next=${encodeURIComponent(`${tenantPath}/settings/account`)}`
    : `${tenantPath}/login`;

  async function request(event: FormEvent) {
    event.preventDefault();
    setChecked(true);
    if (emailError(email)) return input.current?.focus();
    setBusy(true);
    const result = await requestContactVerification(tenant, email);
    setBusy(false);
    if ('unauthenticated' in result) {
      if (onUnauthenticated) {
        onUnauthenticated();
        return;
      }
      setSent(false);
      setIssue(PROBLEMS.signedOut);
      return;
    }
    if ('ok' in result) {
      setSent(true);
      setIssue(null);
      return;
    }
    setSent(false);
    setIssue(result.problem);
  }

  const body = (
    <div className="grid gap-3">
      {issue && (
        <Notice
          tone={(issue.status ?? 0) >= 500 ? 'danger' : 'warn'}
          title={issue.title}
          detail={problemGuidance(issue)}
          code={issue.code || undefined}
        />
      )}
      {isProblem(issue, PROBLEMS.recent) ? (
        <div>
          <a className={PRIMARY} href={loginHref}>
            Sign in again
          </a>
        </div>
      ) : sent ? (
        <div className="grid max-w-[480px] gap-3">
          <CheckEmail
            address={email.trim()}
            onVerify={(code) => openProof(`${tenantPath}/contact/verify`, code)}
            again={modal ? undefined : `${tenantPath}/settings/account`}
          />
          {modal && (
            <Button type="button" size="xs" onClick={() => setSent(false)}>
              Use a different address
            </Button>
          )}
        </div>
      ) : (
        !isProblem(issue, PROBLEMS.contactOff) && (
          <form className="grid max-w-[480px] gap-3" noValidate onSubmit={request}>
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
            {modal ? (
              <>
                <Notice
                  tone="info"
                  title="Initiating browser required"
                  detail="The verification link works only in this browser for this workspace."
                />
                <div className="flex justify-end gap-2">
                  <Button type="button" onClick={() => setOpen(false)}>
                    Cancel
                  </Button>
                  <Button type="submit" variant="primary" disabled={busy}>
                    {busy ? 'Sending…' : 'Send verification link'}
                  </Button>
                </div>
              </>
            ) : (
              <>
                <p className={HINT}>Needs a sign-in from the last five minutes. Your sign-in, password and access do not change.</p>
                <div>
                  <Button type="submit" variant="primary" disabled={busy}>
                    Send verification link
                  </Button>
                </div>
              </>
            )}
          </form>
        )
      )}
    </div>
  );

  if (modal) {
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
          subtitle="Open the emailed link in this browser within fifteen minutes, or paste its code here."
        >
          {body}
        </Modal>
      </Section>
    );
  }

  return (
    <Section
      title="Recovery email"
      aria-label="Recovery email"
      description="Wyrd sends password reset codes for this account to your verified recovery email, and lists this workspace when you ask which workspaces the address can sign in to. Verifying a new address replaces the old one, which is told of the change."
    >
      {body}
    </Section>
  );
}
