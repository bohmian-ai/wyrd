import { useEffect, useState } from 'react';
import { Form, redirect, useActionData, useLoaderData, useNavigation, type ActionFunctionArgs, type LoaderFunctionArgs } from 'react-router';
import { PROVIDERS } from '$lib/onboarding';
import { browserSessions, type SocialProvider } from '$lib/server/auth/browser-sessions';
import { reject } from '$lib/server/auth/session';
import { localAuthEnabled } from '$lib/server/development';
import { field } from '$lib/server/form';
import { safeProblem } from '$lib/server/problem';
import { Entry, EntryLink, Links } from '~/components/onboarding';
import type { ShownProblem } from '~/components/observe/Console';
import { Mark, PasswordInput } from '~/components/settings/parts';
import { Button, Field, Input } from '~/components/ui/primitives';
import { publicAction } from '~/server/session';
import { isHttpError } from '~/server/shims/sveltekit';

export const meta = ({ params }: { params: { tenantKey?: string } }) => [{ title: `Sign up · ${params.tenantKey ?? ''} · Wyrd` }];

/** The shared providers Rust lets an invitation to this tenant join with. */
export async function loader({ params, request }: LoaderFunctionArgs) {
  if (localAuthEnabled()) return redirect('/');
  const tenantKey = params.tenantKey ?? '';
  try {
    const { providers } = await browserSessions.methods(tenantKey, new URL(request.url));
    return { tenantKey, providers, problem: null as ShownProblem | null };
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return { tenantKey, providers: [] as SocialProvider[], problem: safeProblem(cause) as ShownProblem | null };
  }
}

/**
 * Invitation signup: the Rust server consumes the one-use code and either
 * creates the local User with the invitation's Roles and signs them in, or
 * begins the named provider's sign-in for that invitation. Neither the code
 * nor the password is ever echoed back to the page.
 */
export async function action({ params, request }: ActionFunctionArgs) {
  const tenantKey = params.tenantKey ?? '';
  return publicAction(request, async (form, url, jar) => {
    if (localAuthEnabled()) reject('denied');
    const code = field(form, 'invitationCode', 256).trim();
    let target: string;
    if (form.has('provider')) {
      const provider = form.get('provider');
      if (provider !== 'google' && provider !== 'github') reject('validation');
      target = await browserSessions.begin(tenantKey, url, jar.cookies, provider, code);
    } else {
      target = await browserSessions.password('signup', tenantKey, { invitation_code: code, username: field(form, 'username', 256), password: field(form, 'password') }, url, jar.cookies);
    }
    const headers = new Headers();
    jar.applyTo(headers);
    return redirect(target, { headers });
  });
}

export default function TenantSignup() {
  const { tenantKey, providers, problem } = useLoaderData<typeof loader>();
  const acted = useActionData<typeof action>() as { problem?: ShownProblem } | undefined;
  const busy = useNavigation().state === 'submitting';
  const [code, setCode] = useState('');
  // An invitation link carries its code in the fragment, which browsers never
  // send to a server or in a referrer; only this page reads it. The forms post
  // to the bare path so the redirect after signup does not inherit it.
  useEffect(() => setCode(new URLSearchParams(window.location.hash.slice(1)).get('invitation') ?? ''), []);
  const base = `/t/${encodeURIComponent(tenantKey)}`;

  return (
    <Entry heading={`Join ${tenantKey}`} eyebrow={`tenant · ${tenantKey}`} issue={acted?.problem ?? problem}>
      <Form method="post" action={`${base}/signup`} className="grid gap-3">
        <Field label="Invitation code">
          <Input className="h-9 font-mono" type="password" name="invitationCode" required autoComplete="off" value={code} onChange={(event) => setCode(event.currentTarget.value)} />
        </Field>
        <Field label="Username" hint="3–64 characters: letters, digits, dot, underscore or hyphen, starting with a letter or digit. Stored in lowercase.">
          <Input className="h-9" name="username" required minLength={3} maxLength={64} autoComplete="username" />
        </Field>
        <Field label="Password" hint="15–128 characters. A passphrase works well; common passwords are refused.">
          <PasswordInput name="password" required autoComplete="new-password" />
        </Field>
        <Button type="submit" variant="primary" size="md" className="w-full" disabled={busy}>
          {busy ? 'Creating account…' : 'Create account'}
        </Button>
      </Form>
      {providers.map((provider) => (
        <Form key={provider} method="post" action={`${base}/signup`}>
          <input type="hidden" name="provider" value={provider} />
          <input type="hidden" name="invitationCode" value={code} />
          <Button type="submit" size="md" className="w-full" disabled={!code || busy}>
            <Mark method={provider} size={16} />
            Join with {PROVIDERS[provider]}
          </Button>
        </Form>
      ))}
      <Links>
        <EntryLink href={`${base}/login`}>Back to sign-in</EntryLink>
      </Links>
    </Entry>
  );
}
