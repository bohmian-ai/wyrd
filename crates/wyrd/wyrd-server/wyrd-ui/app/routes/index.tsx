import { Form, redirect, useActionData, useLoaderData, useNavigation, type ActionFunctionArgs, type LoaderFunctionArgs } from 'react-router';
import { tenantKeyOf } from 'wyrd-ai-ui/tenant';
import { browserSessions } from '$lib/server/auth/browser-sessions';
import { reject } from '$lib/server/auth/session';
import { localAuthEnabled } from '$lib/server/development';
import { field } from '$lib/server/form';
import { safeProblem } from '$lib/server/problem';
import { Entry, EntryLink, Links, NOTE } from '~/components/onboarding';
import type { ShownProblem } from '~/components/observe/Console';
import { Button, Field, Input } from '~/components/ui/primitives';
import { publicAction } from '~/server/session';
import { isHttpError } from '$lib/server/http';

export const meta = () => [{ title: 'Sign in · Wyrd' }];

/**
 * Sign-in is per tenant at `/t/{tenantKey}/login`; this page only routes
 * there. It offers workspace creation and discovery only when Rust says each
 * is usable now. Local development has one tenant, so it skips the question.
 */
export async function loader({ request }: LoaderFunctionArgs) {
  if (localAuthEnabled()) return redirect('/t/dev/login');
  try {
    const methods = await browserSessions.methods(null, new URL(request.url));
    return { create: methods.signup, discover: methods.email_discovery, problem: null as ShownProblem | null };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { create: false, discover: false, problem: safeProblem(cause) as ShownProblem | null };
  }
}

/** Send the person to the named workspace's sign-in; anything that is not a tenant key is a validation problem. */
export async function action({ request }: ActionFunctionArgs) {
  return publicAction(request, async (form) => {
    const key = tenantKeyOf(field(form, 'tenantKey', 2048));
    if (!key) reject('validation');
    return redirect(`/t/${encodeURIComponent(key)}/login`, 303);
  });
}

export default function Index() {
  const { create, discover, problem } = useLoaderData<typeof loader>();
  const acted = useActionData<typeof action>() as { problem?: ShownProblem } | undefined;
  const busy = useNavigation().state === 'submitting';

  return (
    <Entry heading="Welcome to Wyrd" issue={acted?.problem ?? problem}>
      <p className={NOTE}>Enter your workspace to continue to its sign-in.</p>
      <Form method="post" className="grid gap-3">
        <Field label="Workspace" hint="Its key, such as acme, or its URL.">
          <Input className="h-9 font-mono" name="tenantKey" required autoFocus autoComplete="organization" autoCapitalize="none" spellCheck={false} placeholder="acme" />
        </Field>
        <Button type="submit" variant="primary" size="md" className="w-full" disabled={busy}>
          Continue to sign-in
        </Button>
      </Form>
      {(create || discover) && (
        <Links label="Other ways in">
          {create && <EntryLink href="/signup">Create a workspace</EntryLink>}
          {discover && <EntryLink href="/workspaces">Find my workspaces</EntryLink>}
        </Links>
      )}
    </Entry>
  );
}
