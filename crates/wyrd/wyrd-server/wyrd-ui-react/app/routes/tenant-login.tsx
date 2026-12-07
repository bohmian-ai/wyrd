import { Form, redirect, useActionData, useLoaderData, useNavigation } from 'react-router';
import type { ActionFunctionArgs, LoaderFunctionArgs } from 'react-router';
import { browserSessions } from '$lib/server/auth/browser-sessions';
import { safeProblem } from '$lib/server/problem';
import { createCookieJar } from '~/server/cookies';
import { isHttpError } from '~/server/shims/sveltekit';
import { Button, WyrdLogo } from '~/components/ui/primitives';

/**
 * Where `?next=` asks to return after sign-in: a path inside this tenant on
 * this origin, or `null`. Anything else is ignored, so the login page never
 * redirects off-site or into another tenant.
 */
function nextPath(url: URL, tenantKey: string) {
  const next = url.searchParams.get('next');
  if (!next || !URL.canParse(next, url)) return null;
  const to = new URL(next, url);
  return to.origin === url.origin && to.pathname.startsWith(`/t/${encodeURIComponent(tenantKey)}/`) ? to.pathname + to.search + to.hash : null;
}

export async function loader({ params, request }: LoaderFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const url = new URL(request.url);
  const jar = createCookieJar(request);
  try {
    const existing = await browserSessions.read(tenantKey, url, jar.cookies);
    // A `next` path asks a signed-in session to sign in again; without one there is nothing to do here.
    if (existing && !nextPath(url, tenantKey)) return redirect(`/t/${encodeURIComponent(tenantKey)}`);
    const methods = await browserSessions.methods(tenantKey, url);
    return { tenantKey, password: methods.password, problem: null as { title: string; detail?: string } | null };
  } catch (cause) {
    if (isHttpError(cause)) {
      return { tenantKey, password: true, problem: safeProblem(cause) };
    }
    throw cause;
  }
}

export async function action({ params, request }: ActionFunctionArgs) {
  const tenantKey = params.tenantKey ?? 'dev';
  const url = new URL(request.url);
  const jar = createCookieJar(request);
  const form = await request.formData();
  const username = String(form.get('username') ?? '').trim();
  const password = String(form.get('password') ?? '');
  try {
    const target = await browserSessions.password('login', tenantKey, { username, password }, url, jar.cookies);
    const headers = new Headers();
    jar.applyTo(headers);
    return redirect(nextPath(url, tenantKey) ?? target, { headers });
  } catch (cause) {
    if (isHttpError(cause)) {
      return { problem: safeProblem(cause), username };
    }
    throw cause;
  }
}

export default function TenantLogin() {
  const { tenantKey, problem: loadProblem } = useLoaderData<typeof loader>();
  const actionData = useActionData<typeof action>();
  const nav = useNavigation();
  const busy = nav.state === 'submitting';
  const err = actionData?.problem ?? loadProblem;

  return (
    <div className="flex min-h-screen items-center justify-center bg-[var(--bg)] px-4">
      <div className="w-full max-w-[380px] rounded-[2px] border border-[var(--border)] bg-[var(--surface)] p-6 shadow-[var(--card-shadow)]">
        <div className="mb-5 flex items-center gap-2.5">
          <WyrdLogo size={24} />
          <div>
            <h1 className="m-0 text-[16px] font-semibold text-[var(--text)]">Sign in to Wyrd</h1>
            <p className="m-0 font-mono text-[11.5px] text-[var(--muted)]">tenant · {tenantKey}</p>
          </div>
        </div>

        {err && (
          <div className="mb-4 rounded-[2px] border border-[var(--danger)]/50 bg-[var(--danger-soft)] px-3 py-2 text-[12.5px] text-[var(--text)]">
            <strong className="text-[var(--danger)]">{err.title}</strong>
            {err.detail && <p className="mt-0.5 m-0 text-[12px] text-[var(--muted)]">{err.detail}</p>}
          </div>
        )}

        <Form method="post" className="space-y-3.5">
          <div>
            <label htmlFor="username" className="mb-1 block text-[12px] font-medium text-[var(--text)]">
              Username
            </label>
            <input
              id="username"
              name="username"
              type="text"
              required
              autoFocus
              defaultValue={actionData?.username ?? 'development'}
              className="h-9 w-full rounded-[2px] border border-[var(--border)] bg-[var(--bg)] px-3 font-mono text-[13px] text-[var(--text)] focus:border-[var(--declare)] focus:outline-none"
            />
          </div>

          <div>
            <label htmlFor="password" className="mb-1 block text-[12px] font-medium text-[var(--text)]">
              Password
            </label>
            <input
              id="password"
              name="password"
              type="password"
              required
              defaultValue="development-local"
              className="h-9 w-full rounded-[2px] border border-[var(--border)] bg-[var(--bg)] px-3 font-mono text-[13px] text-[var(--text)] focus:border-[var(--declare)] focus:outline-none"
            />
          </div>

          <Button type="submit" variant="primary" size="md" disabled={busy} className="w-full">
            {busy ? 'Signing in…' : 'Sign in'}
          </Button>
        </Form>

        <p className="mt-4 m-0 font-mono text-[11px] text-[var(--muted)]">
          dev:full default: development / development-local
        </p>
      </div>
    </div>
  );
}
