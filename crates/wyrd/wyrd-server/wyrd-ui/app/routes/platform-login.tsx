import { Form, data, redirect, useActionData, useLoaderData, useNavigation, type ActionFunctionArgs, type LoaderFunctionArgs } from 'react-router';
import { isHttpError } from '$lib/server/http';
import { worded } from '$lib/platform-copy';
import { platformConsole } from '$lib/server/auth/platform-sessions';
import { field } from '$lib/server/form';
import { retryAfter, safeProblem, type WyrdProblem } from '$lib/server/problem';
import { Entry, NOTE } from '~/components/onboarding';
import { PasswordInput } from '~/components/settings/parts';
import { Button, Field, Input, cn } from '~/components/ui/primitives';
import { createCookieJar } from '~/server/cookies';
import { cookieHeaders, relayed } from '~/server/platform';
import { publicAction } from '~/server/session';

/** A signed-in operator goes to the console; anyone else sees the sign-in methods Rust offers. */
export async function loader({ request }: LoaderFunctionArgs) {
  const url = new URL(request.url);
  const jar = createCookieJar(request);
  try {
    if (await platformConsole.read(url, jar.cookies)) return relayed(redirect('/platform/ui', 303), jar);
    const methods = await platformConsole.methods(url);
    return data({ methods, ended: url.searchParams.has('ended'), problem: null as WyrdProblem | null }, { headers: cookieHeaders(jar) });
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return data({ methods: { password: true, oidc: false }, ended: false, problem: safeProblem(cause) as WyrdProblem | null }, { headers: cookieHeaders(jar) });
  }
}

/**
 * Platform-user password sign-in, or with `intent=sso` the start of a
 * platform SSO sign-in. Rust verifies the password or names the provider URL
 * and sets every cookie. A post from another origin is refused before the
 * form is read, and a refusal tells a throttled browser when it may retry.
 */
export function action({ request }: ActionFunctionArgs) {
  return publicAction(request, async (form, url, jar) => {
    const sso = form.get('intent') === 'sso';
    let target = '/platform/ui';
    let username = '';
    try {
      if (sso) target = await platformConsole.beginSso(url, jar.cookies);
      else {
        username = field(form, 'username', 256);
        await platformConsole.password(username, field(form, 'password'), url, jar.cookies);
      }
    } catch (cause) {
      if (!isHttpError(cause)) throw cause;
      const refusal = worded(worded(safeProblem(cause), 'signIn', 401), 'throttled', 429);
      const value = sso ? worded(refusal, 'noSso', 404) : refusal;
      const wait = retryAfter(value);
      return data({ problem: value, username }, { status: value.status, headers: wait ? { 'retry-after': String(wait) } : undefined });
    }
    return redirect(target, { status: 303, headers: cookieHeaders(jar) });
  });
}

/** The console's sign-in page, for operators of this deployment only. */
export default function PlatformLogin() {
  const { methods, ended, problem } = useLoaderData<typeof loader>();
  const acted = useActionData<typeof action>();
  const navigation = useNavigation();
  const busy = navigation.state !== 'idle' ? (navigation.formData?.get('intent') === 'sso' ? 'sso' : 'password') : '';
  return (
    <Entry heading="Platform admin" issue={acted?.problem ?? problem}>
      <title>Platform admin · Wyrd</title>
      {ended && (
        <p role="status" className={cn(NOTE, 'text-center')}>
          Your console session ended. Sign in again.
        </p>
      )}
      <p className={cn(NOTE, 'text-center')}>For operators of this Wyrd deployment. Workspace accounts sign in on their workspace's page.</p>
      {methods.password && (
        <Form method="post" className="grid gap-3">
          <Field label="Username">
            <Input className="h-9" name="username" required autoComplete="username" readOnly={!!busy} defaultValue={acted && 'username' in acted ? acted.username : ''} />
          </Field>
          <Field label="Password">
            <PasswordInput name="password" required autoComplete="current-password" readOnly={!!busy} />
          </Field>
          <Button type="submit" variant="primary" size="md" className="w-full" disabled={!!busy} aria-busy={busy === 'password' || undefined}>
            {busy === 'password' ? 'Signing in…' : 'Sign in'}
          </Button>
        </Form>
      )}
      {methods.oidc && (
        <Form method="post">
          <input type="hidden" name="intent" value="sso" />
          <Button type="submit" size="md" className="w-full" disabled={!!busy}>
            Sign in with platform SSO
          </Button>
        </Form>
      )}
    </Entry>
  );
}
