/**
 * Tenant Settings: the breadcrumb, the section list and one work region. A
 * section without a route yet is listed, visibly unavailable, and is no link.
 */
import type { ReactNode } from 'react';
import { NavLink, useLocation } from 'react-router';
import { Building2, CircleUser, Clock, Cpu, Gauge, KeyRound, LogIn, Plug, ShieldCheck, Users, type LucideIcon } from 'lucide-react';
import { Crumbs } from '~/components/Crumbs';
import { Badge, cn } from '~/components/ui/primitives';

/** The section counts: `null` when the session may not read them, `unavailable` when the read failed. */
export type SectionCounts = { people: number; services: number; roles: number } | 'unavailable' | null;

type Item = { label: string; icon: LucideIcon; to?: string; count?: keyof Exclude<SectionCounts, 'unavailable' | null> };

const GROUPS: readonly (readonly [title: string, items: readonly Item[]])[] = [
  ['You', [{ label: 'Account', icon: CircleUser, to: 'account' }]],
  [
    'Access',
    [
      { label: 'People', icon: Users, to: 'people', count: 'people' },
      { label: 'Service accounts', icon: Building2, to: 'service-accounts', count: 'services' },
      { label: 'Roles', icon: ShieldCheck, to: 'roles', count: 'roles' },
    ],
  ],
  [
    'Security',
    [
      { label: 'Sign-in', icon: LogIn, to: 'sign-in' },
      { label: 'Secrets', icon: KeyRound },
    ],
  ],
  [
    'Workspace',
    [
      { label: 'Integrations', icon: Plug, to: 'integrations' },
      { label: 'LLM Gateway', icon: Cpu },
      { label: 'Usage', icon: Gauge },
      { label: 'Data expiration', icon: Clock },
    ],
  ],
];

const ITEM = 'flex h-8 items-center gap-2.5 rounded-[2px] px-2.5 text-[13px] no-underline';

export function SettingsLayout({ tenantKey, counts, children }: { tenantKey: string; counts: SectionCounts; children: ReactNode }) {
  const { pathname } = useLocation();
  const base = `/t/${encodeURIComponent(tenantKey)}/settings`;
  const current = GROUPS.flatMap(([, items]) => items).find((item) => item.to && pathname.startsWith(`${base}/${item.to}`));
  return (
    <>
      <Crumbs items={[{ label: tenantKey }, { label: 'Settings', href: base }, ...(current ? [{ label: current.label }] : [])]} />
      <div className="flex items-start max-md:flex-col">
        <nav aria-label="Settings" className="flex w-[228px] shrink-0 flex-col gap-4 px-3 py-5 md:sticky md:top-0 max-md:w-full">
          {GROUPS.map(([title, items]) => (
            <div key={title} className="flex flex-col gap-0.5">
              <h2 className="m-0 px-2.5 pb-1 font-mono text-[11px] font-normal uppercase tracking-[0.06em] text-[var(--muted)]">{title}</h2>
              {items.map(({ label, icon: Icon, to, count }) => {
                const total = !count || counts === null ? null : counts === 'unavailable' ? '–' : counts[count];
                return to ? (
                  <NavLink
                    key={label}
                    to={`${base}/${to}`}
                    className={({ isActive }) =>
                      cn(
                        ITEM,
                        'focus-visible:outline-2 focus-visible:-outline-offset-2 focus-visible:outline-[var(--declare)]',
                        isActive ? 'bg-[var(--declare-soft)] font-semibold text-[var(--text)]' : 'text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--text)]'
                      )
                    }
                  >
                    <Icon className="h-4 w-4 shrink-0" aria-hidden="true" />
                    <span className="truncate">{label}</span>
                    {total !== null && (
                      <span className="ml-auto font-mono text-[11.5px] font-normal tabular-nums text-[var(--muted)]" title={total === '–' ? 'Count unavailable' : undefined} aria-label={total === '–' ? 'count unavailable' : undefined}>
                        {total}
                      </span>
                    )}
                  </NavLink>
                ) : (
                  <span key={label} aria-disabled="true" title={`${label} is not available in this UI yet`} className={cn(ITEM, 'cursor-not-allowed text-[var(--muted)]')}>
                    <Icon className="h-4 w-4 shrink-0 opacity-50" aria-hidden="true" />
                    <span className="truncate opacity-50">{label}</span>
                    <Badge className="ml-auto">Soon</Badge>
                  </span>
                );
              })}
            </div>
          ))}
        </nav>
        <div className="min-h-[calc(100vh-42px)] min-w-0 flex-1 self-stretch border-l border-[var(--border)] max-md:border-l-0 max-md:border-t">{children}</div>
      </div>
    </>
  );
}
