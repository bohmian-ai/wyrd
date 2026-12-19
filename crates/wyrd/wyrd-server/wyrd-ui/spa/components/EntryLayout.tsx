/**
 * Shared signed-out entry layout, secondary links, email check, and proof
 * verification view matching the approved entry/login/invitation/reset mocks.
 */
import { useEffect, useRef, useState, type FormEvent, type ReactNode } from 'react';
import { problemGuidance, type ShownProblem } from '../lib/problems';
import { Button, Field, Input, LINK, Notice, WyrdLogo, cn } from './primitives';

export const NOTE = 'm-0 text-[12.5px] leading-[18px] text-[var(--muted)]';
export const WIDE =
  'inline-flex h-9 w-full items-center justify-center gap-1.5 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-3.5 text-[13.5px] font-medium text-[var(--text)] no-underline hover:bg-[var(--surface-hover)]';
export const WIDE_PRIMARY =
  'inline-flex h-9 w-full items-center justify-center gap-1.5 rounded-[2px] border border-transparent bg-[var(--declare-fill)] px-3.5 text-[13.5px] font-semibold text-[var(--declare-ink)] no-underline hover:opacity-90';

export function Links({ label, children }: { label?: string; children: ReactNode }) {
  return (
    <nav aria-label={label} className="flex flex-wrap justify-center gap-x-4 gap-y-1.5">
      {children}
    </nav>
  );
}

export function EntryLink({ href, children }: { href: string; children: ReactNode }) {
  return (
    <a className={cn(LINK, 'text-[12.5px] font-normal')} href={href}>
      {children}
    </a>
  );
}

export function Done({ children }: { children: ReactNode }) {
  return (
    <p role="status" className={NOTE}>
      <span className="text-[var(--ok-text)]" aria-hidden="true">
        ✓
      </span>{' '}
      {children}
    </p>
  );
}

export function Or({ children = 'or' }: { children?: ReactNode }) {
  return (
    <p className="m-0 flex items-center gap-2.5 font-mono text-[11px] text-[var(--muted)] before:h-px before:flex-1 before:bg-[var(--border-soft)] after:h-px after:flex-1 after:bg-[var(--border-soft)]">
      {children}
    </p>
  );
}

export function Entry({
  heading,
  eyebrow,
  issue,
  children,
}: {
  heading: string;
  eyebrow?: string;
  issue?: ShownProblem | null;
  children: ReactNode;
}) {
  const down = (issue?.status ?? 0) >= 500;
  return (
    <main className="flex min-h-screen items-center justify-center bg-[var(--bg)] px-4 py-10">
      <div className="grid w-full max-w-[380px] gap-4 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] p-6">
        <header className="flex items-center gap-2.5">
          <WyrdLogo size={24} />
          <div className="min-w-0">
            <h1 className="m-0 text-[18px] font-semibold tracking-[-0.02em] text-[var(--text)] [overflow-wrap:anywhere]">{heading}</h1>
            {eyebrow && <p className="m-0 font-mono text-[11.5px] text-[var(--muted)]">{eyebrow}</p>}
          </div>
        </header>
        {issue && (
          <Notice
            tone={down ? 'danger' : 'warn'}
            title={down ? 'Sign-in unavailable' : issue.title}
            detail={down ? 'Please try again later.' : problemGuidance(issue)}
            code={issue.code || undefined}
          />
        )}
        {!down && children}
      </div>
    </main>
  );
}

export function CheckEmail({
  address,
  onVerify,
  again,
  againLabel = 'Use a different address',
}: {
  address?: string;
  onVerify: (code: string) => Promise<void> | void;
  again?: string;
  againLabel?: string;
}) {
  const input = useRef<HTMLInputElement>(null);
  const [busy, setBusy] = useState(false);

  async function submit(event: FormEvent) {
    event.preventDefault();
    const code = input.current?.value.trim();
    if (!code) return input.current?.focus();
    setBusy(true);
    await onVerify(code);
    setBusy(false);
  }

  return (
    <>
      <div data-testid="check-email">
        <Notice
          tone="ok"
          title="Check your email"
          detail={
            <>
              {address && (
                <>
                  If mail reaches <b>{address}</b>, it holds a link.{' '}
                </>
              )}
              Open the link in this browser within fifteen minutes, or paste the code from the message here.
            </>
          }
        />
      </div>
      <form className="grid gap-3" noValidate onSubmit={submit}>
        <Field label="Code from the email">
          <Input
            className="h-9 font-mono"
            name="proof"
            autoComplete="one-time-code"
            autoCapitalize="none"
            spellCheck={false}
            readOnly={busy}
            ref={input}
          />
        </Field>
        <Button type="submit" variant="primary" size="md" className="w-full" disabled={busy} aria-busy={busy || undefined}>
          {busy ? 'Checking…' : 'Verify'}
        </Button>
      </form>
      {again && (
        <Links>
          <EntryLink href={again}>{againLabel}</EntryLink>
        </Links>
      )}
    </>
  );
}

export function Proof({
  heading,
  doneHeading,
  eyebrow,
  verify,
  restart,
  problem = null,
  children,
}: {
  heading: string;
  doneHeading: string;
  eyebrow?: string;
  verify: (proof: string) => Promise<ShownProblem | null>;
  restart: readonly [href: string, label: string];
  problem?: ShownProblem | null;
  children: ReactNode;
}) {
  const [phase, setPhase] = useState<'checking' | 'paste' | 'refused' | 'done'>('checking');
  const [issue, setIssue] = useState<ShownProblem | null>(null);
  const opened = useRef(false);

  async function submit(proof: string) {
    setPhase('checking');
    const refused = await verify(proof);
    setIssue(refused);
    setPhase(refused ? 'refused' : 'done');
  }

  useEffect(() => {
    if (opened.current) return;
    opened.current = true;
    const proof = new URLSearchParams(window.location.hash.slice(1)).get('proof');
    if (!proof) {
      setPhase('paste');
      return;
    }
    window.history.replaceState(window.history.state, '', window.location.pathname + window.location.search);
    void submit(proof);
  }, []);

  return (
    <Entry heading={phase === 'done' ? doneHeading : heading} eyebrow={eyebrow} issue={issue ?? problem}>
      {phase === 'checking' ? (
        <p role="status" aria-busy="true" className={NOTE}>
          Checking the link…
        </p>
      ) : phase === 'paste' ? (
        <CheckEmail onVerify={submit} again={restart[0]} againLabel={restart[1]} />
      ) : phase === 'refused' ? (
        <a className={WIDE_PRIMARY} href={restart[0]}>
          {restart[1]}
        </a>
      ) : (
        children
      )}
    </Entry>
  );
}
