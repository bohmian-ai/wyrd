import { Form, redirect, useActionData, useLoaderData, useNavigation, type ActionFunctionArgs, type LoaderFunctionArgs } from 'react-router';
import { browserSessions } from '$lib/server/auth/browser-sessions';
import { reject } from '$lib/server/auth/session';
import { Entry, EntryLink, Links, NOTE } from '~/components/onboarding';
import type { ShownProblem } from '~/components/observe/Console';
import { Button, Field, Input } from '~/components/ui/primitives';
import { publicAction } from '~/server/session';

export const meta = ({ params }: { params: { tenantKey?: string } }) => [{ title: `API key sign-in · ${params.tenantKey ?? ''} · Wyrd` }];

export function loader({ params }: LoaderFunctionArgs) {
  return { tenantKey: params.tenantKey ?? '' };
}

/**
 * Recovery sign-in with an operator API key, outside the routine SSO flow;
 * `wyrd init` posts here to hand its first-run key to the browser. The
 * session's tenant is the key's own: the server scopes every call by the
 * exchanged token, never by this route's tenant key.
 */
export async function action({ params, request }: ActionFunctionArgs) {
  return publicAction(request, async (form, url, jar) => {
    const apiKey = form.get('apiKey');
    if (typeof apiKey !== 'string' || !apiKey || apiKey.length > 4096) reject('validation');
    return redirect(await browserSessions.signInWithApiKey(params.tenantKey ?? '', apiKey, url, jar.cookies), 303);
  });
}

export default function TenantLoginApiKey() {
  const { tenantKey } = useLoaderData<typeof loader>();
  const acted = useActionData<typeof action>() as { problem?: ShownProblem } | undefined;
  const busy = useNavigation().state === 'submitting';
  return (
    <Entry heading={`Sign in to ${tenantKey}`} eyebrow={`tenant · ${tenantKey}`} issue={acted?.problem}>
      <Form method="post" className="grid gap-3">
        <Field label="API key">
          <Input className="h-9 font-mono" type="password" name="apiKey" required autoComplete="off" />
        </Field>
        <p className={NOTE}>Recovery sign-in with an operator API key, for a tenant without SSO or when SSO is unavailable. The key is exchanged once for a session; this browser keeps only an opaque, HttpOnly session cookie, never the key.</p>
        <Button type="submit" variant="primary" size="md" className="w-full" disabled={busy}>
          Sign in with API key
        </Button>
      </Form>
      <Links>
        <EntryLink href={`/t/${encodeURIComponent(tenantKey)}/login`}>Back to sign-in</EntryLink>
      </Links>
    </Entry>
  );
}
