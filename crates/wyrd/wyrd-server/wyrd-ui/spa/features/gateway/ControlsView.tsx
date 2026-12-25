/**
 * Gateway controls: limits, budgets, fallback and capture, one open at a time.
 *
 * Each section keeps its own unsaved draft and saves alone, so a refused save
 * or a reload of the stored policies never disturbs another section's edits.
 */
import { useId, useState, type ReactNode } from 'react';
import { useInfiniteQuery, useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { Link } from '@tanstack/react-router';
import {
  Activity,
  ArrowDown,
  ArrowUp,
  ArrowUpRight,
  ChevronDown,
  ChevronRight,
  CircleAlert,
  Database,
  Gauge,
  Lock,
  Plus,
  Route,
  ShieldCheck,
  TriangleAlert,
  Wallet,
  X,
  type LucideIcon,
} from 'lucide-react';
import { ReadState } from '@spa/components/FacetRail';
import { NextPageButton } from '@spa/components/library';
import { Refused } from '@spa/components/settings/controls';
import { Badge, Button, Checkbox, FOCUS, Input, LINK, SelectMenu, Table, TableCell, TableHead, TableHeaderCell, TableRow, cn } from '@spa/components/ui/core';
import { IconButton, Meter } from '@spa/features/observe/shared';
import type {
  GatewayBudget,
  GatewayControlsView,
  GatewayLimit,
  GatewayPayloadField,
  GatewayPolicySubject,
  GatewayQuotaView,
  UnknownCostPolicy,
} from '@spa/generated/contracts';
import { fmtExact, fmtMoney, fmtNumber } from '@spa/lib/format';
import { patchGatewayGovernance, putGatewayCapture, putGatewayFallback } from '@spa/lib/http';
import type { GatewaySection } from '@spa/lib/investigation';
import { shownProblem } from '@spa/lib/problems';
import {
  gatewayControlsViewQueryOptions,
  gatewayUsageSummaryQueryOptions,
  principalChoicesQueryOptions,
  principalNamesQueryOptions,
  queryKeys,
} from '@spa/lib/queries';
import { BudgetEditor, LimitEditor, ModelAddresses, type PolicyChoices } from './PolicyEditors';
import {
  OPERATION_LABEL,
  budgetKey,
  budgetQuota,
  captureWrite,
  capturedFields,
  fallbackDrafts,
  fallbackPolicy,
  limitKey,
  namedPrincipals,
  periodReset,
  subjectKey,
  targetLabel,
  type FallbackDraft,
} from './policy';
import { useGatewayNavigate, utcClock, utcDay, type GatewayPageProps } from './shared';

/** Unsaved edits, by section; a section without any shows what is stored. */
export interface ControlDrafts {
  readonly limits?: readonly GatewayLimit[];
  readonly budgets?: { readonly budgets: readonly GatewayBudget[]; readonly unknown_cost: UnknownCostPolicy };
  readonly fallback?: readonly FallbackDraft[];
  readonly capture?: readonly GatewayPayloadField[];
}

type UpdateDrafts = (update: (drafts: ControlDrafts) => ControlDrafts) => void;

/** Unsaved edits and the saves under way. Whoever keeps the drafts keeps their saves, so neither depends on which section is open. */
export function useControls(tenant: string, viewer: string) {
  const [drafts, onDrafts] = useState<ControlDrafts>({});
  const target = { tenant, viewer, onDrafts };
  return {
    drafts,
    onDrafts,
    saves: {
      limits: useSectionSave(target, 'limits', (patch: Pick<GatewayControlsView, 'limits'>) => patchGatewayGovernance(tenant, patch)),
      budgets: useSectionSave(target, 'budgets', (patch: BudgetsDraft) => patchGatewayGovernance(tenant, patch)),
      fallback: useSectionSave(target, 'fallback', ({ fallback }: Pick<GatewayControlsView, 'fallback'>) => putGatewayFallback(tenant, fallback)),
      capture: useSectionSave(target, 'capture', ({ capture: { mode, payload_fields } }: Pick<GatewayControlsView, 'capture'>) =>
        putGatewayCapture(tenant, { mode, payload_fields }),
      ),
    },
  };
}

type Controls = ReturnType<typeof useControls>;
type ControlsProps = GatewayPageProps & Controls;

export function ControlsView(props: ControlsProps) {
  const { tenant, viewer, search } = props;
  // These need nothing from each other, so they start together; only names wait.
  const query = useInfiniteQuery(gatewayControlsViewQueryOptions(tenant, viewer));
  const principalPages = useInfiniteQuery(principalChoicesQueryOptions(tenant, viewer));
  const unpriced = useUnpricedThisMonth(tenant, viewer, openSection(search) === 'budgets');
  const view = query.data?.pages[0];
  const firstPage = principalPages.data?.pages[0];
  // Only the first page decides who is still unnamed, so paging further never asks for names again.
  const unnamed =
    view && firstPage ? namedPrincipals(view).filter((id) => !firstPage.choices.some(({ principal_id }) => principal_id === id)) : [];
  const names = useQuery(principalNamesQueryOptions(tenant, viewer, unnamed));
  const principals = [
    ...new Map(
      [...(principalPages.data?.pages.flatMap(({ choices }) => choices) ?? []), ...(names.data?.choices ?? [])].map((choice) => [
        choice.principal_id,
        choice,
      ]),
    ).values(),
  ];
  return (
    <>
      <h1 className="sr-only">Gateway controls</h1>
      <p className="m-0 flex min-h-[48px] items-center gap-2 border-b border-[var(--border)] px-[22px] py-2 text-[12.5px] text-[var(--muted)]">
        <CircleAlert size={15} aria-hidden="true" className="shrink-0" />
        Save each section separately. Enforcement across servers is approximate and can briefly exceed a limit.
      </p>
      <ReadState query={query} loading="Loading controls…">
        {({ pages }) => (
          <Sections
            {...props}
            view={pages[0]}
            unpriced={unpriced}
            choices={{
              tenant,
              viewer,
              principals,
              principalPages,
              names,
              deployments: pages.flatMap((page) => page.deployments),
              deploymentPages: query,
            }}
          />
        )}
      </ReadState>
    </>
  );
}

const openSection = ({ section }: ControlsProps['search']): GatewaySection => section ?? 'budgets';

const same = (a: unknown, b: unknown): boolean => JSON.stringify(a) === JSON.stringify(b);
const count = (n: number, noun: string): string => `${n} ${noun}${n === 1 ? '' : 's'}`;

function Sections({
  base,
  search,
  drafts,
  onDrafts,
  saves,
  view,
  unpriced,
  choices,
}: ControlsProps & { readonly view: GatewayControlsView; readonly unpriced: UnpricedCount; readonly choices: PolicyChoices }) {
  const go = useGatewayNavigate(base);
  const open = openSection(search);

  const who = (subject: GatewayPolicySubject): string => {
    if (subject === 'tenant') return 'Whole workspace';
    if ('role' in subject) return `Role · ${subject.role.role_name}`;
    const id = subject.principal.principal_id;
    return choices.principals.find(({ principal_id }) => principal_id === id)?.label ?? `${id.slice(0, 8)}…`;
  };

  const stored = {
    limits: view.limits,
    budgets: { budgets: view.budgets, unknown_cost: view.unknown_cost },
    fallback: fallbackDrafts(view.fallback),
    capture: capturedFields(view.capture),
  };
  const unsaved = (section: keyof ControlDrafts) => drafts[section] !== undefined && !same(drafts[section], stored[section]);
  const edit = <K extends keyof ControlDrafts>(section: K, draft: ControlDrafts[K]) => onDrafts((all) => ({ ...all, [section]: draft }));
  const shared = { view, who, choices };
  const spend = (drafts.budgets ?? stored.budgets).unknown_cost === 'reject' ? 'Refuse unpriced' : 'Allow unpriced unless budget blocks';

  const section = (id: GatewaySection, icon: LucideIcon, title: string, summary: string, body: ReactNode) => (
    <Accordion
      icon={icon}
      title={title}
      summary={summary}
      unsaved={unsaved(id)}
      open={open === id}
      onOpen={() => go({ tab: 'controls', section: id }, true)}
    >
      {body}
    </Accordion>
  );
  return (
    <>
      {section(
        'limits',
        Gauge,
        'Limits',
        count((drafts.limits ?? stored.limits).length, 'limit'),
        <Limits
          {...shared}
          limits={drafts.limits ?? stored.limits}
          dirty={unsaved('limits')}
          onDraft={(draft) => edit('limits', draft)}
          save={saves.limits}
        />,
      )}
      {section(
        'budgets',
        Wallet,
        'Budgets',
        `${count((drafts.budgets ?? stored.budgets).budgets.length, 'budget')} · ${spend}`,
        <Budgets
          {...shared}
          unpriced={unpriced}
          draft={drafts.budgets ?? stored.budgets}
          dirty={unsaved('budgets')}
          onDraft={(draft) => edit('budgets', draft)}
          save={saves.budgets}
        />,
      )}
      {section(
        'fallback',
        Route,
        'Fallback',
        count((drafts.fallback ?? stored.fallback).length, 'rule'),
        <Fallback
          {...shared}
          rules={drafts.fallback ?? stored.fallback}
          dirty={unsaved('fallback')}
          onDraft={(draft) => edit('fallback', draft)}
          save={saves.fallback}
        />,
      )}
      {section(
        'capture',
        Database,
        'Capture',
        captureLabel(drafts.capture ?? stored.capture),
        <Capture
          {...shared}
          base={base}
          stored={stored.capture}
          fields={drafts.capture ?? stored.capture}
          dirty={unsaved('capture')}
          onDraft={(draft) => edit('capture', draft)}
          save={saves.capture}
        />,
      )}
    </>
  );
}

function Accordion({
  icon: Icon,
  title,
  summary,
  unsaved,
  open,
  onOpen,
  children,
}: {
  readonly icon: LucideIcon;
  readonly title: string;
  readonly summary: string;
  readonly unsaved: boolean;
  readonly open: boolean;
  readonly onOpen: () => void;
  readonly children: ReactNode;
}) {
  const panel = useId();
  const Chevron = open ? ChevronDown : ChevronRight;
  return (
    <section aria-label={title} className="border-b border-[var(--border)]">
      <h2 className="m-0">
        <button
          type="button"
          aria-expanded={open}
          aria-controls={open ? panel : undefined}
          onClick={onOpen}
          className={cn(
            'flex h-[59px] w-full cursor-pointer items-center gap-2 border-0 bg-transparent px-[22px] text-left text-[var(--text)] hover:bg-[var(--surface-hover)]',
            open && 'h-[50px] bg-[var(--declare-soft)] shadow-[inset_3px_0_0_var(--declare)] hover:bg-[var(--declare-soft)]',
            FOCUS,
            'focus-visible:-outline-offset-2',
          )}
        >
          <Icon size={17} aria-hidden="true" className="shrink-0 text-[var(--declare)]" />
          <span className="text-[15px] font-semibold">{title}</span>
          {unsaved && <Badge tone="warn">Unsaved</Badge>}
          <span className="ml-auto min-w-0 truncate text-[12px] font-normal text-[var(--muted)]">{summary}</span>
          <Chevron size={15} aria-hidden="true" className="ml-2.5 shrink-0 text-[var(--muted)]" />
        </button>
      </h2>
      {open && <div id={panel}>{children}</div>}
    </section>
  );
}

/* ── Saving ────────────────────────────────────────────────────────────── */

interface SectionProps<K extends keyof ControlDrafts> {
  readonly view: GatewayControlsView;
  readonly who: (subject: GatewayPolicySubject) => string;
  readonly choices: PolicyChoices;
  readonly dirty: boolean;
  /** Replace this section's draft; undefined returns to what is stored. */
  readonly onDraft: (draft: ControlDrafts[K]) => void;
  readonly save: Controls['saves'][K];
}

/**
 * Store one section's draft, then show it as stored. A refusal changes neither, and newer edits stay unsaved.
 *
 * Saves of one section run one after another, even when the page was left and opened again in between, so an older
 * one never lands last.
 */
function useSectionSave<K extends keyof ControlDrafts, P extends Partial<GatewayControlsView>>(
  { tenant, viewer, onDrafts }: { readonly tenant: string; readonly viewer: string; readonly onDrafts: UpdateDrafts },
  section: K,
  write: (patch: P) => Promise<void>,
) {
  const queryClient = useQueryClient();
  const { queryKey } = gatewayControlsViewQueryOptions(tenant, viewer);
  return useMutation({
    scope: { id: JSON.stringify([...queryKey, section]) },
    mutationFn: ({ patch }: { readonly draft: NonNullable<ControlDrafts[K]>; readonly patch: P }) => write(patch),
    onSuccess: async (_, { draft, patch }) => {
      // A read that began before the save would answer with the policy it replaced.
      await queryClient.cancelQueries({ queryKey });
      queryClient.setQueryData(queryKey, (data) =>
        data && { ...data, pages: data.pages.map((page) => ({ ...page, ...patch })) },
      );
      // Edits made while the save was on its way are not what it stored, so they stay.
      onDrafts((all) => (same(all[section], draft) ? { ...all, [section]: undefined } : all));
      void queryClient.invalidateQueries({ queryKey });
      // Saving budgets also moves them to current prices.
      void queryClient.invalidateQueries({ queryKey: queryKeys.gatewayPricingPrefix(tenant, viewer) });
    },
  });
}

function Intro({ children, action }: { readonly children: ReactNode; readonly action?: ReactNode }) {
  return (
    <div className="flex min-h-[56px] items-center gap-3 px-[22px] py-2">
      <span className="min-w-0 flex-1 text-[13px] text-[var(--muted)]">{children}</span>
      {action}
    </div>
  );
}

function SaveBar({
  name,
  dirty,
  save,
  onSave,
  onDiscard,
  children,
}: {
  readonly name: string;
  readonly dirty: boolean;
  readonly save: { readonly isPending: boolean; readonly isSuccess: boolean; readonly error: Error | null; readonly reset: () => void };
  readonly onSave: () => void;
  readonly onDiscard: () => void;
  readonly children?: ReactNode;
}) {
  return (
    <div className="border-t border-[var(--border)] bg-[var(--surface-2)] px-[22px] py-2.5">
      {save.error && (
        <div className="mb-2.5">
          <Refused problem={shownProblem(save.error)} />
        </div>
      )}
      <div className="flex flex-wrap items-center justify-end gap-2">
        <span role="status" className="mr-auto text-[12.5px] text-[var(--muted)]">
          {save.isPending ? 'Saving…' : dirty ? 'Unsaved changes' : save.isSuccess ? 'Saved' : 'No changes'}
        </span>
        {children}
        <Button
          type="button"
          disabled={!dirty || save.isPending}
          onClick={() => {
            save.reset();
            onDiscard();
          }}
        >
          Discard
        </Button>
        <Button type="button" variant="primary" disabled={!dirty || save.isPending} onClick={onSave}>
          Save {name}
        </Button>
      </div>
    </div>
  );
}

/** A rule open in its editor: the index of an existing one, or `new`. */
type Editing = number | 'new' | null;

const HEAD = 'text-left text-[12px]';
const WHO = 'pl-[22px] py-2';
/** A narrow page stacks a budget in two lines, so its state and Edit stay in view. */
const STACKED = 'max-[760px]:grid max-[760px]:grid-cols-[minmax(0,1fr)_minmax(0,1fr)_auto] max-[760px]:items-center max-[760px]:gap-y-2 max-[760px]:py-3 max-[760px]:[&>td]:h-auto max-[760px]:[&>td]:py-0';
const STACKED_LABEL = 'text-[12px] text-[var(--muted)] min-[761px]:hidden';

function RowEnd({ onEdit, label }: { readonly onEdit: () => void; readonly label: string }) {
  return (
    <TableCell className="w-[70px] pr-[22px] text-right max-[760px]:justify-self-end">
      <button type="button" aria-label={`Edit ${label}`} className={LINK} onClick={onEdit}>
        Edit
      </button>
    </TableCell>
  );
}

/* ── Limits ────────────────────────────────────────────────────────────── */

function Limits({ who, choices, limits, dirty, onDraft, save }: SectionProps<'limits'> & { readonly limits: readonly GatewayLimit[] }) {
  const [editing, setEditing] = useState<Editing>(null);
  const value = (limit: number | null | undefined) => (typeof limit === 'number' ? fmtNumber(limit) : '—');
  const number = 'text-right tabular-nums';
  return (
    <>
      <Intro
        action={
          <Button type="button" onClick={() => setEditing('new')}>
            <Plus size={15} aria-hidden="true" /> Add limit
          </Button>
        }
      >
        One limit may cover each caller and target. A blank value adds no limit of that kind.
      </Intro>
      {limits.length === 0 ? (
        <p className="m-0 border-t border-[var(--border)] px-[22px] py-5 text-[13px] text-[var(--muted)]">No limits.</p>
      ) : (
        <Table>
          <TableHead className="border-t">
            <tr>
              <TableHeaderCell className={cn(HEAD, 'pl-[22px]')}>Who and scope</TableHeaderCell>
              <TableHeaderCell className={cn(HEAD, 'text-right')}>Requests / min</TableHeaderCell>
              <TableHeaderCell className={cn(HEAD, 'text-right')}>Tokens / min</TableHeaderCell>
              <TableHeaderCell className={cn(HEAD, 'text-right')}>Concurrent</TableHeaderCell>
              <TableHeaderCell />
            </tr>
          </TableHead>
          <tbody>
            {limits.map((limit, index) => (
              <TableRow key={limitKey(limit)}>
                <TableCell className={WHO}>
                  <WhoAndScope who={who(limit.subject)} scope={targetLabel(limit.target)} />
                </TableCell>
                <TableCell className={number}>{value(limit.requests_per_minute)}</TableCell>
                <TableCell className={number}>{value(limit.tokens_per_minute)}</TableCell>
                <TableCell className={number}>{value(limit.concurrent_calls)}</TableCell>
                <RowEnd label={`limit for ${who(limit.subject)}, ${targetLabel(limit.target)}`} onEdit={() => setEditing(index)} />
              </TableRow>
            ))}
          </tbody>
        </Table>
      )}
      <SaveBar
        name="limits"
        dirty={dirty}
        save={save}
        onSave={() => save.mutate({ draft: limits, patch: { limits } })}
        onDiscard={() => onDraft(undefined)}
      />
      {editing !== null && (
        <LimitEditor
          rule={editing === 'new' ? null : limits[editing]}
          others={limits.filter((_, index) => index !== editing)}
          choices={choices}
          onApply={(limit) => {
            onDraft(editing === 'new' ? [...limits, limit] : limits.with(editing, limit));
            setEditing(null);
          }}
          onRemove={() => {
            onDraft(limits.filter((_, index) => index !== editing));
            setEditing(null);
          }}
          onClose={() => setEditing(null)}
        />
      )}
    </>
  );
}

function WhoAndScope({ who, scope }: { readonly who: string; readonly scope: string }) {
  return (
    <>
      <b className="block font-semibold">{who}</b>
      <small className="block text-[12px] text-[var(--muted)]">{scope}</small>
    </>
  );
}

/* ── Budgets ───────────────────────────────────────────────────────────── */

type BudgetsDraft = NonNullable<ControlDrafts['budgets']>;

function Budgets({
  view,
  unpriced,
  who,
  choices,
  draft,
  dirty,
  onDraft,
  save,
}: SectionProps<'budgets'> & { readonly draft: BudgetsDraft; readonly unpriced: UnpricedCount }) {
  const { budgets, unknown_cost } = draft;
  const [editing, setEditing] = useState<Editing>(null);
  const refreshed = view.quotas.flatMap(({ scope, refreshed_at }) => ('budget' in scope ? [refreshed_at ?? null] : []));
  const oldest = refreshed.includes(null) ? null : (refreshed as string[]).toSorted()[0];
  return (
    <>
      <Intro
        action={
          <Button type="button" onClick={() => setEditing('new')}>
            <Plus size={15} aria-hidden="true" /> Add budget
          </Button>
        }
      >
        Known spend in {view.currency} · UTC periods
        {refreshed.length > 0 && ` · ${oldest ? `Refreshed at ${utcClock(oldest)}` : 'Spend on other servers is not loaded yet'}`}
      </Intro>
      {budgets.length === 0 ? (
        <p className="m-0 border-t border-[var(--border)] px-[22px] py-5 text-[13px] text-[var(--muted)]">No budgets.</p>
      ) : (
        <Table>
          <TableHead className="border-t max-[760px]:hidden">
            <tr>
              <TableHeaderCell className={cn(HEAD, 'pl-[22px]')}>Who and scope</TableHeaderCell>
              <TableHeaderCell className={HEAD}>Period</TableHeaderCell>
              <TableHeaderCell className={cn(HEAD, 'text-right')}>Budget · {view.currency}</TableHeaderCell>
              <TableHeaderCell className={cn(HEAD, 'pl-9')}>Known cost</TableHeaderCell>
              <TableHeaderCell className={cn(HEAD, 'pl-12')}>On exhaustion</TableHeaderCell>
              <TableHeaderCell />
            </tr>
          </TableHead>
          <tbody>
            {budgets.map((budget, index) => (
              <BudgetRow
                key={budgetKey(budget)}
                budget={budget}
                who={who(budget.subject)}
                quota={budgetQuota(view.quotas, budget)}
                onEdit={() => setEditing(index)}
              />
            ))}
          </tbody>
        </Table>
      )}
      <fieldset className="m-0 grid gap-2.5 border-0 px-[22px] pt-5 pb-4 text-[13.5px]">
        <legend className="float-left p-0 text-[14px] font-semibold">Calls with unknown cost</legend>
        <p className="m-0 clear-both text-[13px] text-[var(--muted)]">
          {unpriced.data
            ? `${fmtNumber(unpriced.data.calls)} call${unpriced.data.calls === 1 ? '' : 's'} this month had no usable price. Their cost is excluded from known spend.`
            : unpriced.error
              ? `This month's count is unavailable: ${shownProblem(unpriced.error).title}. Unpriced calls are excluded from known spend.`
              : 'Counting calls without a price this month…'}
        </p>
        {UNKNOWN_COST.map(({ value, label }) => (
          <label key={value} className="flex w-fit cursor-pointer items-center gap-2.5">
            <input
              type="radio"
              name="unknown-cost"
              checked={value === unknown_cost}
              onChange={() => onDraft({ budgets, unknown_cost: value })}
              className="accent-[var(--declare)]"
            />
            {label}
          </label>
        ))}
      </fieldset>
      <SaveBar name="budgets" dirty={dirty} save={save} onSave={() => save.mutate({ draft, patch: draft })} onDiscard={() => onDraft(undefined)}>
        {!dirty && budgets.length > 0 && (
          <Button type="button" variant="ghost" disabled={save.isPending} onClick={() => save.mutate({ draft, patch: draft })}>
            Update to current prices
          </Button>
        )}
      </SaveBar>
      {editing !== null && (
        <BudgetEditor
          currency={view.currency}
          rule={editing === 'new' ? null : budgets[editing]}
          others={budgets.filter((_, index) => index !== editing)}
          choices={choices}
          onApply={(budget) => {
            onDraft({ unknown_cost, budgets: editing === 'new' ? [...budgets, budget] : budgets.with(editing, budget) });
            setEditing(null);
          }}
          onRemove={() => {
            onDraft({ unknown_cost, budgets: budgets.filter((_, index) => index !== editing) });
            setEditing(null);
          }}
          onClose={() => setEditing(null)}
        />
      )}
    </>
  );
}

const UNKNOWN_COST = [
  { value: 'allow_unpriced', label: 'Allow unless a rejecting budget applies' },
  { value: 'reject', label: 'Refuse unpriced calls' },
] as const;

type UnpricedCount = ReturnType<typeof useUnpricedThisMonth>;

/** Calls without a price since the UTC month began, counted up to when Controls opened. */
function useUnpricedThisMonth(tenant: string, viewer: string, enabled: boolean) {
  const [month] = useState(() => {
    const now = new Date();
    return { from: new Date(Date.UTC(now.getUTCFullYear(), now.getUTCMonth(), 1)).toISOString(), to: now.toISOString() };
  });
  return useQuery({
    ...gatewayUsageSummaryQueryOptions(tenant, viewer, { ...month, section: 'unpriced' }),
    enabled,
    select: (data) => (data.section === 'unpriced' ? data : undefined),
  });
}

function BudgetRow({
  budget,
  who,
  quota,
  onEdit,
}: {
  readonly budget: GatewayBudget;
  readonly who: string;
  readonly quota: GatewayQuotaView | undefined;
  readonly onEdit: () => void;
}) {
  const spent = quota?.consumed ?? null;
  const share = spent === null ? null : Number(spent) / Number(budget.amount);
  const exhausted = share !== null && share >= 1;
  const rejects = budget.on_exhaustion === 'reject';
  const Mode = rejects ? ShieldCheck : Activity;
  const scope = targetLabel(budget.target);
  const day = budget.period === 'calendar_day_utc';
  return (
    <TableRow data-budget={subjectKey(budget.subject)} className={STACKED}>
      <TableCell className={WHO}>
        <WhoAndScope who={who} scope={scope} />
      </TableCell>
      <TableCell>
        {day ? 'UTC day' : 'UTC month'}
        <small className="block text-[12px] text-[var(--muted)]">Resets {utcDay(periodReset(budget.period))}</small>
      </TableCell>
      <TableCell className="text-right tabular-nums max-[760px]:pr-[22px]">
        <span className={STACKED_LABEL}>Budget </span>
        {fmtExact(budget.amount, budget.currency)}
      </TableCell>
      <TableCell className="pl-9 max-[760px]:pl-[22px]">
        <span className={STACKED_LABEL}>Known cost</span>
        {spent === null || share === null ? (
          // A budget that is not stored yet has no consumption, which is not the same as none.
          <span className="text-[13px] text-[var(--muted)]">{quota ? 'Unknown' : 'Shown after saving'}</span>
        ) : (
          <div
            className="w-[210px] max-w-full"
            title={`${fmtMoney(Math.max(0, Number(budget.amount) - Number(spent)), budget.currency)} remaining`}
          >
            <span className="flex items-baseline justify-between tabular-nums">
              {fmtMoney(spent, budget.currency)}
              <small className="text-[12px] text-[var(--muted)]">{Math.round(share * 100)}%</small>
            </span>
            <Meter share={share} color={exhausted ? 'var(--danger)' : 'var(--declare)'} className="mt-1" />
          </div>
        )}
      </TableCell>
      <TableCell className="pl-12 max-[760px]:pl-3">
        <span className="inline-flex items-center gap-2 whitespace-nowrap">
          <Mode size={14} aria-hidden="true" className="text-[var(--declare)]" />
          {rejects ? 'Reject' : 'Report only'}
        </span>
        {exhausted && (
          <small className={cn('block text-[12px]', rejects ? 'text-[var(--danger-text)]' : 'text-[var(--warn-text)]')}>
            {rejects ? 'Exhausted · refusing calls' : 'Exhausted · still allowing calls'}
          </small>
        )}
      </TableCell>
      <RowEnd label={`budget for ${who}, ${scope}, UTC ${day ? 'day' : 'month'}`} onEdit={onEdit} />
    </TableRow>
  );
}

/* ── Fallback ──────────────────────────────────────────────────────────── */

const SCOPES = [
  { value: 'model', label: 'One model' },
  ...Object.entries(OPERATION_LABEL).map(([value, label]) => ({ value: value as FallbackDraft['scope'], label })),
  { value: 'global', label: 'All other calls' },
] as const satisfies readonly { readonly value: FallbackDraft['scope']; readonly label: string }[];

function Fallback({ rules, choices, dirty, onDraft, save }: SectionProps<'fallback'> & { readonly rules: readonly FallbackDraft[] }) {
  const addresses = useId();
  // Said once a save is tried, and then kept current as the rules change.
  const [checked, setChecked] = useState(false);
  const result = fallbackPolicy(rules);
  const problem = checked && dirty && 'reason' in result ? result : null;
  const change = (index: number, rule: Partial<FallbackDraft>) => onDraft(rules.with(index, { ...rules[index], ...rule }));

  function submit() {
    setChecked(true);
    if ('policy' in result) save.mutate({ draft: rules, patch: { fallback: result.policy } });
  }

  return (
    <>
      <Intro
        action={
          <Button type="button" onClick={() => onDraft([...rules, { scope: 'model', model: '', candidates: [''] }])}>
            <Plus size={15} aria-hidden="true" /> Add rule
          </Button>
        }
      >
        Each rule tries its candidates in order. A model cannot fall back to itself.
      </Intro>
      <ModelAddresses id={addresses} deployments={choices.deployments} />
      {rules.length === 0 && (
        <p className="m-0 border-t border-[var(--border)] px-[22px] py-5 text-[13px] text-[var(--muted)]">No fallback rules.</p>
      )}
      {rules.map((rule, index) => {
        const { candidates } = rule;
        const setCandidates = (next: readonly string[]) => change(index, { candidates: next });
        return (
          <div
            key={index}
            role="group"
            aria-label={`Fallback rule ${index + 1}`}
            className="grid grid-cols-[minmax(0,2fr)_minmax(0,3fr)] gap-x-[30px] gap-y-4 border-t border-[var(--border)] px-[22px] pt-4 pb-5 max-[760px]:grid-cols-1"
          >
            <div className="grid content-start justify-items-start gap-2">
              <h3 className="m-0 text-[13.5px] font-semibold">When a call is for</h3>
              <SelectMenu
                ariaLabel="Rule scope"
                options={SCOPES}
                value={rule.scope}
                onChange={(scope) => change(index, { scope })}
                triggerClassName="justify-between font-normal"
              />
              {rule.scope === 'model' && (
                <Input
                  aria-label="Requested model"
                  list={addresses}
                  placeholder="deployment/model"
                  value={rule.model}
                  onChange={(event) => change(index, { model: event.target.value })}
                />
              )}
              <button
                type="button"
                className={cn(LINK, 'text-[13px] text-[var(--danger-text)]')}
                onClick={() => onDraft(rules.filter((_, at) => at !== index))}
              >
                Remove rule
              </button>
            </div>
            <div className="grid content-start gap-2">
              <h3 className="m-0 text-[13.5px] font-semibold">Try in this order</h3>
              {candidates.map((candidate, at) => (
                <div key={at} className="flex items-center gap-2">
                  <span
                    aria-hidden="true"
                    className="inline-flex h-[22px] w-[22px] shrink-0 items-center justify-center rounded-full bg-[var(--declare-soft)] text-[12px] text-[var(--declare)]"
                  >
                    {at + 1}
                  </span>
                  <Input
                    aria-label={`Candidate ${at + 1}`}
                    list={addresses}
                    placeholder="deployment/model"
                    value={candidate}
                    onChange={(event) => setCandidates(candidates.with(at, event.target.value))}
                  />
                  <IconButton
                    label={`Move candidate ${at + 1} up`}
                    disabled={at === 0}
                    onClick={() => setCandidates(candidates.with(at - 1, candidate).with(at, candidates[at - 1]))}
                  >
                    <ArrowUp size={15} aria-hidden="true" />
                  </IconButton>
                  <IconButton label={`Remove candidate ${at + 1}`} onClick={() => setCandidates(candidates.filter((_, each) => each !== at))}>
                    <X size={15} aria-hidden="true" />
                  </IconButton>
                </div>
              ))}
              <button type="button" className={cn(LINK, 'ml-[30px] inline-flex w-fit items-center gap-2 text-[13px]')} onClick={() => setCandidates([...candidates, ''])}>
                <Plus size={14} aria-hidden="true" /> Add candidate
              </button>
            </div>
            {problem?.rule === index && (
              <p role="alert" className="col-span-full m-0 text-[13px] text-[var(--danger-text)]">
                {problem.reason}
              </p>
            )}
          </div>
        );
      })}
      {choices.deploymentPages.hasNextPage && (
        <div className="border-t border-[var(--border)] px-[22px] py-2">
          <NextPageButton query={choices.deploymentPages}>More deployments to choose from</NextPageButton>
        </div>
      )}
      <SaveBar name="fallback" dirty={dirty} save={save} onSave={submit} onDiscard={() => onDraft(undefined)} />
    </>
  );
}

/* ── Capture ───────────────────────────────────────────────────────────── */

const CAPTURE_FIELDS = [
  { field: 'request', icon: ArrowUp, title: 'Request content', about: 'Inputs sent to the model, including prompts.' },
  { field: 'response', icon: ArrowDown, title: 'Response content', about: 'Outputs returned by the model, including generated text.' },
] as const;

function captureLabel(fields: readonly GatewayPayloadField[]): string {
  if (fields.length === 0) return 'Metadata only';
  if (fields.length === 2) return 'Request and response';
  return fields[0] === 'request' ? 'Request only' : 'Response only';
}

const CAPTURE_ROW =
  'grid min-h-[67px] grid-cols-[30px_minmax(0,1fr)_130px] items-center gap-x-3.5 gap-y-1.5 border-t border-[var(--border)] px-[22px] py-2.5 max-[760px]:grid-cols-[30px_minmax(0,1fr)]';
const CAPTURE_END = 'whitespace-nowrap text-[13px] max-[760px]:col-start-2';

function CaptureField({ icon: Icon, title, about, on }: { readonly icon: LucideIcon; readonly title: string; readonly about: string; readonly on: boolean }) {
  return (
    <>
      <span
        aria-hidden="true"
        className={cn(
          'inline-flex h-[30px] w-[30px] items-center justify-center rounded-md bg-[var(--surface-2)] text-[var(--muted)]',
          on && 'bg-[var(--declare-soft)] text-[var(--declare)]',
        )}
      >
        <Icon size={16} />
      </span>
      <span>
        <b className="block text-[14px] font-semibold">{title}</b>
        <small className="block text-[13px] text-[var(--muted)]">{about}</small>
      </span>
    </>
  );
}

function Capture({
  view,
  base,
  stored,
  fields,
  dirty,
  onDraft,
  save,
}: SectionProps<'capture'> & { readonly base: string; readonly stored: readonly GatewayPayloadField[]; readonly fields: readonly GatewayPayloadField[] }) {
  return (
    <>
      <div className="flex flex-wrap items-center justify-between gap-x-6 gap-y-2 px-[22px] py-4">
        <div>
          <h3 className="m-0 text-[15px] font-semibold">Gateway call recording</h3>
          <p className="m-0 mt-1 text-[13px] text-[var(--muted)]">Applies to future calls across this workspace. Metadata recording stays enabled.</p>
        </div>
        <p className="m-0 text-[12.5px] text-[var(--muted)]">
          Saved policy <b className="font-semibold text-[var(--text)]">{captureLabel(stored)}</b>
        </p>
      </div>
      <div className={CAPTURE_ROW}>
        <CaptureField icon={Activity} title="Call metadata" about="Model, timing, outcome, token usage and known cost." on={false} />
        <span className={cn(CAPTURE_END, 'inline-flex items-center gap-2 text-[var(--muted)]')}>
          <Lock size={14} aria-hidden="true" /> Always enabled
        </span>
      </div>
      {CAPTURE_FIELDS.map(({ field, icon, title, about }) => {
        const on = fields.includes(field);
        return (
          <div key={field} className={cn(CAPTURE_ROW, on && 'bg-[var(--surface-2)]')}>
            <CaptureField icon={icon} title={title} about={about} on={on} />
            <Checkbox
              label="Include"
              aria-label={`Include ${title.toLowerCase()}`}
              className={CAPTURE_END}
              checked={on}
              // Always in the stored order, so an undone change is no change.
              onChange={() => onDraft(CAPTURE_FIELDS.map((each) => each.field).filter((each) => (each === field ? !on : fields.includes(each))))}
            />
          </div>
        );
      })}
      <div className="grid gap-3 border-t border-[var(--border)] px-[22px] py-4 text-[13px]">
        {fields.length > 0 ? (
          <div className="flex gap-2.5 rounded-md bg-[var(--warn-soft)] px-3.5 py-3">
            <TriangleAlert size={16} aria-hidden="true" className="mt-0.5 shrink-0 text-[var(--warn-text)]" />
            <div className="grid gap-1">
              <b className="font-semibold text-[var(--warn-text)]">
                {fields.length === 2 ? 'Request and response' : fields[0] === 'request' ? 'Request' : 'Response'} content may include sensitive data
              </b>
              <span>Wyrd redacts recognized secret fields. Sensitive information in free text can remain.</span>
              <span>If the recording queue fills, calls continue. Gateway Overview shows how many recordings were dropped.</span>
            </div>
          </div>
        ) : (
          <div className="flex gap-2.5 rounded-md bg-[var(--surface-2)] px-3.5 py-3">
            <ShieldCheck size={16} aria-hidden="true" className="mt-0.5 shrink-0 text-[var(--muted)]" />
            <div className="grid gap-1">
              <b className="font-semibold">Metadata only</b>
              <span className="text-[var(--muted)]">
                Wyrd skips request and response content for new calls. Previously recorded content is unchanged.
              </span>
            </div>
          </div>
        )}
        <p className="m-0 flex flex-wrap items-center gap-2 text-[var(--muted)]">
          <Database size={14} aria-hidden="true" /> Captured content counts toward stored usage.
          <Link to={`${base}/settings/usage` as never} className={cn(LINK, 'inline-flex items-center gap-1 text-[13px]')}>
            Usage <ArrowUpRight size={13} aria-hidden="true" />
          </Link>
        </p>
        <p className="m-0 flex flex-wrap items-center gap-2 text-[var(--muted)]">
          <Lock size={14} aria-hidden="true" />
          <span>
            Reading content requires <code className="font-mono text-[12px] text-[var(--text)]">gateway_payload:read</code>.
          </span>
        </p>
      </div>
      <SaveBar
        name="capture"
        dirty={dirty}
        save={save}
        onSave={() => save.mutate({ draft: fields, patch: { capture: { ...view.capture, ...captureWrite(fields) } } })}
        onDiscard={() => onDraft(undefined)}
      />
    </>
  );
}
