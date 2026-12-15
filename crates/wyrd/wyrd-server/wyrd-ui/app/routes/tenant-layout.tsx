import { useState, useEffect } from 'react';
import { Form, Link, Outlet, useLoaderData, useLocation, useMatches, useNavigate } from 'react-router';
import type { LoaderFunctionArgs, ShouldRevalidateFunctionArgs } from 'react-router';
import * as Dialog from '@radix-ui/react-dialog';
import * as Popover from '@radix-ui/react-popover';
import {
  Home,
  Layers,
  Cpu,
  Activity,
  ShieldCheck,
  Database,
  Settings,
  Sun,
  Moon,
  Search,
  X,
  FlaskConical,
  GitPullRequest,
  GitBranch,
  Server,
  ListChecks,
  LayoutDashboard,
  Gauge,
  Globe,
  Rocket,
  SlidersHorizontal,
  Coins,
  CircleUser,
  Users,
  Building2,
  LogIn,
  KeyRound,
  Plug,
  Clock,
  Waypoints,
  LogOut,
  type LucideIcon,
} from 'lucide-react';
import { writeInventory } from '$lib/cards-host';
import { tabOf } from '$lib/gateway';
import { requireTenantSession } from '~/server/session';
import { WyrdLogo, cn } from '~/components/ui/primitives';
import { ShellFrame } from '~/components/Shell';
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

type ProductId = 'home' | 'registry' | 'verify' | 'review' | 'observe' | 'gateway' | 'bifrost' | 'settings';
type Destination = { label: string; to: string; icon: LucideIcon; current: boolean };
type Product = { id: ProductId; label: string; icon: LucideIcon; to: string; groups: { heading?: string; items: Destination[] }[] };
type Recent = { href: string; label: string };

/** Record pages the sidebar's Recent list keeps, by path under the tenant. */
const RECORD_PAGES = [/^cards\/detail$/, /^verify\/executions\/[^/]+$/, /^observe\/traces\/[^/]+$/, /^repositories\/(?!github$)[^/]+$/, /^repositories\/[^/]+\/pulls\/\d+$/];
const RECENT_ICONS: [RegExp, LucideIcon][] = [
  [/^cards/, Layers],
  [/^verify/, ListChecks],
  [/^observe/, Waypoints],
  [/^repositories\/[^/]+\/pulls/, GitPullRequest],
  [/^repositories/, GitBranch],
];

/** Which product a path under the tenant belongs to; the first rule that matches wins. */
function productOf(path: string, kind: string | null): ProductId {
  if (path.startsWith('settings/gateway')) return 'gateway';
  if (path.startsWith('settings')) return 'settings';
  if (path.startsWith('cards')) return kind === 'Verifier' ? 'verify' : 'registry';
  if (path.startsWith('verify')) return 'verify';
  if (path.startsWith('repositories')) return 'review';
  if (path.startsWith('observe') || path.startsWith('rum')) return 'observe';
  if (path.startsWith('query')) return 'bifrost';
  return 'home';
}

export default function TenantLayout() {
  const { tenant, me } = useLoaderData<typeof loader>();
  const location = useLocation();
  const navigate = useNavigate();
  const matches = useMatches();
  const themeMode = useThemeMode();
  const [cmdOpen, setCmdOpen] = useState(false);
  const [cmdQuery, setCmdQuery] = useState('');
  const [recents, setRecents] = useState<Recent[]>([]);

  const base = `/t/${encodeURIComponent(tenant.key)}`;
  /** The path under the tenant, without a leading slash. */
  const path = location.pathname.slice(base.length).replace(/^\//, '');
  const search = new URLSearchParams(location.search);
  const kind = search.get('kind');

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

  /** The last five record pages visited in this tab, per tenant, newest first, labelled with the document title. No request. */
  useEffect(() => {
    const key = `wyrd-recent:${tenant.key}`;
    let kept: Recent[] = [];
    try {
      kept = JSON.parse(sessionStorage.getItem(key) ?? '[]') as Recent[];
    } catch {
      kept = [];
    }
    if (RECORD_PAGES.some((page) => page.test(path))) {
      const href = location.pathname + location.search;
      const label = document.title.replace(/ · Wyrd$/, '').split(' · ')[0] || path;
      kept = [{ href, label }, ...kept.filter((each) => each.href !== href)].slice(0, 5);
      try {
        sessionStorage.setItem(key, JSON.stringify(kept));
      } catch {
        // ignore storage failure
      }
    }
    setRecents(kept);
  }, [tenant.key, location.pathname, location.search]);

  const inventory = (k: 'Service' | 'Experiment' | 'Verifier') => `${base}/cards${writeInventory({ kind: k })}`;
  const under = (prefix: string) => path === prefix || path.startsWith(`${prefix}/`);
  const gatewayTab = under('settings/gateway') ? tabOf(search.get('tab')) : undefined;
  const dest = (label: string, to: string, icon: LucideIcon, current: boolean): Destination => ({ label, to, icon, current });
  const setting = (label: string, to: string, icon: LucideIcon) => dest(label, `${base}/settings/${to}`, icon, under(`settings/${to}`));

  const products: Product[] = [
    { id: 'home', label: 'Home', icon: Home, to: base, groups: [] },
    {
      id: 'registry',
      label: 'Registry',
      icon: Layers,
      to: `${base}/cards`,
      groups: [
        {
          items: [
            dest('Services', inventory('Service'), Server, under('cards') && kind === 'Service'),
            dest('Cards', `${base}/cards`, Layers, under('cards') && !['Service', 'Experiment', 'Verifier'].includes(kind ?? '')),
            dest('Experiments', inventory('Experiment'), FlaskConical, under('cards') && kind === 'Experiment'),
          ],
        },
      ],
    },
    {
      id: 'verify',
      label: 'Verify',
      icon: ShieldCheck,
      to: `${base}/verify`,
      groups: [{ items: [dest('Executions', `${base}/verify`, ListChecks, under('verify')), dest('Verifiers', inventory('Verifier'), ShieldCheck, under('cards') && kind === 'Verifier')] }],
    },
    { id: 'review', label: 'Review', icon: GitPullRequest, to: `${base}/repositories`, groups: [{ items: [dest('Repositories', `${base}/repositories`, GitBranch, under('repositories'))] }] },
    {
      id: 'observe',
      label: 'Observe',
      icon: Activity,
      to: `${base}/observe`,
      groups: [
        {
          items: [
            dest('Overview', `${base}/observe/overview`, Gauge, under('observe/overview')),
            dest('Traces', `${base}/observe`, Waypoints, path === 'observe' || under('observe/traces')),
            dest('Browser', `${base}/rum`, Globe, under('rum')),
            dest('Dashboards', `${base}/observe/dashboards`, LayoutDashboard, under('observe/dashboards')),
          ],
        },
      ],
    },
    {
      id: 'gateway',
      label: 'Gateway',
      icon: Cpu,
      to: `${base}/settings/gateway`,
      groups: [
        {
          items: (
            [
              ['Overview', 'overview', Gauge],
              ['Deployments', 'deployments', Rocket],
              ['Controls', 'controls', SlidersHorizontal],
              ['Pricing', 'pricing', Coins],
            ] as const
          ).map(([label, tab, icon]) => dest(label, `${base}/settings/gateway?tab=${tab}`, icon, gatewayTab === tab)),
        },
      ],
    },
    { id: 'bifrost', label: 'Bifrost', icon: Database, to: `${base}/query`, groups: [{ items: [dest('Query', `${base}/query`, Database, under('query'))] }] },
    {
      id: 'settings',
      label: 'Settings',
      icon: Settings,
      to: `${base}/settings/people`,
      groups: [
        { heading: 'Account', items: [setting('Account', 'account', CircleUser)] },
        {
          heading: 'Workspace',
          items: [
            setting('People', 'people', Users),
            setting('Roles', 'roles', ShieldCheck),
            setting('Service accounts', 'service-accounts', Building2),
            setting('Sign-in', 'sign-in', LogIn),
            setting('Secrets', 'secrets', KeyRound),
            setting('Integrations', 'integrations', Plug),
            setting('Usage', 'usage', Gauge),
            setting('Data expiration', 'expiration', Clock),
          ],
        },
      ],
    },
  ];
  // Home lists the other six products.
  products[0].groups = [{ items: products.slice(1, 7).map((p) => dest(p.label, p.to, p.icon, false)) }];

  const current = products.find((p) => p.id === productOf(path, kind)) ?? products[0];
  const destination = current.groups.flatMap((g) => g.items).find((d) => d.current);
  /** A page that draws its own location row and status line says so in its route handle. */
  const ownFrame = matches.some((match) => (match.handle as { frame?: boolean } | undefined)?.frame);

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

  const experiments = inventory('Experiment');
  const commands = [
    { id: 'home', label: 'Go to Home', hint: base, run: () => navigate(base) },
    { id: 'cards', label: 'Go to Cards', hint: `${base}/cards`, run: () => navigate(`${base}/cards`) },
    { id: 'experiments', label: 'Go to Experiments', hint: experiments, run: () => navigate(experiments) },
    { id: 'observe', label: 'Go to Observe · Traces', hint: `${base}/observe`, run: () => navigate(`${base}/observe`) },
    { id: 'verify', label: 'Go to Verify · Executions', hint: `${base}/verify`, run: () => navigate(`${base}/verify`) },
    { id: 'query', label: 'Go to Query', hint: `${base}/query`, run: () => navigate(`${base}/query`) },
    { id: 'theme', label: `Switch to ${themeMode === 'dark' ? 'light' : 'dark'} mode`, hint: 'Appearance', run: toggleTheme },
  ].filter((c) => c.label.toLowerCase().includes(cmdQuery.toLowerCase()));

  const openPalette = () => {
    setCmdQuery('');
    setCmdOpen(true);
  };

  const rail = (p: Product) => {
    const Icon = p.icon;
    const active = p.id === current.id;
    return (
      <Link
        key={p.id}
        to={p.to}
        title={p.label}
        aria-current={active ? 'page' : undefined}
        className={cn(
          'relative grid h-[42px] w-[44px] place-items-center content-center gap-[3px] rounded-[2px] text-[10px] font-medium no-underline',
          active
            ? 'bg-[var(--surface-hover)] text-[var(--text)] before:absolute before:top-[11px] before:bottom-[11px] before:-left-[4px] before:w-[2px] before:bg-[var(--declare)] before:content-[""]'
            : 'text-[var(--muted)] hover:bg-[var(--surface-2)] hover:text-[var(--text)]'
        )}
      >
        <Icon className="h-4 w-4" aria-hidden="true" />
        <span>{p.label}</span>
      </Link>
    );
  };

  const row = 'flex h-7 items-center gap-2 rounded-[2px] mx-1.5 px-1.5 text-[13px] no-underline';

  return (
    <div className="flex h-screen overflow-hidden bg-[var(--bg)] text-[var(--text)]" style={{ '--nav-w': '264px' } as React.CSSProperties}>
      {/* Product rail */}
      <aside aria-label="Products" className="flex h-full w-[52px] flex-none flex-col items-center gap-0.5 border-r border-[var(--border-soft)] bg-[var(--bg)] pt-2.5 pb-2">
        <Link to={base} aria-label="Wyrd home" className="mb-3 grid h-[22px] w-[22px] place-items-center no-underline">
          <WyrdLogo size={22} />
        </Link>
        <nav aria-label="Products" className="flex flex-col items-center gap-0.5">
          {products.slice(0, 7).map(rail)}
        </nav>
        <span className="flex-1" />
        {rail(products[7])}
        <Popover.Root>
          <Popover.Trigger asChild>
            <button
              type="button"
              aria-label={`Signed in as ${me.name}`}
              className="mt-1.5 grid h-[24px] w-[24px] place-items-center rounded-full border-0 bg-[var(--surface-hover)] text-[10px] font-semibold text-[var(--text)] cursor-pointer"
            >
              {initials}
            </button>
          </Popover.Trigger>
          <Popover.Portal>
            <Popover.Content
              side="right"
              align="end"
              sideOffset={8}
              className="z-50 w-[220px] rounded-[2px] border border-[var(--border)] bg-[var(--surface)] p-1 text-[13px] focus:outline-none"
            >
              <div className="border-b border-[var(--border-soft)] px-2.5 pt-1.5 pb-2 leading-tight">
                <b className="block truncate font-semibold text-[var(--text)]">{me.name}</b>
                {me.detail && <span className="block truncate text-[11.5px] text-[var(--muted)]">{me.detail}</span>}
              </div>
              <Popover.Close asChild>
                <Link to={`${base}/settings/account`} className="mt-1 flex h-7 items-center gap-2 rounded-[2px] px-2.5 text-[var(--text)] no-underline hover:bg-[var(--surface-hover)]">
                  <CircleUser className="h-3.5 w-3.5 text-[var(--muted)]" aria-hidden="true" />
                  Account
                </Link>
              </Popover.Close>
              <button
                type="button"
                onClick={toggleTheme}
                className="flex h-7 w-full items-center gap-2 rounded-[2px] border-0 bg-transparent px-2.5 text-left text-[13px] text-[var(--text)] hover:bg-[var(--surface-hover)] cursor-pointer"
              >
                {themeMode === 'dark' ? <Sun className="h-3.5 w-3.5 text-[var(--muted)]" aria-hidden="true" /> : <Moon className="h-3.5 w-3.5 text-[var(--muted)]" aria-hidden="true" />}
                Switch to {themeMode === 'dark' ? 'light' : 'dark'} mode
              </button>
              <Form method="post" action={`${base}/settings/account`}>
                <input type="hidden" name="intent" value="logout" />
                <button
                  type="submit"
                  className="flex h-7 w-full items-center gap-2 rounded-[2px] border-0 bg-transparent px-2.5 text-left text-[13px] text-[var(--text)] hover:bg-[var(--surface-hover)] cursor-pointer"
                >
                  <LogOut className="h-3.5 w-3.5 text-[var(--muted)]" aria-hidden="true" />
                  Sign out
                </button>
              </Form>
            </Popover.Content>
          </Popover.Portal>
        </Popover.Root>
      </aside>

      {/* Product sidebar */}
      <aside aria-label={current.label} className="flex h-full w-[212px] flex-none flex-col border-r border-[var(--border-soft)] bg-[var(--nav-surface)]">
        <div className="flex h-10 flex-none items-center gap-2 border-b border-[var(--border-soft)] pr-2.5 pl-3 text-[13px] font-semibold">
          <span className="truncate" title={tenant.key}>
            {tenant.name}
          </span>
        </div>
        <button
          type="button"
          onClick={openPalette}
          className="mx-2 mt-2 mb-1 flex h-7 items-center gap-2 rounded-[2px] border-0 bg-[var(--surface)] px-2 text-left text-[13px] text-[var(--muted)] hover:text-[var(--text)] cursor-pointer"
        >
          <Search className="h-3.5 w-3.5" aria-hidden="true" />
          <span className="flex-1">Jump to…</span>
          <kbd className="rounded-[2px] border border-[var(--border)] px-1 font-mono text-[10.5px] text-[var(--muted)]">⌘K</kbd>
        </button>
        <nav aria-label={`${current.label} destinations`} className="flex min-h-0 flex-1 flex-col overflow-y-auto pb-2">
          <h4 className="m-0 mx-3 mt-3.5 mb-1 text-[11px] font-medium tracking-[0.02em] text-[var(--muted)]">{current.label}</h4>
          {current.groups.map((group, at) => (
            <div key={at} className="flex flex-col">
              {group.heading && <h4 className="m-0 mx-3 mt-3 mb-1 text-[11px] font-medium tracking-[0.02em] text-[var(--muted)]">{group.heading}</h4>}
              {group.items.map((d) => {
                const Icon = d.icon;
                return (
                  <Link
                    key={d.label}
                    to={d.to}
                    aria-current={d.current ? 'page' : undefined}
                    className={cn(
                      row,
                      d.current
                        ? 'relative bg-[var(--surface-hover)] font-medium text-[var(--text)] before:absolute before:top-[6px] before:bottom-[6px] before:-left-[6px] before:w-[2px] before:bg-[var(--declare)] before:content-[""]'
                        : 'text-[var(--muted)] hover:bg-[var(--surface-2)] hover:text-[var(--text)]'
                    )}
                  >
                    <Icon className="h-3.5 w-3.5 flex-none" aria-hidden="true" />
                    <span className="truncate">{d.label}</span>
                  </Link>
                );
              })}
            </div>
          ))}
          {recents.length > 0 && (
            <>
              <h4 className="m-0 mx-3 mt-4 mb-1 text-[11px] font-medium tracking-[0.02em] text-[var(--muted)]">Recent</h4>
              {recents.map((r) => {
                const at = r.href.slice(base.length + 1);
                const Icon = RECENT_ICONS.find(([test]) => test.test(at))?.[1] ?? Layers;
                return (
                  <Link key={r.href} to={r.href} title={r.label} className={cn(row, 'h-[26px] text-[12px] text-[var(--muted)] hover:bg-[var(--surface-2)] hover:text-[var(--text)]')}>
                    <Icon className="h-3.5 w-3.5 flex-none" aria-hidden="true" />
                    <span className="truncate">{r.label}</span>
                  </Link>
                );
              })}
            </>
          )}
        </nav>
      </aside>

      <main id="main" className="h-full min-w-0 flex-1 bg-[var(--surface)]">
        {ownFrame ? (
          <Outlet />
        ) : (
          <ShellFrame crumbs={[{ label: current.label, to: current.to }, ...(destination && current.id !== 'home' ? [{ label: destination.label }] : [])]}>
            <Outlet />
          </ShellFrame>
        )}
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
