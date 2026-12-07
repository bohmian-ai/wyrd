import { useState } from 'react';
import { PROBLEMS, PROOF_REFUSALS, auth, refusal } from '$lib/onboarding';
import { EntryLink, Links, NOTE, Proof } from '~/components/onboarding';
import type { ShownProblem } from '~/components/observe/Console';
import { Button } from '~/components/ui/primitives';

type Workspace = { tenant: string; display_name: string; login_url: string };

export const meta = () => [{ title: 'Your workspaces · Wyrd' }];

/**
 * The page a discovery link opens: the workspaces where the proven address
 * is a verified recovery email, each linking only to its own sign-in page.
 * Later pages read with the five-minute read cookie the proof set.
 */
export default function WorkspacesVerify() {
  const [shown, setShown] = useState<Workspace[]>([]);
  const [cursor, setCursor] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [issue, setIssue] = useState<ShownProblem | null>(null);

  /** Take one page of the server's answer. */
  function take(body: Record<string, unknown> | null) {
    setShown((before) => [...before, ...((body?.workspaces as Workspace[] | undefined) ?? [])]);
    setCursor(typeof body?.next_cursor === 'string' ? body.next_cursor : null);
  }

  async function verify(proof: string) {
    const answer = await auth('/auth/browser/workspaces/verify', { proof });
    if (answer.status !== 200) return refusal(answer, PROOF_REFUSALS);
    take(answer.body);
    return null;
  }

  async function more() {
    setLoading(true);
    const answer = await auth(`/auth/browser/workspaces?cursor=${encodeURIComponent(cursor ?? '')}`);
    setLoading(false);
    if (answer.status === 200) take(answer.body);
    else setIssue(refusal(answer, { WYRD_AUTH_400_INVALID_STATE: PROBLEMS.readExpired }));
  }

  return (
    <Proof heading="Find your workspaces" doneHeading="Your workspaces" verify={verify} restart={['/workspaces', 'Request a new link']} problem={issue}>
      {shown.length ? (
        <>
          <p className={NOTE}>Sign in to each workspace on its own page. This list stays readable for five minutes.</p>
          <ul aria-label="Workspaces for this address" className="m-0 list-none divide-y divide-[var(--border-soft)] border-y border-[var(--border-soft)] p-0">
            {shown.map((workspace) => (
              <li key={workspace.tenant}>
                <a href={workspace.login_url} className="group flex items-baseline justify-between gap-3 px-1 py-2 text-[13px] no-underline hover:bg-[var(--surface-hover)]">
                  <span className="min-w-0 font-medium text-[var(--declare)] [overflow-wrap:anywhere] group-hover:underline">{workspace.display_name}</span>
                  <code className="font-mono text-[11.5px] text-[var(--muted)]">{workspace.tenant}</code>
                </a>
              </li>
            ))}
          </ul>
          {cursor && !issue && (
            <Button type="button" size="md" className="w-full" onClick={more} disabled={loading} aria-busy={loading || undefined}>
              {loading ? 'Loading…' : 'More workspaces'}
            </Button>
          )}
        </>
      ) : (
        <p role="status" className={NOTE}>
          No workspaces to show for this address. Only workspaces where it is a verified recovery email appear here.
        </p>
      )}
      <Links>
        <EntryLink href="/">Enter a workspace URL</EntryLink>
        {issue && <EntryLink href="/workspaces">Request a new link</EntryLink>}
      </Links>
    </Proof>
  );
}
