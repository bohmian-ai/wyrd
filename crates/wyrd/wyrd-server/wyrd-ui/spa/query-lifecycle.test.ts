// @vitest-environment node
import { focusManager, MutationObserver, onlineManager, QueryObserver } from '@tanstack/react-query';
import { afterEach, expect, test, vi } from 'vitest';
import { classifyHttpError, fallbackProblem, SpaHttpError } from './lib/problems';
import { CACHE_TIERS, createSessionQueryClient, MAX_TRANSIENT_READ_RETRIES } from './lib/query';
import { credentialsQueryOptions, profileQueryOptions } from './lib/queries';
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

test('RT-4 mounted QueryClient coalesces preload+observer, reuses fresh data, serves retained stale data on return, respects 1h gcTime, and ignores focus/reconnect', async () => {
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

test('RT-4 QueryClient retries transient reads with exact backoff (250ms, 500ms), stops after 2 retries, and cancels cleanly', async () => {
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

test('RT-4 QueryClient never retries 4xx, password-invalid 401, refusal, or failing mutations', async () => {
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
  markPendingProviderLogin('board-a', 1_000);
  expect(consumePendingProviderLogin('board-a', { isFixedReturn: false, now: 2_000 })).toBe(false);
  expect(consumePendingProviderLogin('board-b', { isFixedReturn: true, now: 2_000 })).toBe(false);
  expect(consumePendingProviderLogin('board-a', { isFixedReturn: true, now: 2_000 })).toBe(true);
  expect(consumePendingProviderLogin('board-a', { isFixedReturn: true, now: 2_000 })).toBe(false);

  // Abandoned attempt cleared on login/invitation mount.
  markPendingProviderLogin('board-a', 1_000);
  clearPendingProviderLogin('board-a');
  expect(consumePendingProviderLogin('board-a', { isFixedReturn: true, now: 2_000 })).toBe(false);

  // Stale marker (>10 min) never emits a false login notification.
  markPendingProviderLogin('board-a', 1_000);
  expect(consumePendingProviderLogin('board-a', { isFixedReturn: true, now: 1_000 + 11 * 60 * 1000 })).toBe(false);
});

test('FIND-003-20 same-tenant navigation guard keeps cumulative selected-session fetches at 1', async () => {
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
