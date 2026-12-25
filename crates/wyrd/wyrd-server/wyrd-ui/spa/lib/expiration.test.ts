import { expect, test } from 'vitest';
import type { TableExpirationView } from '@spa/generated/contracts';
import { fmtHorizon, retentionSource } from './expiration';

const days = (amount: number) => ({ amount, unit: 'days' as const });
const months = (amount: number) => ({ amount, unit: 'months' as const });
const table = (over: Partial<TableExpirationView>): TableExpirationView => ({
  namespace: 'bifrost.datasets',
  name: 'events',
  owner: 'tenant',
  ...over,
});

test('a retention period agrees with its amount', () => {
  expect([days(1), days(400), months(1)].map(fmtHorizon)).toEqual(['1 day', '400 days', '1 month']);
});

test('the rule that decided the period in force is named, including a bound that overrides the choice', () => {
  const rule = (horizon: TableExpirationView['effective']) => ({ horizon, updated_at: '2026-12-01T00:00:00Z' });
  const label = (over: Partial<TableExpirationView>) => retentionSource(table(over)).label;
  expect(label({})).toBe('No rule');
  expect(label({ policy: rule(days(30)), tenant_default: days(90), effective: days(30) })).toBe('Table rule');
  expect(label({ policy: rule(null), tenant_default: days(90), effective: null })).toBe('Table rule');
  expect(label({ tenant_default: days(90), default: months(13), effective: days(90) })).toBe('Workspace default');
  expect(label({ default: months(13), minimum: months(13), effective: months(13) })).toBe('Table default');
  expect(label({ tenant_default: days(90), minimum: months(13), effective: months(13) })).toBe('Minimum 13 months');
  expect(label({ policy: rule(null), ceiling: days(60), effective: days(60) })).toBe('Maximum 60 days');
  expect(label({ owner: 'deployment', default: days(7), effective: days(7) })).toBe('Deployment');
});
