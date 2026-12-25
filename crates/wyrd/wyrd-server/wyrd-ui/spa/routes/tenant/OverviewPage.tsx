/**
 * Settings › Overview (`/t/$tenantKey/settings`), matching
 * `design/new_style/workspace-overview/review.md` layout C.
 *
 * Read-only. Ten independent reads start together, so one that is refused or
 * fails leaves every other answer on screen. Each figure links to the page that
 * owns it. Only what the server returned can need attention: a read that did
 * not answer is shown as unavailable, never as healthy and never as an issue.
 */
import { useState, type ReactNode } from 'react';
import { Link } from '@tanstack/react-router';
import { useInfiniteQuery, useQuery } from '@tanstack/react-query';
import {
  Activity,
  ArrowRight,
  ChevronRight,
  CircleAlert,
  Clock,
  Lock,
  Plug,
  Server,
  ShieldCheck,
  TriangleAlert,
  Users,
  Wallet,
  Waypoints,
  type LucideIcon,
} from 'lucide-react';
import { ROWS } from '@spa/components/settings/controls';
import { Button, CONTROL, FOCUS, Section, cn } from '@spa/components/ui/core';
import { budgetQuota, deploymentStatus, isExhausted, targetLabel } from '@spa/features/gateway/policy';
import { GITHUB_STATES } from '@spa/features/repositories/readiness';
import type { GatewayPolicySubject, PrincipalStatusCounts } from '@spa/generated/contracts';
import { inForce } from '@spa/lib/expiration';
import { fmtBytes, fmtInstant, fmtMoney, fmtNumber } from '@spa/lib/format';
import { GATEWAY_WINDOWS, gatewayWindowRange } from '@spa/lib/investigation';
import { shownProblem } from '@spa/lib/problems';
import { currentData } from '@spa/lib/query';
import {
  accessCountsQueryOptions,
  gatewayControlsViewQueryOptions,
  gatewayDeploymentsViewQueryOptions,
  gatewayUsageSummaryQueryOptions,
  githubConnectionQueryOptions,
  humanConnectionsQueryOptions,
  invitationsQueryOptions,
  loginPolicyQueryOptions,
  tableExpirationsQueryOptions,
  usageSummaryQueryOptions,
} from '@spa/lib/queries';
import { SOURCES } from '@spa/lib/usage';
import { useTenantSession } from './TenantLayout';

/** Overview reads the first page only, even when the owning page has already loaded more. */
const FIRST_PAGE_ONLY = { getNextPageParam: () => undefined };

type Search = Readonly<Record<string, string>>;
type Read<T> = {
  readonly data: T | undefined;
  readonly error: unknown;
  readonly isError: boolean;
  readonly isFetching: boolean;
  readonly refetch: () => unknown;
};
type Issue = { readonly key: string; readonly icon: LucideIcon; readonly title: string; readonly detail: string; readonly to: string; readonly search: Search };

const accounts = ({ active, suspended }: PrincipalStatusCounts) =>
  `${fmtNumber(active)} active${suspended ? ` · ${fmtNumber(suspended)} suspended` : ''}`;

/** Whom a budget covers; a person or Service account is named on Controls, which reads their names. */
function budgetOwner(subject: GatewayPolicySubject): string {
  if (subject === 'tenant') return 'Workspace';
  return 'role' in subject ? `Role ${subject.role.role_name}` : 'Account';
}

export default function OverviewPage() {
  const { tenant, tenant_name: workspace, principal_id: viewer } = useTenantSession();
  // Fixed while the page is open, so the figures and the links beside them cover the same calls.
  const [week] = useState(() => gatewayWindowRange(GATEWAY_WINDOWS[1]));

  const counts = useQuery(accessCountsQueryOptions(tenant, viewer));
  const invitations = useQuery(invitationsQueryOptions(tenant, viewer));
  const connections = useQuery(humanConnectionsQueryOptions(tenant, viewer));
  const policy = useQuery(loginPolicyQueryOptions(tenant, viewer));
  const deployments = useInfiniteQuery({ ...gatewayDeploymentsViewQueryOptions(tenant, viewer), ...FIRST_PAGE_ONLY });
  const controls = useInfiniteQuery({ ...gatewayControlsViewQueryOptions(tenant, viewer), ...FIRST_PAGE_ONLY });
  const expiration = useQuery(tableExpirationsQueryOptions(tenant, viewer, null));
  const github = useQuery(githubConnectionQueryOptions(tenant, viewer));
  const calls = useQuery({
    ...gatewayUsageSummaryQueryOptions(tenant, viewer, { ...week, section: 'totals' }),
    select: (data) => {
      if (data.section !== 'totals') throw new Error(`Asked for Gateway totals, answered ${data.section}`);
      return data;
    },
  });
  const usage = useQuery(usageSummaryQueryOptions(tenant, viewer));

  const settings = `/t/${tenant}/settings`;
  const gateway = `${settings}/gateway`;

  const access = currentData(counts);
  const undelivered = currentData(invitations)?.invitations.filter(({ delivery }) => delivery === 'failed').length ?? 0;
  const policies = currentData(controls)?.pages[0];
  const issues: Issue[] = [
    ...(undelivered > 0
      ? [
          {
            key: 'invitations',
            icon: Users,
            title: undelivered === 1 ? '1 invitation was not delivered' : `${fmtNumber(undelivered)} invitations were not delivered`,
            detail: 'People',
            to: `${settings}/people`,
            search: { tab: 'invitations' },
          },
        ]
      : []),
    ...(policies?.budgets ?? []).flatMap((budget, index): Issue[] => {
      if (!isExhausted(budget, budgetQuota(policies?.quotas ?? [], budget))) return [];
      const period = budget.period === 'calendar_day_utc' ? 'daily' : 'monthly';
      return [
        {
          key: `budget-${index}`,
          icon: Wallet,
          title: `${budgetOwner(budget.subject)} ${period} budget is exhausted`,
          detail: `${targetLabel(budget.target)} · ${budget.on_exhaustion === 'reject' ? 'Refusing calls' : 'Still allowing calls'}`,
          to: gateway,
          search: { tab: 'controls', section: 'budgets' },
        },
      ];
    }),
    ...(currentData(deployments)?.pages[0]?.deployments ?? []).flatMap((state): Issue[] => {
      const { tone, label } = deploymentStatus(state);
      const { name } = state.deployment;
      if (tone === 'ok') return [];
      return [
        {
          key: `deployment-${name}`,
          icon: tone === 'danger' ? Server : Clock,
          title: `${name} is ${label.toLowerCase()}`,
          detail: 'Deployments',
          to: gateway,
          search: { tab: 'deployments', deployment: name },
        },
      ];
    }),
  ];
  const checks = [invitations, controls, deployments];

  return (
    <div className="@container min-h-0 flex-1 overflow-y-auto">
      <h1 className="sr-only">Overview</h1>
      <div className="grid gap-3.5 px-[22px] py-5 @max-[820px]:px-3.5 @max-[820px]:py-3.5">
        <Card title="Needs attention" icon={TriangleAlert} alert>
          {issues.length > 0 ? (
            <ul className="m-0 grid list-none grid-cols-3 gap-px p-0 @max-[820px]:grid-cols-1">
              {issues.map(({ key, icon: Icon, title, detail, to, search }) => (
                <li key={key} className={cn(CELL, 'min-w-0')}>
                  <Link to={to} search={search as never} className={cn(ROW, 'h-full min-h-[62px] py-2')}>
                    <Icon size={16} aria-hidden="true" className="shrink-0 text-[var(--warn-text)]" />
                    <span className="min-w-0 flex-1 [overflow-wrap:anywhere]">
                      <span className="block font-semibold">{title}</span>
                      <span className="block text-[12px] text-[var(--muted)]">{detail}</span>
                    </span>
                    <Chevron />
                  </Link>
                </li>
              ))}
            </ul>
          ) : (
            <p className="m-0 px-4 py-4 text-[13px] text-[var(--muted)]">
              {checks.some((read) => !read.isError && read.data === undefined)
                ? 'Checking…'
                : checks.every((read) => read.isError)
                  ? 'Invitations, budgets and deployments could not be checked.'
                  : 'No issues found in the available sections.'}
            </p>
          )}
          {controls.isError && (
            <div className="border-t border-[var(--border)]">
              <Unavailable read={controls} what="Budgets" />
            </div>
          )}
        </Card>

        <div className="grid grid-cols-2 items-start gap-4 @max-[820px]:grid-cols-1 @max-[820px]:gap-3.5">
          <div className="grid min-w-0 gap-3.5">
            <Card title="Access" icon={Users}>
              <Answer read={counts} what="Accounts and roles">
                {({ people }) => <Figure label="People" value={accounts(people)} to={`${settings}/people`} />}
              </Answer>
              <Answer read={invitations} what="Invitations">
                {({ invitations: { length } }) => (
                  <Figure
                    label="Invitations"
                    value={`${fmtNumber(length)} pending${undelivered ? ` · ${fmtNumber(undelivered)} not delivered` : ''}`}
                    to={`${settings}/people`}
                    search={{ tab: 'invitations' }}
                  />
                )}
              </Answer>
              {access && (
                <>
                  <Figure label="Roles" value={fmtNumber(access.roles)} to={`${settings}/roles`} />
                  <Figure label="Service accounts" value={accounts(access.services)} to={`${settings}/service-accounts`} />
                </>
              )}
            </Card>

            <Card title="Security" icon={ShieldCheck}>
              <Answer read={connections} what="Company SSO">
                {({ active, candidate }) => (
                  <Figure
                    label="Company SSO"
                    value={active ? 'Enabled' : candidate ? 'Not activated' : 'Not set up'}
                    to={`${settings}/sign-in`}
                  />
                )}
              </Answer>
              <Answer read={policy} what="Sign-in policy">
                {({ require_company_sso: required }) => (
                  <>
                    <Figure label="Require SSO" value={required ? 'Yes' : 'No'} to={`${settings}/sign-in`} />
                    {/* The deployment may also turn passwords off, which this policy does not say. */}
                    <Figure label="Password sign-in" value={required ? 'Not allowed' : 'Allowed by policy'} to={`${settings}/sign-in`} />
                  </>
                )}
              </Answer>
            </Card>

            <Card title="Integrations" icon={Plug}>
              <Answer read={github} what="GitHub status">
                {({ state }) => (
                  <Figure
                    label="GitHub"
                    value={GITHUB_STATES[state].label}
                    warn={GITHUB_STATES[state].tone === 'warn'}
                    to={`${settings}/integrations`}
                  />
                )}
              </Answer>
            </Card>
          </div>

          <div className="grid min-w-0 gap-3.5">
            <Card title="Usage" icon={Activity} note="UTC calendar month">
              <Answer read={usage} what="Usage">
                {({ accounting_start, from, provisional, storage, total_bytes, totals }) => (
                  <>
                    <Figure
                      label="Accepted this month"
                      detail={[
                        Date.parse(accounting_start) > Date.parse(from) && `Recorded from ${fmtInstant(Date.parse(accounting_start))}`,
                        provisional && 'Totals may change',
                      ]}
                      value={fmtBytes(total_bytes)}
                      to={`${settings}/usage`}
                    />
                    {totals.map(({ source, bytes }) => (
                      <Figure key={source} label={SOURCES[source].label} value={fmtBytes(bytes)} to={`${settings}/usage`} part />
                    ))}
                    <Figure
                      label="Storage now · All periods"
                      detail={storage ? [`Measured ${fmtInstant(Date.parse(storage.measured_at))}`] : []}
                      value={storage ? fmtBytes(storage.stored_bytes) : 'Not measured yet'}
                      to={`${settings}/usage`}
                      className="bg-[var(--surface-2)]"
                    />
                  </>
                )}
              </Answer>
            </Card>

            <Card title="Data expiration" icon={Clock} note="First page">
              <Answer read={expiration} what="Data expiration">
                {({ tables }) =>
                  tables.length === 0 ? (
                    <p className="m-0 px-4 py-3 text-[13px] text-[var(--muted)]">No tables</p>
                  ) : (
                    <div className={cn(ROWS, 'max-h-[330px] overflow-y-auto')}>
                      {tables.map((table) => {
                        const id = `${table.namespace}.${table.name}`;
                        return <Figure key={id} label={id} value={inForce(table)} to={`${settings}/expiration`} search={{ table: id }} />;
                      })}
                    </div>
                  )
                }
              </Answer>
            </Card>
          </div>
        </div>

        <Card title="LLM Gateway" icon={Waypoints} note="Last 7 days">
          <Answer read={calls} what="Gateway totals">
            {({ counts: { requests, failed, refused, unpriced }, costs }) => (
              <ul className="m-0 grid list-none grid-cols-5 gap-px p-0 @max-[820px]:grid-cols-3 @max-[520px]:grid-cols-2">
                {(
                  [
                    ['Requests', fmtNumber(requests)],
                    ['Failed', requests === 0 ? '—' : `${((100 * failed) / requests).toFixed(2)}%`],
                    ['Refused by policy', fmtNumber(refused)],
                    // Amounts in different currencies are never added together.
                    ['Known cost', costs.length === 0 ? '—' : costs.map(({ amount, currency }) => fmtMoney(amount, currency)).join(' + ')],
                    ['Unpriced calls', fmtNumber(unpriced)],
                  ] as const
                ).map(([label, value]) => (
                  <li key={label} className={cn(CELL, 'min-w-0 @max-[820px]:last:col-span-2')}>
                    <Link
                      to={gateway}
                      search={week as never}
                      className={cn('block h-full px-4 py-3 text-[var(--text)] no-underline hover:bg-[var(--surface-hover)]', FOCUS, INSET)}
                    >
                      <span className="block text-[12px] text-[var(--muted)]">{label}</span>
                      <span className="block text-[18px] font-semibold tabular-nums [overflow-wrap:anywhere]">{value}</span>
                    </Link>
                  </li>
                ))}
              </ul>
            )}
          </Answer>
          <p className="m-0 px-4 py-2 text-[12px] text-[var(--muted)]">Deployments · First page</p>
          <Answer read={deployments} what="Deployments">
            {({ pages }) =>
              pages[0].deployments.length === 0 ? (
                <p className="m-0 px-4 py-3 text-[13px] text-[var(--muted)]">No deployments</p>
              ) : (
                <div className="grid max-h-[330px] grid-cols-2 gap-px overflow-y-auto @max-[820px]:grid-cols-1">
                  {pages[0].deployments.map((state) => {
                    const { tone, label } = deploymentStatus(state);
                    const { name } = state.deployment;
                    return (
                      <Figure
                        key={name}
                        label={name}
                        value={label}
                        warn={tone !== 'ok'}
                        to={gateway}
                        search={{ tab: 'deployments', deployment: name }}
                        className={CELL}
                      />
                    );
                  })}
                </div>
              )
            }
          </Answer>
        </Card>

        <div className="mt-1.5 flex flex-wrap items-center gap-x-4 gap-y-2.5 rounded-md border border-[var(--border)] px-4 py-3.5">
          <div className="min-w-0 flex-1 basis-[220px]">
            <h2 className="m-0 text-[14px] font-semibold">
              Delete workspace
            </h2>
            <p className="m-0 mt-0.5 text-[13px] text-[var(--muted)] [overflow-wrap:anywhere]">
              Review the impact on {workspace} and the 30-day recovery window.
            </p>
          </div>
          <Link to={`${settings}/delete`} className={cn(CONTROL, 'text-[var(--danger-text)]')}>
            Review deletion
            <ArrowRight size={14} aria-hidden="true" />
          </Link>
        </div>
      </div>
    </div>
  );
}

/** A hairline around each cell of a grid whose last row may be short. */
const CELL = 'shadow-[0_0_0_1px_var(--border)]';
const INSET = 'focus-visible:-outline-offset-2';
const ROW = cn(
  'flex min-h-8 items-center gap-3 px-4 text-[13px] text-[var(--text)] no-underline hover:bg-[var(--surface-hover)]',
  FOCUS,
  INSET,
);

const Chevron = () => <ChevronRight size={14} aria-hidden="true" className="shrink-0 text-[var(--muted)]" />;

function Card({
  title,
  icon: Icon,
  note,
  alert = false,
  children,
}: {
  readonly title: string;
  readonly icon: LucideIcon;
  readonly note?: string;
  readonly alert?: boolean;
  readonly children: ReactNode;
}) {
  return (
    <Section
      aria-label={title}
      padded={false}
      title={
        <span className="flex items-center gap-2.5">
          <Icon size={16} aria-hidden="true" className={alert ? 'text-[var(--warn-text)]' : 'text-[var(--declare)]'} />
          {title}
        </span>
      }
      actions={note && <span className="text-[12px] text-[var(--muted)]">{note}</span>}
      className={alert ? '[&>header]:bg-[var(--warn-soft)]' : '[&>header]:bg-[var(--surface-2)]'}
    >
      <div className={ROWS}>{children}</div>
    </Section>
  );
}

/** One figure, and the link to the page that owns it. */
function Figure({
  label,
  detail = [],
  value,
  to,
  search = {},
  part = false,
  warn = false,
  className,
}: {
  readonly label: string;
  readonly detail?: readonly (string | false)[];
  readonly value: string;
  readonly to: string;
  readonly search?: Search;
  /** One share of the figure above it. */
  readonly part?: boolean;
  readonly warn?: boolean;
  readonly className?: string;
}) {
  const notes = detail.filter(Boolean).join(' · ');
  return (
    <Link to={to} search={search as never} className={cn(ROW, 'py-1', part && 'pl-[31px] text-[var(--muted)]', className)}>
      <span className="min-w-0 flex-1 [overflow-wrap:anywhere]">
        {label}
        {notes && <span className="block text-[12px] text-[var(--muted)]">{notes}</span>}
      </span>
      <span className={cn('text-right font-semibold tabular-nums', warn && 'text-[var(--warn-text)]')}>{value}</span>
      <Chevron />
    </Link>
  );
}

/** One read's figures, or why it has none. A failed reread hides the earlier answer, which may no longer be true. */
function Answer<T>({ read, what, children }: { readonly read: Read<T>; readonly what: string; readonly children: (data: T) => ReactNode }) {
  if (read.isError) return <Unavailable read={read} what={what} />;
  if (read.data === undefined) return <p className="m-0 px-4 py-2 text-[13px] text-[var(--muted)]">Loading {what}…</p>;
  return children(read.data);
}

/** The permission a refusal names, as `resource:action`; some routes send that text and others its parts. */
function requiredPermission(details: unknown): string | null {
  const required = (details as { required?: string | { resource?: unknown; action?: unknown } } | null)?.required;
  if (typeof required === 'string') return required;
  if (typeof required?.resource !== 'string' || typeof required.action !== 'string') return null;
  return required.resource === 'wildcard' ? 'workspace administrator access' : `${required.resource}:${required.action}`;
}

function Unavailable({ read, what }: { readonly read: Read<unknown>; readonly what: string }) {
  const { status, details } = shownProblem(read.error);
  const refused = status === 403;
  const Icon = refused ? Lock : CircleAlert;
  return (
    <div className="flex min-h-11 items-center gap-2.5 px-4 py-2 text-[13px] text-[var(--muted)]">
      <Icon size={15} aria-hidden="true" className="shrink-0" />
      <span className="min-w-0 flex-1 [overflow-wrap:anywhere]">
        {refused ? `${what}: requires ${requiredPermission(details) ?? 'more access'}` : `${what} unavailable`}
      </span>
      {!refused && (
        <Button type="button" size="xs" aria-label={`Retry: ${what}`} disabled={read.isFetching} onClick={() => void read.refetch()}>
          Retry
        </Button>
      )}
    </div>
  );
}
