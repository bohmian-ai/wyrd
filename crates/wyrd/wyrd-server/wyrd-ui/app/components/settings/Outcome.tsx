import { useEffect, useRef, useState } from 'react';
import type { useFetcher } from 'react-router';
import { fmtInstant } from 'wyrd-ai-ui/format';
import { CONTROL } from '~/components/repositories/parts';
import { Button, Notice } from '~/components/ui/primitives';
import { CopyButton } from '~/components/verify/parts';
import type { AccessActed } from '~/server/access';
import { Refused } from './parts';

const DELIVERY = { not_emailed: 'Not emailed', accepted: 'Emailed', failed: 'Not delivered' } as const;
const SECRET = 'block rounded-[2px] border border-[var(--border)] bg-[var(--code-bg)] px-2.5 py-1.5 font-mono text-[12px] text-[var(--code-text)] [overflow-wrap:anywhere] select-all';

/**
 * The one fetcher an access page posts every access action through. Its
 * answer outlives the drawer that posted it, so a key or link shown once
 * stays on the page after the drawer closes.
 */
export type AccessFetcher = ReturnType<typeof useFetcher<AccessActed>>;

/**
 * Run `then` once the server accepts the submission armed by the returned
 * `onSubmit` handler; a refusal runs nothing.
 */
export function useAccepted(fetcher: AccessFetcher, then: () => void) {
  const armed = useRef(false);
  const run = useRef(then);
  run.current = then;
  useEffect(() => {
    if (!armed.current || fetcher.state !== 'idle' || !fetcher.data) return;
    armed.current = false;
    if (!fetcher.data.problem) run.current();
  }, [fetcher.state, fetcher.data]);
  return () => {
    armed.current = true;
  };
}

/** A key's secret, shown once: copy it or dismiss it; a reload never brings it back. */
export function IssuedKey({ credential, onDismiss }: { credential: string; onDismiss: () => void }) {
  return (
    <Notice tone="ok" title="Key created" detail="Copy it now; it is not shown again.">
      <code className={SECRET} data-secret>
        {credential}
      </code>
      <div className="flex gap-2 pt-1">
        <CopyButton className={CONTROL} text={credential} />
        <Button type="button" onClick={onDismiss}>
          Dismiss
        </Button>
      </div>
    </Notice>
  );
}

/**
 * The result of one access action, from the action's own response: a refusal
 * (nothing changed), a confirmation, a new key or new invitation links. Keys
 * and links exist only in this result; dismissing or reloading discards them.
 */
export function Outcome({ form }: { form: AccessFetcher['data'] }) {
  const [dismissed, setDismissed] = useState<string>();
  if (!form) return null;
  if (form.problem) return <Refused problem={form.problem} />;
  const sent = form.invitations && form.invitations[0]?.link !== dismissed ? form.invitations : undefined;
  if (sent?.length)
    return (
      <div aria-label="Invitation links">
        <Notice
          tone="ok"
          title={sent.length === 1 ? '1 invitation sent' : `${sent.length} invitations sent`}
          detail={`Each link works once and expires ${fmtInstant(Date.parse(sent[0].expiresAt))}. Copy them now if email is off; they are not shown again.`}
          remediation={sent.some((one) => one.delivery === 'not_emailed') ? 'Wyrd does not email invitations until an operator configures a mail relay.' : undefined}
        >
          <ul className="m-0 grid list-none gap-2 p-0 pt-1">
            {sent.map((one) => (
              <li key={one.link} className="grid gap-1 text-[12.5px]">
                <span>
                  {one.recipient} <span className="text-[var(--muted)]">· {DELIVERY[one.delivery]}</span>
                </span>
                <code className={SECRET} data-secret>
                  {one.link}
                </code>
              </li>
            ))}
          </ul>
          <div className="flex gap-2 pt-1">
            <CopyButton className={CONTROL} label="Copy links" text={sent.map((one) => `${one.recipient}\t${one.link}`).join('\n')} />
            <Button type="button" onClick={() => setDismissed(sent[0].link)}>
              Dismiss
            </Button>
          </div>
        </Notice>
      </div>
    );
  const issued = form.issued && form.issued.id !== dismissed ? form.issued : undefined;
  if (issued) return <IssuedKey credential={issued.credential} onDismiss={() => setDismissed(issued.id)} />;
  return form.done ? <Notice tone="ok" title={form.done} /> : null;
}
