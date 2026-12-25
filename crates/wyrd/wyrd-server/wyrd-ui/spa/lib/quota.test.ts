import { describe, expect, it } from 'vitest';
import type { OperatorResourcesView, ResourceBudgetStatus } from '@spa/generated/contracts';
import { fmtCapacity, gibText, outcomeOf, parseGib, withLimit } from './quota';

const GIB = 1024 ** 3;

const ingress = (origin: ResourceBudgetStatus['origin'], gib: number, over: Partial<ResourceBudgetStatus> = {}): ResourceBudgetStatus => ({
  resource: 'bifrost_ingress',
  origin,
  period: 'calendar_month_utc',
  limit_bytes: gib * GIB,
  on_exhaustion: 'reject',
  in_effect: true,
  limiting: false,
  state: 'within',
  ...over,
});

const month = { from: '2026-12-01T00:00:00Z', to: '2027-01-01T00:00:00Z', measured_at: '2026-12-18T14:02:00Z', provisional: true };

const view = (budgets: ResourceBudgetStatus[], resources: OperatorResourcesView['resources'] = { retention: [] }): OperatorResourcesView => ({
  tenant_id: '01890000-0000-7000-8000-000000000001',
  display_name: 'Northstar',
  revision: '01890000-0000-7000-8000-000000000002',
  effective_from: '2026-12-01T00:00:00Z',
  resources,
  budgets,
  usage: { ingress_day: { ...month, bytes: GIB }, ingress_month: { ...month, bytes: 5 * GIB }, storage: null },
});

describe('a platform limit', () => {
  it('replaces the plan allowance as a total and gives it back when removed', () => {
    const held = view([ingress('plan', 5, { state: 'rejected' })]);
    expect(outcomeOf(held, 'bifrost_ingress', 8 * GIB)).toEqual({ origin: 'operator', limit: BigInt(8 * GIB), rejects: true, left: BigInt(3 * GIB) });
    expect(outcomeOf(held, 'bifrost_ingress', null)).toMatchObject({ origin: 'plan', left: 0n });
  });

  it('counts a plan’s allowance over the subscription’s cycle and an override over the month', () => {
    const calendar = view([ingress('plan', 5)]);
    const held = { ...calendar, usage: { ...calendar.usage, ingress_cycle: { ...month, bytes: 4 * GIB } } };
    expect(outcomeOf(held, 'bifrost_ingress', null)).toMatchObject({ origin: 'plan', left: BigInt(GIB) });
    expect(outcomeOf(held, 'bifrost_ingress', 8 * GIB)).toMatchObject({ origin: 'operator', left: BigInt(3 * GIB) });
  });

  it('never lifts a tighter workspace budget', () => {
    const held = view([ingress('tenant', 5), ingress('plan', 5)]);
    expect(outcomeOf(held, 'bifrost_ingress', 8 * GIB)).toMatchObject({ origin: 'tenant', left: 0n });
  });

  it('reports capacity as unknown, never zero, when use is not measured', () => {
    const stale = view([ingress('plan', 5, { state: 'not_measured' })]);
    expect(outcomeOf(stale, 'bifrost_ingress', 8 * GIB)).toMatchObject({ origin: 'operator', left: null });
    expect(outcomeOf(view([]), 'object_storage', null)).toBeNull();
  });

  it('lets a budget that refuses limit before a smaller one that only reports', () => {
    const held = view([ingress('tenant', 1, { on_exhaustion: 'allow_and_report' })]);
    expect(outcomeOf(held, 'bifrost_ingress', 8 * GIB)).toMatchObject({ origin: 'operator' });
  });

  it('changes only its own rule, in the period and with the action already in force', () => {
    const held = view([ingress('plan', 5, { period: 'calendar_day_utc', on_exhaustion: 'allow_and_report' })], {
      retention: [],
      member_limit: 50,
      object_storage: { bytes: 2n ** 60n, on_exhaustion: 'reject' },
    });
    expect(withLimit(held, 'bifrost_ingress', 8 * GIB)).toEqual({
      ...held.resources,
      bifrost_ingress: { period: 'calendar_day_utc', bytes: 8 * GIB, on_exhaustion: 'allow_and_report' },
    });
    expect(withLimit(held, 'object_storage', null)).toEqual({ ...held.resources, object_storage: null });
  });
});

it('reads and shows totals in GiB', () => {
  expect(['8', '0.75', ' .5 '].map(parseGib)).toEqual([8 * GIB, 0.75 * GIB, 0.5 * GIB]);
  expect(['', '0', '-1', '1e3', 'eight', '99999999'].map(parseGib)).toEqual([null, null, null, null, null, null]);
  expect([5 * GIB, 0.75 * GIB, 0, 2048].map(fmtCapacity)).toEqual(['5 GiB', '0.75 GiB', '0 GiB', '2.0 KiB']);
  expect(parseGib(gibText(1_234_567_890))).toBe(1_234_567_890);
});
