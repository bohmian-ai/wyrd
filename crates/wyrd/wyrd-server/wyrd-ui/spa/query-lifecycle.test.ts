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

test('RT-4 production settings queryOptions coalesce preload+observer, reuse fresh data, refresh stale data, respect 1h gcTime, and ignore focus/reconnect', async () => {
  vi.useFakeTimers();
  const client = createSessionQueryClient();
  const fetchMock = vi.fn<typeof fetch>();
  vi.stubGlobal('fetch', fetchMock);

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
  const observer = new QueryObserver(client, opts);
  const unsubscribe = observer.subscribe(() => {});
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
  expect(observer.getCurrentResult().data?.username).toBe('alpha-human');

  // Fresh return reuses cached result without another request.
  const fresh = await client.fetchQuery(opts);
  expect(fresh.username).toBe('alpha-human');
  expect(fetchMock).toHaveBeenCalledTimes(1);

  // Advance past 1-hour staleTime: prior data stays visible during 1 background refresh.
  vi.advanceTimersByTime(3_600_001);
  // Focus and reconnect with an active stale observer trigger ZERO automatic network calls.
  focusManager.setFocused(false);
  focusManager.setFocused(true);
  onlineManager.setOnline(false);
  onlineManager.setOnline(true);
  await vi.advanceTimersByTimeAsync(10);
  expect(fetchMock).toHaveBeenCalledTimes(1);

  fetchMock.mockResolvedValueOnce(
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
  const refresh = client.fetchQuery(opts);
  // Previous data remains visible while refresh runs.
  expect(client.getQueryData(opts.queryKey)?.username).toBe('alpha-human');
  expect((await refresh).username).toBe('alpha-human-v2');
  expect(fetchMock).toHaveBeenCalledTimes(2);

  // Unsubscribe and advance past 1-hour inactive gcTime: entry is evicted.
  unsubscribe();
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

  client.clear();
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
