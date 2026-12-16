// @vitest-environment node
import { expect, test, vi } from 'vitest';
import { requestGate, requireApiSession, requireTenantSession, tenantAction } from '~/server/session';
import { LocalSessions, reject } from './session';

/** The server's answer to each session lookup the request helpers make. */
const read = vi.hoisted(() => vi.fn());
vi.mock('./browser-sessions', () => ({ browserSessions: { read } }));

test('missing, forged, expired and revoked sessions fail closed', () => {
  const sessions = new LocalSessions();
  expect(sessions.read(undefined, 0)).toMatchObject({ problem: { status: 401 } });
  expect(sessions.read('forged', 0)).toMatchObject({ problem: { status: 401 } });
  const id = sessions.create(100);
  expect(sessions.read(id, 100).session?.subject.name).toBe('Jordan Reyes');
  expect(sessions.read(id, 100 + 15 * 60_000)).toMatchObject({
    problem: { code: 'WYRD_AUTH_401_TOKEN_EXPIRED' }
  });
  const next = sessions.create(200);
  sessions.remove(next);
  expect(sessions.read(next, 200).session).toBeNull();
});

test('cookie is opaque and page metadata excludes session authority', () => {
  const sessions = new LocalSessions();
  const id = sessions.create();
  expect(id).toMatch(/^[a-f0-9]{64}$/);
  const { session } = sessions.read(id);
  expect(session).not.toBeNull();
  const safe = sessions.metadata(session!);
  expect(Object.keys(safe).sort()).toEqual(['expiresAt', 'subject', 'tenants']);
  expect(JSON.stringify(safe)).not.toContain(id);
  expect(JSON.stringify(safe)).not.toContain('tenantId');
});

/** The thrown value of a request helper that must refuse. */
const thrown = (refusing: Promise<unknown>) =>
  refusing.then(
    () => {
      throw new Error('the request was not refused');
    },
    (cause: unknown) => cause as Response
  );

test('the root gate refuses a mutation without this exact public Origin before anything runs, and passes the rest', async () => {
  const gate = (request: Request) => {
    const next = vi.fn(async () => new Response('ran'));
    return { next, answer: requestGate({ request, params: {}, context: {} as never, unstable_pattern: '' } as never, next) as Promise<Response> };
  };
  const post = (path: string, headers: Record<string, string>) => new Request(`http://localhost${path}`, { method: 'POST', headers, body: new FormData() });
  for (const headers of [{}, { origin: 'http://evil.test' }, { origin: 'http://localhost:8080' }] as Record<string, string>[]) {
    const { next, answer } = gate(post('/t/acme/verify/executions/exec_1/cancel', headers));
    const refused = await answer;
    expect([refused.status, ((await refused.json()) as { code: string }).code]).toEqual([403, 'WYRD_AUTH_403_ORIGIN_REFUSED']);
    expect(next).not.toHaveBeenCalled();
  }
  for (const request of [
    post('/t/acme/verify/executions/exec_1/cancel', { origin: 'http://localhost' }),
    new Request('http://localhost/t/acme/verify'),
    // Rust's authorization server judges its own requests.
    post('/auth/browser/login', {}),
  ]) {
    const { next, answer } = gate(request);
    expect(await (await answer).text()).toBe('ran');
    expect(next).toHaveBeenCalledOnce();
  }
  expect(read).not.toHaveBeenCalled();
});

test('without a live session a page goes to sign-in and a resource read answers the problem; a refused lookup is its safe problem', async () => {
  const page = new Request('http://localhost/t/acme');
  read.mockResolvedValueOnce(null);
  const redirected = await thrown(requireTenantSession('acme', page));
  expect([redirected.status, redirected.headers.get('location')]).toEqual([302, '/t/acme/login']);

  read.mockResolvedValueOnce(null);
  const unauthenticated = await thrown(requireApiSession('acme', page));
  expect([unauthenticated.status, ((await unauthenticated.json()) as { code: string }).code]).toEqual([401, 'WYRD_AUTH_401_UNAUTHENTICATED']);

  read.mockImplementationOnce(() => reject('expired'));
  await expect(requireTenantSession('acme', page)).rejects.toMatchObject({ init: { status: 401 }, data: { code: 'WYRD_AUTH_401_TOKEN_EXPIRED' } });
});

test('a request reads its session once, and the loaders after an action read it again', async () => {
  read.mockReset();
  const live = { tenantKey: 'acme' };
  read.mockResolvedValueOnce(live).mockResolvedValueOnce(null);
  const request = new Request('http://localhost/t/acme/settings/sign-in', { method: 'POST', headers: { origin: 'http://localhost' }, body: new FormData() });
  const answer = await requestGate({ request, params: {}, context: {} as never, unstable_pattern: '' } as never, async () => {
    expect((await requireTenantSession('acme', request)).session).toBe(live);
    expect((await requireTenantSession('acme', request)).session).toBe(live);
    expect(read).toHaveBeenCalledOnce();
    // The action ends the session; the page rendered for its answer sends the browser to sign-in.
    await tenantAction('acme', request, async () => ({ done: true }));
    return thrown(requireTenantSession('acme', request));
  });
  expect(answer).toBeInstanceOf(Response);
  expect([(answer as Response).status, (answer as Response).headers.get('location')]).toEqual([302, '/t/acme/login']);
  expect(read).toHaveBeenCalledTimes(2);
});
