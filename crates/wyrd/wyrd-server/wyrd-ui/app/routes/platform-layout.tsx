import { Link, NavLink, Outlet, useLoaderData, useLocation, type LoaderFunctionArgs } from 'react-router';
import { Activity, KeyRound, LayoutDashboard, LogIn, LogOut, Mail, Moon, ShieldCheck, Sun, Building2, type LucideIcon } from 'lucide-react';
import { problem } from '$lib/server/problem';
import { ConsoleReauth } from '~/components/platform/console';
import { WyrdLogo, cn } from '~/components/ui/primitives';
import { useThemeMode } from '~/lib/chartTheme';
import { consoleGate, consoleSession } from '~/server/platform';

/** Every console page, loader and action runs behind the gate: this origin only, and a live console session. */
export const middleware = [consoleGate];

/** Only the session's safe metadata reaches the page, with the problem the fresh-proof prompt shows when Wyrd is unreachable. */
export function loader(args: LoaderFunctionArgs) {
  const { name, method } = consoleSession(args).view;
  return { me: { name, method }, unreachable: { ...problem('upstream'), remediation: 'Check your connection, then confirm again.' } };
}

const VIEWS: readonly { label: string; to: string; icon: LucideIcon; end?: boolean; also?: string }[] = [
  { label: 'Overview', to: '/platform/ui', icon: LayoutDashboard, end: true },
  { label: 'Workspaces', to: '/platform/ui/workspaces', icon: Building2 },
  { label: 'Sign-in providers', to: '/platform/ui/providers', icon: LogIn },
  { label: 'Mail', to: '/platform/ui/mail', icon: Mail },
  { label: 'Admins', to: '/platform/ui/admins', icon: ShieldCheck },
  { label: 'Stored secrets', to: '/platform/ui/secrets', icon: KeyRound },
  // A platform trace opens from Performance and belongs to it.
  { label: 'Performance', to: '/platform/ui/performance', icon: Activity, also: '/platform/ui/traces/' },
];

const ICON_BUTTON =
  'grid h-7 w-7 shrink-0 cursor-pointer place-items-center rounded-[2px] border border-transparent bg-transparent text-[var(--muted)] hover:border-[var(--border)] hover:text-[var(--text)] focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--declare)]';

/**
 * The platform console: the rail with the console's destinations and the
 * signed-in operator, the fresh-proof prompt, and the page. Rust owns the
 * session; this renders only its safe metadata.
 */
export default function PlatformLayout() {
  const { me, unreachable } = useLoaderData<typeof loader>();
  const { pathname } = useLocation();
  const themeMode = useThemeMode();
  const toggleTheme = () => {
    const next = themeMode === 'dark' ? 'light' : 'dark';
    document.documentElement.classList.toggle('dark', next === 'dark');
    try {
      localStorage.setItem('wyrd-theme', next);
    } catch {
      // The choice still applies to this page without storage.
    }
  };
  return (
    <div className="flex min-h-screen bg-[var(--bg)] text-[var(--text)]">
      <aside aria-label="Primary" className="sticky top-0 flex h-screen w-[212px] shrink-0 flex-col gap-0.5 border-r border-[var(--border)] bg-[var(--nav-surface)] px-2.5 py-3.5">
        <Link to="/platform/ui" className="flex items-center gap-2 px-1.5 pb-3 text-[15px] font-semibold text-[var(--text)] no-underline">
          <WyrdLogo size={22} />
          <span className="font-wordmark font-normal">Wyrd</span>
          <span className="ml-auto text-[10.5px] font-normal uppercase tracking-[0.06em] text-[var(--muted)]">Platform</span>
        </Link>
        <nav aria-label="Destinations" className="flex flex-col gap-0.5">
          {VIEWS.map(({ label, to, icon: Icon, end, also }) => (
            <NavLink
              key={to}
              to={to}
              end={end}
              className={({ isActive }) => {
                const current = isActive || (also !== undefined && pathname.startsWith(also));
                return cn(
                  'flex h-[34px] items-center gap-2.5 rounded-[2px] px-2.5 text-[14px] no-underline transition-colors',
                  'focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-[var(--declare)]',
                  current ? 'bg-[var(--declare-soft)] font-semibold text-[var(--text)]' : 'text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--text)]'
                );
              }}
            >
              <Icon className="h-4 w-4 shrink-0" aria-hidden="true" />
              <span className="truncate">{label}</span>
            </NavLink>
          ))}
        </nav>
        <div className="mt-auto flex items-center gap-1 border-t border-[var(--border-soft)] px-1.5 pt-2">
          <div className="min-w-0 flex-1 leading-tight">
            <b className="block truncate text-[13px] font-semibold text-[var(--text)]" data-testid="operator">
              {me.name}
            </b>
            <span className="block truncate text-[11px] text-[var(--muted)]">Platform admin</span>
          </div>
          <button type="button" aria-label={`Switch to ${themeMode === 'dark' ? 'light' : 'dark'} mode`} onClick={toggleTheme} className={ICON_BUTTON}>
            {themeMode === 'dark' ? <Sun className="h-3.5 w-3.5" /> : <Moon className="h-3.5 w-3.5" />}
          </button>
          {/* A document post: signing out leaves the console's client state behind. */}
          <form method="post" action="/platform/ui/logout">
            <button type="submit" aria-label="Sign out" title="Sign out" className={ICON_BUTTON}>
              <LogOut className="h-3.5 w-3.5" />
            </button>
          </form>
        </div>
      </aside>
      <main id="main" className="min-w-0 flex-1">
        <ConsoleReauth method={me.method} unreachable={unreachable}>
          <Outlet />
        </ConsoleReauth>
      </main>
    </div>
  );
}
