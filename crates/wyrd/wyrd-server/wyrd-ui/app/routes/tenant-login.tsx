import { Form, redirect, useActionData, useLoaderData, useNavigation } from 'react-router';
import type { ActionFunctionArgs, LoaderFunctionArgs } from 'react-router';
import { PROVIDERS } from '$lib/onboarding';
import { browserSessions, type LoginMethods } from '$lib/server/auth/browser-sessions';
import { reject } from '$lib/server/auth/session';
import { field } from '$lib/server/form';
import { problem, safeProblem } from '$lib/server/problem';
import { isHttpError } from '$lib/server/http';
import { EntryLink, NOTE } from '~/components/onboarding';
import { guidance, type ShownProblem } from '~/components/observe/Console';
import { Mark, PasswordInput } from '~/components/settings/parts';
import { Button, Field, Input, Notice, WyrdLogo } from '~/components/ui/primitives';
import { publicAction, tenantSession } from '~/server/session';

export const meta = ({ params }: { params: { tenantKey?: string } }) => [{ title: `Sign in · ${params.tenantKey ?? ''} · Wyrd` }];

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

type Methods = Pick<LoginMethods, 'password' | 'company_sso' | 'providers'>;

/**
 * Only the methods Rust advertises render; a failed read renders none. A
 * provider sign-in Rust refused returns here with `?login=`: its own reasons
 * for a verified identity are notices, and any other failure is the
 * unauthenticated problem.
 */
export async function loader({ params, request }: LoaderFunctionArgs) {
  const tenantKey = params.tenantKey ?? '';
  const url = new URL(request.url);
  const login = url.searchParams.get('login');
  const notice = login === 'no_account' || login === 'account_exists' ? login : null;
  const shown = (methods: Methods, issue: ShownProblem | null) => ({
    tenantKey,
    reset: url.searchParams.get('reset') === 'done',
    notice,
    password: methods.password,
    companySso: methods.company_sso,
    providers: methods.providers,
    problem: issue,
  });
  try {
    // A `next` path asks a signed-in session to sign in again; without one there is nothing to do here.
    if ((await tenantSession(tenantKey, request)) && !nextPath(url, tenantKey)) return redirect(`/t/${encodeURIComponent(tenantKey)}`);
    return shown(await browserSessions.methods(tenantKey, url), login === 'failed' ? problem('unauthenticated') : null);
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return shown({ password: false, company_sso: false, providers: [] }, safeProblem(cause));
  }
}

/**
 * The form's `intent`: local password sign-in, which Rust verifies before
 * setting the session cookie; company SSO; or a shared social provider. A
 * provider sign-in redirects to the URL Rust answered, with its signed login
 * cookie set.
 */
export async function action({ params, request }: ActionFunctionArgs) {
  const tenantKey = params.tenantKey ?? '';
  return publicAction(request, async (form, url, jar) => {
    switch (form.get('intent')) {
      case 'password': {
        const target = await browserSessions.password('login', tenantKey, { username: field(form, 'username', 256), password: field(form, 'password') }, url, jar.cookies);
        return redirect(nextPath(url, tenantKey) ?? target, 303);
      }
      case 'sso':
        return redirect(await browserSessions.begin(tenantKey, url, jar.cookies), 303);
      case 'social': {
        const provider = form.get('provider');
        if (provider !== 'google' && provider !== 'github') reject('validation');
        return redirect(await browserSessions.begin(tenantKey, url, jar.cookies, provider), 303);
      }
      default:
        return reject('validation');
    }
  });
}

export default function TenantLogin() {
  const { tenantKey, reset, notice, password, companySso, providers, problem: loadProblem } = useLoaderData<typeof loader>();
  const acted = useActionData<typeof action>() as { problem?: ShownProblem } | undefined;
  const busy = useNavigation().state === 'submitting';
  const base = `/t/${encodeURIComponent(tenantKey)}`;
  const issue = acted?.problem ?? loadProblem;
  // A server-side refusal (5xx) hides the forms, since nothing the person submits can succeed.
  const down = (issue?.status ?? 0) >= 500;

  // The work surface itself: no panel, no shadow, no tenant navigation before sign-in.
  return (
    <main className="wyrd-sign-in grid min-h-screen place-items-center bg-[var(--bg)] px-6 py-10 text-[var(--text)]">
      <div className="grid w-full max-w-[340px] gap-3.5">
        <p className="m-0 flex items-center gap-2">
          <WyrdLogo size={20} />
          <span className="font-[family-name:var(--font-wordmark)] text-[17px]" aria-hidden="true">
            Wyrd
          </span>
        </p>
        <header>
          <h1 className="m-0 text-[17px] font-semibold tracking-[-0.02em] [overflow-wrap:anywhere]">Sign in to {tenantKey}</h1>
          <p className="m-0 mt-[3px] font-mono text-[11px] text-[var(--muted)]">tenant · {tenantKey}</p>
        </header>
        {issue && (
          <Notice
            tone={down ? 'danger' : 'warn'}
            title={down ? 'Sign-in unavailable' : issue.title}
            detail={down ? 'Please try again later.' : guidance(issue)}
            code={issue.code || undefined}
          />
        )}
        {!down && (
          <>
            {reset && (
              <p role="status" className="m-0 flex gap-2 border-l-2 border-[var(--ok)] bg-[var(--surface-2)] px-2.5 py-2 text-[12.5px] leading-[1.5]">
                <span className="text-[var(--ok-text)]" aria-hidden="true">
                  ✓
                </span>
                Password set. Sign in with your new password.
              </p>
            )}
            {notice === 'no_account' && (
              <p role="status" className={NOTE}>
                No account in {tenantKey} uses that sign-in. Open your invitation link, or ask an administrator to invite you.
              </p>
            )}
            {notice === 'account_exists' && (
              <p role="status" className={NOTE}>
                That sign-in already has an account in {tenantKey}. Sign in with it below, or ask an administrator for more access.
              </p>
            )}
            {password && (
              <Form method="post" className="grid gap-2.5">
                <input type="hidden" name="intent" value="password" />
                <Field label="Username">
                  <Input name="username" required autoComplete="username" />
                </Field>
                <Field label="Password">
                  <PasswordInput name="password" required autoComplete="current-password" />
                </Field>
                <Button type="submit" variant="primary" disabled={busy} className="w-full">
                  {busy ? 'Signing in…' : 'Sign in'}
                </Button>
              </Form>
            )}
            {companySso && (
              <Form method="post">
                <input type="hidden" name="intent" value="sso" />
                <Button type="submit" className="w-full" disabled={busy}>
                  <Mark method="sso" size={14} />
                  Sign in with SSO
                </Button>
              </Form>
            )}
            {providers.map((provider) => (
              <Form key={provider} method="post">
                <input type="hidden" name="intent" value="social" />
                <input type="hidden" name="provider" value={provider} />
                <Button type="submit" className="w-full" disabled={busy}>
                  <Mark method={provider} size={14} />
                  Continue with {PROVIDERS[provider]}
                </Button>
              </Form>
            ))}
            <nav aria-labelledby="other-sign-in" className="grid gap-1.5 border-t border-[var(--border-soft)] pt-3 [&_a]:w-fit">
              <h2 id="other-sign-in" className="m-0 text-[11.5px] font-medium text-[var(--muted)]">
                Other sign-in
              </h2>
              <EntryLink href={`${base}/signup`}>Sign up with an invitation</EntryLink>
              {password && <EntryLink href={`${base}/reset`}>Reset your password</EntryLink>}
              <EntryLink href={`${base}/login/api-key`}>Sign in with an API key</EntryLink>
            </nav>
          </>
        )}
      </div>
    </main>
  );
}
