// @vitest-environment node
import { focusManager, InfiniteQueryObserver, MutationObserver, onlineManager, QueryObserver } from '@tanstack/react-query';
import { afterEach, expect, test, vi } from 'vitest';
import type { AnalyticsAsset } from './generated/contracts';
import { classifyHttpError, fallbackProblem, SpaHttpError } from './lib/problems';
import { CACHE_TIERS, createSessionQueryClient, MAX_TRANSIENT_READ_RETRIES } from './lib/query';
import {
  analyticsAssetQueryOptions,
  analyticsLibraryQueryOptions,
  credentialsQueryOptions,
  facetFieldQueryOptions,
  observeMetricSeriesQueryOptions,
  profileQueryOptions,
  publishSavedAsset,
  rumExplorerQueryOptions,
} from './lib/queries';
import {
  clearPendingProviderLogin,
  consumePendingProviderLogin,
  markPendingProviderLogin,
  SessionController,
} from './lib/session';

afterEach(() => {
  vi.useRealTimers();
  vi.restoreAllMocks();
});

test('mounted QueryClient coalesces preload+observer, reuses fresh data, serves retained stale data on return, respects 1h gcTime, and ignores focus/reconnect', async () => {
  vi.useFakeTimers();
  const client = createSessionQueryClient();
  client.mount();
  const fetchMock = vi.fn<typeof fetch>();
  vi.stubGlobal('fetch', fetchMock);

  try {
    let resolveFirst!: (res: Response) => void;
    fetchMock.mockImplementationOnce(
      () =>
        new Promise<Response>((resolve) => {
          resolveFirst = resolve;
        }),
    );

    const opts = profileQueryOptions('board-a', 'user-1');
    expect(opts.staleTime).toBe(CACHE_TIERS.settings.staleTime);
    expect(opts.gcTime).toBe(CACHE_TIERS.settings.gcTime);

    // Pending preload + mounted QueryObserver share ONE request.
    const preload = client.prefetchQuery(opts);
    const observer1 = new QueryObserver(client, opts);
    const unsubscribe1 = observer1.subscribe(() => {});
    expect(fetchMock).toHaveBeenCalledTimes(1);

    resolveFirst(
      new Response(
        JSON.stringify({
          tenant: 'board-a',
          tenant_id: 't1',
          principal_id: 'user-1',
          principal_kind: 'user',
          username: 'alpha-human',
          display_name: null,
          email: null,
          authentication: 'password',
          permissions: ['cards:read'],
        }),
        { status: 200, headers: { 'content-type': 'application/json' } },
      ),
    );
    await preload;
    expect(observer1.getCurrentResult().data?.username).toBe('alpha-human');

    // Fresh return reuses cached result without another request.
    const fresh = await client.fetchQuery(opts);
    expect(fresh.username).toBe('alpha-human');
    expect(fetchMock).toHaveBeenCalledTimes(1);

    // Advance past 1-hour staleTime while observer1 stays active (stale, NOT GC'd).
    // Focus and reconnect on the mounted QueryClient issue ZERO automatic calls.
    await vi.advanceTimersByTimeAsync(3_600_001);
    expect(client.getQueryCache().find({ queryKey: opts.queryKey })?.isStaleByTime(3_600_000)).toBe(true);
    focusManager.setFocused(false);
    focusManager.setFocused(true);
    onlineManager.setOnline(false);
    onlineManager.setOnline(true);
    await vi.advanceTimersByTimeAsync(10);
    expect(fetchMock).toHaveBeenCalledTimes(1);

    // Leave page (unsubscribe) while query is stale, stay inside 1-hour inactive gcTime:
    // returning mounts observer2 which sees retained stale settings data IMMEDIATELY while
    // 1 background refresh runs and resolves to v2.
    unsubscribe1();
    await vi.advanceTimersByTimeAsync(1_000);
    let resolveRefresh!: (res: Response) => void;
    fetchMock.mockImplementationOnce(
      () =>
        new Promise<Response>((resolve) => {
          resolveRefresh = resolve;
        }),
    );
    const observer2 = new QueryObserver(client, opts);
    const unsubscribe2 = observer2.subscribe(() => {});
    expect(observer2.getCurrentResult().data?.username).toBe('alpha-human');
    expect(observer2.getCurrentResult().isFetching).toBe(true);
    expect(fetchMock).toHaveBeenCalledTimes(2);
    resolveRefresh(
      new Response(
        JSON.stringify({
          tenant: 'board-a',
          tenant_id: 't1',
          principal_id: 'user-1',
          principal_kind: 'user',
          username: 'alpha-human-v2',
          display_name: null,
          email: null,
          authentication: 'password',
          permissions: ['cards:read'],
        }),
        { status: 200, headers: { 'content-type': 'application/json' } },
      ),
    );
    await vi.advanceTimersByTimeAsync(0);
    expect(observer2.getCurrentResult().data?.username).toBe('alpha-human-v2');
    unsubscribe2();

    // Advance past 1-hour inactive gcTime: settings entry is evicted.
    await vi.advanceTimersByTimeAsync(3_600_001);
    expect(client.getQueryData(opts.queryKey)).toBeUndefined();

    // Cursor change only fetches the new credentials key without touching profile.
    const credPage1 = credentialsQueryOptions('board-a', 'user-1', null);
    const credPage2 = credentialsQueryOptions('board-a', 'user-1', 'cursor-2');
    fetchMock.mockResolvedValueOnce(new Response(JSON.stringify({ credentials: [], next_cursor: 'cursor-2' }), { status: 200 }));
    fetchMock.mockResolvedValueOnce(new Response(JSON.stringify({ credentials: [] }), { status: 200 }));
    await client.fetchQuery(credPage1);
    await client.fetchQuery(credPage2);
    expect(fetchMock).toHaveBeenCalledTimes(4);
    expect(String(fetchMock.mock.calls[2][0])).toContain('/credentials?limit=50');
    expect(String(fetchMock.mock.calls[3][0])).toContain('/credentials?limit=50&cursor=cursor-2');
  } finally {
    client.unmount();
    client.clear();
  }
});

test('QueryClient retries transient reads with exact backoff (250ms, 500ms), stops after 2 retries, and cancels cleanly', async () => {
  vi.useFakeTimers();
  const client = createSessionQueryClient();
  let attempts = 0;
  let shouldFail = true;

  const queryFn = vi.fn(async () => {
    attempts += 1;
    if (shouldFail) throw new SpaHttpError(503, fallbackProblem(503), 'unavailable');
    return 'recovered';
  });

  const promise = client.fetchQuery({ queryKey: ['transient-backoff'], queryFn, staleTime: 0 });
  const rejection = expect(promise).rejects.toThrow(SpaHttpError);

  // Attempt 1 immediate.
  await vi.advanceTimersByTimeAsync(0);
  expect(attempts).toBe(1);

  // Retry 1 after 250ms backoff.
  await vi.advanceTimersByTimeAsync(249);
  expect(attempts).toBe(1);
  await vi.advanceTimersByTimeAsync(1);
  expect(attempts).toBe(2);

  // Retry 2 after 500ms backoff.
  await vi.advanceTimersByTimeAsync(499);
  expect(attempts).toBe(2);
  await vi.advanceTimersByTimeAsync(1);
  expect(attempts).toBe(1 + MAX_TRANSIENT_READ_RETRIES);

  // No 4th automatic attempt even after long wait.
  await vi.advanceTimersByTimeAsync(10_000);
  await rejection;
  expect(attempts).toBe(3);

  // Manual retry succeeds cleanly.
  shouldFail = false;
  expect(await client.fetchQuery({ queryKey: ['transient-backoff'], queryFn, staleTime: 0 })).toBe('recovered');
  expect(attempts).toBe(4);

  // Real AbortSignal cancellation stops pending read without retry.
  let sawAborted = false;
  const abortable = client.fetchQuery({
    queryKey: ['abort-real'],
    queryFn: ({ signal }) =>
      new Promise<string>((_resolve, reject) => {
        signal.addEventListener('abort', () => {
          sawAborted = true;
          reject(new DOMException('Aborted', 'AbortError'));
        });
      }),
    staleTime: 0,
  });
  const abortAssertion = expect(abortable).rejects.toThrow();
  await client.cancelQueries({ queryKey: ['abort-real'] });
  await abortAssertion;
  expect(sawAborted).toBe(true);

  client.clear();
});

test('QueryClient never retries 4xx, password-invalid 401, refusal, or failing mutations', async () => {
  const client = createSessionQueryClient();
  const passwordProblem = { ...fallbackProblem(401), code: 'WYRD_AUTH_401_PASSWORD_INVALID' };
  expect(classifyHttpError(401, passwordProblem)).toBe('client');
  expect(classifyHttpError(401, fallbackProblem(401))).toBe('unauthenticated');

  for (const error of [
    new SpaHttpError(400, fallbackProblem(400), 'client'),
    new SpaHttpError(401, passwordProblem, 'client'),
    new SpaHttpError(401, fallbackProblem(401), 'unauthenticated'),
    new SpaHttpError(403, fallbackProblem(403), 'refused'),
    new SpaHttpError(404, fallbackProblem(404), 'refused'),
  ]) {
    let attempts = 0;
    await expect(
      client.fetchQuery({
        queryKey: ['no-retry', error.status, error.kind, error.problem.code],
        queryFn: async () => {
          attempts += 1;
          throw error;
        },
        staleTime: 0,
      }),
    ).rejects.toThrow();
    expect(attempts).toBe(1);
  }

  // Real failing mutation executes exactly once (never retries).
  let mutationAttempts = 0;
  const mutation = new MutationObserver(client, {
    mutationFn: async () => {
      mutationAttempts += 1;
      throw new SpaHttpError(503, fallbackProblem(503), 'unavailable');
    },
  });
  await expect(mutation.mutate(undefined)).rejects.toThrow(SpaHttpError);
  expect(mutationAttempts).toBe(1);
  client.clear();
});

test('SessionController logout handles 2xx, 401, 400 ambiguous, and 503 identically for shell and Account', async () => {
  const controller = new SessionController();
  const fetchMock = vi.fn<typeof fetch>();
  vi.stubGlobal('fetch', fetchMock);
  const broadcastSpy = vi.spyOn(controller, 'broadcast');

  // 2xx success tears down, clears Recent, and broadcasts logout once.
  controller.bindIdentity('acme', 'user-1');
  controller.queryClient.setQueryData(['sample'], 'old');
  controller.recordRecent({ key: 'r1', href: '/t/acme', label: 'Home' });
  fetchMock.mockResolvedValueOnce(new Response(null, { status: 204 }));
  const ok204 = await controller.logout('acme');
  expect(ok204.ok).toBe(true);
  expect(controller.activeViewer).toBeNull();
  expect(controller.recent).toHaveLength(0);
  expect(controller.queryClient.getQueryData(['sample'])).toBeUndefined();
  expect(broadcastSpy).toHaveBeenCalledTimes(1);
  expect(broadcastSpy).toHaveBeenCalledWith('acme', 'logout');

  // 503 failure keeps session intact without broadcasting.
  broadcastSpy.mockClear();
  controller.bindIdentity('acme', 'user-1');
  controller.queryClient.setQueryData(['sample'], 'keep-me');
  fetchMock.mockResolvedValueOnce(
    new Response(JSON.stringify({ code: 'WYRD_SPEC_502_UPSTREAM_FAILURE', title: 'Unavailable', status: 503 }), { status: 503 }),
  );
  const fail503 = await controller.logout('acme');
  expect(fail503.ok).toBe(false);
  expect(controller.activeViewer).toBe('user-1');
  expect(controller.queryClient.getQueryData(['sample'])).toBe('keep-me');
  expect(broadcastSpy).not.toHaveBeenCalled();

  // 400 ambiguous cookie keeps session intact without broadcasting.
  fetchMock.mockResolvedValueOnce(
    new Response(
      JSON.stringify({ code: 'WYRD_SPEC_400_VALIDATION', title: 'Ambiguous', status: 400, details: { reason: 'browser_session_ambiguous' } }),
      { status: 400 },
    ),
  );
  const fail400 = await controller.logout('acme');
  expect(fail400.ok).toBe(false);
  expect(controller.activeViewer).toBe('user-1');
  expect(broadcastSpy).not.toHaveBeenCalled();

  // Already-ended 401 session tears down and notifies siblings.
  fetchMock.mockResolvedValueOnce(
    new Response(JSON.stringify({ code: 'WYRD_AUTH_401_UNAUTHENTICATED', title: 'Expired', status: 401 }), { status: 401 }),
  );
  const ok401 = await controller.logout('acme');
  expect(ok401.ok).toBe(true);
  expect(controller.activeViewer).toBeNull();
  expect(broadcastSpy).toHaveBeenCalledWith('acme', 'logout');

  controller.dispose();
});

test('pending provider login marker requires fixed return, clears on abandonment, and rejects stale timestamps', () => {
  const backing = new Map<string, string>();
  vi.stubGlobal('sessionStorage', {
    getItem: (k: string) => backing.get(k) ?? null,
    setItem: (k: string, v: string) => void backing.set(k, v),
    removeItem: (k: string) => void backing.delete(k),
  });

  // Non-fixed return (e.g. Account deep link) does not consume or broadcast.
  markPendingProviderLogin('board-a', null, 1_000);
  expect(consumePendingProviderLogin('board-a', { isFixedReturn: false, now: 2_000 })).toBeNull();
  expect(consumePendingProviderLogin('board-b', { isFixedReturn: true, now: 2_000 })).toBeNull();
  expect(consumePendingProviderLogin('board-a', { isFixedReturn: true, now: 2_000 })).toEqual({ next: null });
  expect(consumePendingProviderLogin('board-a', { isFixedReturn: true, now: 2_000 })).toBeNull();

  // Abandoned attempt cleared on login/invitation mount.
  markPendingProviderLogin('board-a', null, 1_000);
  clearPendingProviderLogin('board-a');
  expect(consumePendingProviderLogin('board-a', { isFixedReturn: true, now: 2_000 })).toBeNull();

  // Stale marker (>10 min) never emits a false login notification.
  markPendingProviderLogin('board-a', null, 1_000);
  expect(consumePendingProviderLogin('board-a', { isFixedReturn: true, now: 1_000 + 11 * 60 * 1000 })).toBeNull();

  // The login continues once to the page that asked for it.
  markPendingProviderLogin('board-a', '/t/board-a/settings/sign-in', 1_000);
  expect(consumePendingProviderLogin('board-a', { isFixedReturn: true, now: 2_000 })).toEqual({ next: '/t/board-a/settings/sign-in' });
  expect(consumePendingProviderLogin('board-a', { isFixedReturn: true, now: 2_000 })).toBeNull();
});

test('Browser RUM keeps the last answer up within one application, never across tenant, viewer or application', async () => {
  const fetchMock = vi.fn<typeof fetch>(() => new Promise<Response>(() => {}));
  fetchMock.mockResolvedValueOnce(new Response(JSON.stringify({ problems: [] }), { status: 200 }));
  vi.stubGlobal('fetch', fetchMock);
  const client = createSessionQueryClient();
  const view = {
    app: 'shop',
    applications: true,
    tab: 'sessions',
    from: '2026-12-23T00:00:00Z',
    to: '2026-12-23T01:00:00Z',
    session: null,
    error: null,
    error_type: null,
    message: null,
    page: null,
    cursor: null,
    occurrence_cursor: null,
    event_cursor: null,
  } as const;
  const answered = rumExplorerQueryOptions('acme', 'user-1', view);
  await client.prefetchQuery(answered);
  const shownAfter = (next: typeof answered) => {
    const observer = new QueryObserver(client, answered);
    const unsubscribe = observer.subscribe(() => {});
    observer.setOptions(next);
    const { data, isPlaceholderData } = observer.getCurrentResult();
    unsubscribe();
    return data === undefined ? 'nothing' : isPlaceholderData ? 'previous' : 'own';
  };
  try {
    expect(shownAfter(answered)).toBe('own');
    expect(shownAfter(rumExplorerQueryOptions('acme', 'user-1', { ...view, session: 's1' }))).toBe('previous');
    expect(shownAfter(rumExplorerQueryOptions('acme', 'user-1', { ...view, app: 'admin' }))).toBe('nothing');
    expect(shownAfter(rumExplorerQueryOptions('acme', 'user-2', view))).toBe('nothing');
    expect(shownAfter(rumExplorerQueryOptions('globex', 'user-1', view))).toBe('nothing');
  } finally {
    client.clear();
    vi.unstubAllGlobals();
  }
});

test('same-tenant navigation guard keeps cumulative selected-session fetches at 1', async () => {
  const { createMemoryHistory } = await import('@tanstack/react-router');
  const { createSpaRouter } = await import('./router');
  const fetchMock = vi.fn<typeof fetch>(async (input) => {
    const url = String(input);
    if (url.includes('/auth/browser/session?tenant=board-a')) {
      return new Response(
        JSON.stringify({
          sessions: [
            {
              tenant: 'board-a',
              tenant_id: 't1',
              tenant_name: 'Board A',
              principal_id: 'user-1',
              principal_kind: 'user',
              username: 'alpha-human',
              permissions: ['cards:read'],
              expires_at: '2030-01-01T00:00:00Z',
            },
          ],
        }),
        { status: 200, headers: { 'content-type': 'application/json' } },
      );
    }
    return new Response(JSON.stringify({}), { status: 200 });
  });
  vi.stubGlobal('fetch', fetchMock);

  const controller = new SessionController();
  const router = createSpaRouter(controller);
  const history = createMemoryHistory({ initialEntries: ['/t/board-a/settings/account'] });
  router.update({ history, context: router.options.context });

  const sessionCalls = () => fetchMock.mock.calls.filter(([url]) => String(url).includes('/auth/browser/session?tenant=board-a')).length;

  await router.load();
  expect(sessionCalls()).toBe(1);

  // Confirm active identity as TenantLayout does on mount.
  controller.bindIdentity('board-a', 'user-1');

  // Cursor paging, Home, and Account return must issue ZERO extra selected-session requests.
  await router.navigate({ to: '/t/$tenantKey/settings/account', params: { tenantKey: 'board-a' }, search: { after: 'c1' } });
  expect(sessionCalls()).toBe(1);

  await router.navigate({ to: '/t/$tenantKey', params: { tenantKey: 'board-a' } });
  expect(sessionCalls()).toBe(1);

  await router.navigate({ to: '/t/$tenantKey/settings/account', params: { tenantKey: 'board-a' }, search: { after: undefined } });
  expect(sessionCalls()).toBe(1);

  controller.dispose();
});

test('late non-aborted Metrics series response is discarded across selection and equal-bounds workspace switches', async () => {
  let resolveLateGrouped!: (res: Response) => void;
  let resolveLateTenantA!: (res: Response) => void;
  let groupedFetchAborted = false;
  let tenantAFetchAborted = false;

  const groupedPayload = {
    interval: '1m',
    interval_ms: 60_000,
    truncated: false,
    series: [
      { label: 'us-east', points: [{ bucket_start: '2026-12-23T00:00:00Z', value: 12.5 }] },
      { label: 'eu-west', points: [{ bucket_start: '2026-12-23T00:00:00Z', value: 18.2 }] },
    ],
  };
  const ungroupedPayload = {
    interval: '1m',
    interval_ms: 60_000,
    truncated: false,
    series: [{ label: 'alpha.latency', points: [{ bucket_start: '2026-12-23T00:00:00Z', value: 15.0 }] }],
  };
  const tenantBPayload = {
    interval: '1m',
    interval_ms: 60_000,
    truncated: false,
    series: [{ label: 'beta.latency', points: [{ bucket_start: '2026-12-23T00:00:00Z', value: 4.0 }] }],
  };

  const fetchMock = vi.fn<typeof fetch>((input, init) => {
    const url = String(input);
    const body = typeof init?.body === 'string' ? (JSON.parse(init.body) as { group_by?: string[]; metric_name?: string }) : {};
    if (url.includes('/v1/tenants/board-a/observe/metrics/series')) {
      if (body.group_by?.includes('attributes.region') && !resolveLateGrouped) {
        init?.signal?.addEventListener('abort', () => {
          groupedFetchAborted = true;
        });
        // Intentionally ignore AbortSignal and resolve late with 2 regional series!
        return new Promise<Response>((res) => {
          resolveLateGrouped = res;
        });
      }
      if (body.group_by?.includes('attributes.region')) {
        init?.signal?.addEventListener('abort', () => {
          tenantAFetchAborted = true;
        });
        return new Promise<Response>((res) => {
          resolveLateTenantA = res;
        });
      }
      return Promise.resolve(
        new Response(JSON.stringify(ungroupedPayload), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
      );
    }
    if (url.includes('/v1/tenants/board-b/observe/metrics/series')) {
      return Promise.resolve(
        new Response(JSON.stringify(tenantBPayload), {
          status: 200,
          headers: { 'content-type': 'application/json' },
        }),
      );
    }
    return Promise.resolve(new Response(JSON.stringify({}), { status: 200 }));
  });
  vi.stubGlobal('fetch', fetchMock);

  const controller = new SessionController();
  controller.bindIdentity('board-a', 'user-a');
  const from = '2026-12-23T00:00:00Z';
  const to = '2026-12-23T01:00:00Z';

  // 1. Same-document selection switch: grouped (us-east, eu-west) resolves LATE after
  //    ungrouped selection has settled -> active ungrouped cache entry stays 1 series!
  const groupedOpts = observeMetricSeriesQueryOptions('board-a', 'user-a', {
    from,
    to,
    metric_name: 'alpha.latency',
    group_by: ['attributes.region'],
  });
  const ungroupedOpts = observeMetricSeriesQueryOptions('board-a', 'user-a', {
    from,
    to,
    metric_name: 'alpha.latency',
  });

  const lateGroupedPromise = controller.queryClient.fetchQuery(groupedOpts);
  const ungroupedData = await controller.queryClient.fetchQuery(ungroupedOpts);
  expect(ungroupedData.series.map((s) => s.label)).toEqual(['alpha.latency']);

  // Deliver the real 2-series HTTP 200 response late (bypassing abort)!
  resolveLateGrouped(
    new Response(JSON.stringify(groupedPayload), {
      status: 200,
      headers: { 'content-type': 'application/json' },
    }),
  );
  const lateGroupedData = await lateGroupedPromise;
  expect(lateGroupedData.series.map((s) => s.label)).toEqual(['us-east', 'eu-west']);
  // Active ungrouped selection is completely isolated from the late 2-series reply!
  const currentUngrouped = controller.queryClient.getQueryData(ungroupedOpts.queryKey);
  expect(currentUngrouped?.series.map((s) => s.label)).toEqual(['alpha.latency']);

  // 2. Equal-bounds workspace switch A -> B via resetForIdentityChange:
  //    Tenant A's 2-series HTTP 200 resolves LATE AFTER Tenant B resolves ->
  //    signals abort on A, new QueryClient holds ONLY Tenant B, zero A leakage!
  const lateTenantAPromise = controller.queryClient
    .fetchQuery({
      ...groupedOpts,
      staleTime: 0,
    })
    .catch(() => null);
  controller.resetForIdentityChange({ tenant: 'board-a', event: 'switch', broadcast: false });
  controller.bindIdentity('board-b', 'user-b');
  expect(tenantAFetchAborted).toBe(true);

  const tenantBOpts = observeMetricSeriesQueryOptions('board-b', 'user-b', {
    from,
    to,
    metric_name: 'beta.latency',
  });
  const tenantBData = await controller.queryClient.fetchQuery(tenantBOpts);
  expect(tenantBData.series.map((s) => s.label)).toEqual(['beta.latency']);

  // Deliver Tenant A's late 2-series HTTP 200 response AFTER Tenant B resolved!
  resolveLateTenantA(
    new Response(JSON.stringify(groupedPayload), {
      status: 200,
      headers: { 'content-type': 'application/json' },
    }),
  );
  await lateTenantAPromise;

  // Active Tenant B QueryClient has ZERO Tenant A entries and retains only beta.latency!
  expect(controller.queryClient.getQueryData(groupedOpts.queryKey)).toBeUndefined();
  expect(controller.queryClient.getQueryData(ungroupedOpts.queryKey)).toBeUndefined();
  expect(controller.queryClient.getQueryData(tenantBOpts.queryKey)?.series.map((s) => s.label)).toEqual([
    'beta.latency',
  ]);
  expect(groupedFetchAborted).toBe(false);

  controller.dispose();
});

const jsonResponse = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json' } });

test('same-user session reset disposes the old client and refetches under identical operation keys', async () => {
  const answered = (value: number) => ({
    interval: '1m',
    interval_ms: 60_000,
    truncated: false,
    series: [{ label: 'latency', group_values: {}, points: [{ bucket_start: '2026-12-23T00:00:00Z', value }] }],
  });
  const pending: AbortSignal[] = [];
  const fetchMock = vi.fn<typeof fetch>();
  vi.stubGlobal('fetch', fetchMock);

  const controller = new SessionController();
  controller.bindIdentity('board-a', 'user-a');
  const request = { from: '2026-12-23T00:00:00Z', to: '2026-12-23T01:00:00Z', metric_name: 'latency' };
  const before = observeMetricSeriesQueryOptions('board-a', 'user-a', request);
  fetchMock.mockResolvedValueOnce(jsonResponse(answered(1)));
  expect((await controller.queryClient.fetchQuery(before)).series[0]?.points[0]?.value).toBe(1);
  controller.recordRecent({ key: 'metric', href: '/t/board-a/observe', label: 'Metrics' });

  // A second read is still outstanding when the session ends.
  const other = observeMetricSeriesQueryOptions('board-a', 'user-a', { ...request, group_by: ['attributes.region'] });
  fetchMock.mockImplementationOnce((_input, init) => {
    const signal = init?.signal;
    if (!signal) throw new Error('the read carries no abort signal');
    pending.push(signal);
    return new Promise<Response>((_resolve, reject) => {
      signal.addEventListener('abort', () => reject(new DOMException('Aborted', 'AbortError')));
    });
  });
  const outstanding = controller.queryClient.fetchQuery(other).then(
    () => 'answered',
    () => 'cancelled',
  );
  await vi.waitFor(() => expect(pending).toHaveLength(1));

  const oldClient = controller.queryClient;
  const newClient = controller.resetForIdentityChange({ tenant: 'board-a', event: 'logout', broadcast: false });
  expect(newClient).not.toBe(oldClient);
  expect(controller.queryClient).toBe(newClient);
  expect(oldClient.getQueryCache().getAll()).toEqual([]);
  expect(newClient.getQueryCache().getAll()).toEqual([]);
  expect(controller.recent).toEqual([]);
  expect(controller.activeViewer).toBeNull();
  expect(pending[0]?.aborted).toBe(true);
  expect(await outstanding).toBe('cancelled');

  // The same person returns to the same view: identical keys, and still a new request.
  controller.bindIdentity('board-a', 'user-a');
  const after = observeMetricSeriesQueryOptions('board-a', 'user-a', request);
  expect(after.queryKey).toEqual(before.queryKey);
  fetchMock.mockResolvedValueOnce(jsonResponse(answered(2)));
  expect((await controller.queryClient.fetchQuery(after)).series[0]?.points[0]?.value).toBe(2);
  expect(fetchMock).toHaveBeenCalledTimes(3);
  expect(oldClient.getQueryCache().getAll()).toEqual([]);

  controller.dispose();
});

test('a refused resource drops only its own disclosed data and keeps siblings and the session', async () => {
  const fetchMock = vi.fn<typeof fetch>();
  vi.stubGlobal('fetch', fetchMock);
  const controller = new SessionController();
  controller.bindIdentity('acme', 'user-1');
  const client = controller.queryClient;
  const broadcast = vi.spyOn(controller, 'broadcast');
  const first = credentialsQueryOptions('acme', 'user-1', null);
  const second = credentialsQueryOptions('acme', 'user-1', 'cursor-2');
  for (const options of [first, second]) {
    fetchMock.mockResolvedValueOnce(jsonResponse({ credentials: [] }));
    await client.fetchQuery(options);
  }

  fetchMock.mockResolvedValueOnce(jsonResponse({ code: 'WYRD_AUTH_403_FORBIDDEN', title: 'Forbidden', status: 403 }, 403));
  await expect(client.fetchQuery({ ...first, staleTime: 0 })).rejects.toMatchObject({ kind: 'refused' });
  expect(fetchMock).toHaveBeenCalledTimes(3);
  expect(client.getQueryState(first.queryKey)).toMatchObject({ status: 'error', data: undefined });
  expect(client.getQueryData(second.queryKey)).toMatchObject({ credentials: [] });
  expect(controller.activeViewer).toBe('user-1');
  expect(controller.hidden).toBe(false);

  // Evicting names one exact key: the first page's key is not a prefix of the second's.
  controller.evictQuery(first.queryKey);
  expect(client.getQueryState(first.queryKey)).toBeUndefined();
  expect(client.getQueryData(second.queryKey)).toMatchObject({ credentials: [] });
  expect(controller.queryClient).toBe(client);
  expect(controller.activeViewer).toBe('user-1');
  expect(broadcast).not.toHaveBeenCalled();

  controller.dispose();
});

test.each([401, 403, 404])('data withdrawn by a %i stays gone through a failed retry until an authorized read', async (status) => {
  const client = createSessionQueryClient();
  const asset = analyticsAssetQueryOptions('acme', 'user-1', 'asset-1');
  const library = analyticsLibraryQueryOptions('acme', 'user-1', { kind: 'query' });
  const fetchMock = vi.fn<typeof fetch>();
  vi.stubGlobal('fetch', fetchMock);
  const assetObserver = new QueryObserver(client, { ...asset, enabled: false, retry: false });
  const libraryObserver = new InfiniteQueryObserver(client, { ...library, enabled: false, retry: false });
  const subscriptions = [assetObserver.subscribe(() => {}), libraryObserver.subscribe(() => {})];
  const readBoth = async (answer: number, title = '') => {
    fetchMock.mockImplementation(async (input) => {
      if (answer !== 200) return jsonResponse(fallbackProblem(answer), answer);
      const summary = { id: 'asset-1', title };
      return jsonResponse(String(input).includes('/assets/asset-1') ? { summary, title } : { assets: [summary] });
    });
    await Promise.all([assetObserver.refetch(), libraryObserver.refetch()]);
  };
  const expectShown = (title: string) => {
    expect(client.getQueryState(asset.queryKey)).toMatchObject({ status: 'success', data: { title } });
    expect(client.getQueryState(library.queryKey)).toMatchObject({
      status: 'success',
      data: { pages: [{ assets: [{ title }] }] },
    });
  };
  const expectNothingShown = (failure: number) => {
    for (const { queryKey } of [asset, library]) {
      const state = client.getQueryCache().find({ queryKey, exact: true })?.state;
      expect(state).toMatchObject({ status: 'error', error: { status: failure } });
      expect(state?.data).toBeUndefined();
    }
    expect(assetObserver.getCurrentResult().data).toBeUndefined();
    expect(libraryObserver.getCurrentResult().data).toBeUndefined();
  };

  try {
    await readBoth(200, 'Private');
    expectShown('Private');
    await readBoth(status);
    expectNothingShown(status);
    await readBoth(500);
    expectNothingShown(500);
    await readBoth(200, 'Granted again');
    expectShown('Granted again');
  } finally {
    for (const unsubscribe of subscriptions) unsubscribe();
    client.clear();
    vi.unstubAllGlobals();
  }
});

test('publishing a saved revision fills that revision and the latest without touching older ones', () => {
  const client = createSessionQueryClient();
  const revision = (number: number, sql: string) =>
    ({
      summary: { id: 'asset-1', revision: number },
      revision: number,
      title: `Query rev ${number}`,
      definition: { kind: 'query', spec: { sql } },
    }) as AnalyticsAsset;
  const cached = (number: number | null) =>
    client.getQueryData(analyticsAssetQueryOptions('acme', 'user-1', 'asset-1', number).queryKey);
  const [first, second] = [revision(1, 'SELECT 1'), revision(2, 'SELECT 2')];
  const original = structuredClone(first);

  publishSavedAsset(client, 'acme', 'user-1', first);
  expect(cached(null)).toBe(first);
  publishSavedAsset(client, 'acme', 'user-1', second);
  expect(cached(2)).toEqual(second);
  expect(cached(null)).toEqual(second);
  expect(cached(1)).toBe(first);
  expect(first).toEqual(original);

  // A slower answer for the older revision never moves the latest back.
  publishSavedAsset(client, 'acme', 'user-1', revision(1, 'SELECT 1'));
  expect(cached(null)).toEqual(second);
  expect(cached(1)).toEqual(original);
  client.clear();
});

test('facet fields share one request that is aborted only when every field has left', async () => {
  const requests: Array<{ body: Record<string, unknown>; signal: AbortSignal; answer: () => void }> = [];
  vi.stubGlobal(
    'fetch',
    vi.fn<typeof fetch>((_input, init) => {
      const signal = init?.signal;
      if (!signal || typeof init?.body !== 'string') throw new Error('a facet read carries a body and an abort signal');
      const body = JSON.parse(init.body) as { fields: string[] };
      return new Promise<Response>((resolve, reject) => {
        signal.addEventListener('abort', () => reject(new DOMException('Aborted', 'AbortError')));
        const facets = body.fields.map((field) => ({ field, values: [{ value: `${field}-value`, count: 1 }], next_cursor: null }));
        requests.push({ body, signal, answer: () => resolve(jsonResponse({ facets })) });
      });
    }),
  );
  const client = createSessionQueryClient();
  const facet = (field: string, search = '', cursor: string | null = null) =>
    facetFieldQueryOptions('acme', 'user-1', {
      domain: 'verify',
      field,
      from: '2026-12-23T00:00:00Z',
      to: '2026-12-23T01:00:00Z',
      filters: {},
      search,
      limit: 10,
      cursor,
    });
  const read = (options: ReturnType<typeof facet>) =>
    client.fetchQuery(options).then(
      (section) => section.values.map((each) => each.value),
      () => 'cancelled',
    );
  const leave = (options: ReturnType<typeof facet>) => client.cancelQueries({ queryKey: options.queryKey, exact: true });

  // Two fields of one population travel together, and each keeps its own cache entry.
  const [status, verdict] = [read(facet('status')), read(facet('verdict'))];
  await vi.waitFor(() => expect(requests).toHaveLength(1));
  expect(requests[0]?.body.fields).toEqual(['status', 'verdict']);
  await leave(facet('status'));
  expect(await status).toBe('cancelled');
  expect(requests[0]?.signal.aborted).toBe(false);
  requests[0]?.answer();
  expect(await verdict).toEqual(['verdict-value']);
  expect(client.getQueryData(facet('status').queryKey)).toBeUndefined();

  // A cached field is not asked for again beside a missing one.
  const [again, missing] = [read(facet('verdict')), read(facet('status'))];
  await vi.waitFor(() => expect(requests).toHaveLength(2));
  expect(requests[1]?.body.fields).toEqual(['status']);
  requests[1]?.answer();
  expect([await again, await missing]).toEqual([['verdict-value'], ['status-value']]);

  // The transport ends once the last field leaves, not before.
  const abandoned = [read(facet('status', 'pass')), read(facet('verdict', 'pass'))];
  await vi.waitFor(() => expect(requests).toHaveLength(3));
  await leave(facet('status', 'pass'));
  expect(requests[2]?.signal.aborted).toBe(false);
  await leave(facet('verdict', 'pass'));
  expect(requests[2]?.signal.aborted).toBe(true);
  expect(await Promise.all(abandoned)).toEqual(['cancelled', 'cancelled']);

  // A continuation belongs to one field, so it never joins another field's request.
  const pages = [read(facet('status', '', 'next')), read(facet('verdict', 'fail'))];
  await vi.waitFor(() => expect(requests).toHaveLength(5));
  const continuation = requests.slice(3).find((each) => each.body.cursors !== undefined);
  expect(continuation?.body).toMatchObject({ fields: ['status'], cursors: { status: 'next' } });
  for (const each of requests.slice(3)) each.answer();
  expect(await Promise.all(pages)).toEqual([['status-value'], ['verdict-value']]);
  client.clear();
});

test('protected analytical 401 notifies active SessionController while 403 refusal and disposed clients do not', async () => {
  const controller = new SessionController();
  controller.bindIdentity('board-a', 'user-1');

  let expirySignals = 0;
  const unsub = controller.onUnauthenticated(() => {
    expirySignals += 1;
  });

  // Resource refusal (403) suppresses only that key and never triggers session expiry.
  await expect(
    controller.queryClient.fetchQuery({
      queryKey: ['tenant', 'board-a', 'viewer', 'user-1', 'analytical', 'refused'],
      queryFn: async () => {
        throw new SpaHttpError(403, { code: 'WYRD_PERMISSION_403_DENIED_RBAC', title: 'Forbidden' }, 'refused');
      },
      retry: false,
    }),
  ).rejects.toThrow();
  expect(expirySignals).toBe(0);

  // Confirmed 401 on an analytical read belonging to the active client fires session expiry.
  const firstClient = controller.queryClient;
  await expect(
    firstClient.fetchQuery({
      queryKey: ['tenant', 'board-a', 'viewer', 'user-1', 'analytical', 'expired'],
      queryFn: async () => {
        throw new SpaHttpError(401, { code: 'WYRD_AUTH_401_UNAUTHENTICATED', title: 'Session expired' }, 'unauthenticated');
      },
      retry: false,
    }),
  ).rejects.toThrow();
  expect(expirySignals).toBe(1);

  // After identity reset, a late 401 on the disposed client must never tear down the new session.
  controller.resetForIdentityChange({ broadcast: false });
  controller.bindIdentity('board-a', 'user-2');
  await expect(
    firstClient.fetchQuery({
      queryKey: ['tenant', 'board-a', 'viewer', 'user-1', 'analytical', 'late-expired'],
      queryFn: async () => {
        throw new SpaHttpError(401, { code: 'WYRD_AUTH_401_UNAUTHENTICATED', title: 'Session expired' }, 'unauthenticated');
      },
      retry: false,
    }),
  ).rejects.toThrow();
  expect(expirySignals).toBe(1);

  unsub();
  controller.dispose();
});

test('a 401 on any change ends the session once, while a refused change does not', async () => {
  const controller = new SessionController();
  controller.bindIdentity('board-a', 'user-1');
  let expirySignals = 0;
  const unsub = controller.onUnauthenticated(() => {
    expirySignals += 1;
  });
  const change = (status: number, code: string, kind: 'refused' | 'unauthenticated') =>
    controller.queryClient
      .getMutationCache()
      .build(controller.queryClient, { mutationFn: () => Promise.reject(new SpaHttpError(status, { code, title: 'Refused' }, kind)) })
      .execute(undefined);

  await expect(change(403, 'WYRD_AUTH_403_RECENT_LOGIN_REQUIRED', 'refused')).rejects.toThrow();
  expect(expirySignals).toBe(0);
  await expect(change(401, 'WYRD_AUTH_401_UNAUTHENTICATED', 'unauthenticated')).rejects.toThrow();
  expect(expirySignals).toBe(1);

  unsub();
  controller.dispose();
});
