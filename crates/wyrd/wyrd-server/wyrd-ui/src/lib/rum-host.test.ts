import { render } from '@testing-library/svelte';
import { expect, test, vi } from 'vitest';
import { readRum, rumHref, rumResolved } from './rum-host';
import RumPage from '../routes/t/[tenantKey]/rum/(explorer)/(group)/+page.svelte';

vi.mock('$app/navigation', () => ({ goto: vi.fn() }));

const FROM = '2026-11-30T12:00:00.000Z';
const TO = '2026-12-01T12:00:00.000Z';

test('a URL names only the state its tab can show', () => {
  // A page filter belongs to Sessions and a list cursor never to Performance.
  expect(readRum(new URLSearchParams(`app=shop&from=${FROM}&to=${TO}&tab=performance&page=/a&cursor=c`))).toEqual({ app: 'shop', range: '24h', from: FROM, to: TO, tab: 'performance', page: undefined, cursor: undefined, session: undefined, event_cursor: undefined, error: undefined });
  // A group is only an Errors type and message pair, and an open error wins over a session and its timeline page.
  const errors = readRum(new URLSearchParams('tab=errors&error_type=TypeError&message=&occurrence_cursor=o&session=s&event_cursor=e&error=x'));
  expect([errors.error_type, errors.message, errors.occurrence_cursor, errors.session, errors.event_cursor, errors.error]).toEqual(['TypeError', '', 'o', undefined, undefined, 'x']);
  expect(readRum(new URLSearchParams('tab=errors&error_type=TypeError')).error_type).toBeUndefined();
  expect(readRum(new URLSearchParams('tab=sessions&error_type=TypeError&message=m')).error_type).toBeUndefined();
  expect(readRum(new URLSearchParams('event_cursor=e')).event_cursor).toBeUndefined();
  expect(readRum(new URLSearchParams('range=2y&tab=nope')).range).toBe('24h');
});

test('a URL without a window resolves one at the instant it is opened, and keeps it after', () => {
  const now = Date.parse(TO);
  expect(rumResolved(new URL('http://ui.test/t/k/rum?app=shop&range=1h'), now)).toBe(`/t/k/rum?app=shop&range=1h&from=${encodeURIComponent('2026-12-01T11:00:00.000Z')}&to=${encodeURIComponent(TO)}`);
  expect(rumResolved(new URL(`http://ui.test/t/k/rum?from=${FROM}&to=${TO}`), now)).toBeNull();
  expect(rumHref('/t/k', { app: 'shop', range: '24h', from: FROM, to: TO, tab: 'sessions' })).toBe(`/t/k/rum?${new URLSearchParams({ app: 'shop', from: FROM, to: TO })}`);
});

test('one failed Performance panel shows its problem while the others render', () => {
  const problem = { type: 'about:blank', title: 'Query failed', status: 500, detail: '', code: 'WYRD_BIFROST_500_QUERY_FAILED', remediation: '' };
  const application = { application_id: 'a', name: 'shop', service: 'shop', environments: ['production'], created_at: FROM, updated_at: FROM };
  const performance = {
    vitals: [
      { name: 'LCP', unit: 'ms', p75: 300, measured_views: 3 },
      { name: 'INP', unit: 'ms', p75: null, measured_views: 0 },
      { name: 'CLS', unit: 'unitless', p75: 0, measured_views: 2 }
    ],
    lcp_trend: [],
    inp_trend: [],
    cls_trend: [],
    pages: [{ page: '/checkout', views: 2, lcp_p75_ms: 300, lcp_views: 2, inp_p75_ms: null, inp_views: 0, cls_p75: 0, cls_views: 2 }],
    resources: null,
    sampling: { min_sample_rate: 0.25, max_sample_rate: 1 },
    problems: [{ section: 'resources', problem }]
  };
  const page = render(RumPage, {
    data: {
      tenant: { key: 'k', name: 'K' },
      applications: { value: { applications: [application], next_after: null } },
      application,
      view: { app: 'shop', range: '24h', from: FROM, to: TO, tab: 'performance' },
      sessions: null,
      errors: null,
      performance: { value: performance },
      group: null,
      occurrences: null,
      drawer: {},
      timeline: null,
      error: null
    }
  } as never);
  expect(page.getByLabelText('Slowest requests').textContent).toContain('WYRD_BIFROST_500_QUERY_FAILED');
  expect(page.getByTestId('rum-vital-LCP').textContent).toMatch(/300.*3 measured views/);
  expect(page.getByTestId('rum-vital-INP').textContent).toMatch(/Unknown.*0 measured views/);
  expect(page.getByTestId('rum-vital-CLS').textContent).toMatch(/p75\s*0\s*2 measured views/);
  expect(page.getByTestId('rum-sampled').textContent).toContain('Sampled at 25%–100% of sessions');
  expect(page.getByRole('link', { name: '/checkout' }).getAttribute('href')).toBe(`/t/k/rum?${new URLSearchParams({ app: 'shop', from: FROM, to: TO, page: '/checkout' })}`);
});
