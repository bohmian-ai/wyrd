/**
 * The one confirmation boundary for sensitive platform changes. Rust decides
 * when fresh proof is needed: a change is sent as asked, and only when the
 * server answers that recent sign-in is required does this dialog name the
 * administrator and the pending change, collect proof through that
 * administrator's own method, and send the same change again.
 *
 * Exactly one change is pending at a time. Cancelling forgets it and withdraws
 * the sign-in the server is waiting for, so a sign-in window that finishes later
 * neither resumes the change nor counts as fresh proof for another one.
 */
import { createContext, use, useEffect, useRef, useState, type FormEvent, type ReactNode } from 'react';
import type { PlatformBrowserSessionView } from '@spa/generated/contracts';
import { PasswordInput } from '@spa/components/settings/controls';
import { Button, Field, Modal } from '@spa/components/ui/core';
import { initials } from '@spa/lib/format';
import { deletePlatformOidcReauth, getPlatformSession, postPlatformOidcReauth, postPlatformPasswordReauth } from '@spa/lib/http';
import { needsConfirmation, onPlatformMessage } from '@spa/lib/platform';
import { isEnded, problemGuidance, shownProblem } from '@spa/lib/problems';

/** A pending change in the administrator's words. */
export type Change = {
  /** The dialog's title, such as "Confirm and save settings". */
  readonly title: string;
  /** What changes and how far it reaches. */
  readonly effect: ReactNode;
};

/** Sends a change, confirming it first when the server asks. Resolves to `null` when the administrator cancels. */
export type Send = <T>(change: Change, send: () => Promise<T>) => Promise<{ readonly sent: T } | null>;

type Pending = {
  readonly change: Change;
  /** Send the change again; answers whether the server still wants proof. */
  readonly resume: () => Promise<boolean>;
  readonly cancel: () => void;
};

const SendContext = createContext<Send | null>(null);

/** The console's confirmation boundary. */
export function useSend(): Send {
  const send = use(SendContext);
  if (!send) throw new Error('useSend needs the platform console around it');
  return send;
}

export function ConfirmProvider({
  session,
  onEnded,
  children,
}: {
  session: PlatformBrowserSessionView;
  /** The session is over, or belongs to somebody else now. */
  onEnded: () => void;
  children: ReactNode;
}) {
  const [pending, setPending] = useState<Pending | null>(null);

  const send: Send = async (change, ask) => {
    /** A change refused as unauthenticated means the session is over, which no page has to explain. */
    const attempt = async () => {
      try {
        return await ask();
      } catch (cause) {
        if (isEnded(cause)) onEnded();
        throw cause;
      }
    };
    try {
      return { sent: await attempt() };
    } catch (cause) {
      if (!needsConfirmation(cause)) throw cause;
    }
    return new Promise((resolve, reject) => {
      setPending({
        change,
        cancel: () => {
          setPending(null);
          resolve(null);
        },
        resume: async () => {
          try {
            const sent = await attempt();
            setPending(null);
            resolve({ sent });
          } catch (cause) {
            if (needsConfirmation(cause)) return false;
            setPending(null);
            reject(cause as Error);
          }
          return true;
        },
      });
    });
  };

  return (
    <SendContext value={send}>
      {children}
      {pending && <ConfirmDialog pending={pending} session={session} onEnded={onEnded} />}
    </SendContext>
  );
}

const BLOCKED = 'The sign-in window was blocked. Allow pop-ups for this site and try again.';

function ConfirmDialog({ pending, session, onEnded }: { pending: Pending; session: PlatformBrowserSessionView; onEnded: () => void }) {
  const [password, setPassword] = useState('');
  const [phase, setPhase] = useState<'idle' | 'waiting' | 'cancelling' | 'saving'>('idle');
  const [error, setError] = useState<string>();
  /** The opaque state of the sign-in window this dialog is waiting for. */
  const awaited = useRef<string | null>(null);
  /** Set once the dialog is cancelled or unmounted, so nothing in flight can resume the change. */
  const over = useRef(false);
  const bySso = session.method === 'oidc';
  const wrongPerson = `Sign in as ${session.name} to continue. Nothing was changed.`;

  function refuse(message: string) {
    if (over.current) return;
    awaited.current = null;
    setPhase('idle');
    setError(message);
  }

  /** Resume only when the server says this same administrator is freshly proven. */
  async function resumeAs(live: PlatformBrowserSessionView) {
    if (over.current) return;
    if (live.principal_id !== session.principal_id) return onEnded();
    if (!live.recent) return refuse(wrongPerson);
    setPhase('saving');
    if (!(await pending.resume())) refuse('Confirm again to continue. Nothing was changed.');
  }

  /** A `401` may mean refused proof or a finished session; only the session itself can tell. */
  async function afterRefusal(cause: unknown, message: string) {
    if (!isEnded(cause)) {
      const problem = shownProblem(cause);
      return refuse(`${problem.title}. ${problemGuidance(problem)}`);
    }
    await refuseIfLive(message);
  }

  /** Say why proof was refused, unless the session it was for is over or somebody else's: then the console goes. */
  async function refuseIfLive(message: string) {
    try {
      const live = await getPlatformSession();
      if (over.current) return;
      if (live.principal_id !== session.principal_id) return onEnded();
      refuse(message);
    } catch (gone) {
      if (over.current) return;
      if (isEnded(gone)) return onEnded();
      refuse(`${shownProblem(gone).title}. ${problemGuidance(shownProblem(gone))}`);
    }
  }

  useEffect(() => {
    over.current = false;
    const stop = onPlatformMessage((message) => {
      if (message.kind !== 'proof' || message.state !== awaited.current) return;
      awaited.current = null;
      if (!message.accepted) return void refuseIfLive(wrongPerson);
      getPlatformSession().then(resumeAs, (cause: unknown) => afterRefusal(cause, wrongPerson));
    });
    return () => {
      over.current = true;
      stop();
      // Gone without an answer: the sign-in it was waiting for must not count later.
      if (awaited.current) void deletePlatformOidcReauth().catch(() => undefined);
    };
  }, []);

  async function confirmPassword(event: FormEvent) {
    event.preventDefault();
    setError(undefined);
    setPhase('saving');
    try {
      const live = await postPlatformPasswordReauth({ password });
      await resumeAs(live);
    } catch (cause) {
      await afterRefusal(cause, 'Password not accepted. Try again.');
    } finally {
      setPassword('');
    }
  }

  async function confirmSso() {
    setError(undefined);
    // Opened inside the click, before any await, or the browser blocks it.
    const popup = window.open('', '_blank', 'popup,width=520,height=680');
    if (!popup) return setError(BLOCKED);
    setPhase('waiting');
    try {
      const begun = await postPlatformOidcReauth();
      if (over.current) return popup.close();
      awaited.current = begun.state;
      popup.location.href = begun.authorization_url;
    } catch (cause) {
      popup.close();
      await afterRefusal(cause, wrongPerson);
    }
  }

  async function cancel() {
    // A change already sent cannot be called back.
    if (phase === 'saving' || phase === 'cancelling') return;
    over.current = true;
    if (phase === 'waiting') {
      setPhase('cancelling');
      try {
        await deletePlatformOidcReauth();
      } catch (cause) {
        if (isEnded(cause)) return onEnded();
        over.current = false;
        setPhase('waiting');
        return setError('The sign-in could not be cancelled. Cancel again.');
      }
      awaited.current = null;
    }
    pending.cancel();
  }

  const actions = (
    <div className="flex justify-end gap-2 pt-1">
      <Button type="button" onClick={() => void cancel()} disabled={phase === 'saving' || phase === 'cancelling'}>
        Cancel
      </Button>
      {bySso ? (
        <Button type="button" variant="primary" disabled={phase !== 'idle'} onClick={() => void confirmSso()}>
          {phase === 'idle' ? 'Sign in with SSO' : phase === 'saving' ? 'Saving…' : 'Waiting for SSO…'}
        </Button>
      ) : (
        <Button type="submit" variant="primary" disabled={phase !== 'idle' || !password}>
          {phase === 'saving' ? 'Confirming…' : 'Confirm and save'}
        </Button>
      )}
    </div>
  );

  return (
    <Modal open onOpenChange={(open) => !open && void cancel()} title={pending.change.title}>
      <form className="grid gap-3.5" onSubmit={bySso ? (event) => event.preventDefault() : confirmPassword}>
        <p className="m-0 flex items-center gap-2 text-[14px]">
          <span
            aria-hidden="true"
            className="flex h-7 w-7 shrink-0 items-center justify-center rounded-full bg-[var(--declare-soft)] text-[12px] font-semibold text-[var(--declare)]"
          >
            {initials(session.name)}
          </span>
          <span className="min-w-0 [overflow-wrap:anywhere]">
            <b>{session.name}</b> · Platform admin
          </span>
        </p>
        <p className="m-0 text-[14px]">{pending.change.effect}</p>
        {error && (
          <p role="alert" className="m-0 rounded-md bg-[var(--warn-soft)] px-3 py-2 text-[14px] text-[var(--warn-text)]">
            {error}
          </p>
        )}
        {bySso ? (
          <p className="m-0 text-[14px] text-[var(--muted)]">
            Sign in again with platform SSO in a new window. Once confirmed, Wyrd will make this change.
          </p>
        ) : (
          <Field label="Platform password">
            <PasswordInput autoFocus autoComplete="current-password" value={password} onChange={(event) => setPassword(event.currentTarget.value)} />
          </Field>
        )}
        {actions}
      </form>
    </Modal>
  );
}
