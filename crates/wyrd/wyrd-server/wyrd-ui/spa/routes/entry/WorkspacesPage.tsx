/** Generic, non-enumerating workspace discovery request (`/workspaces`). */
import { useRef, useState, type FormEvent } from 'react';
import { useQuery } from '@tanstack/react-query';
import { PROBLEMS, emailError, isProblem, openProof, requestWorkspaceDiscovery } from '@spa/lib/onboarding';
import { CheckEmail, Entry, EntryLink, Links, NOTE, WIDE_PRIMARY } from '@spa/components/onboarding';
import { Button, Field, Input } from '@spa/components/ui/core';
import { SpaHttpError, type ShownProblem } from '@spa/lib/problems';
import { methodsQueryOptions } from '@spa/lib/queries';

export default function WorkspacesPage() {
  const input = useRef<HTMLInputElement>(null);
  const methodsQuery = useQuery(methodsQueryOptions(null));
  const [issue, setIssue] = useState<ShownProblem | null>(null);
  const [email, setEmail] = useState('');
  const [checked, setChecked] = useState(false);
  const [sent, setSent] = useState(false);
  const [busy, setBusy] = useState(false);

  const loadProblem = methodsQuery.error instanceof SpaHttpError ? methodsQuery.error.problem : null;
  const discoveryOff = methodsQuery.isSuccess && !methodsQuery.data.email_discovery;
  const shownIssue = issue ?? loadProblem ?? (discoveryOff ? PROBLEMS.discoveryOff : null);
  const error = checked ? emailError(email) : '';

  async function request(event: FormEvent) {
    event.preventDefault();
    setChecked(true);
    if (emailError(email)) return input.current?.focus();
    setBusy(true);
    const failed = await requestWorkspaceDiscovery(email);
    setBusy(false);
    setSent(!failed);
    setIssue(failed);
  }

  return (
    <Entry
      heading={sent ? 'Check your email' : 'Find your workspaces'}
      issue={shownIssue}
      recovery={
        methodsQuery.isError ? (
          <Button type="button" size="md" className="w-full" onClick={() => void methodsQuery.refetch()}>
            Retry
          </Button>
        ) : undefined
      }
    >
      {methodsQuery.isPending ? (
        <p role="status" aria-busy="true" className={NOTE}>
          Checking whether email discovery is available…
        </p>
      ) : methodsQuery.isError ? null : sent ? (
        <CheckEmail address={email.trim()} onVerify={(code) => openProof('/workspaces/verify', code)} again="/workspaces" />
      ) : isProblem(shownIssue, PROBLEMS.discoveryOff) || !methodsQuery.data.email_discovery ? (
        <a className={WIDE_PRIMARY} href="/">
          Enter a workspace URL
        </a>
      ) : (
        <>
          <p className={NOTE}>
            We email a link that lists the workspaces where this address is a verified recovery email. The message itself names no workspace.
          </p>
          <form className="grid gap-3" noValidate onSubmit={request}>
            <Field label="Email" error={error || undefined}>
              <Input
                className="h-9"
                type="email"
                name="email"
                autoComplete="email"
                readOnly={busy}
                ref={input}
                value={email}
                onChange={(event) => setEmail(event.currentTarget.value)}
              />
            </Field>
            <Button type="submit" variant="primary" size="md" className="w-full" disabled={busy}>
              Email me a link
            </Button>
          </form>
          <Links>
            <EntryLink href="/">Enter a workspace URL</EntryLink>
          </Links>
        </>
      )}
    </Entry>
  );
}
