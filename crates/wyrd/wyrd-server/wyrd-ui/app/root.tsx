import { Links, Meta, Outlet, Scripts, ScrollRestoration, isRouteErrorResponse, useRouteError, type MiddlewareFunction } from 'react-router';
import '@fontsource/dm-sans/400.css';
import '@fontsource/dm-sans/500.css';
import '@fontsource/dm-sans/600.css';
import '@fontsource/dm-sans/700.css';
import '@fontsource/caprasimo/latin-400.css';
import '@fontsource/jetbrains-mono/400.css';
import '@fontsource/jetbrains-mono/500.css';
import '@fontsource/jetbrains-mono/600.css';
import './app.css';
import { requestGate, withPrivateCache } from '~/server/session';

/**
 * Every response this app answers, pages, loader data, actions, resource reads
 * and refusals alike, is private to its reader. `requestGate` refuses a
 * mutation from another origin before anything runs and relays every cookie
 * Rust answered.
 */
export const middleware: MiddlewareFunction<Response>[] = [async (_args, next) => withPrivateCache(await next()), requestGate];

export function Layout({ children }: { children: React.ReactNode }) {
  return (
    <html lang="en" className="dark" suppressHydrationWarning>
      <head>
        <meta charSet="utf-8" />
        <meta name="viewport" content="width=device-width, initial-scale=1" />
        <title>Wyrd</title>
        <Meta />
        <Links />
        <script
          dangerouslySetInnerHTML={{
            __html: `(function(){try{var m=localStorage.getItem('wyrd-theme');if(m==='light')document.documentElement.classList.remove('dark');else document.documentElement.classList.add('dark');}catch(e){}})();`,
          }}
        />
      </head>
      <body>
        {children}
        <ScrollRestoration />
        <Scripts />
      </body>
    </html>
  );
}

export default function App() {
  return <Outlet />;
}

/**
 * What a route could not answer. A thrown problem shows its own title, what
 * to do and the server's stable code under its status; anything else says
 * only that the page failed, never an internal message.
 */
export function ErrorBoundary() {
  const error = useRouteError();
  const thrown = isRouteErrorResponse(error) ? error : undefined;
  const body = thrown && typeof thrown.data === 'object' && thrown.data !== null ? (thrown.data as { title?: unknown; remediation?: unknown; detail?: unknown; code?: unknown }) : {};
  const text = (value: unknown) => (typeof value === 'string' && value ? value : undefined);
  const denied = thrown?.status === 403;
  const title = text(body.title) ?? (thrown?.status === 404 ? 'Page not found' : 'This page could not be shown');
  const guidance = text(body.remediation) ?? text(body.detail) ?? (thrown?.status === 404 ? 'Check the address, or go back.' : 'Please try again later.');
  return (
    <main className="grid min-h-screen place-items-center bg-[var(--bg)] px-4">
      <title>{`${title} · Wyrd`}</title>
      <div
        role="alert"
        data-state={denied ? 'unauthorized' : 'error'}
        className={`w-full max-w-[520px] rounded-[2px] border border-dashed bg-[var(--surface)] p-4 ${denied ? 'border-[var(--warn)]' : 'border-[var(--danger)]'}`}
      >
        <strong className="block text-[14px] font-semibold text-[var(--text)]">
          {denied ? '⊘' : '✕'} {title}
        </strong>
        <p className="m-0 mt-1.5 text-[13px] leading-[19px] text-[var(--muted)]">{guidance}</p>
        <p className="m-0 mt-2 flex flex-wrap items-baseline gap-x-3 font-mono text-[11px] text-[var(--muted)]">
          {thrown && <span>HTTP {thrown.status}</span>}
          {text(body.code) && <code>{text(body.code)}</code>}
        </p>
        <a href="" className="mt-3 inline-flex h-8 items-center rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-3 text-[13px] text-[var(--text)] no-underline hover:bg-[var(--surface-hover)]">
          Try again
        </a>
      </div>
    </main>
  );
}
