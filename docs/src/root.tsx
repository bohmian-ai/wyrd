import { RootProvider } from 'fumadocs-ui/provider/react-router';
import type { ReactNode } from 'react';
import { isRouteErrorResponse, Links, Meta, Outlet, Scripts, ScrollRestoration } from 'react-router';
import type { Route } from './+types/root';
import SearchDialog from '@/lib/components/SearchDialog';
import { NotFound } from '@/lib/components/Shell';
import { errorMeta } from '@/lib/seo';
import { withBase } from '@/lib/site';
import './styles/app.css';

/**
 * The document every page shares: the skip link, then the Fumadocs provider,
 * which owns the theme and the search dialog. The theme is stored under
 * `wyrd:theme` and written to both the `dark` class (Fumadocs) and
 * `data-theme` (the Wyrd tokens), so the two always agree.
 */
export function Layout({ children }: { children: ReactNode }) {
  return (
    <html lang="en" suppressHydrationWarning>
      <head>
        <meta charSet="utf-8" />
        <meta name="viewport" content="width=device-width, initial-scale=1" />
        <link rel="icon" href={withBase('/favicon.svg')} />
        <Meta />
        <Links />
      </head>
      <body>
        <a className="skip" href="#content">Skip to content</a>
        <RootProvider theme={{ attribute: ['class', 'data-theme'], storageKey: 'wyrd:theme' }} search={{ SearchDialog }}>
          {children}
        </RootProvider>
        <ScrollRestoration />
        <Scripts />
      </body>
    </html>
  );
}

export default function App() {
  return <Outlet />;
}

const statusOf = (error: unknown) => (isRouteErrorResponse(error) ? error.status : 500);

export function meta({ error }: Route.MetaArgs) {
  return error ? errorMeta(statusOf(error)) : [];
}

export function ErrorBoundary({ error }: Route.ErrorBoundaryProps) {
  const status = statusOf(error);
  return <NotFound status={status} message={error instanceof Error ? error.message : undefined} />;
}
