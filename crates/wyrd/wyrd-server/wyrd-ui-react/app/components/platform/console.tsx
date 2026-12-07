/**
 * The pieces every platform console page shares: a refusal, an action's
 * outcome, and same-operator re-authentication before a destructive change.
 */
import { createContext, use, useCallback, useEffect, useRef, useState, type FormEvent, type ReactNode } from 'react';
import { useFetcher } from 'react-router';
import { worded } from '$lib/platform-copy';
import type { PlatformMethod } from '$lib/server/auth/platform-sessions';
import type { WyrdProblem } from '$lib/server/problem';
import { guidance } from '~/components/observe/Console';
import { PasswordInput } from '~/components/settings/parts';
import { Button, Field, Modal, Notice } from '~/components/ui/primitives';

/** Rust's refusal of a destructive change whose five-minute proof is stale. */
const STALE = 'WYRD_AUTH_403_RECENT_LOGIN_REQUIRED';

/** What a console action answers: a refusal with nothing changed, or a confirmation. */
export type Acted = { problem?: WyrdProblem; notice?: string };

/** A console refusal: its title, what to do about it and Rust's code. */
export function ConsoleProblem({ issue, testid }: { issue: WyrdProblem; testid?: string }) {
  return (
    <div data-testid={testid}>
      <Notice tone={issue.status >= 500 ? 'danger' : 'warn'} title={issue.title} detail={guidance(issue)} code={issue.code || undefined} />
    </div>
  );
}

/** An action's outcome above the page: its refusal, or its confirmation. */
export function Outcome({ acted }: { acted: Acted | undefined }) {
  return (
    <>
      {acted?.problem && <ConsoleProblem issue={acted.problem} />}
      <div role="status" aria-live="polite" data-testid="notice">
        {acted?.notice && <Notice tone="ok" title={acted.notice} />}
      </div>
    </>
  );
}

/** The destructive change waiting on the operator's fresh proof: what it is, and the form that applies it. */
type Pending = { label: string; form: HTMLFormElement };

const Ask = createContext<(change: Pending) => void>(() => undefined);

/**
 * One console page's form actions. `guard(label)` is the `onSubmit` of a
 * form: when Rust refuses its change for a stale proof, the console asks the
 * operator to confirm it is them and submits that same form again. `acted`
 * is the latest answer without that refusal, and `round` counts accepted
 * answers, so a form keyed by it starts clean after each one.
 */
export function useConsoleChange<T extends Acted = Acted>() {
  const fetcher = useFetcher<T>();
  const ask = use(Ask);
  const submitted = useRef<Pending | null>(null);
  const [round, setRound] = useState(0);
  useEffect(() => {
    if (!fetcher.data) return;
    if (fetcher.data.problem?.code === STALE) {
      if (submitted.current) ask(submitted.current);
    } else if (!fetcher.data.problem) setRound((count) => count + 1);
    // Only a new answer asks or counts.
  }, [fetcher.data]);
  const guard = (label: string) => (event: FormEvent<HTMLFormElement>) => {
    submitted.current = { label, form: event.currentTarget };
  };
  return { fetcher, guard, round, busy: fetcher.state !== 'idle', acted: fetcher.data?.problem?.code === STALE ? undefined : fetcher.data };
}

/**
 * Same-operator re-authentication around the console's pages. A password
 * session proves its own password again; an SSO session signs in anew at the
 * platform identity provider in a pop-up the callback page reports back
 * from. A proof finishing after Cancel, or for a change since replaced,
 * applies nothing. `unreachable` is the problem shown when the console
 * cannot reach Wyrd.
 */
export function ConsoleReauth({ method, unreachable, children }: { method: PlatformMethod; unreachable: WyrdProblem; children: ReactNode }) {
  const [pending, setPending] = useState<Pending | null>(null);
  const [issue, setIssue] = useState<WyrdProblem | null>(null);
  const [confirming, setConfirming] = useState(false);
  /** The change still asked about, read after each await. */
  const asked = useRef<Pending | null>(null);

  const ask = useCallback((change: Pending) => {
    asked.current = change;
    setPending(change);
    setIssue(null);
    setConfirming(false);
  }, []);
  const cancel = () => {
    asked.current = null;
    setPending(null);
    setConfirming(false);
  };
  /** Apply `change` only while it is still the one asked about. */
  const proven = (change: Pending | null) => {
    if (!change || asked.current !== change) return;
    cancel();
    change.form.requestSubmit();
  };
  /** Only the prompt still asking takes the refusal, and it stays open to retry. */
  const refused = (change: Pending | null, problem: WyrdProblem) => {
    if (asked.current !== change) return;
    setConfirming(false);
    setIssue(problem);
  };
  const begin = () => {
    setConfirming(true);
    setIssue(null);
    return asked.current;
  };

  async function password(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const value = String(new FormData(event.currentTarget).get('password') ?? '');
    const change = begin();
    let problem: WyrdProblem;
    try {
      const response = await fetch('/platform/ui/reauth', { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify({ password: value }) });
      if (response.ok) return proven(change);
      problem = worded((await response.json()) as WyrdProblem, 'reauth', 401);
    } catch {
      problem = unreachable;
    }
    refused(change, problem);
  }

  async function sso() {
    const change = begin();
    // Opened before any await, so the click still allows it.
    const popup = window.open('', 'wyrd-platform-reauth', 'popup,width=520,height=680');
    let problem: WyrdProblem;
    try {
      const response = await fetch('/platform/ui/reauth/sso', { method: 'POST' });
      const body = (await response.json()) as WyrdProblem & { authorization_url?: string };
      const target = response.ok ? body.authorization_url : undefined;
      if (target) {
        // Without a pop-up the console page itself goes to the provider and nothing is applied.
        if (!popup) return location.assign(target);
        // The pop-up's report; `undefined` once it closed unreported or the prompt was cancelled.
        const returned = await new Promise<WyrdProblem | null | undefined>((resolve) => {
          const done = (value: WyrdProblem | null | undefined) => {
            removeEventListener('message', heard);
            clearInterval(watch);
            resolve(value);
          };
          const heard = (event: MessageEvent) => {
            if (event.origin !== location.origin || event.source !== popup || event.data?.type !== 'wyrd-platform-reauth') return;
            done((event.data.problem as WyrdProblem | null | undefined) ?? null);
          };
          const watch = setInterval(() => {
            if (popup.closed || asked.current !== change) done(undefined);
          }, 500);
          addEventListener('message', heard);
          popup.location.assign(target);
        });
        popup.close();
        if (returned === null) return proven(change);
        if (returned === undefined) {
          if (asked.current === change) setConfirming(false);
          return;
        }
        problem = returned;
      } else problem = body;
    } catch {
      problem = unreachable;
    }
    popup?.close();
    refused(change, problem);
  }

  return (
    <Ask value={ask}>
      {children}
      <Modal open={pending !== null} onOpenChange={(open) => !open && cancel()} title="Confirm it is you">
        <div className="grid gap-3 text-[13px]">
          <p className="m-0">
            <b>{pending?.label}</b> is a destructive platform change. Confirm your own sign-in again; it stays fresh for five minutes. Nothing changes until you do.
          </p>
          {issue && <ConsoleProblem issue={issue} />}
          {method === 'password' ? (
            <form className="grid gap-3" onSubmit={password}>
              <Field label="Your password">
                <PasswordInput name="password" required autoComplete="current-password" readOnly={confirming} />
              </Field>
              <div className="flex justify-end gap-2">
                <Button type="button" onClick={cancel}>
                  Cancel
                </Button>
                <Button type="submit" variant="primary" disabled={confirming} aria-busy={confirming || undefined}>
                  {confirming ? 'Confirming…' : 'Confirm'}
                </Button>
              </div>
            </form>
          ) : (
            <>
              <p className="m-0 text-[var(--muted)]">Your identity provider asks you to sign in again, even if you are signed in there.</p>
              <div className="flex justify-end gap-2">
                <Button type="button" onClick={cancel}>
                  Cancel
                </Button>
                <Button type="button" variant="primary" onClick={sso} disabled={confirming} aria-busy={confirming || undefined}>
                  {confirming ? 'Waiting for platform SSO…' : 'Continue with platform SSO'}
                </Button>
              </div>
            </>
          )}
        </div>
      </Modal>
    </Ask>
  );
}
