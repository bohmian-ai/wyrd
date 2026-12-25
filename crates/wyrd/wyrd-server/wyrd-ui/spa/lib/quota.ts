/**
 * What a change to one platform limit would do, worked out before it is sent.
 *
 * The server decides admission. This applies the same rules to one policy it
 * returned: the workspace's own budget always applies, and a platform limit
 * replaces the plan allowance of the same resource and period, as a total.
 */
import type {
  AccountingPeriod,
  BudgetExhaustionAction,
  BudgetedResource,
  IngressUsage,
  OperatorResourcesView,
  ResourceBudgetStatus,
  TenantResourcePolicyV1,
} from '@spa/generated/contracts';
import { fmtBytes, fmtNumber } from './format';

const GIB = 1024 ** 3;

/** A quantity of bytes as an administrator enters it → "5 GiB" / "0.75 GiB"; under a hundredth of a GiB, in its own unit. */
export function fmtCapacity(bytes: number | bigint): string {
  const gib = Number(bytes) / GIB;
  return gib === 0 || gib >= 0.01 ? `${fmtNumber(gib)} GiB` : fmtBytes(bytes);
}

/** A total typed in GiB as whole bytes, or `null` when it is not a positive amount the browser holds exactly. */
export function parseGib(text: string): number | null {
  if (!/^(\d+\.?\d*|\.\d+)$/.test(text.trim())) return null;
  const bytes = Math.round(Number(text) * GIB);
  return bytes > 0 && Number.isSafeInteger(bytes) ? bytes : null;
}

/** Bytes as the shortest GiB text that parses back to them. */
export const gibText = (bytes: number | bigint) => String(Number(bytes) / GIB);

/** `view`'s budget from one source, if it sets one. */
export function budgetOf(
  view: OperatorResourcesView,
  resource: BudgetedResource,
  origin: ResourceBudgetStatus['origin'],
): ResourceBudgetStatus | undefined {
  return view.budgets.find((budget) => budget.resource === resource && budget.origin === origin);
}

/** The period a platform limit on `resource` covers: its own, else the plan's, else the month; `null` for storage. */
export function limitPeriod(view: OperatorResourcesView, resource: BudgetedResource): AccountingPeriod | null {
  if (resource === 'object_storage') return null;
  const set = budgetOf(view, resource, 'operator') ?? budgetOf(view, resource, 'plan');
  return set?.period ?? 'calendar_month_utc';
}

/** What happens at a platform limit on `resource`: as it does now, else as the plan's does, else refusal. */
function limitAction(view: OperatorResourcesView, resource: BudgetedResource): BudgetExhaustionAction {
  const set = budgetOf(view, resource, 'operator') ?? budgetOf(view, resource, 'plan');
  return set?.on_exhaustion ?? 'reject';
}

/** The ingress a budget is held to: a plan's monthly allowance covers the subscription's own cycle, every other budget the UTC calendar. */
export function ingressFor(
  { usage }: OperatorResourcesView,
  period: AccountingPeriod | null | undefined,
  origin?: ResourceBudgetStatus['origin'],
): IngressUsage | null | undefined {
  if (period === 'calendar_day_utc') return usage.ingress_day;
  return (origin === 'plan' && usage.ingress_cycle) || usage.ingress_month;
}

/** Bytes used against `origin`'s budget over `period`, or `null` when they were never measured. */
export function usedBytes(
  view: OperatorResourcesView,
  resource: BudgetedResource,
  period: AccountingPeriod | null | undefined,
  origin?: ResourceBudgetStatus['origin'],
): bigint | null {
  const bytes = resource === 'object_storage' ? view.usage.storage?.standalone_bytes : ingressFor(view, period, origin)?.bytes;
  return bytes === undefined ? null : BigInt(bytes);
}

/** The whole set of platform rules with only `resource`'s limit replaced by `bytes`, or removed. */
export function withLimit(view: OperatorResourcesView, resource: BudgetedResource, bytes: number | null): TenantResourcePolicyV1 {
  if (resource === 'object_storage') {
    return { ...view.resources, object_storage: bytes === null ? null : { bytes, on_exhaustion: limitAction(view, resource) } };
  }
  const period = limitPeriod(view, resource) ?? 'calendar_month_utc';
  return { ...view.resources, bifrost_ingress: bytes === null ? null : { period, bytes, on_exhaustion: limitAction(view, resource) } };
}

/** The budget that would limit a resource after a change. */
export type Outcome = {
  readonly origin: ResourceBudgetStatus['origin'];
  readonly limit: bigint;
  /** Whether reaching the limit refuses new writes rather than only reporting them. */
  readonly rejects: boolean;
  /** Bytes still available, or `null` when current use is not known. */
  readonly left: bigint | null;
};

/** What would limit `resource` with a platform limit of `bytes`, or with none; `null` when nothing would. */
export function outcomeOf(view: OperatorResourcesView, resource: BudgetedResource, bytes: number | null): Outcome | null {
  const period = limitPeriod(view, resource);
  const set = (origin: ResourceBudgetStatus['origin']) => budgetOf(view, resource, origin);
  const plan = set('plan');
  const candidates = [
    set('tenant'),
    bytes === null ? undefined : { origin: 'operator' as const, period, limit_bytes: bytes, on_exhaustion: limitAction(view, resource) },
    plan && (bytes === null || (plan.period ?? null) !== period) ? plan : undefined,
  ].filter((budget) => budget !== undefined);
  const outcomes = candidates.map((budget): Outcome => {
    const covers = (each: ResourceBudgetStatus) => each.resource === resource && (each.period ?? null) === (budget.period ?? null);
    const measured = view.budgets.some((each) => covers(each) && each.state !== 'not_measured');
    const used = measured ? usedBytes(view, resource, budget.period, budget.origin) : null;
    const limit = BigInt(budget.limit_bytes);
    return {
      origin: budget.origin,
      limit,
      rejects: budget.on_exhaustion === 'reject',
      left: used === null ? null : used >= limit ? 0n : limit - used,
    };
  });
  // Refusing before reporting, then the least left; the workspace's own budget is first, so it wins a tie.
  return outcomes.reduce<Outcome | null>((least, each) => {
    if (!least || each.rejects !== least.rejects) return !least || each.rejects ? each : least;
    return (each.left ?? each.limit) < (least.left ?? least.limit) ? each : least;
  }, null);
}
