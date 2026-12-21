/**
 * The pieces every signed-out page shares: the centered entry card, the
 * answer to an email-proof request, and the page an email link opens.
 */
import { useEffect, useRef, useState, type FormEvent, type ReactNode } from 'react';
import { problemGuidance, type ShownProblem } from '@spa/lib/problems';
import { PRIMARY } from '@spa/components/settings/controls';
import { Button, CONTROL, Field, Input, LINK, Notice, WyrdLogo, cn } from '@spa/components/ui/core';

/** A link drawn as a full-width `Button`. */
export const WIDE = cn(CONTROL, 'h-9 w-full justify-center');
/** A link drawn as a full-width primary `Button`. */
export const WIDE_PRIMARY = cn(PRIMARY, 'h-9 w-full justify-center');
/** A short line of muted guidance inside the card. */
export const NOTE = 'm-0 text-[12.5px] leading-[18px] text-[var(--muted)]';

/** The secondary links that close a card. */
export function Links({ label, children }: { label?: string; children: ReactNode }) {
  return (
    <nav aria-label={label} className="flex flex-wrap justify-center gap-x-4 gap-y-1.5">
      {children}
    </nav>
  );
}

/** One secondary link; a plain anchor, since these pages cross documents and proofs. */
export function EntryLink({ href, children }: { href: string; children: ReactNode }) {
  return (
    <a className={cn(LINK, 'text-[12.5px] font-normal')} href={href}>
      {children}
    </a>
  );
}

/** A finished step, said in words and a glyph. */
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

/** The rule with a word that separates two ways through one card. */
export function Or({ children = 'or' }: { children?: ReactNode }) {
  return (
    <p className="m-0 flex items-center gap-2.5 font-mono text-[11px] text-[var(--muted)] before:h-px before:flex-1 before:bg-[var(--border-soft)] after:h-px after:flex-1 after:bg-[var(--border-soft)]">
      {children}
    </p>
  );
}

/**
 * The signed-out entry card: the mark, the page heading, the safe problem
 * when there is one, an optional recovery control shown even during 5xx
 * outages, and the page's forms. A server-side refusal (5xx) hides the forms,
 * since nothing the person submits can succeed.
 */
export function Entry({
  heading,
  eyebrow,
  issue,
  recovery,
  children,
}: {
  heading: string;
  eyebrow?: string;
  issue?: ShownProblem | null;
  recovery?: ReactNode;
  children: ReactNode;
}) {
  const down = (issue?.status ?? 0) >= 500 || (issue !== null && issue !== undefined && issue.status === undefined && !issue.code);
  return (
    <main className="flex min-h-screen items-center justify-center bg-[var(--bg)] px-4 py-10">
      <div className="grid w-full max-w-[380px] gap-4 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] p-6 shadow-[var(--card-shadow)]">
        <header className="flex items-center gap-2.5">
          <WyrdLogo size={24} />
          <div className="min-w-0">
            <h1 className="m-0 text-[16px] font-semibold text-[var(--text)] [overflow-wrap:anywhere]">{heading}</h1>
            {eyebrow && <p className="m-0 font-mono text-[11.5px] text-[var(--muted)]">{eyebrow}</p>}
          </div>
        </header>
        {issue && (
          <Notice
            tone={down ? 'danger' : 'warn'}
            title={down ? (issue.status && issue.status >= 500 ? 'Sign-in unavailable' : issue.title) : issue.title}
            detail={down ? (issue.remediation || 'Please try again later.') : problemGuidance(issue)}
            code={issue.code || undefined}
          />
        )}
        {recovery}
        {!down && children}
      </div>
    </main>
  );
}

/**
 * The answer to every email-proof request: identical whatever the address,
 * with a field to paste the message's code. `onVerify` receives the trimmed
 * code and settles when the page has the server's answer.
 */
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

/**
 * The page an email link opens. Opening it consumes nothing: on mount the
 * page clears the link's `#proof=` fragment from the address bar, then POSTs
 * the proof; without a fragment the person pastes the code. `verify` POSTs
 * one proof and answers the problem to show, or null once it is accepted, so
 * each purpose keeps its own endpoint and wording. `children` is the accepted
 * state; `problem` is a refusal after acceptance, such as an expired list read.
 */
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
    // A proof works once, so a development double-mount must not post it twice.
    if (opened.current) return;
    opened.current = true;
    const proof = new URLSearchParams(location.hash.slice(1)).get('proof');
    if (!proof) return setPhase('paste');
    history.replaceState(history.state, '', location.pathname + location.search);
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
