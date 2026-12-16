import { useState, useEffect } from 'react';
import { Link, Outlet, useLoaderData, useLocation, useNavigate } from 'react-router';
import type { LoaderFunctionArgs, ShouldRevalidateFunctionArgs } from 'react-router';
import * as Dialog from '@radix-ui/react-dialog';
import {
  Home,
  Layers,
  GitBranch,
  Cpu,
  Activity,
  ShieldCheck,
  Database,
  Settings,
  Sun,
  Moon,
  ChevronLeft,
  ChevronRight,
  Search,
  X,
  FlaskConical,
} from 'lucide-react';
import { writeInventory } from '$lib/cards-host';
import { requireTenantSession } from '~/server/session';
import { WyrdLogo, cn } from '~/components/ui/primitives';
import { useThemeMode } from '~/lib/chartTheme';
import type { BrowserSession } from '$lib/server/auth/browser-sessions';
import { currentProfile } from '$lib/server/profile';

/**
 * The shell shows the tenant and who is signed in, which change only with
 * the tenant or after an action; any other navigation in the tenant, a page
 * of one table included, leaves it settled. Each page still checks the
 * session on its own request.
 */
export function shouldRevalidate({ currentParams, nextParams, formMethod, defaultShouldRevalidate }: ShouldRevalidateFunctionArgs) {
  return formMethod || currentParams.tenantKey !== nextParams.tenantKey ? defaultShouldRevalidate : false;
}

/**
 * The name block's person: display name, else username, else email, with the
 * email as the second line. Read from the caller's own `/principals/me`, which
 * refuses a principal that is not a User: one signed in with its API key shows
 * as that, never as its id. The read is shared with a page reading the same
 * profile in this request.
 */
async function identity(session: BrowserSession): Promise<{ name: string; detail: string | null } | null> {
  const read = await currentProfile(session);
  if (!read.ok) return read.problem.status === 403 ? { name: 'API key', detail: null } : null;
  const { display_name, username, email } = read.profile;
  const name = display_name ?? username ?? email;
  return name ? { name, detail: email } : null;
}

export async function loader({ params, request }: LoaderFunctionArgs) {
  const { session } = await requireTenantSession(params.tenantKey ?? '', request);
  return {
    tenant: { key: session.tenantKey, name: session.tenantName },
    me: (await identity(session)) ?? { name: session.tenantName, detail: session.tenantKey },
  };
}

export default function TenantLayout() {
  const { tenant, me } = useLoaderData<typeof loader>();
  const location = useLocation();
  const navigate = useNavigate();
  const themeMode = useThemeMode();
  const [collapsed, setCollapsed] = useState(false);
  const [cmdOpen, setCmdOpen] = useState(false);
  const [cmdQuery, setCmdQuery] = useState('');

  const base = `/t/${encodeURIComponent(tenant.key)}`;

  const toggleTheme = () => {
    const next = themeMode === 'dark' ? 'light' : 'dark';
    if (next === 'dark') document.documentElement.classList.add('dark');
    else document.documentElement.classList.remove('dark');
    try {
      localStorage.setItem('wyrd-theme', next);
    } catch {
      // ignore storage failure
    }
  };

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === 'k') {
        e.preventDefault();
        setCmdOpen((o) => !o);
        setCmdQuery('');
      }
    };
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, []);

  const isCurrent = (to?: string, exact?: boolean) =>
    Boolean(to && (exact ? location.pathname === to : location.pathname.startsWith(to)));

  /**
   * Experiments are the Cards inventory filtered to the Experiment kind, so
   * that inventory and an Experiment's detail page (its workspace) are
   * Experiments; every other Cards page stays Cards.
   */
  const inExperiments = isCurrent(`${base}/cards`) && new URLSearchParams(location.search).get('kind') === 'Experiment';
  const experiments = `${base}/cards${writeInventory({ kind: 'Experiment' })}`;

  const navGroups: Array<Array<{ label: string; to?: string; icon: typeof Home; exact?: boolean; also?: string; current?: boolean }>> = [
    [
      { label: 'Home', to: base, icon: Home, exact: true },
      { label: 'Cards', to: `${base}/cards`, icon: Layers, current: isCurrent(`${base}/cards`) && !inExperiments },
      { label: 'Experiments', to: experiments, icon: FlaskConical, current: inExperiments },
      { label: 'Repositories', to: `${base}/repositories`, icon: GitBranch },
      { label: 'LLM Gateway', to: `${base}/settings/gateway`, icon: Cpu },
    ],
    [
      { label: 'Observe', to: `${base}/observe`, icon: Activity, also: `${base}/rum` },
      { label: 'Verify', to: `${base}/verify`, icon: ShieldCheck },
      { label: 'Query', to: `${base}/query`, icon: Database },
    ],
  ];

  /** Settings is current on every section but the Gateway, which has its own destination. */
  const inSettings = isCurrent(`${base}/settings`) && !isCurrent(`${base}/settings/gateway`);

  const initials = (/\s/.test(me.name.trim())
    ? me.name
        .trim()
        .split(/\s+/)
        .map((p) => p[0])
        .join('')
    : me.name.trim()
  )
    .slice(0, 2)
    .toUpperCase();

  const commands = [
    { id: 'home', label: 'Go to Home', hint: base, run: () => navigate(base) },
    { id: 'cards', label: 'Go to Cards', hint: `${base}/cards`, run: () => navigate(`${base}/cards`) },
    { id: 'experiments', label: 'Go to Experiments', hint: experiments, run: () => navigate(experiments) },
    { id: 'observe', label: 'Go to Observe · Traces', hint: `${base}/observe`, run: () => navigate(`${base}/observe`) },
    { id: 'verify', label: 'Go to Verify · Executions', hint: `${base}/verify`, run: () => navigate(`${base}/verify`) },
    { id: 'query', label: 'Go to Query', hint: `${base}/query`, run: () => navigate(`${base}/query`) },
    { id: 'theme', label: `Switch to ${themeMode === 'dark' ? 'light' : 'dark'} mode`, hint: 'Appearance', run: toggleTheme },
  ].filter((c) => c.label.toLowerCase().includes(cmdQuery.toLowerCase()));

  return (
    <div
      className="flex min-h-screen bg-[var(--bg)] text-[var(--text)]"
      style={{ '--nav-w': collapsed ? '56px' : '212px' } as React.CSSProperties}
    >
      {/* Persistent Left Rail — faithful to Shell.svelte */}
      <aside
        aria-label="Primary"
        className={cn(
          'sticky top-0 flex h-screen shrink-0 flex-col gap-0.5 border-r border-[var(--border)] bg-[var(--nav-surface)] px-2.5 py-3.5 transition-[width]',
          collapsed ? 'w-[56px]' : 'w-[212px]'
        )}
      >
        <div className="flex items-center justify-between px-1.5 pb-3">
          <Link to={base} className="flex items-center gap-2 text-[15px] font-semibold text-[var(--text)] no-underline">
            <WyrdLogo size={22} />
            {!collapsed && <span className="font-wordmark font-normal">Wyrd</span>}
          </Link>
          <button
            type="button"
            aria-label={collapsed ? 'Expand navigation' : 'Collapse navigation'}
            onClick={() => setCollapsed((c) => !c)}
            className="inline-flex h-7 w-7 items-center justify-center border-0 bg-transparent text-[var(--muted)] hover:text-[var(--text)] cursor-pointer"
          >
            {collapsed ? <ChevronRight className="h-3.5 w-3.5" /> : <ChevronLeft className="h-3.5 w-3.5" />}
          </button>
        </div>

        <nav aria-label="Destinations" className="flex flex-col gap-0.5">
          {navGroups.map((group, gIdx) => (
            <div key={gIdx} className="flex flex-col gap-0.5">
              {gIdx > 0 && <div className="mx-1 my-2 h-px bg-[var(--border-soft)]" aria-hidden="true" />}
              {group.map((dest) => {
                const Icon = dest.icon;
                const active = dest.current ?? (isCurrent(dest.to, dest.exact) || isCurrent(dest.also));
                if (dest.to) {
                  return (
                    <Link
                      key={dest.label}
                      to={dest.to}
                      title={dest.label}
                      aria-current={active ? 'page' : undefined}
                      className={cn(
                        'flex h-[34px] items-center gap-2.5 rounded-[2px] px-2.5 text-[14px] no-underline transition-colors',
                        active
                          ? 'bg-[var(--declare-soft)] font-semibold text-[var(--text)]'
                          : 'text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--text)]'
                      )}
                    >
                      <Icon className="h-4 w-4 shrink-0" />
                      {!collapsed && <span className="truncate">{dest.label}</span>}
                    </Link>
                  );
                }
                return (
                  <span
                    key={dest.label}
                    title={`${dest.label} (ported in later phase)`}
                    className="flex h-[34px] items-center gap-2.5 rounded-[2px] px-2.5 text-[14px] text-[var(--muted)] opacity-50 cursor-not-allowed"
                  >
                    <Icon className="h-4 w-4 shrink-0" />
                    {!collapsed && <span className="truncate">{dest.label}</span>}
                  </span>
                );
              })}
            </div>
          ))}
        </nav>

        <div className="mt-auto flex flex-col gap-0.5">
          <Link
            to={`${base}/settings`}
            title="Settings"
            aria-current={inSettings ? 'page' : undefined}
            className={cn(
              'flex h-[34px] items-center gap-2.5 rounded-[2px] px-2.5 text-[14px] no-underline transition-colors',
              inSettings
                ? 'bg-[var(--declare-soft)] font-semibold text-[var(--text)]'
                : 'text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--text)]'
            )}
          >
            <Settings className="h-4 w-4 shrink-0" />
            {!collapsed && <span>Settings</span>}
          </Link>

          <div
            className={cn(
              'mt-1.5 flex items-center gap-2.5 border-t border-[var(--border-soft)] pt-2',
              collapsed ? 'flex-col px-0' : 'px-2.5'
            )}
          >
            <span
              aria-hidden="true"
              className="grid h-[26px] w-[26px] shrink-0 place-items-center rounded-full bg-[var(--declare-soft)] text-[11px] font-semibold text-[var(--text)]"
            >
              {initials}
            </span>
            {!collapsed && (
              <div className="min-w-0 leading-tight">
                <b className="block truncate text-[13px] font-semibold text-[var(--text)]">{me.name}</b>
                <span className="block truncate text-[11px] text-[var(--muted)]">{me.detail}</span>
              </div>
            )}
            <button
              type="button"
              aria-label={`Switch to ${themeMode === 'dark' ? 'light' : 'dark'} mode`}
              onClick={toggleTheme}
              className={cn(
                'grid h-7 w-7 shrink-0 place-items-center rounded-[2px] border border-transparent bg-transparent text-[var(--muted)] hover:border-[var(--border)] hover:text-[var(--text)] cursor-pointer',
                !collapsed && 'ml-auto'
              )}
            >
              {themeMode === 'dark' ? <Sun className="h-3.5 w-3.5" /> : <Moon className="h-3.5 w-3.5" />}
            </button>
          </div>
        </div>
      </aside>

      <main id="main" className="min-w-0 flex-1">
        <Outlet />
      </main>

      {/* Accessible ⌘K Command Palette via Radix Dialog */}
      <Dialog.Root open={cmdOpen} onOpenChange={setCmdOpen}>
        <Dialog.Portal>
          <Dialog.Overlay className="fixed inset-0 z-50 bg-black/50" />
          <Dialog.Content
            aria-describedby={undefined}
            className="fixed top-[14vh] left-1/2 z-50 w-full max-w-[460px] -translate-x-1/2 overflow-hidden rounded-[2px] border border-[var(--border)] bg-[var(--surface)] shadow-2xl focus:outline-none"
          >
            <Dialog.Title className="sr-only">Command palette</Dialog.Title>
            <div className="flex items-center gap-2 border-b border-[var(--border-soft)] px-3.5 py-2.5">
              <Search className="h-4 w-4 text-[var(--muted)]" />
              <input
                autoFocus
                value={cmdQuery}
                onChange={(e) => setCmdQuery(e.target.value)}
                placeholder="Jump to a screen or command…"
                className="w-full bg-transparent text-[13px] text-[var(--text)] placeholder:text-[var(--muted)] focus:outline-none"
              />
              <Dialog.Close asChild>
                <button type="button" className="border-0 bg-transparent text-[var(--muted)] hover:text-[var(--text)] cursor-pointer">
                  <X className="h-4 w-4" />
                </button>
              </Dialog.Close>
            </div>
            <div className="max-h-[300px] overflow-y-auto p-1.5">
              {commands.map((cmd) => (
                <button
                  key={cmd.id}
                  type="button"
                  onClick={() => {
                    cmd.run();
                    setCmdOpen(false);
                  }}
                  className="flex w-full items-center justify-between rounded-[2px] border-0 bg-transparent px-3 py-2 text-left text-[13px] text-[var(--text)] hover:bg-[var(--declare-soft)] hover:text-[var(--declare)] cursor-pointer"
                >
                  <span>{cmd.label}</span>
                  <span className="font-mono text-[11px] text-[var(--muted)]">{cmd.hint}</span>
                </button>
              ))}
            </div>
          </Dialog.Content>
        </Dialog.Portal>
      </Dialog.Root>
    </div>
  );
}
