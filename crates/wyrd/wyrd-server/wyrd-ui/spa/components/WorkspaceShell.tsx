/**
 * Approved console shell matching `design/new_style/shells`:
 * - 56px full-height plum product rail with Settings and the viewer at the bottom
 * - 208px collapsible and resizable sidebar: Jump to…, the product's sections, tab-local Recent, page extras
 * - Home's sidebar holds only the product links, matching `design/new_style/home`
 * - 48px top bar: sidebar toggle, breadcrumb, page actions, account menu
 * - 24px status bar
 * - Narrow (<1280px): rail and sidebar move into a drawer that closes on Escape and on desktop resize
 * Every color is a token from `brand/theme.css`.
 */
import {
  useEffect,
  useRef,
  useState,
  useSyncExternalStore,
  type KeyboardEvent as ReactKeyboardEvent,
  type PointerEvent as ReactPointerEvent,
  type ReactNode,
  type Ref,
} from 'react';
import { flushSync } from 'react-dom';
import { Link, useLocation, useNavigate, useRouterState } from '@tanstack/react-router';
import * as Dialog from '@radix-ui/react-dialog';
import {
  Activity,
  Bookmark,
  Boxes,
  ChartLine,
  ChevronRight,
  Clock,
  Database,
  Fingerprint,
  GitBranch,
  GitPullRequest,
  History,
  House,
  KeyRound,
  LayoutDashboard,
  LayoutGrid,
  Link2,
  ListChecks,
  LogOut,
  Moon,
  PanelLeft,
  PanelTop,
  Plug,
  ScrollText,
  Search,
  Server,
  Settings,
  ShieldCheck,
  SlidersHorizontal,
  SquareTerminal,
  Sun,
  Table2,
  User,
  Users,
  Wallet,
  Waypoints,
  Workflow,
  type LucideIcon,
} from 'lucide-react';
import type { GatewayTab, ObserveTab, QueryTab } from '../lib/investigation';
import { initials } from '../lib/format';
import type { RecentEntry } from '../lib/session';
import {
  MAX_SIDEBAR_WIDTH,
  MIN_SIDEBAR_WIDTH,
  isDarkTheme,
  readSidebarCollapsed,
  readSidebarWidth,
  toggleTheme,
  writeSidebarCollapsed,
  writeSidebarWidth,
} from '../lib/theme';
import { Button, Dropdown, FOCUS, WyrdLogo, cn } from '@spa/components/ui/core';

type ShellSection = {
  readonly label: string;
  readonly suffix: string;
  readonly icon: LucideIcon;
  /** Observe, Gateway and Bifrost each keep their sections in one route's `tab` search value. */
  readonly tab?: ObserveTab | GatewayTab | QueryTab;
  /** Fixed search for a section that is a filtered view of another product's route. */
  readonly search?: Readonly<Record<string, string>>;
  /** Breadcrumb text, when it differs from `label`. */
  readonly crumb?: string;
  /** Sidebar heading, when a product's sections fall under more than one. */
  readonly scope?: 'Account' | 'Workspace';
  /** Draws a divider above this section to open a new group of related pages. */
  readonly divided?: boolean;
};

export type RailProduct = {
  readonly id: string;
  readonly label: string;
  readonly suffix: string;
  /** Path prefixes this product owns, when they differ from `suffix`. */
  readonly owns?: readonly string[];
  readonly icon: LucideIcon;
  readonly sections: readonly ShellSection[];
};

export const RAIL_PRODUCTS: readonly RailProduct[] = [
  { id: 'home', label: 'Home', suffix: '', icon: House, sections: [{ label: 'Home', suffix: '', icon: House }] },
  { id: 'registry', label: 'Registry', suffix: '/cards', icon: Boxes, sections: [{ label: 'Cards', suffix: '/cards', icon: Boxes }] },
  {
    id: 'verify',
    label: 'Verify',
    suffix: '/verify',
    icon: ShieldCheck,
    sections: [
      { label: 'Executions', suffix: '/verify', icon: ListChecks },
      { label: 'Verifiers', suffix: '/cards', icon: ShieldCheck, search: { kind: 'Verifier' } },
    ],
  },
  {
    id: 'review',
    label: 'Review',
    suffix: '/pulls',
    owns: ['/pulls', '/repositories'],
    icon: GitPullRequest,
    sections: [
      { label: 'Pull requests', suffix: '/pulls', icon: GitPullRequest },
      { label: 'Repositories', suffix: '/repositories', icon: GitBranch },
    ],
  },
  {
    id: 'observe',
    label: 'Observe',
    suffix: '/observe',
    owns: ['/observe', '/dashboards'],
    icon: Activity,
    sections: [
      { label: 'Overview', suffix: '/observe', icon: LayoutGrid, tab: 'overview' },
      { label: 'Traces', suffix: '/observe', icon: Waypoints, tab: 'traces' },
      { label: 'Spans', suffix: '/observe', icon: Workflow, tab: 'spans' },
      { label: 'Logs', suffix: '/observe', icon: ScrollText, tab: 'logs' },
      { label: 'Metrics', suffix: '/observe', icon: ChartLine, tab: 'metrics' },
      { label: 'Browser', suffix: '/observe', icon: PanelTop, tab: 'rum' },
      { label: 'Dashboards', suffix: '/dashboards', icon: LayoutDashboard },
    ],
  },
  {
    id: 'gateway',
    label: 'Gateway',
    suffix: '/settings/gateway',
    icon: Waypoints,
    sections: [
      { label: 'Overview', suffix: '/settings/gateway', icon: LayoutGrid, tab: 'overview' },
      { label: 'Deployments', suffix: '/settings/gateway', icon: Server, tab: 'deployments' },
      { label: 'Controls', suffix: '/settings/gateway', icon: SlidersHorizontal, tab: 'controls' },
      { label: 'Pricing', suffix: '/settings/gateway', icon: Wallet, tab: 'pricing' },
    ],
  },
  {
    id: 'bifrost',
    label: 'Bifrost',
    suffix: '/query',
    icon: Database,
    sections: [
      { label: 'SQL Workbench', suffix: '/query', icon: SquareTerminal, tab: 'workbench' },
      { label: 'Tables', suffix: '/query', icon: Table2, tab: 'tables' },
      { label: 'Saved', suffix: '/query', icon: Bookmark, tab: 'saved' },
    ],
  },
  {
    id: 'settings',
    label: 'Settings',
    suffix: '/settings',
    icon: Settings,
    sections: [
      { label: 'Account', suffix: '/settings/account', icon: User, scope: 'Account' },
      { label: 'Overview', suffix: '/settings', icon: LayoutGrid, scope: 'Workspace' },
      { label: 'People', suffix: '/settings/people', icon: Users, scope: 'Workspace', divided: true },
      { label: 'Roles', suffix: '/settings/roles', icon: ShieldCheck, scope: 'Workspace' },
      { label: 'Service accounts', suffix: '/settings/service-accounts', icon: Server, scope: 'Workspace' },
      { label: 'Sign-in', suffix: '/settings/sign-in', icon: Fingerprint, scope: 'Workspace', divided: true },
      { label: 'Secrets', suffix: '/settings/secrets', icon: KeyRound, scope: 'Workspace' },
      { label: 'Integrations', suffix: '/settings/integrations/notifications', icon: Link2, scope: 'Workspace', divided: true },
      { label: 'Data expiration', suffix: '/settings/expiration', icon: Clock, scope: 'Workspace', divided: true },
      { label: 'Integrations', suffix: '/settings/integrations', icon: Plug, scope: 'Workspace' },
      { label: 'Usage', suffix: '/settings/usage', icon: Activity, scope: 'Workspace' },
    ],
  },
];

const under = (path: string, prefix: string) => path === prefix || path.startsWith(`${prefix}/`);

/** The product owning a workspace-relative path. Products are listed so Gateway claims its path before Settings. */
function productAt(path: string): RailProduct | undefined {
  if (path === '' || path === '/' || under(path, '/getting-started')) return RAIL_PRODUCTS[0];
  return RAIL_PRODUCTS.find((product) => product.id !== 'home' && (product.owns ?? [product.suffix]).some((prefix) => under(path, prefix)));
}

function sectionAt(product: RailProduct | undefined, path: string, tab: unknown): ShellSection | undefined {
  if (product?.id === 'bifrost') return product.sections.find((section) => section.tab === (tab ?? 'workbench'));
  if (product?.id === 'gateway') return product.sections.find((section) => section.tab === (tab ?? 'overview'));
  if (product?.id === 'settings' || product?.id === 'review') {
    // Overview's path contains every other Settings path, so the longest match is the open section.
    const open = product.sections.filter((section) => under(path, section.suffix));
    return open.sort((a, b) => b.suffix.length - a.suffix.length)[0] ?? product.sections[0];
  }
  if (product?.id !== 'observe') return product?.sections[0];
  if (under(path, '/dashboards')) return product.sections.find((section) => section.suffix === '/dashboards');
  const shown = under(path, '/observe/traces') ? 'traces' : (tab ?? 'overview');
  return product.sections.find((section) => section.tab === shown);
}

/** A product's sidebar groups: one per scope heading, or one named for the product. */
function sidebarGroups(product: RailProduct): { product: RailProduct; heading: string; sections: readonly ShellSection[] }[] {
  const headings = [...new Set(product.sections.map((section) => section.scope ?? product.label))];
  return headings.map((heading) => ({
    product,
    heading,
    sections: product.sections.filter((section) => (section.scope ?? product.label) === heading),
  }));
}

/** Breadcrumb text for the page inside its product; undefined when a link names no known tab. */
function pageCrumb(product: RailProduct | undefined, section: ShellSection | undefined, path: string): string | undefined {
  if (!product) return 'Shared link';
  if (under(path, '/verify/executions')) return 'Execution';
  if (under(path, '/getting-started')) return 'Getting started';
  return section?.crumb ?? section?.label;
}

const DESKTOP = '(min-width: 1280px)';

export function subscribeDesktop(listener: () => void): () => void {
  if (typeof window.matchMedia !== 'function') return () => {};
  const query = window.matchMedia(DESKTOP);
  query.addEventListener('change', listener);
  return () => query.removeEventListener('change', listener);
}

export const readDesktop = () => typeof window.matchMedia !== 'function' || window.matchMedia(DESKTOP).matches;

const SIDEBAR_HEADING = 'm-0 mx-[9px] mt-5 mb-1.5 text-[13px] font-semibold text-[var(--muted)]';
const SIDEBAR_LINK = cn(
  'flex min-h-8 items-center gap-[7px] rounded-md px-1.5 text-[13px] tracking-[-0.018em] text-[var(--muted)] no-underline hover:bg-[var(--declare-soft)] hover:text-[var(--declare)]',
  FOCUS,
  'focus-visible:-outline-offset-2',
);
/** Product and section links are 14px; Recent entries stay at 13px. */
const SIDEBAR_SECTION = cn(SIDEBAR_LINK, 'text-[14px] font-[450] tracking-[-0.012em]');
const MENU_ITEM = cn(
  'flex h-8 w-full cursor-pointer items-center gap-2 rounded-md border-0 bg-transparent px-2.5 text-left text-[14px] text-[var(--text)] no-underline hover:bg-[var(--declare-soft)] hover:text-[var(--declare)]',
  FOCUS,
);
const RAIL_FOCUS = 'focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-[var(--evidence)]';

export function WorkspaceShell({
  tenantKey,
  tenantName,
  viewerName,
  viewerDetail,
  recent,
  onSignOut,
  topBarTitleRef,
  topBarActionsRef,
  sidebarExtraRef,
  children,
}: {
  tenantKey: string;
  tenantName: string;
  viewerName: string;
  viewerDetail: string | null;
  recent: readonly RecentEntry[];
  onSignOut: () => void;
  /** Receives the last breadcrumb, which a page showing one named record fills. */
  topBarTitleRef?: Ref<HTMLLIElement>;
  /** Receives the top bar element that page actions render into. */
  topBarActionsRef?: Ref<HTMLDivElement>;
  /** Receives the sidebar element that page filters render into; absent while the sidebar is hidden. */
  sidebarExtraRef?: Ref<HTMLDivElement>;
  children: ReactNode;
}) {
  const { pathname, search } = useLocation();
  const navigate = useNavigate();
  const base = `/t/${encodeURIComponent(tenantKey)}`;
  const path = pathname.startsWith(base) ? pathname.slice(base.length) : '';
  const product = productAt(path);
  const onHome = product?.id === 'home';
  const section = sectionAt(product, path, (search as { tab?: unknown }).tab);
  const crumb = pageCrumb(product, section, path);
  /** The list a page showing one of its records goes back to. */
  const parent = path.startsWith('/dashboards/')
    ? { label: 'Dashboards', suffix: '/dashboards' }
    : path.startsWith('/pulls/')
      ? { label: 'Pull requests', suffix: '/pulls' }
      : path.startsWith('/repositories/')
        ? { label: 'Repositories', suffix: '/repositories' }
        : path === '/cards/detail'
          ? { label: 'Cards', suffix: '/cards' }
          : null;
  const traceId = under(path, '/observe/traces') ? path.split('/')[3] : undefined;

  const desktop = useSyncExternalStore(subscribeDesktop, readDesktop, () => true);
  const [dark, setDark] = useState(isDarkTheme);
  const [sidebarWidth, setSidebarWidth] = useState(readSidebarWidth);
  const [collapsed, setCollapsed] = useState(readSidebarCollapsed);
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [jump, setJump] = useState('');
  const jumpRef = useRef<HTMLInputElement>(null);
  const drawerRef = useRef<HTMLDivElement>(null);
  const toggleRef = useRef<HTMLButtonElement>(null);
  const dragStart = useRef<{ x: number; width: number } | null>(null);

  // An open drawer must not survive the desktop breakpoint, where it would trap focus unseen.
  if (desktop && drawerOpen) setDrawerOpen(false);

  // Links a Bifrost page puts in the drawer cannot close it themselves, so arriving at another view does.
  const { tab: shownTab, asset: shownAsset } = search as { tab?: unknown; asset?: unknown };
  const place = under(path, '/query') ? JSON.stringify([shownTab, shownAsset]) : '';
  const [drawerPlace, setDrawerPlace] = useState(place);
  if (place !== drawerPlace) {
    setDrawerPlace(place);
    setDrawerOpen(false);
  }

  // Clear the jump text once a navigation resolves; a cancelled one (failed route chunk) keeps it.
  const resolvedHref = useRouterState({ select: (state) => state.resolvedLocation?.href });
  const [jumpHref, setJumpHref] = useState(resolvedHref);
  if (resolvedHref !== jumpHref) {
    setJumpHref(resolvedHref);
    if (jumpHref !== undefined) setJump('');
  }

  function setSidebarHidden(hidden: boolean) {
    setCollapsed(hidden);
    writeSidebarCollapsed(hidden);
  }

  function openJump() {
    flushSync(() => {
      if (!desktop) setDrawerOpen(true);
      else if (collapsed) setSidebarHidden(false);
    });
    jumpRef.current?.focus();
    jumpRef.current?.select();
  }

  useEffect(() => {
    function onKeyDown(event: KeyboardEvent) {
      if (event.defaultPrevented || event.key.toLowerCase() !== 'k' || !(event.ctrlKey || event.metaKey) || event.altKey || event.shiftKey) return;
      // Home has no jump input to focus.
      if (onHome) return;
      // Leave the shortcut alone while a page dialog owns the keyboard.
      if (!drawerOpen && document.querySelector('[role="dialog"]')) return;
      event.preventDefault();
      openJump();
    }
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  });

  function resizeSidebar(width: number) {
    setSidebarWidth(width);
    writeSidebarWidth(width);
  }

  function handleResizeKeyDown(event: ReactKeyboardEvent<HTMLDivElement>) {
    if (event.key !== 'ArrowLeft' && event.key !== 'ArrowRight') return;
    event.preventDefault();
    const next = sidebarWidth + (event.key === 'ArrowRight' ? 16 : -16);
    resizeSidebar(Math.max(MIN_SIDEBAR_WIDTH, Math.min(MAX_SIDEBAR_WIDTH, next)));
  }

  function handleResizePointerDown(event: ReactPointerEvent<HTMLDivElement>) {
    event.currentTarget.setPointerCapture(event.pointerId);
    dragStart.current = { x: event.clientX, width: sidebarWidth };
  }

  function handleResizePointerMove(event: ReactPointerEvent<HTMLDivElement>) {
    if (!dragStart.current) return;
    const next = dragStart.current.width + event.clientX - dragStart.current.x;
    setSidebarWidth(Math.max(MIN_SIDEBAR_WIDTH, Math.min(MAX_SIDEBAR_WIDTH, next)));
  }

  function handleResizeEnd() {
    if (!dragStart.current) return;
    dragStart.current = null;
    writeSidebarWidth(sidebarWidth);
  }

  const closeDrawer = () => setDrawerOpen(false);

  // Jump text searches every product's sections; without it the sidebar shows only the current product.
  const needle = jump.trim().toLowerCase();
  const matches = (label: string) => label.toLowerCase().includes(needle);
  const groups = (needle
    ? RAIL_PRODUCTS.map((each) => ({ ...each, sections: matches(each.label) ? each.sections : each.sections.filter((item) => matches(item.label)) })).filter(
        (each) => each.sections.length > 0,
      )
    : product
      ? [product]
      : []
  ).flatMap(sidebarGroups);
  const shownRecent = recent.filter((entry) => matches(entry.label));

  /** Switching Observe sections keeps the time range being investigated; switching Bifrost sections keeps the open definition. */
  function sectionSearch(item: ShellSection): Record<string, unknown> {
    if (!item.tab) return { ...item.search };
    if (item.suffix === '/query') return { ...(under(path, '/query') ? search : {}), tab: item.tab };
    const { from, to } = under(path, '/observe') ? (search as { from?: unknown; to?: unknown }) : {};
    return { tab: item.tab, ...(from !== undefined && to !== undefined && { from, to }) };
  }

  function handleJumpKeyDown(event: ReactKeyboardEvent<HTMLInputElement>) {
    if (event.key !== 'Enter' || !needle) return;
    const first = groups[0]?.sections[0];
    if (first) void navigate({ to: `${base}${first.suffix}`, search: sectionSearch(first) as never, resetScroll: false });
    else if (shownRecent[0]) void navigate({ href: shownRecent[0].href });
    else return;
    closeDrawer();
  }

  const railLink = (each: RailProduct) => {
    const Icon = each.icon;
    const active = each === product;
    return (
      <Link
        key={each.id}
        to={`${base}${each.suffix}`}
        activeOptions={{ exact: true }}
        onClick={closeDrawer}
        aria-label={each.label}
        aria-current={active ? 'page' : undefined}
        title={each.label}
        className={cn(
          'flex h-10 w-10 shrink-0 items-center justify-center rounded-lg no-underline',
          RAIL_FOCUS,
          active ? 'bg-[var(--rail-active)] text-[var(--evidence)]' : 'text-[var(--rail-text)] hover:bg-[var(--rail-active)] hover:text-[var(--evidence)]',
        )}
      >
        <Icon size={20} strokeWidth={1.75} aria-hidden="true" />
      </Link>
    );
  };

  const rail = (
    <aside aria-label="Product rail" className="flex h-full w-14 shrink-0 flex-col items-center overflow-y-auto bg-[var(--rail)] pt-3 pb-2.5">
      <Link
        to={base}
        activeOptions={{ exact: true }}
        onClick={closeDrawer}
        aria-label="Wyrd home"
        className={cn('mb-3 inline-flex shrink-0 rounded-sm', RAIL_FOCUS)}
      >
        <WyrdLogo size={25} rail />
      </Link>
      <nav aria-label="Primary" className="flex flex-1 flex-col items-center gap-[5px]">
        {RAIL_PRODUCTS.filter((each) => each.id !== 'settings').map(railLink)}
        <span className="flex-1" />
        {RAIL_PRODUCTS.filter((each) => each.id === 'settings').map(railLink)}
      </nav>
      <span
        aria-hidden="true"
        title={viewerName}
        className="mt-3 mb-0.5 flex h-[30px] w-[30px] shrink-0 items-center justify-center rounded-full bg-[var(--avatar-bg)] text-[12px] font-semibold text-[var(--avatar-ink)]"
      >
        {initials(viewerName)}
      </span>
    </aside>
  );

  const sidebarBody = onHome ? (
    <nav aria-label="Products" className="shrink-0">
      <ul className="m-0 list-none p-0">
        {RAIL_PRODUCTS.filter((each) => each.id !== 'home' && each.id !== 'settings').map((each) => {
          const Icon = each.icon;
          return (
            <li key={each.id}>
              <Link
                to={`${base}${each.suffix}`}
                activeOptions={{ exact: true }}
                onClick={closeDrawer}
                className={SIDEBAR_SECTION}
              >
                <Icon size={16} aria-hidden="true" className="shrink-0" />
                <span className="truncate">{each.label}</span>
              </Link>
            </li>
          );
        })}
      </ul>
    </nav>
  ) : (
    <>
      <label className="relative mt-1.5 flex shrink-0 items-center text-[var(--muted)]">
        <span className="sr-only">Jump to a page or recent item</span>
        <Search size={16} aria-hidden="true" className="pointer-events-none absolute left-1.5" />
        <input
          ref={jumpRef}
          type="search"
          value={jump}
          onChange={(event) => setJump(event.currentTarget.value)}
          onKeyDown={handleJumpKeyDown}
          placeholder="Jump to…"
          aria-keyshortcuts="Control+K Meta+K"
          className={cn(
            'h-8 w-full min-w-0 rounded-md border-0 bg-transparent pr-14 pl-[29px] text-[14px] text-[var(--text)] placeholder:text-[var(--muted)] hover:bg-[var(--declare-soft)]',
            FOCUS,
            'focus-visible:-outline-offset-2',
          )}
        />
        {!jump && <kbd className="pointer-events-none absolute right-1.5 font-sans text-[12px]">Ctrl K</kbd>}
      </label>

      <nav aria-label="Sections" className="shrink-0">
        {groups.map((group) => (
          <div key={`${group.product.id}:${group.heading}`}>
            <h2 className={SIDEBAR_HEADING}>{group.heading}</h2>
            <ul className="m-0 list-none p-0">
              {group.sections.map((item, index) => {
                const Icon = item.icon;
                const active = group.product.id === product?.id && item.label === section?.label;
                return (
                  <li key={item.label} className={cn(item.divided && index > 0 && 'mt-2 border-t border-[var(--border)] pt-2')}>
                    <Link
                      to={`${base}${item.suffix}`}
                      search={sectionSearch(item) as never}
                      resetScroll={false}
                      activeOptions={{ exact: true }}
                      onClick={closeDrawer}
                      aria-current={active ? 'page' : undefined}
                      className={cn(SIDEBAR_SECTION, active && 'bg-[var(--declare-soft)] font-semibold text-[var(--declare)]')}
                    >
                      <Icon size={16} aria-hidden="true" className="shrink-0" />
                      <span className="truncate">{item.label}</span>
                    </Link>
                  </li>
                );
              })}
            </ul>
          </div>
        ))}
        {needle && groups.length === 0 && <p className="m-0 mt-5 px-[9px] text-[13px] text-[var(--muted)]">No matching pages</p>}
      </nav>

      {/* Bifrost lists its own recently opened definitions; a jump still searches every recent item. */}
      {(product?.id !== 'bifrost' || needle) && (
        <div data-testid="sidebar-recent" className="shrink-0">
          <h2 className={SIDEBAR_HEADING}>Recent</h2>
          {shownRecent.length === 0 ? (
            <p className="m-0 px-[9px] py-1 text-[13px] text-[var(--muted)]">{recent.length === 0 ? 'No recent items' : 'No matching items'}</p>
          ) : (
            <ul className="m-0 list-none p-0">
              {shownRecent.map((entry) => {
                const Icon = productAt(entry.href.split(/[?#]/)[0]?.slice(base.length) ?? '')?.icon ?? History;
                return (
                  <li key={entry.key}>
                    <Link to={entry.href} activeOptions={{ exact: true }} onClick={closeDrawer} title={entry.label} className={SIDEBAR_LINK}>
                      <Icon size={16} aria-hidden="true" className="shrink-0" />
                      <span className="truncate">{entry.label}</span>
                    </Link>
                  </li>
                );
              })}
            </ul>
          )}
        </div>
      )}

      <div ref={sidebarExtraRef} className="mt-4 min-w-0 shrink-0 border-t border-[var(--border)] pt-2 empty:hidden" />
    </>
  );

  const sidebar = (
    <div className="flex h-full min-h-0 min-w-0 flex-col overflow-x-hidden overflow-y-auto bg-[var(--nav-surface)] px-2.5 pb-2.5">
      <div className="flex h-12 shrink-0 items-center gap-1.5 px-1 text-[14px] font-medium" title={tenantKey}>
        <span className="font-[family-name:var(--font-wordmark)] text-[21px] leading-none tracking-[-0.04em] text-[var(--declare)]">Wyrd</span>
        <span aria-hidden="true" className="text-[var(--muted)]">
          /
        </span>
        <span className="truncate">{tenantName}</span>
      </div>

      {sidebarBody}
    </div>
  );

  const toggleLabel = !desktop ? 'Navigation' : collapsed ? 'Expand sidebar' : 'Collapse sidebar';

  return (
    <div className="flex h-dvh w-full overflow-hidden bg-[var(--bg)] text-[var(--text)]">
      {desktop && rail}

      <Dialog.Root open={drawerOpen} onOpenChange={setDrawerOpen}>
        <Dialog.Portal>
          <Dialog.Overlay className="fixed inset-0 z-40 bg-[var(--evidence-ink)]/30" />
          <Dialog.Content
            ref={drawerRef}
            aria-describedby={undefined}
            // Page filters arrive through a portal, so Radix sees a press on them as outside the drawer.
            onInteractOutside={(event) => {
              if (drawerRef.current?.contains(event.target as Node)) event.preventDefault();
            }}
            onCloseAutoFocus={(event) => {
              event.preventDefault();
              requestAnimationFrame(() => toggleRef.current?.focus());
            }}
            className="fixed inset-y-0 left-0 z-50 flex w-[264px] max-w-[90vw] border-r border-[var(--border)] bg-[var(--nav-surface)] shadow-[var(--overlay-shadow)] focus:outline-none"
          >
            <Dialog.Title className="sr-only">Navigation</Dialog.Title>
            {!desktop && (
              <>
                {rail}
                <div className="min-w-0 flex-1">{sidebar}</div>
              </>
            )}
          </Dialog.Content>
        </Dialog.Portal>
      </Dialog.Root>

      <div className="flex min-w-0 flex-1 flex-col">
        <div className="flex min-h-0 flex-1">
          {desktop && !collapsed && (
            <aside
              aria-label="Workspace sidebar"
              style={{ width: `${sidebarWidth}px` }}
              className="relative h-full shrink-0 border-r border-[var(--border)] bg-[var(--nav-surface)]"
            >
              {sidebar}
              <div
                role="separator"
                aria-orientation="vertical"
                aria-label="Resize sidebar"
                aria-valuemin={MIN_SIDEBAR_WIDTH}
                aria-valuemax={MAX_SIDEBAR_WIDTH}
                aria-valuenow={sidebarWidth}
                tabIndex={0}
                onKeyDown={handleResizeKeyDown}
                onPointerDown={handleResizePointerDown}
                onPointerMove={handleResizePointerMove}
                onLostPointerCapture={handleResizeEnd}
                className="absolute inset-y-0 -right-1 z-10 flex w-[7px] cursor-col-resize touch-none justify-center after:w-0.5 hover:after:bg-[var(--level-info)] focus-visible:outline-none focus-visible:after:bg-[var(--declare)]"
              />
            </aside>
          )}

          <div className="flex min-w-0 flex-1 flex-col">
            <header className="flex h-12 shrink-0 items-center gap-2 border-b border-[var(--border)] bg-[var(--bg)] px-3 font-medium sm:gap-4 sm:pr-[22px] sm:pl-[15px]">
              <Button
                ref={toggleRef}
                type="button"
                variant="ghost"
                size="xs"
                aria-label={toggleLabel}
                title={toggleLabel}
                aria-expanded={desktop ? !collapsed : drawerOpen}
                onClick={() => (desktop ? setSidebarHidden(!collapsed) : setDrawerOpen(true))}
                className="w-7 shrink-0 px-0"
              >
                <PanelLeft size={17} aria-hidden="true" />
              </Button>
              <nav aria-label="Breadcrumb" className="min-w-0 flex-1">
                <ol className="m-0 flex list-none items-center gap-[7px] p-0 text-[14px]">
                  {parent ? (
                    <li className="shrink-0">
                      <Link
                        to={`${base}${parent.suffix}`}
                        className={cn('rounded-sm text-[var(--muted)] no-underline hover:text-[var(--declare)]', FOCUS)}
                      >
                        {parent.label}
                      </Link>
                    </li>
                  ) : (
                    <li className={cn('min-w-0 truncate', !traceId && 'text-[var(--muted)]')}>{product && !onHome ? product.label : tenantName}</li>
                  )}
                  {under(path, '/getting-started') && (
                    <li className="hidden shrink-0 items-center gap-[7px] text-[var(--muted)] sm:flex">
                      <ChevronRight size={16} aria-hidden="true" />
                      <Link to={base} className={cn('rounded-sm text-[var(--muted)] no-underline hover:text-[var(--declare)]', FOCUS)}>
                        Home
                      </Link>
                    </li>
                  )}
                  {section?.scope === 'Workspace' && (
                    <li className="hidden shrink-0 items-center gap-[7px] text-[var(--muted)] sm:flex">
                      <ChevronRight size={16} aria-hidden="true" />
                      Workspace
                    </li>
                  )}
                  {traceId ? (
                    <>
                      <li className="flex shrink-0 items-center gap-[7px]">
                        <ChevronRight size={16} aria-hidden="true" className="text-[var(--muted)]" />
                        <Link
                          to={`${base}/observe`}
                          search={{ tab: 'traces' } as never}
                          className={cn('rounded-sm text-[var(--text)] no-underline hover:text-[var(--declare)]', FOCUS)}
                        >
                          {crumb}
                        </Link>
                      </li>
                      <li className="flex min-w-0 items-center gap-[7px]" aria-current="page">
                        <ChevronRight size={16} aria-hidden="true" className="shrink-0 text-[var(--muted)]" />
                        <code title={traceId} className="truncate text-[13px] font-normal">
                          {traceId.slice(0, 12)}…
                        </code>
                      </li>
                    </>
                  ) : (
                    crumb &&
                    !parent && (
                      <li className="flex shrink-0 items-center gap-[7px] font-semibold" aria-current="page">
                        <ChevronRight size={16} aria-hidden="true" className="text-[var(--muted)]" />
                        {crumb}
                      </li>
                    )
                  )}
                  <li ref={topBarTitleRef} className="flex min-w-0 items-center gap-[7px] empty:hidden" />
                </ol>
              </nav>
              <div ref={topBarActionsRef} className="flex min-w-0 items-center gap-2 empty:hidden" />
              <Dropdown
                align="end"
                panelLabel="Account menu"
                triggerLabel={`Signed in as ${viewerName}`}
                triggerVariant="ghost"
                triggerClassName="px-2 text-[var(--text)]"
                trigger={
                  <>
                    <User size={16} aria-hidden="true" className="text-[var(--muted)]" />
                    <span className="hidden max-w-[140px] truncate sm:inline">{viewerName}</span>
                  </>
                }
              >
                {(close) => (
                  <>
                    {viewerDetail && (
                      <p className="m-0 mb-1 truncate border-b border-[var(--border)] px-2.5 py-2 text-[13px] font-normal text-[var(--muted)]">{viewerDetail}</p>
                    )}
                    <Link to={`${base}/settings/account`} onClick={close} className={MENU_ITEM}>
                      <User size={16} aria-hidden="true" />
                      Account
                    </Link>
                    <button type="button" onClick={() => setDark(toggleTheme())} className={MENU_ITEM}>
                      {dark ? <Sun size={16} aria-hidden="true" /> : <Moon size={16} aria-hidden="true" />}
                      {dark ? 'Switch to light mode' : 'Switch to dark mode'}
                    </button>
                    <button
                      type="button"
                      onClick={() => {
                        close();
                        onSignOut();
                      }}
                      className={MENU_ITEM}
                    >
                      <LogOut size={16} aria-hidden="true" />
                      Sign out
                    </button>
                  </>
                )}
              </Dropdown>
            </header>

            <main className="min-h-0 flex-1 overflow-x-hidden overflow-y-auto">{children}</main>
          </div>
        </div>

        <footer
          aria-label="Status bar"
          className="flex h-6 shrink-0 items-center gap-2.5 border-t border-[var(--border)] bg-[var(--nav-surface)] px-3.5 text-[12px] text-[var(--muted)]"
        >
          <span className="inline-flex items-center gap-1.5">
            <span aria-hidden="true" className="h-[7px] w-[7px] rounded-full bg-[var(--ok)]" />
            Connected
          </span>
          <span className="truncate">{tenantName}</span>
          <span aria-hidden="true">/</span>
          <span className="truncate">{tenantKey}</span>
        </footer>
      </div>
    </div>
  );
}
