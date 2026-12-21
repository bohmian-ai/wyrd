/** Root workspace entry page (`/`). Accepts a workspace key or pasted URL and stays on this origin. */
import { useState, type FormEvent } from 'react';
import { useNavigate } from '@tanstack/react-router';
import { useQuery } from '@tanstack/react-query';
import { Entry, EntryLink, Links, NOTE } from '@spa/components/onboarding';
import { Button, Field, Input } from '@spa/components/ui/core';
import { methodsQueryOptions } from '@spa/lib/queries';
import { SpaHttpError, type ShownProblem } from '@spa/lib/problems';
import { tenantKeyOf } from '@spa/lib/tenant';

export default function HomeEntry() {
  const navigate = useNavigate();
  const [value, setValue] = useState('');
  const [issue, setIssue] = useState<ShownProblem | null>(null);
  const methodsQuery = useQuery(methodsQueryOptions(null));

  const create = methodsQuery.data?.signup ?? false;
  const discover = methodsQuery.data?.email_discovery ?? false;
  const loadProblem = methodsQuery.error instanceof SpaHttpError ? methodsQuery.error.problem : null;

  function onSubmit(event: FormEvent) {
    event.preventDefault();
    const key = tenantKeyOf(value);
    if (!key) {
      setIssue({
        status: 400,
        code: 'WYRD_SPEC_400_VALIDATION',
        title: 'Enter a valid workspace key or URL',
        remediation: 'Use a lowercase slug like acme, or paste a /t/<slug> URL.',
      });
      return;
    }
    setIssue(null);
    void navigate({ to: '/t/$tenantKey/login', params: { tenantKey: key } });
  }

  return (
    <Entry
      heading="Welcome to Wyrd"
      issue={issue ?? loadProblem}
      recovery={
        methodsQuery.isError ? (
          <Button type="button" size="sm" className="w-full" onClick={() => void methodsQuery.refetch()}>
            Retry loading options
          </Button>
        ) : undefined
      }
    >
      <p className={NOTE}>Enter your workspace to continue to its sign-in.</p>
      <form onSubmit={onSubmit} className="grid gap-3">
        <Field label="Workspace" hint="Its key, such as acme, or its URL.">
          <Input
            className="h-9 font-mono"
            name="tenantKey"
            required
            autoFocus
            autoComplete="organization"
            autoCapitalize="none"
            spellCheck={false}
            placeholder="acme"
            value={value}
            onChange={(event) => setValue(event.currentTarget.value)}
          />
        </Field>
        <Button type="submit" variant="primary" size="md" className="w-full">
          Continue to sign-in
        </Button>
      </form>
      {(create || discover) && (
        <Links label="Other ways in">
          {create && <EntryLink href="/signup">Create a workspace</EntryLink>}
          {discover && <EntryLink href="/workspaces">Find my workspaces</EntryLink>}
        </Links>
      )}
    </Entry>
  );
}
