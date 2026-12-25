// @vitest-environment jsdom
import { act } from 'react';
import { createRoot } from 'react-dom/client';
import { expect, test, vi } from 'vitest';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import type { BrowserSessionView, SubscriptionPlan, SubscriptionStatus } from '@spa/generated/contracts';
import { queryKeys } from '@spa/lib/queries';
import { SubscriptionSection } from './SubscriptionSection';

const GIB = 1024 ** 3;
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
const QUOTED = {
  plan: PLAN,
  operation_id: '00000000-0000-4000-8000-000000000001',
  request_id: '00000000-0000-4000-8000-000000000002',
  catalog_revision: 'r1',
  expected_revision: '00000000-0000-4000-8000-000000000003',
  created_at: '2026-01-01T00:00:00Z',
  starts_at: '2026-01-01T00:00:00Z',
  ends_at: '2026-02-01T00:00:00Z',
};
const STATUS = { policy_revision: QUOTED.expected_revision, catalog_revision: 'r1', plans: [], term: null, pending: null };

test.each([
  ['on offer', { ...STATUS, plans: [PLAN] }],
  ['waiting for payment', { ...STATUS, pending: QUOTED }],
  ['bought', { ...STATUS, term: QUOTED }],
])('a plan %s shows every digit it charges', async (_, status) => {
  vi.stubGlobal('IS_REACT_ACT_ENVIRONMENT', true);
  const session = { tenant: 'acme', principal_id: 'user-1' } as BrowserSessionView;
  const client = new QueryClient({ defaultOptions: { queries: { staleTime: Infinity } } });
  client.setQueryData(queryKeys.subscription(session.tenant, session.principal_id), status as SubscriptionStatus);
  const host = document.createElement('div');
  const root = createRoot(host);
  await act(async () =>
    root.render(
      <QueryClientProvider client={client}>
        <SubscriptionSection session={session} />
      </QueryClientProvider>,
    ),
  );
  expect(host.textContent).toContain('$1,234,567,890,123,456.789 per month');
  expect(host.textContent).toContain('then $1.0049 per 1 GiB');
  await act(async () => root.unmount());
  client.clear();
});
