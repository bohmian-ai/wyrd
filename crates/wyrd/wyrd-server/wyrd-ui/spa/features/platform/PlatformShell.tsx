/** The platform console's frame: grouped navigation, the signed-in administrator, breadcrumb and status line. */
import { createContext, use, useMemo, useRef, useState, useSyncExternalStore, type ReactNode } from 'react';
import { createPortal } from 'react-dom';
import { Link, useLocation } from '@tanstack/react-router';
import * as Dialog from '@radix-ui/react-dialog';
import {
  Activity,
  AtSign,
  Building2,
  ChevronRight,
  Fingerprint,
  LayoutGrid,
  LogOut,
  Moon,
  PanelLeft,
  ShieldCheck,
  Sun,
  type LucideIcon,
} from 'lucide-react';
import type { UseQueryResult } from '@tanstack/react-query';
import type { PlatformBrowserSessionView } from '@spa/generated/contracts';
import { Button, FOCUS, ProblemNotice, WyrdLogo, cn } from '@spa/components/ui/core';
import { readDesktop, subscribeDesktop } from '@spa/components/WorkspaceShell';
import { initials } from '@spa/lib/format';
import { PLATFORM_HOME, PLATFORM_PERFORMANCE } from '@spa/lib/platform';
import { shownProblem } from '@spa/lib/problems';
import { isDarkTheme, toggleTheme } from '@spa/lib/theme';

type Page = { readonly path: string; readonly label: string; readonly icon: LucideIcon };

const GROUPS: readonly { readonly label?: string; readonly pages: readonly Page[] }[] = [
  { pages: [{ path: PLATFORM_HOME, label: 'Overview', icon: LayoutGrid }] },
  {
    label: 'Administration',
    pages: [
      { path: `${PLATFORM_HOME}/tenants`, label: 'Workspaces', icon: Building2 },
      { path: `${PLATFORM_HOME}/admins`, label: 'Admins', icon: ShieldCheck },
    ],
  },
  {
    label: 'Configuration',
    pages: [
      { path: `${PLATFORM_HOME}/providers`, label: 'Sign-in providers', icon: Fingerprint },
      { path: `${PLATFORM_HOME}/mail`, label: 'Mail', icon: AtSign },
    ],
  },
  { label: 'Operations', pages: [{ path: PLATFORM_PERFORMANCE, label: 'Performance', icon: Activity }] },
];

type Viewer = { readonly session: PlatformBrowserSessionView; readonly signOut: () => void };
const ViewerContext = createContext<Viewer | null>(null);

/** The signed-in administrator and how they sign out. */
export function useViewer(): Viewer {
  const viewer = use(ViewerContext);
  if (!viewer) throw new Error('useViewer needs the platform console around it');
  return viewer;
}

/** Places in the frame a page can fill: after the breadcrumb, or at the right of the status line. */
type Slot = 'header' | 'footer';
const SlotsContext = createContext<Readonly<Record<Slot, HTMLElement | null>>>({ header: null, footer: null });

/** Show `children` in the frame's header or status line while the page is mounted. */
export function ShellSlot({ at, children }: { at: Slot; children: ReactNode }) {
  const slot = use(SlotsContext)[at];
  return slot && createPortal(children, slot);
}

export function PlatformShell({
  session,
  onSignOut,
  children,
}: {
  session: PlatformBrowserSessionView;
  onSignOut: () => void;
  children: ReactNode;
}) {
  const { pathname } = useLocation();
  const desktop = useSyncExternalStore(subscribeDesktop, readDesktop, () => true);
  const [collapsed, setCollapsed] = useState(false);
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [dark, setDark] = useState(isDarkTheme);
  const toggleRef = useRef<HTMLButtonElement>(null);
  const [header, setHeader] = useState<HTMLElement | null>(null);
  const [footer, setFooter] = useState<HTMLElement | null>(null);
  const slots = useMemo(() => ({ header, footer }), [header, footer]);
  const here = pathname.replace(/\/+$/, '');
  const current = GROUPS.flatMap((group) => group.pages).find((page) => page.path === here);

  // An open drawer must not survive the desktop breakpoint, where it would trap focus unseen.
  if (desktop && drawerOpen) setDrawerOpen(false);

  const sidebar = (
    <div className="flex h-full w-[224px] flex-col bg-[var(--nav-surface)]">
      <div className="flex h-[61px] shrink-0 items-center gap-1.5 px-[15px]">
        <span className="flex h-7 w-7 items-center justify-center rounded-md bg-[var(--rail)]">
          <WyrdLogo size={19} rail />
        </span>
        <span className="font-[family-name:var(--font-wordmark)] text-[19px] leading-none tracking-[-0.04em] text-[var(--declare)]" aria-hidden="true">
          Wyrd
        </span>
        <span className="border-l border-[var(--border)] py-0.5 pl-2 text-[12px] font-semibold whitespace-nowrap">Platform admin</span>
      </div>
      <nav aria-label="Platform" className="min-h-0 flex-1 overflow-y-auto px-[9px] pt-2.5">
        {GROUPS.map((group) => (
          <div key={group.label ?? 'home'} className="mb-4">
            {group.label && <h2 className="m-0 mb-1 px-3 text-[13px] font-semibold text-[var(--muted)]">{group.label}</h2>}
            <ul className="m-0 grid list-none gap-0.5 p-0">
              {group.pages.map(({ path, label, icon: Icon }) => {
                // A page opened from another keeps that one marked; every page is under the home page.
                const active = path === here || (path !== PLATFORM_HOME && here.startsWith(`${path}/`));
                return (
                  <li key={path}>
                    <Link
                      to={path}
                      activeOptions={{ exact: true }}
                      aria-current={path === here ? 'page' : active ? 'true' : undefined}
                      onClick={() => setDrawerOpen(false)}
                      className={cn(
                        'flex h-[37px] items-center gap-2.5 rounded-md px-3 text-[14px] font-medium text-[var(--text)] no-underline hover:bg-[var(--declare-soft)] hover:text-[var(--declare)]',
                        FOCUS,
                        active && 'bg-[var(--declare-soft)] font-semibold text-[var(--declare)]',
                      )}
                    >
                      <Icon size={16} aria-hidden="true" className="shrink-0" />
                      {label}
                    </Link>
                  </li>
                );
              })}
            </ul>
          </div>
        ))}
      </nav>
      <div className="flex shrink-0 items-center gap-2 border-t border-[var(--border)] px-2.5 py-3">
        <span
          aria-hidden="true"
          className="flex h-8 w-8 shrink-0 items-center justify-center rounded-full bg-[var(--declare-soft)] text-[12px] font-semibold text-[var(--declare)]"
        >
          {initials(session.name)}
        </span>
        <p className="m-0 min-w-0 flex-1 text-[13px] font-semibold">
          <span className="block truncate" title={session.name}>
            {session.name}
          </span>
          <span className="block text-[12px] font-normal text-[var(--muted)]">Platform admin</span>
        </p>
        <Button
          type="button"
          variant="ghost"
          size="xs"
          className="w-7 px-0"
          aria-label={dark ? 'Switch to light mode' : 'Switch to dark mode'}
          onClick={() => setDark(toggleTheme())}
        >
          {dark ? <Sun size={16} aria-hidden="true" /> : <Moon size={16} aria-hidden="true" />}
        </Button>
        <Button type="button" variant="ghost" size="xs" className="w-7 px-0" aria-label="Sign out" onClick={onSignOut}>
          <LogOut size={16} aria-hidden="true" />
        </Button>
      </div>
    </div>
  );

  return (
    <div className="flex h-dvh w-full overflow-hidden bg-[var(--bg)] text-[var(--text)]">
      {desktop && !collapsed && (
        <aside aria-label="Platform sidebar" className="h-full shrink-0 border-r border-[var(--border)]">
          {sidebar}
        </aside>
      )}
      <Dialog.Root open={drawerOpen} onOpenChange={setDrawerOpen}>
        <Dialog.Portal>
          <Dialog.Overlay className="fixed inset-0 z-40 bg-[var(--evidence-ink)]/30" />
          <Dialog.Content
            aria-describedby={undefined}
            onCloseAutoFocus={(event) => {
              event.preventDefault();
              toggleRef.current?.focus();
            }}
            className="fixed inset-y-0 left-0 z-50 border-r border-[var(--border)] shadow-[var(--overlay-shadow)] focus:outline-none"
          >
            <Dialog.Title className="sr-only">Navigation</Dialog.Title>
            {sidebar}
          </Dialog.Content>
        </Dialog.Portal>
      </Dialog.Root>
      <div className="flex min-w-0 flex-1 flex-col">
        <header className="flex h-12 shrink-0 items-center gap-3 border-b border-[var(--border)] px-4 sm:px-[22px]">
          <Button
            ref={toggleRef}
            type="button"
            variant="ghost"
            size="xs"
            className="w-7 px-0"
            aria-label={!desktop ? 'Navigation' : collapsed ? 'Expand sidebar' : 'Collapse sidebar'}
            aria-expanded={desktop ? !collapsed : drawerOpen}
            onClick={() => (desktop ? setCollapsed(!collapsed) : setDrawerOpen(true))}
          >
            <PanelLeft size={17} aria-hidden="true" />
          </Button>
          {current && (
            <nav aria-label="Breadcrumb">
              <ol className="m-0 flex list-none items-center gap-2 p-0 text-[14px]">
                <li className="text-[var(--muted)]">Platform admin</li>
                <li aria-current="page" className="flex items-center gap-2 font-semibold">
                  <ChevronRight size={14} aria-hidden="true" className="text-[var(--muted)]" />
                  {current.label}
                </li>
              </ol>
            </nav>
          )}
          <div ref={setHeader} className="flex min-w-0 flex-1 items-center justify-end gap-4" />
        </header>
        <main className="min-h-0 flex-1 overflow-x-hidden overflow-y-auto">
          <SlotsContext value={slots}>
            <ViewerContext value={{ session, signOut: onSignOut }}>{children}</ViewerContext>
          </SlotsContext>
        </main>
        <footer
          aria-label="Status bar"
          className="flex h-6 shrink-0 items-center gap-1.5 border-t border-[var(--border)] px-[18px] text-[12px] text-[var(--muted)]"
        >
          <ShieldCheck size={14} aria-hidden="true" />
          Platform admin
          <span ref={setFooter} className="ml-auto truncate" />
        </footer>
      </div>
    </div>
  );
}

/** A page's heading, description and primary action over its content, at the console's content width. */
export function PlatformPage({
  title,
  description,
  action,
  children,
}: {
  title: string;
  description: string;
  action?: ReactNode;
  children: ReactNode;
}) {
  return (
    <div className="mx-auto w-full max-w-[1240px] px-4 py-7 sm:px-8">
      <header className="mb-6 flex flex-wrap items-start justify-between gap-3">
        <div className="min-w-0">
          <h1 className="m-0 text-[24px] font-semibold tracking-[-0.035em]">{title}</h1>
          <p className="m-0 mt-1.5 text-[14px] text-[var(--muted)]">{description}</p>
        </div>
        {action}
      </header>
      {children}
    </div>
  );
}

/** What a read needs to say that it failed and to be tried again. */
export type Read = Pick<UseQueryResult, 'error' | 'isFetching'> & { readonly refetch: () => unknown };

/** Why a read failed once its automatic retries ran out, with the administrator's own retry. */
export function ReadProblem({ read }: { read: Read }) {
  if (!read.error) return null;
  return (
    <div className="mb-5 grid justify-items-start gap-3">
      <ProblemNotice problem={shownProblem(read.error)} />
      <Button type="button" disabled={read.isFetching} onClick={() => void read.refetch()}>
        Retry
      </Button>
    </div>
  );
}

/** One titled card of a platform page. */
export function Card({ title, aside, children, className }: { title: string; aside?: ReactNode; children: ReactNode; className?: string }) {
  return (
    <section className={cn('self-start overflow-hidden rounded-[10px] border border-[var(--border)]', className)}>
      <header className="flex min-h-14 items-center justify-between gap-3 border-b border-[var(--border)] px-5 py-2.5">
        <h2 className="m-0 text-[16px] font-semibold tracking-[-0.02em]">{title}</h2>
        {aside}
      </header>
      {children}
    </section>
  );
}

/** One label and value of a [`Card`]. */
export function Line({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="flex min-h-12 items-center justify-between gap-4 border-b border-[var(--border)] px-5 py-2 text-[14px] last:border-b-0">
      <dt className="shrink-0 text-[13px] text-[var(--muted)]">{label}</dt>
      <dd className="m-0 min-w-0 text-right [overflow-wrap:anywhere]">{children}</dd>
    </div>
  );
}
