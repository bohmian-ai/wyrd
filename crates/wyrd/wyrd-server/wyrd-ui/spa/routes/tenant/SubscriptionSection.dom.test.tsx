// @vitest-environment jsdom
import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { afterEach, expect, test, vi } from 'vitest';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import type { BillingReceipt, BrowserSessionView, PendingSubscription, SubscriptionDelinquency, SubscriptionOffer, SubscriptionPlan, SubscriptionStatus, SubscriptionTerm } from '@spa/generated/contracts';
import { queryKeys } from '@spa/lib/queries';
import { SubscriptionSection } from './SubscriptionSection';

const GIB = 1024 ** 3;
const AT = '2026-01-16T12:00:00Z';
const PLAN: SubscriptionPlan = {
  name: 'metered',
  label: 'Metered',
  pricing: {
    currency: 'USD',
    base_fee: '1234567890123456.789',
    bifrost_ingress: { included_bytes: GIB, overage: { amount: '1.0049', per_bytes: GIB } },
  },
  resources: { retention: [] },
};
const TERM: SubscriptionTerm = {
  operation_id: '00000000-0000-4000-8000-000000000001',
  plan: PLAN,
  starts_at: '2026-01-01T00:00:00Z',
  ends_at: '2026-02-01T00:00:00Z',
  included_bytes: 62.5 * GIB,
  base_amount: '32',
  paid_amount: '32',
  checkout: { amount: '32', tax: null, total: null },
  usage: { accepted_bytes: 32 * GIB, remaining_bytes: 35.5 * GIB, excess_amount: '5', total_amount: '37', measured_at: AT },
  scheduled: null,
};
const OFFER: SubscriptionOffer = {
  plan: { ...PLAN, name: 'small', label: 'Small' },
  change: 'downgrade',
  amount_due: '0',
  added_bytes: 0,
  effective_at: TERM.ends_at,
  limits: { member_limit: 1, object_storage_bytes: 10 * GIB },
  shorter_retention: { amount: 7, unit: 'days' },
};
const STATUS: SubscriptionStatus = {
  policy_revision: '00000000-0000-4000-8000-000000000003',
  catalog_revision: 'r1',
  quoted_at: AT,
  offers: [],
  term: null,
  pending: null,
  invoice: null,
  credits: [],
  undercharge: null,
  limits: { member_limit: null, object_storage_bytes: null },
  delinquency: null,
  members: 8,
  standalone_bytes: 35 * GIB,
};

let unmount = async () => {};
afterEach(async () => {
  await unmount();
  vi.unstubAllGlobals();
});

/** The section showing `status`, and the text a reader sees. */
async function shown(status: Partial<SubscriptionStatus>, returned = false, readAt = Date.now()) {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  const session = { tenant: 'acme', principal_id: 'user-1' } as BrowserSessionView;
  const client = new QueryClient({ defaultOptions: { queries: { staleTime: Infinity, retry: false } } });
  client.setQueryData(queryKeys.subscription(session.tenant, session.principal_id), { ...STATUS, ...status }, { updatedAt: readAt });
  const host = document.createElement('div');
  const root = createRoot(host);
  unmount = async () => {
    await act(async () => root.unmount());
    client.clear();
  };
  await act(async () =>
    root.render(
      <QueryClientProvider client={client}>
        <SubscriptionSection session={session} returned={returned} />
      </QueryClientProvider>,
    ),
  );
  const button = (name: string) => [...host.querySelectorAll('button')].find((each) => each.textContent === name);
  const press = (name: string) => act(async () => button(name)?.click());
  return { host, button, press };
}

test.each<[string, Partial<SubscriptionStatus>]>([
  ['on offer', { offers: [{ ...OFFER, plan: PLAN }] }],
  ['scheduled', { term: { ...TERM, scheduled: { schedule_id: TERM.operation_id!, request_id: TERM.operation_id!, created_by: TERM.operation_id!, plan: PLAN, created_at: AT } } }],
  ['bought', { term: TERM }],
])('a plan %s shows every digit it charges', async (_, status) => {
  const { host } = await shown(status);
  expect(host.textContent).toContain(_ === 'scheduled' ? 'then $1.0049 per 1 GiB' : '$1,234,567,890,123,456.789');
  if (_ === 'on offer') expect(host.textContent).toContain('$1.0049 per 1 GiB');
});

test('only the administrator who started a change is offered its payment', async () => {
  const pending: PendingSubscription = {
    operation_id: TERM.operation_id!,
    request_id: TERM.operation_id!,
    plan: PLAN,
    catalog_revision: STATUS.catalog_revision,
    expected_revision: STATUS.policy_revision,
    quote: { change: 'start', quoted_at: AT, amount_due: '15', added_bytes: 0, expires_at: TERM.starts_at },
    created_at: AT,
    can_continue: true,
  };
  const mine = await shown({ pending });
  expect(mine.button('Continue to payment')).toBeDefined();
  await unmount();
  const theirs = await shown({ pending: { ...pending, can_continue: false } });
  expect(theirs.button('Continue to payment')).toBeUndefined();
  expect(theirs.host.textContent).toContain('by another administrator, who alone can continue');
});

test('a running cycle shows what is left and owed, and never a tax nobody calculated', async () => {
  const { host } = await shown({ term: TERM });
  expect(host.textContent).toContain('32 GiB · 62.5 GiB included35.5 GiB left · $5.00 past the allowance');
  expect(host.textContent).toContain('$37.00');
  expect(host.textContent).toContain('Paid before tax$32');
  expect(host.textContent).toContain('Tax at checkoutNot available yet');
  expect(host.textContent).toContain('Charged at checkoutNot available yet');
});

test('storage and payment past what a float holds are compared to the last digit', async () => {
  const limits = { member_limit: null, object_storage_bytes: 2n ** 53n + 1n } as unknown as SubscriptionStatus['limits'];
  const term: SubscriptionTerm = { ...TERM, base_amount: '9007199254740993', paid_amount: '9007199254740992' };
  const { host } = await shown({ term, limits, standalone_bytes: 2 ** 53 });
  expect(host.textContent).toContain('1 B available');
  expect(host.textContent).toContain('Paid before tax$9,007,199,254,740,992.00, the renewal is invoiced');
});

test('an old quote cannot be accepted until the read replacing it answers', async () => {
  const upgrade: SubscriptionOffer = { ...OFFER, change: 'upgrade', amount_due: '17', effective_at: null, shorter_retention: null };
  let answer = (_: Response) => {};
  const send = vi.fn((_url: RequestInfo | URL, _init?: RequestInit) => new Promise<Response>((resolve) => (answer = resolve)));
  vi.stubGlobal('fetch', send);
  const { host, button, press } = await shown({ term: TERM, offers: [upgrade] }, false, Date.now() - 16 * 60_000);
  await press('Choose Small');
  expect(button('Updating price…')?.disabled).toBe(true);
  const quoted_at = '2026-01-16T12:16:00Z';
  await act(async () => answer(Response.json({ ...STATUS, term: TERM, quoted_at, offers: [{ ...upgrade, amount_due: '16.5' }] })));
  await vi.waitFor(() => expect(button('Continue to payment')?.disabled).toBe(false));
  expect(host.textContent).toContain('$16.50');
  await press('Continue to payment');
  await vi.waitFor(() => expect(send).toHaveBeenCalledTimes(2));
  expect(JSON.parse(String(send.mock.calls[1][1]?.body))).toMatchObject({ quoted_at });
});

test('agreeing to one retention never agrees to a shorter one read later', async () => {
  let answer = (_: Response) => {};
  vi.stubGlobal('fetch', vi.fn(() => new Promise<Response>((resolve) => (answer = resolve))));
  const { host, button, press } = await shown({ term: TERM, offers: [OFFER] }, false, Date.now() - 16 * 60_000);
  await press('Choose Small');
  const consent = () => host.querySelector<HTMLInputElement>('input[type=checkbox]')!;
  await act(async () => consent().click());
  expect(consent().checked).toBe(true);
  const shorter: SubscriptionOffer = { ...OFFER, shorter_retention: { amount: 1, unit: 'days' } };
  await act(async () => answer(Response.json({ ...STATUS, term: TERM, catalog_revision: 'r2', offers: [shorter] })));
  await vi.waitFor(() => expect(button('Schedule change')).toBeDefined());
  expect(host.textContent).toContain('Data is kept for 1 day');
  expect(consent().checked).toBe(false);
  expect(button('Schedule change')?.disabled).toBe(true);
  await act(async () => consent().click());
  expect(button('Schedule change')?.disabled).toBe(false);
});

test('a quote that could not be read again stays refused until one is', async () => {
  const upgrade: SubscriptionOffer = { ...OFFER, change: 'upgrade', amount_due: '17', effective_at: null, shorter_retention: null };
  const send = vi.fn(async () => new Response('{}', { status: 403 }));
  vi.stubGlobal('fetch', send);
  const { host, button, press } = await shown({ term: TERM, offers: [upgrade] }, false, Date.now() - 16 * 60_000);
  await press('Choose Small');
  await vi.waitFor(() => expect(button('Retry')?.disabled).toBe(false));
  expect(host.textContent).toContain('The latest subscription could not be read');
  expect(button('Price not updated')?.disabled).toBe(true);
  send.mockImplementation(async () => Response.json({ ...STATUS, term: TERM, offers: [upgrade] }));
  await press('Retry');
  await vi.waitFor(() => expect(button('Continue to payment')?.disabled).toBe(false));
  expect(button('Retry')).toBeUndefined();
});

test('a quote left on screen is read again before it can expire', async () => {
  vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval', 'setTimeout', 'clearTimeout'] });
  const send = vi.fn(() => new Promise<Response>(() => {}));
  vi.stubGlobal('fetch', send);
  try {
    await shown({ term: TERM, offers: [OFFER] });
    expect(send).not.toHaveBeenCalled();
    await act(async () => vi.advanceTimersByTimeAsync(300_000));
    expect(send).toHaveBeenCalledTimes(1);
    await unmount();
  } finally {
    vi.useRealTimers();
  }
});

test('a renewal is never called paid before its payment is confirmed', async () => {
  const renewal: SubscriptionTerm = { ...TERM, base_amount: '15', paid_amount: '0', checkout: null };
  const { host } = await shown({ term: renewal });
  expect(host.textContent).toContain('Price this period$15');
  expect(host.textContent).toContain('Not yet, the renewal is invoiced a day after it starts');
  expect(host.textContent).not.toContain('at checkout');
});

test('a smaller plan names seats and storage apart and waits for its retention warning', async () => {
  const { host, button, press } = await shown({ term: TERM, offers: [OFFER] });
  expect(host.textContent).not.toContain('allowed');
  expect([...host.querySelectorAll('thead th')].map((each) => each.textContent)).toEqual(['Plan features', 'Small', 'Metered']);
  await press('Choose Small');
  expect(host.textContent).toContain('8 members, 1 allowed. Changes and new work are refused until 7 lose access.');
  expect(host.textContent).toContain('35 GiB of standalone storage, 10 GiB allowed.');
  expect(host.textContent).toContain('Feb 1, 2026');
  expect(button('Schedule change')?.disabled).toBe(true);
  await act(async () => host.querySelector<HTMLInputElement>('input[type=checkbox]')?.click());
  expect(button('Schedule change')?.disabled).toBe(false);
});

const PAID: BillingReceipt = { provider_reference: 'sim', tax: '1.25', total: '16.84', paid_at: AT, failed_at: null };
test.each<[string, BillingReceipt | null, BillingReceipt | null, string[]]>([
  ['paid and refunded', PAID, { ...PAID, tax: '0.02', total: '0.22' }, ['Tax$1.25', 'Total$16.84', 'PaymentPaid Jan 16, 2026', 'Refunded$0.22 with tax']],
  ['exempt and unpaid', { ...PAID, tax: '0', total: '15.59', paid_at: null }, { ...PAID, tax: '0', total: '0.2', paid_at: null }, ['Tax$0.00', 'Total$15.59', 'PaymentNot paid yet', 'Taken off this invoice$0.20 with tax']],
  ['without a tax calculation', { ...PAID, tax: null, total: null }, { ...PAID, tax: null, total: null }, ['TaxNot available yet', 'TotalNot available yet', 'Refunded$0.20 before tax']],
  ['during an outage', null, null, ['TaxNot available yet', 'TotalNot available yet', 'PaymentWaiting for the billing service', 'Credit waiting$0.20 before tax']],
])('an invoice %s says only what the provider confirmed', async (_, receipt, returned, texts) => {
  const line = { from: TERM.starts_at, to: TERM.ends_at, plans: ['metered'], bytes: null };
  const { host } = await shown({
    term: TERM,
    invoice: {
      invoice_id: TERM.operation_id!,
      issued_at: AT,
      currency: 'USD',
      lines: [
        { ...line, kind: 'renewal', amount: '15' },
        { ...line, kind: 'excess', plans: ['retired', 'metered'], bytes: 1.5 * GIB, amount: '0.39' },
        { ...line, kind: 'excess', bytes: 0.5 * GIB, amount: '0.2' },
      ],
      subtotal: '15.59',
      excess_withheld: false,
      receipt,
    },
    credits: [{ credit_id: TERM.operation_id!, created_at: AT, prior_period: false, amount: '0.2', receipt: returned }],
    undercharge: { amount: '1', noticed_at: AT },
  });
  for (const text of ['$15.00Metered', '$0.39retired and Metered · 1.5 GiB extra', '$0.20Metered · 0.5 GiB extra', '$15.59', '$1.00 will be added to the invoice after Feb 1, 2026', ...texts]) expect(host.textContent).toContain(text);
});

const FAILED: SubscriptionStatus['invoice'] = {
  invoice_id: TERM.operation_id!,
  issued_at: AT,
  currency: 'USD',
  lines: [],
  subtotal: '15.59',
  excess_withheld: false,
  receipt: { ...PAID, paid_at: null, failed_at: AT },
};
const UNPAID: SubscriptionDelinquency = {
  stage: 'grace',
  due_at: '2026-12-16T14:00:00Z',
  restricts_at: '2026-12-30T14:00:00Z',
  closes_at: '2027-01-15T14:00:00Z',
  review_at: '2027-03-16T14:00:00Z',
  settled_at: null,
};
test.each<[SubscriptionDelinquency['stage'], string[], string | null]>([
  ['grace', ['Payment failed · resolve before 2026-12-30 14:00 UTC', 'The $16.84 invoice remains unpaid. Normal access and metered billing continue'], 'Resolve payment'],
  ['restricted', ['Workspace restricted · payment overdue', 'Gateway calls are paused. Reading, export and cleanup remain available. The subscription closes 2027-01-15 14:00 UTC'], 'Resolve payment'],
  ['closed', ['Subscription closed', 'Administrators can export remaining data and resolve payment through 2027-03-16 14:00 UTC', 'requires a new subscription'], 'Review outstanding invoice'],
  ['review', ['Recovery period ended', 'awaiting operator review', 'It has not been automatically erased'], null],
])('an unpaid renewal at %s says what stopped, until when and what to do', async (stage, texts, action) => {
  const { host, button } = await shown({ term: TERM, invoice: FAILED, delinquency: { ...UNPAID, stage } });
  for (const text of texts) expect(host.textContent).toContain(text);
  expect([...host.querySelectorAll('button')].map((each) => each.textContent)).toEqual(action ? [action] : []);
  if (action) expect(button(action)?.disabled).toBe(false);
  // A closed subscription is no current plan.
  expect(host.textContent?.includes('Current plan')).toBe(stage === 'grace' || stage === 'restricted');
});

test('coming back from the portal confirms nothing, and settlement restores access', async () => {
  const restricted = { ...UNPAID, stage: 'restricted' as const };
  const back = await shown({ term: TERM, invoice: FAILED, delinquency: restricted }, true);
  expect(back.host.textContent).toContain('Workspace restricted');
  expect(back.host.textContent).toContain('Restrictions remain until the billing provider confirms payment.');
  expect(back.button('Check status')).toBeDefined();
  await unmount();
  const { host, button } = await shown({ term: TERM, invoice: { ...FAILED!, receipt: PAID }, delinquency: { ...restricted, settled_at: AT } }, true);
  expect(host.textContent).toContain('Payment confirmed · access restored');
  expect(host.textContent).toContain('Usage and allowance are unchanged, and the plan still renews Feb 1, 2026.');
  expect(host.textContent).not.toContain('Workspace restricted');
  expect(button('Check status')).toBeUndefined();
});

test('a closed subscription offers payment and watches for it only while something is owed', async () => {
  vi.useFakeTimers({ toFake: ['setInterval', 'clearInterval', 'setTimeout', 'clearTimeout'] });
  const read = vi.fn(() => new Promise<Response>(() => {}));
  const closed = { ...UNPAID, stage: 'closed' as const };
  try {
    for (const [invoice, owed] of [
      [FAILED, true],
      [{ ...FAILED!, receipt: null }, true],
      [{ ...FAILED!, receipt: PAID }, false],
      [{ ...FAILED!, subtotal: '0', receipt: null }, false],
      [null, false],
    ] as const) {
      vi.stubGlobal('fetch', read);
      read.mockClear();
      const { host, button } = await shown({ term: TERM, invoice, delinquency: closed }, true);
      expect(host.textContent).toContain('Subscription closed');
      expect(button('Review outstanding invoice') !== undefined).toBe(owed);
      expect(button('Check status') !== undefined).toBe(owed);
      expect(host.textContent?.includes('and resolve payment')).toBe(owed);
      await act(async () => vi.advanceTimersByTimeAsync(11_000));
      expect(read.mock.calls.length > 0).toBe(owed);
      await unmount();
    }
  } finally {
    vi.useRealTimers();
  }
});

test('a portal that cannot be opened leaves the status as it was', async () => {
  const refused = { type: 'about:blank', title: 'Service unavailable', status: 503, code: 'WYRD_SERVER_503_SERVICE_UNAVAILABLE', detail: '', instance: '', request_id: '', remediation: '' };
  vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify(refused), { status: 503, headers: { 'content-type': 'application/problem+json' } })));
  const { host, button, press } = await shown({ term: TERM, invoice: FAILED, delinquency: UNPAID });
  await press('Resolve payment');
  await vi.waitFor(() => expect(host.textContent).toContain('Billing portal unavailable'));
  expect(host.textContent).toContain('Payment failed · resolve before 2026-12-30 14:00 UTC');
  expect(button('Resolve payment')?.disabled).toBe(true);
  expect(button('Try again')?.disabled).toBe(false);
});
