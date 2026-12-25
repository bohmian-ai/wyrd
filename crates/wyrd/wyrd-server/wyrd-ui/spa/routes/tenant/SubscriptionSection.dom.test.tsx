// @vitest-environment jsdom
import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { afterEach, expect, test, vi } from 'vitest';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import type { BrowserSessionView, SubscriptionOffer, SubscriptionPlan, SubscriptionStatus, SubscriptionTerm } from '@spa/generated/contracts';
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
  base_tax: null,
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
  members: 8,
  standalone_bytes: 35 * GIB,
};

let unmount = async () => {};
afterEach(async () => {
  await unmount();
  vi.unstubAllGlobals();
});

/** The section showing `status`, and the text a reader sees. */
async function shown(status: Partial<SubscriptionStatus>) {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  const session = { tenant: 'acme', principal_id: 'user-1' } as BrowserSessionView;
  const client = new QueryClient({ defaultOptions: { queries: { staleTime: Infinity } } });
  client.setQueryData(queryKeys.subscription(session.tenant, session.principal_id), { ...STATUS, ...status });
  const host = document.createElement('div');
  const root = createRoot(host);
  unmount = async () => {
    await act(async () => root.unmount());
    client.clear();
  };
  await act(async () =>
    root.render(
      <QueryClientProvider client={client}>
        <SubscriptionSection session={session} />
      </QueryClientProvider>,
    ),
  );
  const button = (name: string) => [...host.querySelectorAll('button')].find((each) => each.textContent === name);
  const press = (name: string) => act(async () => button(name)?.click());
  return { host, button, press };
}

test.each<[string, Partial<SubscriptionStatus>]>([
  ['on offer', { offers: [{ ...OFFER, plan: PLAN }] }],
  ['scheduled', { term: { ...TERM, scheduled: { request_id: TERM.operation_id!, created_by: TERM.operation_id!, plan: PLAN, created_at: AT } } }],
  ['bought', { term: TERM }],
])('a plan %s shows every digit it charges', async (_, status) => {
  const { host } = await shown(status);
  expect(host.textContent).toContain('then $1.0049 per 1 GiB');
  if (_ !== 'scheduled') expect(host.textContent).toContain('$1,234,567,890,123,456.789 per month');
});

test('a running cycle shows what is left and owed, and never a tax nobody calculated', async () => {
  const { host } = await shown({ term: TERM });
  expect(host.textContent).toContain('35.5 GiB of 62.5 GiB');
  expect(host.textContent).toContain('$37.00');
  expect(host.textContent).toContain('Tax paidNot available yet');
});

test('a smaller plan names seats and storage apart and waits for its retention warning', async () => {
  const { host, button, press } = await shown({ term: TERM, offers: [OFFER] });
  expect(host.textContent).not.toContain('allowed');
  await press('Choose Small');
  expect(host.textContent).toContain('8 members, 1 allowed. New work is refused until 7 are removed.');
  expect(host.textContent).toContain('35 GiB of standalone storage, 10 GiB allowed.');
  expect(host.textContent).toContain('Feb 1, 2026');
  expect(button('Schedule change')?.disabled).toBe(true);
  await act(async () => host.querySelector<HTMLInputElement>('input[type=checkbox]')?.click());
  expect(button('Schedule change')?.disabled).toBe(false);
});

test('an invoice shows its lines, its actual tax and what came back', async () => {
  const receipt = { provider_reference: 'sim', tax: '1.25' };
  const line = { from: TERM.starts_at, to: TERM.ends_at, plan: 'metered', bytes: null };
  const { host } = await shown({
    term: TERM,
    invoice: {
      invoice_id: TERM.operation_id!,
      issued_at: AT,
      currency: 'USD',
      lines: [
        { ...line, kind: 'renewal', amount: '15' },
        { ...line, kind: 'excess', amount: '0.59' },
      ],
      subtotal: '15.59',
      excess_withheld: false,
      receipt,
    },
    credits: [{ credit_id: TERM.operation_id!, created_at: AT, amount: '0.2', receipt }],
    undercharge: { amount: '1', noticed_at: AT },
  });
  for (const text of ['$0.59', '$15.59', 'Tax$1.25', 'Credited$0.20', '$1.00 will be added to the next invoice']) expect(host.textContent).toContain(text);
});
