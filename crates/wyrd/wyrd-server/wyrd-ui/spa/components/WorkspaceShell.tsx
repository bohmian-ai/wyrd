/**
 * Approved console shell matching `design/new_style/review.md` and `shells/index.html`:
 * - 56px full-height left product rail with all 8 canonical links
 * - 208px initially collapsible and resizable workspace sidebar (keyboard resize, search filter, empty tab-local Recent)
 * - 48px top header with user menu (theme switch, Account, Sign out)
 * - 24px bottom status bar communicating state with words and glyphs
 * - Narrow (<1280px) drawer toggled by `button[aria-label="Navigation"]`, closing on Escape
 */
import { useEffect, useRef, useState, type KeyboardEvent as ReactKeyboardEvent, type PointerEvent as ReactPointerEvent, type ReactNode } from 'react';
import { Link, useLocation } from '@tanstack/react-router';
import * as Dialog from '@radix-ui/react-dialog';
import {
  Activity,
  Boxes,
  CheckCircle2,
  Database,
  GitPullRequest,
  Home,
  LogOut,
  Menu,
  Moon,
  PanelLeftClose,
  PanelLeftOpen,
  Search,
  Settings,
  Sun,
  User,
  Waypoints,
  X,
} from 'lucide-react';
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
import { WyrdLogo, cn } from '@spa/components/ui/core';

export type RailProduct = {
  readonly id: string;
  readonly label: string;
  readonly suffix: string;
  readonly icon: typeof Home;
};

export const RAIL_PRODUCTS: readonly RailProduct[] = [
  { id: 'home', label: 'Home', suffix: '', icon: Home },
  { id: 'registry', label: 'Registry', suffix: '/cards', icon: Boxes },
  { id: 'verify', label: 'Verify', suffix: '/verify', icon: CheckCircle2 },
  { id: 'review', label: 'Review', suffix: '/pulls', icon: GitPullRequest },
  { id: 'observe', label: 'Observe', suffix: '/observe', icon: Activity },
  { id: 'gateway', label: 'Gateway', suffix: '/settings/gateway', icon: Waypoints },
  { id: 'bifrost', label: 'Bifrost', suffix: '/query', icon: Database },
  { id: 'settings', label: 'Settings', suffix: '/settings/account', icon: Settings },
];

type SidebarGroup = {
  readonly heading: string;
  readonly items: readonly { readonly label: string; readonly suffix: string }[];
};

const SIDEBAR_GROUPS: readonly SidebarGroup[] = [
  {
    heading: 'Workspace',
    items: [
      { label: 'Home', suffix: '' },
      { label: 'Account', suffix: '/settings/account' },
    ],
  },
];

function isCurrentProduct(pathname: string, base: string, product: RailProduct): boolean {
  const rel = pathname.startsWith(base) ? pathname.slice(base.length) : '';
  if (product.id === 'home') return rel === '' || rel === '/';
  if (product.id === 'gateway') return rel.startsWith('/settings/gateway');
  if (product.id === 'settings') return rel.startsWith('/settings') && !rel.startsWith('/settings/gateway');
  return rel === product.suffix || rel.startsWith(`${product.suffix}/`);
}

export function WorkspaceShell({
  tenantKey,
  tenantName,
  viewerName,
  viewerDetail,
  recent,
  onSignOut,
  children,
}: {
  tenantKey: string;
  tenantName: string;
  viewerName: string;
  viewerDetail: string | null;
  recent: readonly RecentEntry[];
  onSignOut: () => void;
  children: ReactNode;
}) {
  const { pathname } = useLocation();
  const base = `/t/${encodeURIComponent(tenantKey)}`;
  const [dark, setDark] = useState(() => isDarkTheme());
  const [sidebarWidth, setSidebarWidth] = useState(() => readSidebarWidth());
  const [collapsed, setCollapsed] = useState(() => readSidebarCollapsed());
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [menuOpen, setMenuOpen] = useState(false);
  const [filter, setFilter] = useState('');
  const menuRef = useRef<HTMLDivElement>(null);
  const navTriggerRef = useRef<HTMLButtonElement>(null);
  const dragStart = useRef<{ x: number; width: number } | null>(null);

  // Close the narrow drawer automatically when crossing to desktop width so an
  // invisible active Radix modal can never trap keyboard focus on desktop.
  useEffect(() => {
    if (typeof window === 'undefined' || typeof window.matchMedia !== 'function') return;
    const query = window.matchMedia('(min-width: 1280px)');
    const onChange = (event: MediaQueryListEvent) => {
      if (event.matches) setDrawerOpen(false);
    };
    if (query.matches && drawerOpen) setDrawerOpen(false);
    query.addEventListener('change', onChange);
    return () => query.removeEventListener('change', onChange);
  }, [drawerOpen]);

  useEffect(() => {
    function onKeyDown(event: KeyboardEvent) {
      if (event.key === 'Escape' && menuOpen) {
        setMenuOpen(false);
      }
    }
    window.addEventListener('keydown', onKeyDown);
    return () => window.removeEventListener('keydown', onKeyDown);
  }, [menuOpen]);

  useEffect(() => {
    if (!menuOpen) return;
    function onPointerDown(event: MouseEvent) {
      if (menuRef.current && !menuRef.current.contains(event.target as Node)) {
        setMenuOpen(false);
      }
    }
    document.addEventListener('mousedown', onPointerDown);
    return () => document.removeEventListener('mousedown', onPointerDown);
  }, [menuOpen]);

  function handleToggleTheme() {
    setDark(toggleTheme());
  }

  function handleToggleCollapse() {
    setCollapsed((prev) => {
      const next = !prev;
      writeSidebarCollapsed(next);
      return next;
    });
  }

  function handleResizeKeyDown(event: ReactKeyboardEvent<HTMLDivElement>) {
    if (event.key === 'ArrowLeft') {
      event.preventDefault();
      const next = Math.max(MIN_SIDEBAR_WIDTH, sidebarWidth - 16);
      setSidebarWidth(next);
      writeSidebarWidth(next);
    } else if (event.key === 'ArrowRight') {
      event.preventDefault();
      const next = Math.min(MAX_SIDEBAR_WIDTH, sidebarWidth + 16);
      setSidebarWidth(next);
      writeSidebarWidth(next);
    }
  }

  function handleResizePointerDown(event: ReactPointerEvent<HTMLDivElement>) {
    event.currentTarget.setPointerCapture(event.pointerId);
    dragStart.current = { x: event.clientX, width: sidebarWidth };
  }

  function handleResizePointerMove(event: ReactPointerEvent<HTMLDivElement>) {
    if (!dragStart.current) return;
    const delta = event.clientX - dragStart.current.x;
    const next = Math.max(MIN_SIDEBAR_WIDTH, Math.min(MAX_SIDEBAR_WIDTH, dragStart.current.width + delta));
    setSidebarWidth(next);
  }

  function handleResizePointerUp(event: ReactPointerEvent<HTMLDivElement>) {
    if (!dragStart.current) return;
    event.currentTarget.releasePointerCapture(event.pointerId);
    dragStart.current = null;
    writeSidebarWidth(sidebarWidth);
  }

  const normalizedFilter = filter.trim().toLowerCase();
  const visibleGroups = SIDEBAR_GROUPS.map((group) => ({
    ...group,
    items: group.items.filter((item) => !normalizedFilter || item.label.toLowerCase().includes(normalizedFilter)),
  })).filter((group) => group.items.length > 0);
  const visibleRecent = recent.filter((entry) => !normalizedFilter || entry.label.toLowerCase().includes(normalizedFilter));

  const railNav = (onNavigate?: () => void) => (
    <nav aria-label="Primary" className="flex flex-1 flex-col items-center gap-1 py-2">
      {RAIL_PRODUCTS.map((product) => {
        const Icon = product.icon;
        const active = isCurrentProduct(pathname, base, product);
        return (
          <Link
            key={product.id}
            to={`${base}${product.suffix}`}
            onClick={onNavigate}
            aria-label={product.label}
            aria-current={active ? 'page' : undefined}
            title={product.label}
            className={cn(
              'relative flex h-9 w-9 items-center justify-center rounded-[2px] no-underline transition-colors',
              'focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--declare)]',
              active
                ? 'bg-[var(--declare-soft)] text-[var(--declare)]'
                : 'text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--text)]',
            )}
          >
            {active && <span aria-hidden="true" className="absolute left-0 top-1.5 bottom-1.5 w-[2px] bg-[var(--declare-fill)]" />}
            <Icon size={17} aria-hidden="true" />
            <span className="sr-only">{product.label}</span>
          </Link>
        );
      })}
    </nav>
  );

  const sidebarContent = (onNavigate?: () => void) => (
    <div className="flex h-full min-h-0 flex-col bg-[var(--nav-surface)]">
      <div className="flex h-12 shrink-0 items-center justify-between gap-2 border-b border-[var(--border-soft)] px-3">
        <span className="flex min-w-0 items-center gap-2">
          <span className="truncate text-[13.5px] font-semibold text-[var(--text)]" title={tenantKey}>
            {tenantName}
          </span>
        </span>
        <button
          type="button"
          onClick={onNavigate ? onNavigate : handleToggleCollapse}
          aria-label={onNavigate ? 'Close navigation' : 'Collapse sidebar'}
          className="inline-flex h-6 w-6 shrink-0 cursor-pointer items-center justify-center rounded-[2px] border-0 bg-transparent text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--text)] focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--declare)]"
        >
          {onNavigate ? <X size={14} aria-hidden="true" /> : <PanelLeftClose size={14} aria-hidden="true" />}
        </button>
      </div>

      <div className="border-b border-[var(--border-soft)] p-2">
        <label className="relative flex items-center">
          <span className="sr-only">Filter navigation</span>
          <Search size={13} aria-hidden="true" className="pointer-events-none absolute left-2 text-[var(--muted)]" />
          <input
            type="search"
            value={filter}
            onChange={(event) => setFilter(event.currentTarget.value)}
            placeholder="Filter…"
            className="h-7 w-full rounded-[2px] border border-[var(--border)] bg-[var(--surface)] pl-7 pr-2 text-[12px] text-[var(--text)] placeholder:text-[var(--muted)] focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--declare)]"
          />
        </label>
      </div>

      <div className="flex-1 overflow-y-auto px-2 py-2.5">
        {visibleGroups.map((group) => (
          <div key={group.heading} className="mb-4">
            <h2 className="m-0 mb-1 px-2 text-[11px] font-medium uppercase tracking-[0.06em] text-[var(--muted)]">{group.heading}</h2>
            <ul className="m-0 grid list-none gap-0.5 p-0">
              {group.items.map((item) => {
                const to = `${base}${item.suffix}`;
                const active = pathname === to || (item.suffix !== '' && pathname.startsWith(`${to}/`));
                return (
                  <li key={item.label}>
                    <Link
                      to={to}
                      onClick={onNavigate}
                      aria-current={active ? 'page' : undefined}
                      className={cn(
                        'block rounded-[2px] px-2 py-1.5 text-[13px] no-underline transition-colors',
                        'focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--declare)]',
                        active
                          ? 'bg-[var(--declare-soft)] font-medium text-[var(--declare)]'
                          : 'text-[var(--text)] hover:bg-[var(--surface-hover)]',
                      )}
                    >
                      {item.label}
                    </Link>
                  </li>
                );
              })}
            </ul>
          </div>
        ))}

        <div data-testid="sidebar-recent">
          <h2 className="m-0 mb-1 px-2 text-[11px] font-medium uppercase tracking-[0.06em] text-[var(--muted)]">Recent</h2>
          {visibleRecent.length === 0 ? (
            <p className="m-0 px-2 py-1 text-[12px] text-[var(--muted)]">No recent items</p>
          ) : (
            <ul className="m-0 grid list-none gap-0.5 p-0">
              {visibleRecent.map((entry) => (
                <li key={entry.key}>
                  <Link
                    to={entry.href}
                    onClick={onNavigate}
                    className="block truncate rounded-[2px] px-2 py-1 text-[12.5px] text-[var(--text)] no-underline hover:bg-[var(--surface-hover)]"
                  >
                    {entry.label}
                  </Link>
                </li>
              ))}
            </ul>
          )}
        </div>
      </div>
    </div>
  );

  return (
    <div className="flex h-screen w-full overflow-hidden bg-[var(--bg)] text-[var(--text)]">
      {/* Desktop full-height 56px product rail */}
      <aside
        aria-label="Product rail"
        className="hidden xl:flex h-full w-[56px] shrink-0 flex-col items-center border-r border-[var(--border-soft)] bg-[var(--nav-surface)]"
      >
        <div className="flex h-12 w-full shrink-0 items-center justify-center border-b border-[var(--border-soft)]">
          <Link to={base} aria-label="Wyrd home" className="inline-flex items-center justify-center">
            <WyrdLogo size={22} />
          </Link>
        </div>
        {railNav()}
      </aside>

      {/* Desktop collapsible and resizable sidebar (initially 208px) */}
      {!collapsed && (
        <aside
          aria-label="Workspace sidebar"
          style={{ width: `${sidebarWidth}px` }}
          className="hidden xl:flex relative h-full shrink-0 flex-col border-r border-[var(--border-soft)] bg-[var(--nav-surface)]"
        >
          {sidebarContent()}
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
            onPointerUp={handleResizePointerUp}
            className="absolute right-0 top-0 bottom-0 w-1 cursor-col-resize hover:bg-[var(--declare)]/40 focus-visible:bg-[var(--declare)] focus-visible:outline-none"
          />
        </aside>
      )}

      {/* Narrow (<1280px) accessible Radix modal drawer: traps Tab, closes on Escape, restores focus to trigger */}
      <Dialog.Root open={drawerOpen} onOpenChange={setDrawerOpen}>
        <Dialog.Portal>
          <Dialog.Overlay className="fixed inset-0 z-40 bg-black/45 xl:hidden" />
          <Dialog.Content
            aria-describedby={undefined}
            onCloseAutoFocus={(event) => {
              event.preventDefault();
              requestAnimationFrame(() => {
                navTriggerRef.current?.focus();
              });
            }}
            className="fixed inset-y-0 left-0 z-50 flex h-full w-[264px] max-w-[90vw] border-r border-[var(--border)] bg-[var(--nav-surface)] focus:outline-none xl:hidden"
          >
            <Dialog.Title className="sr-only">Navigation</Dialog.Title>
            <div className="flex h-full w-[56px] shrink-0 flex-col items-center border-r border-[var(--border-soft)] bg-[var(--nav-surface)]">
              <div className="flex h-12 w-full shrink-0 items-center justify-center border-b border-[var(--border-soft)]">
                <WyrdLogo size={22} />
              </div>
              {railNav(() => setDrawerOpen(false))}
            </div>
            <div className="min-w-0 flex-1">{sidebarContent(() => setDrawerOpen(false))}</div>
          </Dialog.Content>
        </Dialog.Portal>
      </Dialog.Root>

      {/* Main column: 48px header, scrollable work area, 24px status bar */}
      <div className="flex min-w-0 flex-1 flex-col overflow-hidden">
        <header className="flex h-12 shrink-0 items-center justify-between gap-2 border-b border-[var(--border-soft)] bg-[var(--bg)] px-3">
          <div className="flex min-w-0 items-center gap-2">
            <button
              ref={navTriggerRef}
              type="button"
              aria-label="Navigation"
              aria-expanded={drawerOpen}
              onClick={() => setDrawerOpen((prev) => !prev)}
              className="inline-flex xl:hidden h-8 w-8 shrink-0 cursor-pointer items-center justify-center rounded-[2px] border border-[var(--border)] bg-[var(--surface)] text-[var(--text)] hover:bg-[var(--surface-hover)] focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--declare)]"
            >
              <Menu size={16} aria-hidden="true" />
            </button>
            {collapsed && (
              <button
                type="button"
                aria-label="Expand sidebar"
                onClick={handleToggleCollapse}
                className="hidden xl:inline-flex h-7 w-7 shrink-0 cursor-pointer items-center justify-center rounded-[2px] border-0 bg-transparent text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--text)] focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--declare)]"
              >
                <PanelLeftOpen size={15} aria-hidden="true" />
              </button>
            )}
            <span className="font-[family-name:var(--font-wordmark)] text-[16px] leading-none text-[var(--text)] xl:hidden" aria-hidden="true">
              Wyrd
            </span>
            <span className="truncate text-[13px] font-medium text-[var(--muted)]" title={tenantKey}>
              {tenantName}
            </span>
          </div>

          <div ref={menuRef} className="relative shrink-0">
            <button
              type="button"
              aria-label={`Signed in as ${viewerName}`}
              aria-expanded={menuOpen}
              onClick={() => setMenuOpen((prev) => !prev)}
              className="inline-flex h-8 cursor-pointer items-center gap-2 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] px-2.5 text-[12.5px] font-medium text-[var(--text)] hover:bg-[var(--surface-hover)] focus-visible:outline-2 focus-visible:outline-offset-1 focus-visible:outline-[var(--declare)]"
            >
              <User size={14} aria-hidden="true" className="text-[var(--muted)]" />
              <span className="max-w-[140px] truncate">{viewerName}</span>
            </button>
            {menuOpen && (
              <div
                role="dialog"
                aria-label="Account menu"
                className="absolute right-0 top-10 z-50 grid w-[220px] gap-0.5 rounded-[2px] border border-[var(--border)] bg-[var(--surface)] p-1 text-[13px]"
              >
                {viewerDetail && (
                  <p className="m-0 truncate border-b border-[var(--border-soft)] px-2.5 py-1.5 text-[11.5px] text-[var(--muted)]">{viewerDetail}</p>
                )}
                <Link
                  to={`${base}/settings/account`}
                  onClick={() => setMenuOpen(false)}
                  className="flex items-center gap-2 rounded-[2px] px-2.5 py-1.5 text-[var(--text)] no-underline hover:bg-[var(--surface-hover)]"
                >
                  <User size={14} aria-hidden="true" />
                  Account
                </Link>
                <button
                  type="button"
                  onClick={handleToggleTheme}
                  className="flex w-full cursor-pointer items-center gap-2 rounded-[2px] border-0 bg-transparent px-2.5 py-1.5 text-left text-[13px] text-[var(--text)] hover:bg-[var(--surface-hover)]"
                >
                  {dark ? <Sun size={14} aria-hidden="true" /> : <Moon size={14} aria-hidden="true" />}
                  {dark ? 'Switch to light mode' : 'Switch to dark mode'}
                </button>
                <button
                  type="button"
                  onClick={() => {
                    setMenuOpen(false);
                    onSignOut();
                  }}
                  className="flex w-full cursor-pointer items-center gap-2 rounded-[2px] border-0 bg-transparent px-2.5 py-1.5 text-left text-[13px] text-[var(--text)] hover:bg-[var(--surface-hover)]"
                >
                  <LogOut size={14} aria-hidden="true" />
                  Sign out
                </button>
              </div>
            )}
          </div>
        </header>

        <main className="min-h-0 flex-1 overflow-y-auto overflow-x-hidden">{children}</main>

        <footer
          aria-label="Status bar"
          className="flex h-6 shrink-0 items-center justify-between gap-3 border-t border-[var(--border-soft)] bg-[var(--nav-surface)] px-3 text-[11.5px] text-[var(--muted)]"
        >
          <span className="inline-flex min-w-0 items-center gap-1.5 truncate">
            <span aria-hidden="true" className="text-[var(--ok-text)]">
              ●
            </span>
            <span>Connected · {tenantKey}</span>
          </span>
          <span className="hidden sm:inline font-mono text-[11px]">{dark ? 'dark' : 'light'}</span>
        </footer>
      </div>
    </div>
  );
}
