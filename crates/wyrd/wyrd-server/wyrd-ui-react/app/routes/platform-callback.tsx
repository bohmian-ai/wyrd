import { useEffect, useState } from 'react';
import { data, redirect, useLoaderData, type LoaderFunctionArgs } from 'react-router';
import { isHttpError } from '$lib/server/http';
import { worded } from '$lib/platform-copy';
import { platformConsole } from '$lib/server/auth/platform-sessions';
import { safeProblem, type WyrdProblem } from '$lib/server/problem';
import { Entry, NOTE, WIDE_PRIMARY } from '~/components/onboarding';
import { cn } from '~/components/ui/primitives';
import { createCookieJar } from '~/server/cookies';
import { cookieHeaders } from '~/server/platform';

/**
 * Where the platform identity provider returns: Rust finishes the login
 * bound to this browser. A sign-in opens the console; a re-authentication
 * refreshed the session the console asked about, which this page reports to it.
 */
export async function loader({ request }: LoaderFunctionArgs) {
  const url = new URL(request.url);
  const jar = createCookieJar(request);
  const [code, state, iss] = ['code', 'state', 'iss'].map((key) => url.searchParams.get(key) ?? '');
  let reauthenticated: boolean;
  try {
    reauthenticated = await platformConsole.finishSso({ code, state, iss: iss || undefined }, url, jar.cookies);
  } catch (cause) {
    if (!isHttpError(cause)) throw cause;
    return data({ reauthenticated: false, problem: worded(safeProblem(cause), 'identity', 401) as WyrdProblem | null }, { headers: cookieHeaders(jar) });
  }
  if (!reauthenticated) return redirect('/platform/ui', { status: 303, headers: cookieHeaders(jar) });
  return data({ reauthenticated, problem: null as WyrdProblem | null }, { headers: cookieHeaders(jar) });
}

/**
 * The platform SSO return. A console re-authentication opened it as a
 * pop-up: it tells the console how Rust answered, and the console closes it.
 */
export default function PlatformCallback() {
  const { reauthenticated, problem } = useLoaderData<typeof loader>();
  const [reported, setReported] = useState(false);
  useEffect(() => {
    if (!window.opener) return;
    (window.opener as Window).postMessage({ type: 'wyrd-platform-reauth', problem }, location.origin);
    // The console closes this pop-up once it has the report.
    setReported(true);
  }, []);
  return (
    <Entry heading="Platform admin" issue={problem}>
      <title>Platform admin · Wyrd</title>
      {reported ? (
        <p role="status" className={cn(NOTE, 'text-center')}>
          Returning to the console…
        </p>
      ) : reauthenticated ? (
        <>
          <p role="status" className={cn(NOTE, 'text-center')}>
            Your sign-in is confirmed for five minutes.
          </p>
          <a className={WIDE_PRIMARY} href="/platform/ui">
            Back to the console
          </a>
        </>
      ) : (
        <a className={WIDE_PRIMARY} href="/platform">
          Back to sign-in
        </a>
      )}
    </Entry>
  );
}
