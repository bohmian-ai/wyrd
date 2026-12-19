/**
 * Merged React production host (`node build/index.js`) against a real Wyrd
 * server: authenticated page/data loading, a Bifrost-backed view, file
 * preview/download, and tenant/resource refusals. Nothing here mocks the BFF
 * or the server.
 *
 * Skipped unless `WYRD_UI_INTEGRATION=1`; needs `mise run ts:build`,
 * `ts:build:testing`, `build:server`, and `pnpm build` under `wyrd-ui`.
 * From the repository root:
 *
 *   mise exec -- scripts/postgres/with-test-postgres.sh -- bash -lc \
 *     'mise run db:migrate:all:inner && env WYRD_UI_INTEGRATION=1 \
 *      pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run app/lib/server/production-host.integration.test.ts'
 */
import { spawn, type ChildProcess } from 'node:child_process';
import { mkdtempSync, writeFileSync } from 'node:fs';
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { afterAll, beforeAll, expect, vi } from 'vitest';
import { Bifrost, Cards, TableConfig, WyrdClient } from 'wyrd-ai';
import { z } from 'zod';
import { declared, fixture, serverTest } from '../../../../../../../sdks/wyrd-sdk-ts/wyrd/tests/support/server.js';

vi.setConfig({ testTimeout: 120_000 });

const test = serverTest();
const UI_ROOT = resolve(import.meta.dirname, '../../..');

/** Pick an ephemeral local TCP port for the production BFF. */
function freePort(): Promise<number> {
  return new Promise((resolvePort, reject) => {
    const probe = createServer();
    probe.once('error', reject);
    probe.listen(0, '127.0.0.1', () => {
      const { port } = probe.address() as AddressInfo;
      probe.close(() => resolvePort(port));
    });
  });
}

let bffPort = 0;
let previousPublicUrl: string | undefined;

beforeAll(async () => {
  previousPublicUrl = process.env.WYRD_PUBLIC_URL;
  bffPort = await freePort();
  process.env.WYRD_PUBLIC_URL = `http://127.0.0.1:${bffPort}`;
});

afterAll(() => {
  if (previousPublicUrl === undefined) delete process.env.WYRD_PUBLIC_URL;
  else process.env.WYRD_PUBLIC_URL = previousPublicUrl;
});

/** Start the built React Router production host in front of `serverUrl` on `port`. */
async function startBff(serverUrl: string, port: number): Promise<{ origin: string; stop: () => void }> {
  const origin = `http://127.0.0.1:${port}`;
  const child: ChildProcess = spawn('node', ['build/index.js'], {
    cwd: UI_ROOT,
    env: { ...process.env, HOST: '127.0.0.1', PORT: String(port), ORIGIN: origin, WYRD_SERVER_URL: serverUrl },
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  const stderr: string[] = [];
  child.stderr?.on('data', (chunk: Buffer) => stderr.push(chunk.toString()));
  await new Promise<void>((ready, fail) => {
    child.stdout?.on('data', (chunk: Buffer) => {
      if (/listening on/i.test(chunk.toString())) ready();
    });
    child.once('exit', (code) => fail(new Error(`BFF exited with ${code}: ${stderr.join('')}`)));
  });
  return { origin, stop: () => void child.kill() };
}

/** Extract `name=value` cookie pairs from `Set-Cookie` headers. */
function cookieHeader(response: Response): string {
  return response.headers
    .getSetCookie()
    .map((header) => header.split(';', 1)[0])
    .join('; ');
}

const HUMAN_PASSWORD = 'ui-host-human-password-1';

/** Post local password credentials to `/t/{tenantKey}/login` on the BFF. */
function passwordSignIn(origin: string, tenantKey: string, username: string, password: string): Promise<Response> {
  return fetch(`${origin}/t/${tenantKey}/login`, {
    method: 'POST',
    headers: { origin, 'content-type': 'application/x-www-form-urlencoded' },
    body: new URLSearchParams({ intent: 'password', username, password }),
    redirect: 'manual',
  });
}

/** Create a local human User via the tenant's headless admin key, sign in by password on the BFF, and return the session cookie header. */
async function signIn(
  serverUrl: string,
  origin: string,
  tenantKey: string,
  adminKey: string,
  username: string,
  assignments: Array<{ role: string; scope: unknown }>,
): Promise<string> {
  const exchanged = await fetch(`${serverUrl}/auth/token`, {
    method: 'POST',
    body: new URLSearchParams({
      grant_type: 'urn:ietf:params:oauth:grant-type:token-exchange',
      subject_token: adminKey,
      subject_token_type: 'urn:wyrd:oauth:token-type:api_key',
    }),
  });
  expect(exchanged.status).toBe(200);
  const { access_token } = (await exchanged.json()) as { access_token: string };
  const created = await fetch(`${serverUrl}/v1/tenants/${tenantKey}/principals/users`, {
    method: 'POST',
    headers: {
      'x-wyrd-access-token': `Bearer ${access_token}`,
      'content-type': 'application/json',
      'idempotency-key': crypto.randomUUID(),
    },
    body: JSON.stringify({
      username,
      password: HUMAN_PASSWORD,
      assignments: assignments.length ? assignments : [{ role: 'viewer', scope: 'all' }],
    }),
  });
  expect(created.status, await created.clone().text()).toBeLessThan(300);
  if (!assignments.length) {
    const { principal_id } = (await created.json()) as { principal_id: string };
    const access = await fetch(`${serverUrl}/v1/tenants/${tenantKey}/principals/${principal_id}/access`, {
      headers: { 'x-wyrd-access-token': `Bearer ${access_token}` },
    });
    expect(access.status).toBe(200);
    const { grants } = (await access.json()) as { grants: Array<{ binding_id: string }> };
    for (const grant of grants) {
      const removed = await fetch(`${serverUrl}/v1/tenants/${tenantKey}/access/bindings/${grant.binding_id}`, {
        method: 'DELETE',
        headers: { 'x-wyrd-access-token': `Bearer ${access_token}`, 'idempotency-key': crypto.randomUUID() },
      });
      expect(removed.status, await removed.clone().text()).toBe(200);
    }
  }
  const response = await passwordSignIn(origin, tenantKey, username, HUMAN_PASSWORD);
  expect(response.status, await response.clone().text()).toBe(303);
  const cookie = cookieHeader(response);
  expect(cookie).toContain('=');
  return cookie;
}

test('merged React production host serves authenticated pages, Bifrost query, file preview/download, and tenant/resource refusals', async ({
  server,
}) => {
  const tenantA = 'ui-host-a';
  const tenantB = 'ui-host-b';
  const tenantAId = server.seedTenant(tenantA);
  const tenantBId = server.seedTenant(tenantB);
  const adminAKey = server.bootstrapServiceInTenant(tenantAId, ['admin'], 'ui-host-a-admin');
  const adminBKey = server.bootstrapServiceInTenant(tenantBId, ['admin'], 'ui-host-b-admin');

  const clientA = WyrdClient.connect({ credential: adminAKey });

  // Seed a Bifrost table in tenant A.
  const tableName = 'bifrost.datasets.ui_host_proof';
  const writer = await Bifrost.connect({
    client: clientA,
    table: TableConfig.fromJsonSchema(tableName, z.object({ label: z.string(), score: z.number().int() })),
  });
  await writer.register();
  writer.insert({ label: 'alpha', score: 42 });
  writer.insert({ label: 'beta', score: 99 });
  await writer.flush();
  await writer.shutdown();
  server.flushBifrost();

  // Declare a Model Card in tenant A for authenticated Card detail page loading.
  const cardsA = await Cards.connect({ client: clientA });
  const modelCard = declared(await cardsA.declareFromPath(fixture('cards/declare_and_pull/support-model.yaml')));

  // Seed an Experiment Run with a previewable text file and a non-previewable binary file.
  const tempDir = mkdtempSync(join(tmpdir(), 'wyrd-ui-host-'));
  const binPath = join(tempDir, 'payload.bin');
  writeFileSync(binPath, Buffer.from([0x00, 0x01, 0x02, 0x03]));
  const previewText = 'merged react host preview bytes';
  const { textCard, binCard } = await clientA.experiments.withRun({ experiment: 'ui-host-exp', runName: 'seed' }, async (run) => {
    const textCard = await run.logText(previewText, { path: 'notes/summary.txt' });
    const binCard = await run.logArtifact(binPath, { path: 'payload.bin' });
    return { textCard, binCard };
  });
  server.flushBifrost();

  const bff = await startBff(server.baseUrl, bffPort);
  try {
    const cookieA = await signIn(server.baseUrl, bff.origin, tenantA, adminAKey, 'ui-host-a-human-admin', [{ role: 'admin', scope: 'all' }]);
    const cookieViewerA = await signIn(server.baseUrl, bff.origin, tenantA, adminAKey, 'ui-host-a-human-none', []);
    const cookieB = await signIn(server.baseUrl, bff.origin, tenantB, adminBKey, 'ui-host-b-human-admin', [{ role: 'admin', scope: 'all' }]);

    // 1. Authenticated page and Card detail loading.
    const home = await fetch(`${bff.origin}/t/${tenantA}`, { headers: { cookie: cookieA } });
    expect(home.status).toBe(200);
    expect(await home.text()).toContain(tenantA);

    const detailUrl = `${bff.origin}/t/${tenantA}/cards/detail?${new URLSearchParams({
      kind: modelCard.kind,
      name: modelCard.name,
      version: modelCard.version,
    })}`;
    const detail = await fetch(detailUrl, { headers: { cookie: cookieA } });
    expect(detail.status).toBe(200);
    const detailHtml = await detail.text();
    expect(detailHtml).toContain(modelCard.name);
    expect(detailHtml).toContain(modelCard.version);

    // 2. Bifrost-backed view and query execution through the production BFF.
    const queryPage = await fetch(`${bff.origin}/t/${tenantA}/query`, { headers: { cookie: cookieA } });
    expect(queryPage.status).toBe(200);

    const queryRun = await fetch(`${bff.origin}/t/${tenantA}/query/api/run`, {
      method: 'POST',
      headers: {
        cookie: cookieA,
        origin: bff.origin,
        'content-type': 'application/json',
      },
      body: JSON.stringify({
        sql: `SELECT label, score FROM ${tableName} ORDER BY label`,
        params: '[]',
        limit: '100',
      }),
    });
    expect(queryRun.status).toBe(200);
    const queryJson = (await queryRun.json()) as { result: { rows: unknown[][] } };
    expect(queryJson.result.rows).toEqual([
      ['alpha', 42],
      ['beta', 99],
    ]);

    // 3. File download and inline preview through the production BFF.
    const artifactBase = `${bff.origin}/t/${tenantA}/cards/artifact?${new URLSearchParams({
      uid: textCard.uid ?? '',
      path: 'summary.txt',
    })}`;
    const downloaded = await fetch(artifactBase, { headers: { cookie: cookieA } });
    expect(downloaded.status).toBe(200);
    expect(downloaded.headers.get('content-disposition')).toContain('attachment');
    expect(downloaded.headers.get('x-content-type-options')).toBe('nosniff');
    expect(await downloaded.text()).toBe(previewText);

    const previewed = await fetch(`${artifactBase}&inline=1`, { headers: { cookie: cookieA } });
    expect(previewed.status).toBe(200);
    expect(previewed.headers.get('x-content-type-options')).toBe('nosniff');
    expect(await previewed.text()).toBe(previewText);

    const blockedPreview = await fetch(
      `${bff.origin}/t/${tenantA}/cards/artifact?${new URLSearchParams({
        uid: binCard.uid ?? '',
        path: 'payload.bin',
        inline: '1',
      })}`,
      { headers: { cookie: cookieA } },
    );
    expect(blockedPreview.status).toBe(400);

    // 4. Tenant isolation and resource permission refusals.
    const crossTenantSameUrl = await fetch(artifactBase, { headers: { cookie: cookieB }, redirect: 'manual' });
    expect([302, 401, 403]).toContain(crossTenantSameUrl.status);

    const crossTenantOwnUrl = await fetch(
      `${bff.origin}/t/${tenantB}/cards/artifact?${new URLSearchParams({
        uid: textCard.uid ?? '',
        path: 'summary.txt',
      })}`,
      { headers: { cookie: cookieB } },
    );
    expect(crossTenantOwnUrl.status).toBe(404);

    const deniedArtifact = await fetch(artifactBase, { headers: { cookie: cookieViewerA } });
    expect(deniedArtifact.status).toBe(403);
    expect(await deniedArtifact.json()).toMatchObject({ code: expect.stringMatching(/_403_/) });

    const deniedQuery = await fetch(`${bff.origin}/t/${tenantA}/query/api/run`, {
      method: 'POST',
      headers: {
        cookie: cookieViewerA,
        origin: bff.origin,
        'content-type': 'application/json',
      },
      body: JSON.stringify({
        sql: `SELECT label, score FROM ${tableName} ORDER BY label`,
        params: '[]',
        limit: '100',
      }),
    });
    expect(deniedQuery.status).toBe(403);
    expect(await deniedQuery.json()).toMatchObject({ problem: { code: 'WYRD_PERMISSION_403_DENIED_RBAC' } });

    // 5. Duplicate workspace cookies are forwarded to Rust and rejected without mutating either session.
    const secondLogin = await passwordSignIn(bff.origin, tenantA, 'ui-host-a-human-admin', HUMAN_PASSWORD);
    expect(secondLogin.status, await secondLogin.clone().text()).toBe(303);
    const cookieA2 = cookieHeader(secondLogin);
    expect(cookieA2).not.toBe(cookieA);
    const ambiguousCookie = `${cookieA}; ${cookieA2}`;

    const ambiguousPage = await fetch(`${bff.origin}/t/${tenantA}`, { headers: { cookie: ambiguousCookie }, redirect: 'manual' });
    expect(ambiguousPage.status).toBe(400);
    expect(await ambiguousPage.text()).not.toContain(modelCard.name);

    const ambiguousDetail = await fetch(detailUrl, { headers: { cookie: ambiguousCookie }, redirect: 'manual' });
    expect(ambiguousDetail.status).toBe(400);
    expect(await ambiguousDetail.text()).not.toContain(modelCard.name);

    const ambiguousLogout = await fetch(`${bff.origin}/t/${tenantA}/settings/account`, {
      method: 'POST',
      headers: { cookie: ambiguousCookie, origin: bff.origin, 'content-type': 'application/x-www-form-urlencoded' },
      body: new URLSearchParams({ intent: 'logout' }),
      redirect: 'manual',
    });
    expect(ambiguousLogout.status).toBe(400);

    const newPassword = 'ui-host-human-password-2';
    const ambiguousPassword = await fetch(`${bff.origin}/t/${tenantA}/settings/account`, {
      method: 'POST',
      headers: { cookie: ambiguousCookie, origin: bff.origin, 'content-type': 'application/x-www-form-urlencoded' },
      body: new URLSearchParams({ intent: 'password', currentPassword: HUMAN_PASSWORD, newPassword }),
      redirect: 'manual',
    });
    expect(ambiguousPassword.status).toBe(400);

    const expectProtectedDetail = async (cookie: string) => {
      const response = await fetch(detailUrl, { headers: { cookie }, redirect: 'manual' });
      expect(response.status).toBe(200);
      expect(response.headers.get('location')).toBeNull();
      const html = await response.text();
      expect(html).toContain(modelCard.name);
      expect(html).not.toContain('name="intent" value="password"');
    };

    // Password was not changed and both sessions remain independently live.
    expect((await passwordSignIn(bff.origin, tenantA, 'ui-host-a-human-admin', newPassword)).status).toBe(401);
    const unchangedLogin = await passwordSignIn(bff.origin, tenantA, 'ui-host-a-human-admin', HUMAN_PASSWORD);
    expect(unchangedLogin.status).toBe(303);
    await expectProtectedDetail(cookieA);
    await expectProtectedDetail(cookieA2);

    // A valid selected workspace cookie continues to work alongside an unrelated workspace cookie.
    await expectProtectedDetail(`${cookieB}; ${cookieA}`);

    // Ordinary single-cookie logout revokes only its selected session.
    const singleLogout = await fetch(`${bff.origin}/t/${tenantA}/settings/account`, {
      method: 'POST',
      headers: { cookie: cookieA, origin: bff.origin, 'content-type': 'application/x-www-form-urlencoded' },
      body: new URLSearchParams({ intent: 'logout' }),
      redirect: 'manual',
    });
    expect(singleLogout.status).toBe(303);
    const revoked = await fetch(`${bff.origin}/t/${tenantA}`, { headers: { cookie: cookieA }, redirect: 'manual' });
    expect(revoked.status).toBe(302);
    expect(revoked.headers.get('location')).toBe(`/t/${tenantA}/login`);
    await expectProtectedDetail(cookieA2);
  } finally {
    bff.stop();
  }
});
