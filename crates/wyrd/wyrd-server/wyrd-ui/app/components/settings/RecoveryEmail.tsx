/**
 * Browser-safe Account Recovery email section shared by SSR and SPA hosts.
 * Calls `/auth/browser/email/request` directly from the browser because Rust
 * binds that flow's cookie to `/auth/browser/email`.
 */
import { useRef, useState, type FormEvent } from 'react';
import { PROBLEMS, auth, emailError, openProof, refusal } from '$lib/onboarding';
import { problemGuidance, type ShownProblem } from '$lib/problems';
import { CheckEmail } from '~/components/onboarding';
import { HINT, PRIMARY } from '~/components/settings/controls';
import { Button, Field, Input, Modal, Notice, Section } from '~/components/ui/core';

/**
 * The Account page's Recovery email section. Supports both inline rendering
 * (SSR) and dialog rendering (SPA) while sharing one validation, request,
 * proof-check, and refusal workflow.
 */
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
      {issue === PROBLEMS.recent ? (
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
        issue !== PROBLEMS.contactOff && (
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
                <Notice tone="info" title="Initiating browser required" detail="The verification link works only in this browser for this workspace." />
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
