// Sample Usage and Billing values. Every number here is illustrative: the plan, allowance and prices are not a
// settled catalog. Accepted ingress is uncompressed bytes counted once, when Wyrd accepts the data.
import { seeded } from './format.js';

const DAY = 86_400_000;
/** Usage is counted through this instant; today (24 Nov) is partial. */
export const COUNTED_THROUGH = Date.UTC(2026, 10, 24, 13, 0);
export const REFRESHED_MINUTES_AGO = 6;

export const SOURCES = [
  { key: 'telemetry', label: 'Bifrost telemetry', counts: 'Spans, logs and metrics accepted by ingest' },
  { key: 'evidence', label: 'Verification evidence', counts: 'Evidence that verification runs retain' },
  { key: 'capture', label: 'Gateway capture', counts: 'Prompts and responses LLM Gateway captures' },
  { key: 'uploads', label: 'File and artifact uploads', counts: 'Each file at its uploaded length; archives are not unpacked' },
];

function period(key, year, month, days, counted, scale, seed) {
  const r = seeded(seed);
  const start = Date.UTC(year, month, 1);
  const dayList = Array.from({ length: days }, (_, d) => start + d * DAY);
  const partialDay = counted < days ? counted - 1 : -1;
  const values = Object.fromEntries(SOURCES.map(({ key: k }) => [k, []]));
  for (let d = 0; d < days; d++) {
    const weekend = [0, 6].includes(new Date(dayList[d]).getUTCDay());
    const share = d === partialDay ? 13 / 24 : 1;
    const day = (base) => (d < counted ? Math.round(base * share) : null);
    values.telemetry.push(day(scale * 11.2e9 * (weekend ? 0.68 : 0.86 + 0.28 * r())));
    values.evidence.push(day(scale * (1.4e9 + 1.1e9 * r()) * (weekend ? 0.5 : 1)));
    values.capture.push(day(scale * (0.55e9 + 0.5e9 * r()) * (weekend ? 0.6 : 1)));
    values.uploads.push(day(r() < 0.25 ? 2.2e9 + 3.8e9 * r() : 0.08e9 + 0.4e9 * r()));
  }
  const totals = Object.fromEntries(SOURCES.map(({ key: k }) => [k, values[k].reduce((a, v) => a + (v ?? 0), 0)]));
  const total = Object.values(totals).reduce((a, v) => a + v, 0);
  return { key, start, end: start + days * DAY, days: dayList, partialDay, values, totals, total, open: counted < days };
}

export const PERIODS = [
  period('2026-11', 2026, 10, 30, 24, 1, 11),
  period('2026-10', 2026, 9, 31, 31, 0.96, 10),
  period('2026-09', 2026, 8, 30, 30, 1.3, 9),
];

/** Physical retained storage today, all periods: compressed bytes on object storage, not ingress. */
export const RETAINED = { physical: 41_823_446_018, logical: 329_604_118_552 };

/** Sample SaaS plan. The allowance and policy are presentation of an enterprise plan, not enforced by this UI. */
export const PLAN = {
  name: 'Team',
  version: '2026-10',
  allowance: 500e9,
  currency: 'USD',
  base: 400,
  overagePerGB: 0.3,
};

/**
 * The same periods under a hard cap: once a period's accepted ingress reaches the allowance, Wyrd refuses new ingress
 * until the next period, so the rest is never accepted or counted. The crossing day is cut to the allowance across
 * its sources; later days accept nothing. `capReached` is that day.
 */
function capped(p) {
  let sum = 0;
  let capReached = null;
  const values = Object.fromEntries(SOURCES.map(({ key }) => [key, [...p.values[key]]]));
  p.days.forEach((day, d) => {
    const today = SOURCES.reduce((a, { key }) => a + (values[key][d] ?? 0), 0);
    if (values.telemetry[d] === null || sum + today <= PLAN.allowance) { sum += today; return; }
    const share = capReached === null ? (PLAN.allowance - sum) / today : 0;
    capReached ??= day;
    for (const { key } of SOURCES) values[key][d] = Math.floor(values[key][d] * share);
    sum += SOURCES.reduce((a, { key }) => a + values[key][d], 0);
  });
  const totals = Object.fromEntries(SOURCES.map(({ key }) => [key, values[key].reduce((a, v) => a + (v ?? 0), 0)]));
  return { ...p, values, totals, total: Object.values(totals).reduce((a, v) => a + v, 0), capReached };
}
const CAPPED = PERIODS.map(capped);

/** Usage periods as the workspace's plan records them: capped only under a SaaS hard cap. */
export const periodsFor = (policy) => (policy === 'hard-cap' ? CAPPED : PERIODS);

export function estimate(p, policy) {
  const over = Math.max(0, p.total - PLAN.allowance);
  const overGB = over / 1e9;
  const overage = policy === 'overage' ? Math.round(overGB * PLAN.overagePerGB * 100) / 100 : 0;
  return { over, overGB, overage, total: PLAN.base + overage };
}

export function invoices(policy) {
  const closed = periodsFor(policy).filter((p) => !p.open).map((p) => {
    const e = estimate(p, policy);
    return {
      id: `INV-${p.key}`,
      period: p,
      issued: p.end + 2 * DAY,
      status: 'paid',
      due: p.end + 16 * DAY,
      lines: [
        { label: `${PLAN.name} plan, ${PLAN.version}`, amount: PLAN.base },
        ...(e.over > 0 && policy === 'overage' ? [{ label: `Ingress beyond allowance, ${e.overGB.toFixed(2)} GB × $${PLAN.overagePerGB.toFixed(2)}`, amount: e.overage }] : []),
      ],
      total: e.total,
    };
  });
  return [...closed, { id: 'INV-2026-08', period: { key: '2026-08', start: Date.UTC(2026, 7, 1), end: Date.UTC(2026, 8, 1), total: 471_208_330_114 }, issued: Date.UTC(2026, 8, 3), status: 'paid', due: Date.UTC(2026, 8, 17), lines: [{ label: `${PLAN.name} plan, 2026-07`, amount: PLAN.base }], total: PLAN.base }];
}

export const PAYMENT = { brand: 'Visa', last4: '4242', expires: '08/2028', contact: 'billing@example.com' };
