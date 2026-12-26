/**
 * One workspace's resource limits as the platform operator sees them: measured
 * use, the limit in force and who set it, and a change to the platform's own
 * limit previewed before it is sent. It shows limits and byte totals only,
 * never what the workspace stores.
 *
 * An open editor keeps the policy it was opened on. A policy that moved
 * meanwhile refuses the change, and the administrator reviews the same entry
 * against the reloaded policy before applying it again.
 */
import { useState, type FormEvent } from 'react';
import { Link, useParams } from '@tanstack/react-router';
import { useQuery, useQueryClient } from '@tanstack/react-query';
import { Activity, ArrowRight, ChevronRight, CircleAlert, CircleCheck, Database, X } from 'lucide-react';
import type { BudgetedResource, DelinquencyStage, OperatorResourcesView, ResourceBudgetStatus, SubscriptionDelinquency, SubscriptionTerm } from '@spa/generated/contracts';
import { Button, FOCUS, Field, Input, KeyValueList, LINK, Notice, ProblemNotice, cn } from '@spa/components/ui/core';
import { fmtExact, fmtInstant, fmtMoney } from '@spa/lib/format';
import { putTenantResources } from '@spa/lib/http';
import { PLATFORM_TENANTS, platformKeys, tenantResourcesOptions } from '@spa/lib/platform';
import { shownProblem, type ShownProblem } from '@spa/lib/problems';
import { budgetOf, fmtCapacity, gibText, ingressFor, limitPeriod, outcomeOf, parseGib, usedBytes, withLimit, type Outcome } from '@spa/lib/quota';
import { useSend } from './confirm';
import { PlatformPage, ReadProblem, ShellSlot } from './PlatformShell';

const RESOURCES = ['bifrost_ingress', 'object_storage'] as const;

const STATE: Readonly<Record<ResourceBudgetStatus['state'], readonly [string, string]>> = {
  within: ['Within limit', 'text-[var(--ok-text)]'],
  exhausted_reported: ['At limit', 'text-[var(--warn-text)]'],
  rejected: ['At limit', 'text-[var(--warn-text)]'],
  not_measured: ['Unknown', 'text-[var(--warn-text)]'],
};

const SOURCE: Readonly<Record<ResourceBudgetStatus['origin'], string>> = {
  tenant: 'Workspace budget',
  operator: 'Platform override',
  plan: 'Plan allowance',
};

const DAY = new Intl.DateTimeFormat('en-US', { month: 'short', day: 'numeric', timeZone: 'UTC' });
const MONTH = new Intl.DateTimeFormat('en-US', { month: 'long', year: 'numeric', timeZone: 'UTC' });
const CLOCK = new Intl.DateTimeFormat('en-GB', { hour: '2-digit', minute: '2-digit', timeZone: 'UTC' });

/** When a measurement was taken: its time if today in UTC, else its full date too. */
function measuredAt(instant: string): string {
  const at = new Date(instant);
  const today = at.toISOString().slice(0, 10) === new Date().toISOString().slice(0, 10);
  return `Measured ${today ? `${CLOCK.format(at)} UTC` : fmtInstant(at.getTime())}`;
}

function titleOf(resource: BudgetedResource, period: ResourceBudgetStatus['period']): string {
  if (resource === 'object_storage') return 'Standalone storage';
  return period === 'calendar_day_utc' ? 'Daily ingress' : 'Monthly ingress';
}

/** A budget in words, naming what it does when it is not refusal over the shown period. */
function budgetText(budget: ResourceBudgetStatus | undefined, period: ResourceBudgetStatus['period']): string {
  if (!budget) return 'None';
  const other = (budget.period ?? null) !== (period ?? null) ? (budget.period === 'calendar_day_utc' ? ' per day' : ' per month') : '';
  return `${fmtCapacity(budget.limit_bytes)}${other} · ${budget.on_exhaustion === 'reject' ? 'Reject' : 'Report only'}`;
}

export default function ResourcesPage() {
  const { tenantId = '' }: { tenantId?: string } = useParams({ strict: false });
  return <Resources key={tenantId} tenantId={tenantId} />;
}

function Resources({ tenantId }: { tenantId: string }) {
  const read = useQuery(tenantResourcesOptions(tenantId));
  const client = useQueryClient();
  /** The resource being edited and the policy its editor was opened on. */
  const [editing, setEditing] = useState<{ resource: BudgetedResource; view: OperatorResourcesView } | null>(null);
  const [saved, setSaved] = useState(false);
  const view = read.data;
  const name = view?.display_name ?? 'Workspace';

  return (
    <PlatformPage title={name} description="Workspace resources">
      <ShellSlot at="header">
        <nav aria-label="Breadcrumb" className="mr-auto min-w-0">
          <ol className="m-0 flex list-none items-center gap-2 p-0 text-[14px] whitespace-nowrap text-[var(--muted)]">
            <li className="max-sm:hidden">Platform admin</li>
            <li className="flex items-center gap-2">
              <ChevronRight size={14} aria-hidden="true" className="max-sm:hidden" />
              <Link to={PLATFORM_TENANTS} className={LINK}>
                Workspaces
              </Link>
            </li>
            <li className="flex min-w-0 items-center gap-2 max-sm:hidden">
              <ChevronRight size={14} aria-hidden="true" className="shrink-0" />
              <span className="truncate">{name}</span>
            </li>
            <li aria-current="page" className="flex items-center gap-2 font-semibold text-[var(--text)]">
              <ChevronRight size={14} aria-hidden="true" />
              Resources
            </li>
          </ol>
        </nav>
      </ShellSlot>
      <ReadProblem read={read} />
      {read.isPending && (
        <p role="status" className="m-0 text-[14px] text-[var(--muted)]">
          Loading limits…
        </p>
      )}
      {saved && (
        <p role="status" className="m-0 mb-4 flex items-center gap-2 text-[14px] text-[var(--ok-text)]">
          <CircleCheck size={16} aria-hidden="true" className="shrink-0" />
          Policy saved. Enforcement updates as replicas refresh.
        </p>
      )}
      {view && (
        <div className="grid items-start gap-6 border-t border-[var(--border)] pt-5 lg:grid-cols-[1.15fr_1fr]">
          <section aria-labelledby="effective-limits" className="grid min-w-0 gap-3.5">
            <h2 id="effective-limits" className="m-0 text-[16px] font-semibold">
              Effective limits
            </h2>
            {RESOURCES.map((resource) => (
              <Limit
                key={resource}
                view={view}
                resource={resource}
                editing={editing?.resource === resource}
                onEdit={() => {
                  setSaved(false);
                  setEditing({ resource, view });
                }}
              />
            ))}
            <p className="m-0 text-[13px] text-[var(--muted)]">
              Monthly ingress resets {DAY.format(nextMonth())} at 00:00 UTC{view.subscription && ', a plan allowance when its billing period ends'}. Storage
              reflects the latest measurement.
            </p>
            {view.delinquency && <Unpaid unpaid={view.delinquency} />}
            {view.subscription && <Subscription term={view.subscription} />}
          </section>
          {editing && (
            <Editor
              key={editing.resource}
              tenantId={tenantId}
              view={editing.view}
              resource={editing.resource}
              onReload={async () => {
                const latest = await read.refetch();
                if (!latest.data || latest.isError) throw latest.error;
                setEditing({ resource: editing.resource, view: latest.data });
              }}
              onClose={() => setEditing(null)}
              onSaved={() => {
                setEditing(null);
                setSaved(true);
                void client.invalidateQueries({ queryKey: [...platformKeys.resources, tenantId] });
              }}
            />
          )}
        </div>
      )}
    </PlatformPage>
  );
}

const UNPAID: Readonly<Record<DelinquencyStage, string>> = {
  grace: 'Payment failed',
  restricted: 'Restricted for nonpayment',
  closed: 'Closed for nonpayment',
  review: 'Awaiting your review',
};

/** How far the workspace's unpaid renewal has gone, and its dates from the original due time; nothing here acts on it. */
export function Unpaid({ unpaid }: { unpaid: SubscriptionDelinquency }) {
  const at = (instant: string) => fmtInstant(Date.parse(instant));
  if (unpaid.settled_at) return null;
  return (
    <section aria-label="Unpaid renewal" className="grid gap-2 rounded-lg border border-[var(--border)] p-3 sm:p-[18px]">
      <h2 className="m-0 text-[14px] font-semibold">Unpaid renewal · {UNPAID[unpaid.stage]}</h2>
      <KeyValueList
        items={[
          { label: 'Due', value: at(unpaid.due_at) },
          { label: 'Restricted', value: at(unpaid.restricts_at) },
          { label: 'Closed', value: at(unpaid.closes_at) },
          { label: 'Operator review', value: at(unpaid.review_at) },
        ]}
      />
      {unpaid.stage === 'review' && <p className="m-0 text-[13px] text-[var(--muted)]">Self-service recovery ended. Nothing was erased.</p>}
    </section>
  );
}

/** The workspace's current billing period, as its own administrators see it. */
function Subscription({ term }: { term: SubscriptionTerm }) {
  const { plan, usage } = term;
  const { currency } = plan.pricing;
  return (
    <section aria-label="Subscription" className="grid gap-2 rounded-lg border border-[var(--border)] p-3 sm:p-[18px]">
      <h2 className="m-0 text-[14px] font-semibold">Subscription · {plan.label}</h2>
      <KeyValueList
        items={[
          { label: 'Billing period', value: `${fmtInstant(Date.parse(term.starts_at))} to ${fmtInstant(Date.parse(term.ends_at))}` },
          { label: 'Included left', value: usage ? `${fmtCapacity(usage.remaining_bytes)} of ${fmtCapacity(term.included_bytes)}` : 'Not measured yet' },
          { label: 'Past allowance', value: usage ? fmtMoney(usage.excess_amount, currency) : 'Not measured yet' },
          { label: 'Paid before tax', value: `${fmtExact(term.paid_amount, currency)} of ${fmtExact(term.base_amount, currency)}` },
          { label: 'Total before tax', value: usage ? fmtMoney(usage.total_amount, currency) : 'Not measured yet' },
          ...(term.scheduled ? [{ label: 'At renewal', value: term.scheduled.plan.label }] : []),
        ]}
      />
    </section>
  );
}

function nextMonth(): Date {
  const now = new Date();
  return new Date(Date.UTC(now.getUTCFullYear(), now.getUTCMonth() + 1, 1));
}

/** One resource's use against the limit in force. */
function Limit({
  view,
  resource,
  editing,
  onEdit,
}: {
  view: OperatorResourcesView;
  resource: BudgetedResource;
  editing: boolean;
  onEdit: () => void;
}) {
  const limiting = view.budgets.find((budget) => budget.resource === resource && budget.limiting);
  const period = limiting ? limiting.period : limitPeriod(view, resource);
  const used = usedBytes(view, resource, period, limiting?.origin);
  const measured = resource === 'object_storage' ? view.usage.storage?.measured_at : ingressFor(view, period, limiting?.origin)?.measured_at;
  const [state, ink] = limiting ? STATE[limiting.state] : ['No limit', 'text-[var(--muted)]'];
  const share = limiting && used !== null && limiting.state !== 'not_measured' ? Math.min(100, (Number(used) / Number(limiting.limit_bytes)) * 100) : 0;
  const title = titleOf(resource, period);
  const Icon = resource === 'object_storage' ? Database : Activity;

  return (
    <button
      type="button"
      aria-label={`Edit ${title.toLowerCase()} limit`}
      aria-pressed={editing}
      onClick={onEdit}
      className={cn(
        'grid w-full cursor-pointer gap-2.5 rounded-lg border bg-transparent p-3 text-left text-[14px] text-[var(--text)] sm:p-[18px]',
        FOCUS,
        editing ? 'border-[var(--declare)] bg-[var(--selected)]' : 'border-[var(--border)] hover:bg-[var(--surface-hover)]',
      )}
    >
      <span className="flex items-center gap-2">
        <Icon size={17} aria-hidden="true" className="shrink-0" />
        <b className="font-semibold">{title}</b>
        <span className={cn('ml-auto', ink)}>{state}</span>
      </span>
      <span aria-hidden="true" className="my-1 block h-1.5 overflow-hidden rounded-full bg-[var(--border)]">
        <span className="block h-full rounded-full bg-[var(--declare)]" style={{ width: `${share}%` }} />
      </span>
      <span className="flex flex-wrap items-center justify-between gap-x-3 gap-y-1">
        <span>
          {used === null ? 'Usage unavailable' : fmtCapacity(used)}
          {limiting && ` ${used === null ? '·' : 'of'} ${fmtCapacity(limiting.limit_bytes)}${used === null ? ' limit' : ''}`}
        </span>
        <span className="text-[13px] text-[var(--muted)]">{measured ? measuredAt(measured) : 'Not measured yet'}</span>
      </span>
      <span className="mt-1 flex items-center justify-between gap-3 border-t border-[var(--border)] pt-3 text-[13px] text-[var(--declare)]">
        {limiting ? SOURCE[limiting.origin] : 'No limit set'}
        <span className="flex items-center gap-1.5">
          {editing ? (
            'Editing'
          ) : (
            <>
              Edit limit <ChevronRight size={14} aria-hidden="true" />
            </>
          )}
        </span>
      </span>
    </button>
  );
}

/** What a change leaves available, and whether that is good news. */
function consequence(resource: BudgetedResource, after: Outcome | null): readonly [boolean, string] {
  if (!after) return [true, 'No limit will apply after refresh.'];
  if (after.left === null) return [false, 'Usage is out of date. Available capacity is unknown.'];
  if (after.left > 0n) return [true, `${fmtCapacity(after.left)} available after refresh at current usage.`];
  if (!after.rejects) return [false, 'Use is past this limit, which reports and does not block.'];
  if (after.origin === 'tenant') {
    const work = resource === 'object_storage' ? 'new objects' : 'ingress';
    return [false, `The workspace budget still blocks ${work}. A workspace admin can review that budget.`];
  }
  return [false, 'New writes will be blocked after policy refresh. Existing data stays intact.'];
}

function Editor({
  tenantId,
  view,
  resource,
  onReload,
  onClose,
  onSaved,
}: {
  tenantId: string;
  view: OperatorResourcesView;
  resource: BudgetedResource;
  onReload: () => Promise<void>;
  onClose: () => void;
  onSaved: () => void;
}) {
  const send = useSend();
  const period = limitPeriod(view, resource);
  const plan = budgetOf(view, resource, 'plan');
  const override = budgetOf(view, resource, 'operator');
  const replaces = plan && (plan.period ?? null) === period ? plan : undefined;
  const start = override ?? plan;
  const [draft, setDraft] = useState(start ? gibText(start.limit_bytes) : '');
  const [removing, setRemoving] = useState(false);
  const [conflict, setConflict] = useState(false);
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<ShownProblem | null>(null);

  const removal = removing && override !== undefined;
  const typed = parseGib(draft);
  const bytes = removal ? null : typed;
  const refused =
    !removal &&
    (typed === null || (override && BigInt(typed) === BigInt(override.limit_bytes)) || (replaces && BigInt(typed) <= BigInt(replaces.limit_bytes)));
  const before = view.budgets.find((budget) => budget.resource === resource && budget.limiting);
  const after = refused ? null : outcomeOf(view, resource, bytes);
  const [good, text] = refused
    ? [false, `Enter a ${replaces ? 'higher total than the plan allowance' : 'total above zero'}, different from the current limit.`]
    : consequence(resource, after);
  const title = titleOf(resource, period);
  const place =
    resource === 'object_storage' ? 'Current retained objects' : `${period === 'calendar_day_utc' ? `${DAY.format(new Date())}, ` : ''}${MONTH.format(new Date())} · UTC`;

  async function apply(event: FormEvent) {
    event.preventDefault();
    if (refused) return;
    setBusy(true);
    setProblem(null);
    try {
      const done = await send(
        {
          title: removal ? 'Confirm and remove override' : 'Confirm and apply override',
          effect: removal ? (
            <>
              This removes the platform’s {title.toLowerCase()} limit for <b>{view.display_name}</b>. Usage stays unchanged.
            </>
          ) : (
            <>
              This sets the platform’s {title.toLowerCase()} limit for <b>{view.display_name}</b> to {fmtCapacity(typed ?? 0)} total. Usage stays unchanged.
            </>
          ),
        },
        () => putTenantResources(tenantId, { expected_revision: view.revision, resources: withLimit(view, resource, bytes) }),
      );
      if (done) onSaved();
    } catch (cause) {
      const shown = shownProblem(cause);
      if (shown.code === 'WYRD_SPEC_409_CONFLICT') setConflict(true);
      else setProblem(shown);
    } finally {
      setBusy(false);
    }
  }

  async function reload() {
    setBusy(true);
    setProblem(null);
    try {
      await onReload();
      setConflict(false);
    } catch (cause) {
      setProblem(shownProblem(cause));
    } finally {
      setBusy(false);
    }
  }

  const rows = [
    ...(plan ? [['Plan allowance', fmtCapacity(plan.limit_bytes) + (replaces ? '' : plan.period === 'calendar_day_utc' ? ' per day' : ' per month')]] : []),
    ['Platform override', override ? fmtCapacity(override.limit_bytes) : 'None'],
    ['Workspace budget', budgetText(budgetOf(view, resource, 'tenant'), period)],
  ];

  return (
    <section aria-label={`${title} limit`} className="min-w-0 rounded-lg border border-[var(--border)] px-4 py-[18px] sm:px-5">
      <div className="flex items-center justify-between gap-3">
        <h2 className="m-0 text-[16px] font-semibold">{title}</h2>
        <Button type="button" variant="ghost" size="xs" className="w-7 px-0" aria-label="Close editor" disabled={busy} onClick={onClose}>
          <X size={16} aria-hidden="true" />
        </Button>
      </div>
      <p className="m-0 mt-1 text-[13px] text-[var(--muted)] [overflow-wrap:anywhere]">
        {view.display_name} · {place}
      </p>
      <dl className="m-0 mt-4">
        {rows.map(([label, value]) => (
          <div key={label} className="flex min-h-[37px] items-center justify-between gap-4 border-b border-[var(--border)] text-[14px]">
            <dt className="text-[var(--muted)]">{label}</dt>
            <dd className="m-0 text-right font-medium">{value}</dd>
          </div>
        ))}
      </dl>
      {conflict ? (
        <Notice tone="warn" className="mt-5" title="Policy changed · Nothing saved" detail="Reload the latest limits and review your change again.">
          <Button type="button" className="mt-2" disabled={busy} onClick={() => void reload()}>
            {busy ? 'Reloading…' : 'Reload policy'}
          </Button>
        </Notice>
      ) : (
        <form noValidate className="mt-5 grid gap-3.5" onSubmit={(event) => void apply(event)}>
          {override && (
            <div className="flex items-center justify-between gap-3 text-[14px]">
              <b className="font-semibold">{removal ? (plan ? 'Restore plan allowance' : 'Remove platform limit') : 'Change override'}</b>
              <button type="button" className={LINK} disabled={busy} onClick={() => setRemoving(!removal)}>
                {removal ? 'Edit instead' : 'Remove override'}
              </button>
            </div>
          )}
          {!removal && (
            <Field label="New platform limit (GiB)" hint={replaces ? 'Enter the total limit, including the existing allowance.' : 'Enter the total limit.'}>
              <Input
                autoFocus
                inputMode="decimal"
                autoComplete="off"
                value={draft}
                disabled={busy}
                onChange={(event) => setDraft(event.currentTarget.value)}
              />
            </Field>
          )}
          <div aria-live="polite" className="grid gap-2 rounded-md bg-[var(--surface-2)] p-3.5 text-[14px]">
            <p className="m-0 flex flex-wrap items-center gap-2">
              Effective limit
              <span className="ml-auto flex items-center gap-2">
                <b className="font-semibold">{before ? fmtCapacity(before.limit_bytes) : 'None'}</b>
                <ArrowRight size={16} role="img" aria-label="becomes" />
                <b className="text-[16px] font-semibold text-[var(--declare)]">{refused ? '—' : after ? fmtCapacity(after.limit) : 'None'}</b>
              </span>
            </p>
            <p className={cn('m-0 flex items-start gap-2 text-[13px]', good ? 'text-[var(--ok-text)]' : 'text-[var(--warn-text)]')}>
              {good ? (
                <CircleCheck size={16} aria-hidden="true" className="mt-0.5 shrink-0" />
              ) : (
                <CircleAlert size={16} aria-hidden="true" className="mt-0.5 shrink-0" />
              )}
              {text}
            </p>
          </div>
          <p className="m-0 text-[13px] text-[var(--muted)]">
            Usage stays unchanged. {plan && 'Plan and pricing stay unchanged. '}
            {!removal && 'Applies until removed.'}
          </p>
          {problem && <ProblemNotice problem={problem} />}
          <div className="flex justify-end gap-2">
            <Button type="button" disabled={busy} onClick={onClose}>
              Cancel
            </Button>
            <Button type="submit" variant="primary" disabled={busy || refused}>
              {busy ? 'Saving…' : removal ? 'Remove override' : 'Apply override'}
            </Button>
          </div>
        </form>
      )}
      {conflict && problem && <ProblemNotice problem={problem} />}
    </section>
  );
}
