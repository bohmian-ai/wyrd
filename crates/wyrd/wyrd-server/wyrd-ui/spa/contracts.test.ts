// @vitest-environment node
import { afterEach, expect, test, vi } from 'vitest';
import {
  PROBLEM_EXAMPLES,
  type BrowserCredential,
  type BrowserSessionView,
  type CodeReviewReport,
  type CredentialListResponse,
  type CredentialMetadata,
  type CurrentUserProfile,
  type IssuedCredential,
  type JsonValue,
  type WyrdErrorCode,
  type WyrdProblem,
} from '@spa/generated/contracts';
import {
  credentialsPath,
  isValidKeyLifetimeDays,
  keyLifetimeSeconds,
  keyState,
  MAX_KEY_LIFETIME_DAYS,
  holdsPermission,
} from '@spa/lib/account';
import {
  getBrowserSessions,
  getCurrentUserProfile,
  getLoginMethods,
  listPrincipalCredentials,
  narrowCodeReviewReport,
  postPasswordLogin,
} from '@spa/lib/http';
import { fetchSignupProof, PROBLEMS, refusal } from '@spa/lib/onboarding';
import {
  fallbackProblem,
  parseProblem,
  problemGuidance,
  SpaHttpError,
} from '@spa/lib/problems';
import {
  credentialsQueryOptions,
  issueViewerCredential,
  profileQueryOptions,
  revokeViewerCredential,
  sessionListQueryOptions,
} from '@spa/lib/queries';
import { createSessionQueryClient, shouldRetryRead } from '@spa/lib/query';
import { isValidTenantKey, tenantKeyOf } from '@spa/lib/tenant';
import { safeNextPath } from '@spa/lib/tenant-navigation';

afterEach(() => {
  vi.restoreAllMocks();
});

test('generated BrowserSessionView.credential accepts serialized Rust enum variants and rejects the former object shape', () => {
  const validCredentials: readonly BrowserCredential[] = ['sso', 'api_key', 'password', 'social'];
  expect(validCredentials).toHaveLength(4);

  const validSession: BrowserSessionView = {
    tenant: 'acme',
    tenant_id: '01950000-0000-7000-8000-000000000001',
    tenant_name: 'Acme',
    principal_id: '01950000-0000-7000-8000-000000000002',
    principal_kind: 'user',
    username: 'alice',
    credential: 'password',
    hosted_billing: false,
    deleting: false,
    permissions: ['cards:read'],
    expires_at: '2026-12-31T00:00:00Z',
  };
  expect(validSession.credential).toBe('password');

  const ssoSession: BrowserSessionView = {
    ...validSession,
    username: null,
    credential: 'sso',
  };
  expect(ssoSession.username).toBeNull();

  // Control: former handwritten optional object shape must be rejected by TypeScript.
  const rejectedObjectCredential: BrowserSessionView = {
    ...validSession,
    // @ts-expect-error BrowserCredential is a serialized enum string, never an object.
    credential: { id: 'cred-1', kind: 'password' },
  };
  expect(rejectedObjectCredential).toBeDefined();

  // Control: omitting required `credential` must be rejected by TypeScript.
  // @ts-expect-error BrowserSessionView.credential is required.
  const rejectedMissingCredential: BrowserSessionView = {
    tenant: 'acme',
    tenant_id: '01950000-0000-7000-8000-000000000001',
    tenant_name: 'Acme',
    principal_id: '01950000-0000-7000-8000-000000000002',
    principal_kind: 'user',
    username: 'alice',
    permissions: ['cards:read'],
    expires_at: '2026-12-31T00:00:00Z',
  };
  expect(rejectedMissingCredential).toBeDefined();
});

test('credential issuance and listing use distinct generated response contracts and preserve optional fields', () => {
  const issued: IssuedCredential = { id: 'cred-1', credential: 'wyrd_sk_secret' };
  const metadata: CredentialMetadata = {
    id: 'cred-1',
    prefix: 'wyrd_sk_abcd',
    created_at: '2026-12-01T00:00:00Z',
    expires_at: null,
    last_used_at: null,
    revoked_at: null,
  };
  const listed: CredentialListResponse = { credentials: [metadata] };
  const profile: CurrentUserProfile = {
    authentication: 'password',
    display_name: null,
    email: null,
    permissions: ['cards:read'],
    principal_id: 'u1',
    principal_kind: 'user',
    tenant: 'acme',
    tenant_id: 't1',
    username: 'alice',
  };

  // @ts-expect-error IssuedCredential cannot satisfy CredentialListResponse.
  const wrongList: CredentialListResponse = issued;
  // @ts-expect-error CredentialListResponse cannot satisfy IssuedCredential.
  const wrongIssued: IssuedCredential = listed;

  expect(profile.principal_kind).toBe('user');
  expect(listed.next_cursor).toBeUndefined();
  expect(wrongList).toBeDefined();
  expect(wrongIssued).toBeDefined();
});

test('generated PROBLEM_EXAMPLES conform to WyrdProblem and canonical catalog codes', () => {
  const entries = Object.entries(PROBLEM_EXAMPLES);
  expect(entries.length).toBeGreaterThan(20);
  for (const [key, value] of entries) {
    const typed: WyrdProblem & { readonly code: WyrdErrorCode } = value;
    expect(typed.code, key).toMatch(/^WYRD_/);
    expect(typed.status, key).toBeGreaterThanOrEqual(400);
    expect(typed.title.length, key).toBeGreaterThan(0);
  }
  expect(fallbackProblem(403).code).toBe('WYRD_PERMISSION_403_DENIED_RBAC');
  expect(fallbackProblem(503).code).toBe('WYRD_SPEC_502_UPSTREAM_FAILURE');
  expect(fallbackProblem(503).status).toBe(503);
  // Preserves unfamiliar server-provided codes without rejecting them.
  const futureCode = parseProblem(422, { code: 'WYRD_FUTURE_422_NEW_CHECK', title: 'Future check', status: 422 });
  expect(futureCode.code).toBe('WYRD_FUTURE_422_NEW_CHECK');
  expect(problemGuidance({ title: 'Rate limited', details: { retry_after_seconds: 12 } })).toBe('Try again in 12 seconds.');
  expect(problemGuidance({ title: 'Rate limited', details: { retry_after_seconds: 90 } })).toBe('Try again in 2 minutes.');
  expect(problemGuidance({ title: 'Rate limited', details: { retry_after_seconds: 60 } })).toBe('Try again in 1 minute.');
});

test('http boundary surfaces network failure, cancellation, malformed 2xx, and server problems distinctly', async () => {
  const fetchMock = vi.fn<typeof fetch>();
  vi.stubGlobal('fetch', fetchMock);

  // Cancellation produces kind='aborted' with no fabricated Wyrd code.
  fetchMock.mockRejectedValueOnce(new DOMException('Aborted', 'AbortError'));
  await expect(getBrowserSessions({ tenant: 'acme' })).rejects.toMatchObject({
    kind: 'aborted',
    serverProblem: null,
  });

  // Network failure produces kind='network' with no fabricated Wyrd code.
  fetchMock.mockRejectedValueOnce(new TypeError('Failed to fetch'));
  try {
    await getBrowserSessions({ tenant: 'acme' });
    expect.unreachable();
  } catch (err) {
    expect(err).toBeInstanceOf(SpaHttpError);
    const httpErr = err as SpaHttpError;
    expect(httpErr.kind).toBe('network');
    expect(httpErr.serverProblem).toBeNull();
    expect(httpErr.problem.code).toBeUndefined();
  }

  // Malformed JSON on 200 produces kind='malformed' with no fabricated Wyrd code.
  fetchMock.mockResolvedValueOnce(new Response('not-json', { status: 200 }));
  await expect(getCurrentUserProfile('acme')).rejects.toMatchObject({
    kind: 'malformed',
    serverProblem: null,
  });

  // Wrong JSON shape on 200 produces kind='malformed'.
  fetchMock.mockResolvedValueOnce(new Response(JSON.stringify({ wrong: true }), { status: 200 }));
  await expect(getCurrentUserProfile('acme')).rejects.toMatchObject({
    kind: 'malformed',
    serverProblem: null,
  });

  // Server 403 carries real serverProblem.
  fetchMock.mockResolvedValueOnce(
    new Response(
      JSON.stringify({ code: 'WYRD_PERMISSION_403_DENIED_RBAC', title: 'Denied', status: 403 }),
      { status: 403 },
    ),
  );
  await expect(getCurrentUserProfile('acme')).rejects.toMatchObject({
    kind: 'refused',
    status: 403,
    serverProblem: { code: 'WYRD_PERMISSION_403_DENIED_RBAC' },
  });

  // Body-stream failure AFTER headers preserves cancellation and network failure distinctly on both 200 and 503.
  const failingStreamResponse = (status: number, err: unknown) => {
    const stream = new ReadableStream({
      start(controller) {
        controller.error(err);
      },
    });
    return new Response(stream, { status });
  };

  fetchMock.mockResolvedValueOnce(failingStreamResponse(200, new DOMException('Aborted', 'AbortError')));
  await expect(getBrowserSessions({ tenant: 'acme' })).rejects.toMatchObject({
    kind: 'aborted',
    serverProblem: null,
  });

  fetchMock.mockResolvedValueOnce(failingStreamResponse(200, new TypeError('network reset')));
  await expect(getBrowserSessions({ tenant: 'acme' })).rejects.toMatchObject({
    kind: 'network',
    serverProblem: null,
  });

  fetchMock.mockResolvedValueOnce(failingStreamResponse(503, new DOMException('Aborted', 'AbortError')));
  await expect(getBrowserSessions({ tenant: 'acme' })).rejects.toMatchObject({
    kind: 'aborted',
    serverProblem: null,
  });

  fetchMock.mockResolvedValueOnce(failingStreamResponse(503, new TypeError('network reset')));
  await expect(getBrowserSessions({ tenant: 'acme' })).rejects.toMatchObject({
    kind: 'network',
    serverProblem: null,
  });

  // Malformed element inside sessions array (`sessions: [null]`) is rejected at decode boundary (non-retryable malformed, never TypeError in Query).
  fetchMock.mockResolvedValueOnce(new Response(JSON.stringify({ sessions: [null] }), { status: 200 }));
  await expect(getBrowserSessions({ tenant: 'acme' })).rejects.toMatchObject({
    kind: 'malformed',
    serverProblem: null,
  });

  // Malformed consumed collections (`signup_providers: "google"`, `permission_ceiling: "cards:read"`)
  // and missing session `credential` fail at the HTTP decode boundary as non-retryable malformed errors.
  fetchMock.mockResolvedValueOnce(
    new Response(
      JSON.stringify({ password: true, providers: [], signup_providers: 'google' }),
      { status: 200 },
    ),
  );
  const badMethodsErr = await getLoginMethods({}).catch((e: unknown) => e);
  expect(badMethodsErr).toBeInstanceOf(SpaHttpError);
  expect(badMethodsErr).toMatchObject({ kind: 'malformed', serverProblem: null });
  expect(shouldRetryRead(0, badMethodsErr)).toBe(false);

  fetchMock.mockResolvedValueOnce(
    new Response(
      JSON.stringify({ credentials: [{ id: 'c1', permission_ceiling: 'cards:read' }] }),
      { status: 200 },
    ),
  );
  const badCredsErr = await listPrincipalCredentials('acme', 'p1', { limit: 50 }).catch((e: unknown) => e);
  expect(badCredsErr).toBeInstanceOf(SpaHttpError);
  expect(badCredsErr).toMatchObject({ kind: 'malformed', serverProblem: null });
  expect(shouldRetryRead(0, badCredsErr)).toBe(false);

  fetchMock.mockResolvedValueOnce(
    new Response(JSON.stringify({ tenant: 'acme', principal_id: 'p1' }), { status: 200 }),
  );
  await expect(
    postPasswordLogin({ tenant: 'acme', username: 'alice', password: 'pw' }),
  ).rejects.toMatchObject({ kind: 'malformed', serverProblem: null });

  // Onboarding refusal preserves actual server HTTP status and code instead of fabricating replacements.
  const methodRefusal = new SpaHttpError(
    403,
    parseProblem(403, {
      code: 'WYRD_AUTH_403_METHOD_UNAVAILABLE',
      status: 403,
      title: 'Method unavailable',
    }),
    'refused',
    parseProblem(403, {
      code: 'WYRD_AUTH_403_METHOD_UNAVAILABLE',
      status: 403,
      title: 'Method unavailable',
    }),
  );
  const mappedMethod = refusal(methodRefusal, {
    WYRD_AUTH_403_METHOD_UNAVAILABLE: PROBLEMS.disabled,
  });
  expect(mappedMethod.status).toBe(403);
  expect(mappedMethod.code).toBe('WYRD_AUTH_403_METHOD_UNAVAILABLE');
  expect(mappedMethod.title).toBe(PROBLEMS.disabled.title);

  // Unfamiliar 503 upstream failure preserves status 503 and server code.
  const upstream503 = parseProblem(503, {
    code: 'WYRD_FUTURE_503_RELAY_DOWN',
    status: 503,
    title: 'Relay unavailable',
  });
  const mapped503 = refusal(new SpaHttpError(503, upstream503, 'unavailable', upstream503));
  expect(mapped503.status).toBe(503);
  expect(mapped503.code).toBe('WYRD_FUTURE_503_RELAY_DOWN');

  // fetchSignupProof 401 preserves status 401 and actual server code.
  fetchMock.mockResolvedValueOnce(
    new Response(
      JSON.stringify({ code: 'WYRD_AUTH_401_INVALID_TOKEN', title: 'Expired', status: 401 }),
      { status: 401 },
    ),
  );
  await expect(fetchSignupProof()).rejects.toMatchObject({
    status: 401,
    problem: { status: 401, code: 'WYRD_AUTH_401_INVALID_TOKEN', title: PROBLEMS.expired.title },
  });
});

test('shared tenant key, safeNextPath, and account helpers enforce exact boundaries', () => {
  for (const valid of ['a', 'acme', 'team_1-a', 'a'.repeat(63)]) {
    expect(isValidTenantKey(valid), valid).toBe(true);
  }
  for (const invalid of ['', 'Acme', '-acme', '_acme', 'acme!', 'a'.repeat(64), 'a/b', 'a b']) {
    expect(isValidTenantKey(invalid), invalid).toBe(false);
  }
  expect(tenantKeyOf('https://wyrd.example/t/acme/settings/account')).toBe('acme');
  expect(tenantKeyOf('/t/team_1-a?x=1')).toBe('team_1-a');
  expect(tenantKeyOf('/t/acme%2fother')).toBeNull();
  expect(tenantKeyOf('/t/BAD')).toBeNull();

  expect(safeNextPath('/t/acme', 'acme', 'https://wyrd.example/t/acme/login')).toBe('/t/acme');
  expect(safeNextPath('/t/acme?tab=1#top', 'acme', 'https://wyrd.example/t/acme/login')).toBe('/t/acme?tab=1#top');
  expect(safeNextPath('/t/acme/settings/account?after=c1', 'acme', 'https://wyrd.example/t/acme/login')).toBe(
    '/t/acme/settings/account?after=c1',
  );
  expect(safeNextPath('/t/acme%2fother', 'acme', 'https://wyrd.example/t/acme/login')).toBeNull();
  expect(safeNextPath('/t/acme2/settings', 'acme', 'https://wyrd.example/t/acme/login')).toBeNull();
  expect(safeNextPath('https://evil.test/t/acme', 'acme', 'https://wyrd.example/t/acme/login')).toBeNull();
  expect(safeNextPath('//evil.test/t/acme', 'acme', 'https://wyrd.example/t/acme/login')).toBeNull();

  expect(isValidKeyLifetimeDays(1)).toBe(true);
  expect(isValidKeyLifetimeDays(MAX_KEY_LIFETIME_DAYS)).toBe(true);
  expect(isValidKeyLifetimeDays(0)).toBe(false);
  expect(isValidKeyLifetimeDays(MAX_KEY_LIFETIME_DAYS + 1)).toBe(false);
  expect(isValidKeyLifetimeDays(1.5)).toBe(false);
  expect(keyLifetimeSeconds(30)).toBe(2_592_000);
  expect(credentialsPath('user/1', { limit: 50 })).toBe('/principals/user%2F1/credentials?limit=50');
  expect(credentialsPath('user/1', { limit: 50, cursor: 'a+b' })).toBe(
    '/principals/user%2F1/credentials?limit=50&cursor=a%2Bb',
  );
  expect(keyState({ revoked_at: '2026-01-01T00:00:00Z', expires_at: null }, Date.parse('2026-01-02T00:00:00Z'))).toBe(
    'revoked',
  );
  expect(keyState({ revoked_at: null, expires_at: '2026-01-01T00:00:00Z' }, Date.parse('2026-01-02T00:00:00Z'))).toBe(
    'expired',
  );
  expect(keyState({ revoked_at: null, expires_at: '2026-01-03T00:00:00Z' }, Date.parse('2026-01-02T00:00:00Z'))).toBe(
    'active',
  );
});

test('issueViewerCredential and revokeViewerCredential invalidate only the changed viewer credential pages without touching profile, session list, or another viewer', async () => {
  const client = createSessionQueryClient();
  const calls: string[] = [];
  const fetchMock = vi.fn<typeof fetch>(async (input, init) => {
    const url = String(input);
    const method = init?.method ?? 'GET';
    calls.push(`${method} ${url}`);
    if (method === 'POST' && url.endsWith('/credentials')) {
      return new Response(JSON.stringify({ id: 'cred-new', credential: 'wyrd_sk_new' }), { status: 200 });
    }
    if (method === 'DELETE') {
      return new Response(null, { status: 204 });
    }
    if (url.includes('/principals/me')) {
      return new Response(
        JSON.stringify({
          tenant: 'acme',
          tenant_id: 't1',
          principal_id: 'v1',
          principal_kind: 'user',
          username: 'alice',
          display_name: null,
          email: null,
          authentication: 'password',
          permissions: ['cards:read'],
        }),
        { status: 200 },
      );
    }
    if (url === '/auth/browser/session') {
      return new Response(JSON.stringify({ sessions: [] }), { status: 200 });
    }
    return new Response(JSON.stringify({ credentials: [] }), { status: 200 });
  });
  vi.stubGlobal('fetch', fetchMock);

  try {
    const v1Page1 = credentialsQueryOptions('acme', 'v1', null);
    const v1Page2 = credentialsQueryOptions('acme', 'v1', 'c1');
    const v2Page1 = credentialsQueryOptions('acme', 'v2', null);
    const v1Profile = profileQueryOptions('acme', 'v1');
    const v1Sessions = sessionListQueryOptions('acme', 'v1');

    // Warm all reads for both viewers.
    await Promise.all([
      client.fetchQuery(v1Page1),
      client.fetchQuery(v1Page2),
      client.fetchQuery(v2Page1),
      client.fetchQuery(v1Profile),
      client.fetchQuery(v1Sessions),
    ]);
    // Keep v1 page 1 actively observed so invalidation refetches only active v1 credentials.
    const unsub = client.getQueryCache().subscribe(() => {});
    const observer = new (await import('@tanstack/react-query')).QueryObserver(client, v1Page1);
    const unsubObs = observer.subscribe(() => {});
    calls.length = 0;

    await issueViewerCredential(client, 'acme', 'v1', {
      name: 'cli',
      permission_ceiling: ['cards:read'],
      expires_in: 86_400,
    });

    // Only POST + active v1 page 1 refetch ran; v1 page 2 is marked stale, while profile, sessions, and v2 stay fresh.
    expect(calls).toEqual([
      'POST /v1/tenants/acme/principals/v1/credentials',
      'GET /v1/tenants/acme/principals/v1/credentials?limit=50',
    ]);
    expect(client.getQueryState(v1Page2.queryKey)?.isInvalidated).toBe(true);
    expect(client.getQueryState(v2Page1.queryKey)?.isInvalidated).toBe(false);
    expect(client.getQueryState(v1Profile.queryKey)?.isInvalidated).toBe(false);
    expect(client.getQueryState(v1Sessions.queryKey)?.isInvalidated).toBe(false);

    calls.length = 0;
    await revokeViewerCredential(client, 'acme', 'v1', 'cred-new');
    expect(calls).toEqual([
      'DELETE /v1/tenants/acme/principals/v1/credentials/cred-new',
      'GET /v1/tenants/acme/principals/v1/credentials?limit=50',
    ]);
    expect(client.getQueryState(v2Page1.queryKey)?.isInvalidated).toBe(false);
    expect(client.getQueryState(v1Profile.queryKey)?.isInvalidated).toBe(false);
    expect(client.getQueryState(v1Sessions.queryKey)?.isInvalidated).toBe(false);

    unsubObs();
    unsub();
  } finally {
    client.clear();
  }
});

test('narrowCodeReviewReport accepts complete reports and returns null for any malformed member', () => {
  const anchor = { path: 'src/lib.rs', commit: 'a'.repeat(40), start_line: 3, end_line: 5 };
  const finding = {
    id: 'finding-1',
    severity: 'high',
    confidence: 'medium',
    title: 'Unchecked input',
    explanation: 'The value reaches the query unvalidated.',
    locations: [anchor],
    evidence: [anchor],
    remediation: { explanation: 'Validate it.', suggested_edit: { location: anchor, replacement: 'checked' } },
  } as const;
  const report = {
    format: 'code_review',
    version: 1,
    summary: 'One finding.',
    coverage: { complete: false, limitations: ['Generated files skipped.'] },
    findings: [finding],
  } as const satisfies CodeReviewReport;
  const without = (value: object, key: string): JsonValue =>
    Object.fromEntries(Object.entries(value).filter(([name]) => name !== key));

  const other = { ...finding, id: 'finding-2' };
  const edit = other.remediation.suggested_edit;
  const withFinding = (value: JsonValue): JsonValue => ({ ...report, findings: [finding, value] });
  const withAnchor = (value: JsonValue): JsonValue => withFinding({ ...other, locations: [value] });

  const accepted: Record<string, JsonValue> = {
    complete: report,
    'two distinct findings': withFinding(other),
    'no findings': { ...report, findings: [] },
    'no locations or remediation': withFinding({ ...other, locations: [], evidence: [], remediation: null }),
    'no suggested edit': withFinding({ ...other, remediation: { ...other.remediation, suggested_edit: null } }),
    'one line at the u32 limit': withAnchor({ ...anchor, start_line: 4_294_967_295, end_line: 4_294_967_295 }),
    'sha-256 commit': withAnchor({ ...anchor, commit: '0f'.repeat(32) }),
    'dotfile path': withAnchor({ ...anchor, path: '.github/a..b.yml' }),
  };
  for (const [name, value] of Object.entries(accepted)) {
    expect(narrowCodeReviewReport(value), name).toBe(value);
  }

  const refused: Record<string, JsonValue | undefined> = {
    absent: undefined,
    null: null,
    list: [report],
    'other format': { ...report, format: 'verdict' },
    'other version': { ...report, version: 2 },
    'coverage null': { ...report, coverage: null },
    'coverage without complete': { ...report, coverage: { limitations: [] } },
    'coverage without limitations': { ...report, coverage: { complete: true } },
    'coverage limitation not text': { ...report, coverage: { complete: true, limitations: [1] } },
    'findings not a list': { ...report, findings: {} },
    'only a null finding': { ...report, findings: [null] },
    'null finding after a valid one': withFinding(null),
    'text finding': withFinding('finding-2'),
    'empty finding id': withFinding({ ...other, id: '' }),
    'duplicate finding id': withFinding({ ...other, id: finding.id }),
    'unknown severity': withFinding({ ...other, severity: 'blocker' }),
    'unknown confidence': withFinding({ ...other, confidence: 'certain' }),
    'null location': withAnchor(null),
    'malformed evidence': withFinding({ ...other, evidence: [{ ...anchor, start_line: 0 }] }),
    'remediation without suggested_edit': withFinding({ ...other, remediation: { explanation: 'x' } }),
    'edit without location': withFinding({
      ...other,
      remediation: { ...other.remediation, suggested_edit: { replacement: 'y' } },
    }),
    'edit with a malformed location': withFinding({
      ...other,
      remediation: { ...other.remediation, suggested_edit: { ...edit, location: { ...anchor, end_line: 2 } } },
    }),
    'extra report member': { ...report, extra: true },
    'extra coverage member': { ...report, coverage: { ...report.coverage, extra: true } },
    'extra finding member': withFinding({ ...other, extra: true }),
    'extra location member': withAnchor({ ...anchor, extra: true }),
    'extra remediation member': withFinding({ ...other, remediation: { ...other.remediation, extra: true } }),
    'extra suggested edit member': withFinding({
      ...other,
      remediation: { ...other.remediation, suggested_edit: { ...edit, extra: true } },
    }),
    'both lines past u32': withAnchor({ ...anchor, start_line: 4_294_967_296, end_line: 4_294_967_296 }),
    'inverted range': withAnchor({ ...anchor, start_line: 9 }),
  };
  for (const line of [0, -1, 3.5, 4_294_967_296, '3', null]) {
    refused[`start_line ${JSON.stringify(line)}`] = withAnchor({ ...anchor, start_line: line, end_line: 4_294_967_295 });
    refused[`end_line ${JSON.stringify(line)}`] = withAnchor({ ...anchor, end_line: line });
  }
  for (const path of ['', '/abs', '../x', 'src/./x', 'src//x', 'src/', 'src\\x']) {
    refused[`path ${JSON.stringify(path)}`] = withAnchor({ ...anchor, path });
  }
  for (const commit of ['', 'HEAD', 'a'.repeat(39), 'a'.repeat(41), 'A'.repeat(40), 'g'.repeat(40)]) {
    refused[`commit ${JSON.stringify(commit)}`] = withAnchor({ ...anchor, commit });
  }
  for (const key of Object.keys(report)) refused[`report without ${key}`] = without(report, key);
  for (const key of Object.keys(other)) refused[`finding without ${key}`] = withFinding(without(other, key));
  for (const key of Object.keys(anchor)) refused[`location without ${key}`] = withAnchor(without(anchor, key));
  for (const [name, value] of Object.entries(refused)) {
    expect(narrowCodeReviewReport(value), name).toBeNull();
  }
});

test('a permission is held exactly or through an administrator wildcard, and by nothing else', () => {
  const holds = (...held: string[]) => holdsPermission(held, 'table_expiration:write');
  expect(holds('cards:read', 'table_expiration:write')).toBe(true);
  expect(holds('wildcard:wildcard')).toBe(true);
  expect(holds('table_expiration:read', 'cards:write')).toBe(false);
  expect(holds()).toBe(false);
});
