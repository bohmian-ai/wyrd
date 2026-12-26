import { expect, test } from 'vitest';
import type { GatewayBudget, GatewayFallbackPolicy, GatewayQuotaView } from '@spa/generated/contracts';
import { fmtExact, fmtMoney } from '@spa/lib/format';
import { GATEWAY_WINDOWS, gatewayWindowOf, gatewayWindowRange, parseGatewaySearch } from '@spa/lib/investigation';
import {
  budgetKey,
  budgetQuota,
  captureWrite,
  capturedFields,
  coverage,
  coverageDraft,
  fallbackDrafts,
  fallbackPolicy,
  hasOtherRates,
  isBudgetAmount,
  isExhausted,
  namedPrincipals,
  parseModelAddress,
  perMillion,
  periodReset,
  resolveSubject,
  type FallbackDraft,
} from './policy';

const budget = (change: Partial<GatewayBudget> = {}): GatewayBudget => ({
  subject: { principal: { principal_id: 'p1' } },
  target: 'all',
  period: 'calendar_month_utc',
  amount: '10',
  currency: 'USD',
  on_exhaustion: 'allow_and_report',
  ...change,
});

test('two budgets collide only on the same subject, target and period', () => {
  const key = budgetKey(budget());
  expect(budgetKey(budget({ amount: '99', on_exhaustion: 'reject' }))).toBe(key);
  const others = [
    budget({ period: 'calendar_day_utc' }),
    budget({ subject: 'tenant' }),
    // A role may be named like a principal, and a deployment like "all".
    budget({ subject: { role: { role_name: 'p1' } } }),
    budget({ target: { deployment: { deployment: 'all' } } }),
    budget({ target: { deployment: { deployment: 'a' } } }),
    budget({ target: { model: { model: { deployment: 'a', model: 'b' } } } }),
  ].map(budgetKey);
  expect(new Set([key, ...others]).size).toBe(others.length + 1);
});

test('a budget reads only the quota of its own subject, target and period', () => {
  const quota = (change: Partial<GatewayBudget>, consumed: string): GatewayQuotaView => {
    const { subject, target, period } = budget(change);
    return { scope: { budget: { subject, target, period } }, approximate: true, limit: '10', measure: 'spend', consumed };
  };
  const quotas = [quota({ period: 'calendar_day_utc' }, '1'), quota({}, '7')];
  expect(budgetQuota(quotas, budget())?.consumed).toBe('7');
  expect(budgetQuota(quotas, budget({ subject: 'tenant' }))).toBeUndefined();
});

test('a budget is exhausted once its known cost reaches it, to the last digit', () => {
  const exhausted = (amount: string, consumed: string | null) =>
    isExhausted(budget({ amount }), { scope: { budget: budget({ amount }) }, approximate: true, limit: amount, measure: 'spend', consumed });
  expect(exhausted('100000.000000000001', '100000')).toBe(false);
  expect(exhausted('100000.000000000001', '100000.000000000001')).toBe(true);
  expect(exhausted('100000', '100000.000000000001')).toBe(true);
  expect(exhausted('9007199254740993', '9007199254740992')).toBe(false);
  // Longer text is not a larger amount.
  expect(exhausted('10', '9.75')).toBe(false);
  expect(exhausted('0.5', '0.49')).toBe(false);
  expect(exhausted('10', null)).toBe(false);
  expect(isExhausted(budget(), undefined)).toBe(false);
});

test('a budget amount is a positive plain decimal of any precision', () => {
  expect(['1', '0.01', '5000.50', '0.000001'].every(isBudgetAmount)).toBe(true);
  expect(['', '0', '0.00', '-1', '0.000000', '1e3', '1.', '.5', '1,000', 'NaN'].some(isBudgetAmount)).toBe(false);
});

test('a period resets at the next UTC midnight or month', () => {
  const at = new Date('2026-12-31T23:59:59Z');
  expect(periodReset('calendar_day_utc', at).toISOString()).toBe('2027-01-01T00:00:00.000Z');
  expect(periodReset('calendar_month_utc', new Date('2026-12-05T00:00:00Z')).toISOString()).toBe('2027-01-01T00:00:00.000Z');
});

test('a coverage draft round-trips each subject and target, and an incomplete one names neither', () => {
  const rules = [
    budget({ subject: 'tenant' }),
    budget({ subject: { role: { role_name: 'eng' } }, target: { deployment: { deployment: 'a' } } }),
    budget({ target: { model: { model: { deployment: 'a', model: 'org/b' } } } }),
  ];
  for (const { subject, target } of rules) {
    expect(coverage(coverageDraft({ subject, target }))).toEqual({ subject, target });
  }
  const empty = coverageDraft(null);
  expect(coverage({ ...empty, who: 'service', what: 'model', model: 'nodeployment' })).toEqual({ subject: null, target: null });
});

test('a stored principal is neither a User nor a Service account until it is found, and can be saved either way', () => {
  const unresolved = resolveSubject(coverageDraft(budget()), [{ principal_id: 'p2', kind: 'user', label: 'Other' }]);
  expect(unresolved.who).toBe('unresolved');
  expect(coverage(unresolved).subject).toEqual(budget().subject);
  for (const kind of ['user', 'service'] as const) {
    const resolved = resolveSubject(unresolved, [{ principal_id: 'p1', kind, label: 'Ada' }]);
    expect([resolved.who, coverage(resolved).subject]).toEqual([kind, budget().subject]);
  }
});

test('the principals to name are those the policies use, each once', () => {
  expect(namedPrincipals({ limits: [{ subject: { principal: { principal_id: 'p2' } }, target: 'all' }], budgets: [budget(), budget(), budget({ subject: 'tenant' })] })).toEqual(['p2', 'p1']);
});

test('a model address keeps every slash after the deployment', () => {
  expect(parseModelAddress(' prod/org/llama ')).toEqual({ deployment: 'prod', model: 'org/llama' });
  expect(['', 'prod', '/m', 'prod/'].map(parseModelAddress)).toEqual([null, null, null, null]);
});

test('a stored fallback policy survives editing unchanged, in order', () => {
  const policy: GatewayFallbackPolicy = {
    rules: [
      { scope: 'global', candidates: [{ deployment: 'b', model: 'm' }, { deployment: 'a', model: 'm' }] },
      { scope: { operation: { operation: 'embeddings' } }, candidates: [{ deployment: 'a', model: 'e' }] },
      { scope: { model: { model: { deployment: 'a', model: 'm' } } }, candidates: [{ deployment: 'b', model: 'm' }] },
    ],
  };
  expect(fallbackPolicy(fallbackDrafts(policy))).toEqual({ policy });
});

test('a fallback draft is refused at the rule that breaks it', () => {
  const rule = (change: Partial<FallbackDraft> = {}): FallbackDraft => ({ scope: 'model', model: 'a/m', candidates: ['b/m'], ...change });
  const refused = (...rules: FallbackDraft[]) => {
    const result = fallbackPolicy(rules);
    return 'reason' in result ? [result.rule, result.reason] : null;
  };
  expect(refused(rule(), rule({ candidates: ['c/m'] }))).toEqual([1, 'Another rule already covers these calls.']);
  expect(refused(rule({ model: 'a' }))).toEqual([0, 'Name the model as deployment/model.']);
  expect(refused(rule({ candidates: [] }))).toEqual([0, 'Add a candidate, or remove the rule.']);
  expect(refused(rule({ candidates: ['b/m', ''] }))).toEqual([0, 'Name every candidate as deployment/model.']);
  expect(refused(rule({ candidates: ['b/m', 'b/m'] }))).toEqual([0, 'A candidate is listed twice.']);
  expect(refused(rule({ candidates: ['b/m', 'a/m'] }))).toEqual([0, 'A model cannot fall back to itself.']);
});

test('a rate reads per million tokens whatever its unit, at its lowest tier', () => {
  const rates = [
    { dimension: 'input_tokens', unit: '1m_tokens', price: '5', min_input_tokens: 200_000 },
    { dimension: 'input_tokens', unit: 'tokens', price: '0.0000024' },
    { dimension: 'output_tokens', unit: '1k_tokens', price: '0' },
    { dimension: 'cache_read_input_tokens', unit: 'requests', price: '9' },
  ];
  expect(['input_tokens', 'output_tokens', 'cache_read_input_tokens'].map((each) => perMillion(rates, each))).toEqual(['2.4', '0', null]);
  expect(hasOtherRates(rates)).toBe(true);
  expect(hasOtherRates(rates.slice(2, 3))).toBe(false);
});

test('a price keeps every digit when it becomes one per million tokens', () => {
  const rate = (unit: string, price: string) => perMillion([{ dimension: 'input_tokens', unit, price }], 'input_tokens');
  expect(rate('tokens', '0.0000012345678901234567')).toBe('1.2345678901234567');
  expect(rate('1k_tokens', '1234567890.12345')).toBe('1234567890123.45');
  expect(rate('1m_tokens', '1234567890123.4567')).toBe('1234567890123.4567');
  expect(rate('tokens', '12')).toBe('12000000');
});

test('an amount somebody set is shown with every digit', () => {
  expect([fmtExact('10.005', 'USD'), fmtExact('0.0000004', 'USD'), fmtExact('5000', 'USD'), fmtExact('1234567890123.4567')]).toEqual([
    '$10.005',
    '$0.0000004',
    '$5,000.00',
    '1,234,567,890,123.4567',
  ]);
});

test('money keeps the digits of a small amount and only cents of a large one', () => {
  expect([fmtMoney('566.7711', 'USD'), fmtMoney('0.003', 'USD'), fmtMoney('0', 'USD')]).toEqual(['$566.77', '$0.003', '$0.00']);
  // Only nothing reads as nothing, and a large amount passes through no float.
  expect([fmtMoney('0.0000001', 'USD'), fmtMoney('9007199254740993.01', 'USD')]).toEqual(['$0.0000001', '$9,007,199,254,740,993.01']);
});

test('each usage window ends at the close of its current bucket', () => {
  const now = Date.parse('2026-12-17T14:32:00Z');
  for (const window of GATEWAY_WINDOWS) {
    const range = gatewayWindowRange(window, now);
    expect(gatewayWindowOf(range)).toBe(window);
    expect(Date.parse(range.to)).toBeGreaterThanOrEqual(now);
    expect(Date.parse(range.to) - now).toBeLessThan(window.bucketMs);
  }
});

test('a Gateway link carries only what its page reads', () => {
  const day = { from: '2026-12-16T15:00:00Z', to: '2026-12-17T15:00:00Z' };
  expect(parseGatewaySearch({ tab: 'overview', ...day, deployment: 'a' })).toMatchObject({ ok: true, value: { ...day, deployment: 'a' } });
  expect(parseGatewaySearch({ tab: 'pricing', model: 'a/m', before: day.from })).toMatchObject({ ok: true });
  for (const raw of [
    { tab: 'overview', from: day.from, to: '2026-12-17T14:00:00Z' },
    { tab: 'deployments', ...day },
    { tab: 'controls', section: 'other' },
    { tab: 'pricing', before: day.from },
    { tab: 'other' },
  ]) {
    expect(parseGatewaySearch(raw), JSON.stringify(raw)).toMatchObject({ ok: false });
  }
});

test('capture records exactly the chosen content, and Disabled reads as none', () => {
  expect(capturedFields({ mode: 'disabled', payload_fields: [], version: 1 })).toEqual([]);
  expect(capturedFields({ mode: 'payload', payload_fields: ['response'], version: 2 })).toEqual(['response']);
  expect(captureWrite([])).toEqual({ mode: 'metadata', payload_fields: [] });
  expect(captureWrite(['request'])).toEqual({ mode: 'payload', payload_fields: ['request'] });
});
