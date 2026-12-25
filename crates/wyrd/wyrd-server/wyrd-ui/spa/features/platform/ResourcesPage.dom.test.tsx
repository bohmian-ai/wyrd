// @vitest-environment jsdom
import { renderToStaticMarkup } from 'react-dom/server';
import { expect, test } from 'vitest';
import type { SubscriptionDelinquency } from '@spa/generated/contracts';
import { Unpaid } from './ResourcesPage';

const UNPAID: SubscriptionDelinquency = {
  stage: 'review',
  due_at: '2026-12-16T14:00:00Z',
  restricts_at: '2026-12-30T14:00:00Z',
  closes_at: '2027-01-15T14:00:00Z',
  review_at: '2027-03-16T14:00:00Z',
  settled_at: null,
};

test('an operator is told which unpaid workspace awaits review, and nothing once it is paid', () => {
  const referred = renderToStaticMarkup(<Unpaid unpaid={UNPAID} />);
  expect(referred).toContain('Awaiting your review');
  expect(referred).toContain('2027-03-16 14:00 UTC');
  expect(referred).toContain('Nothing was erased');
  expect(renderToStaticMarkup(<Unpaid unpaid={{ ...UNPAID, settled_at: UNPAID.closes_at }} />)).toBe('');
});
