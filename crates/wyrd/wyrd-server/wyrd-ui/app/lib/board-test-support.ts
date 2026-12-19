/**
 * The real-browser harness the board and spike journeys share: a recording
 * reverse proxy in front of a Wyrd server, the production BFF (`node build`)
 * behind it, and a Chromium that reaches that BFF under the public origin.
 */
import { spawn } from 'node:child_process';
import { createServer, request as forward, type IncomingMessage, type ServerResponse } from 'node:http';
import type { AddressInfo } from 'node:net';
import { chromium, type Browser, type Page } from 'playwright';

/**
 * A desktop Chrome's user agent. React Router renders a whole document before sending it to a crawler, and
 * `isbot` counts headless Chromium's own agent as one, so every page and document here presents this agent and
 * streams as it does for a person.
 */
export const userAgent = 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36';
export const browserContext = { viewport: { width: 1440, height: 900 }, userAgent };

/**
 * One upstream request the BFF made: its start sequence, method, path with
 * query, for a query its SQL and ordered typed binds, and once answered its
 * status and finish sequence. Start and finish share one counter, so two
 * entries' order and overlap read directly. `forwarded` is the path sent
 * upstream when the proxy's `rewrite` changed it; `path` stays what the BFF asked.
 */
export type Upstream = { seq: number; method: string; path: string; forwarded?: string; sql?: string; params?: unknown[]; status?: number; done?: number };

/**
 * A held upstream answer: `arrived` resolves with the first matching entry once its reply is in; `release` lets
 * it through, or sends `answer` in its place, so a scenario can refuse one read inside an otherwise real answer.
 */
export type Gate = { matches: (entry: Upstream) => boolean; answer?: Answer; arrived: Promise<Upstream>; release: () => void; open: (entry: Upstream) => Promise<void> };

/** A problem answer a gate sends instead of the server's reply. */
export type Answer = { status: number; body: unknown };

/**
 * A reverse proxy in front of the Wyrd server at `server` that records every
 * request the BFF sends upstream, with each query's SQL and binds, and holds
 * the reply of a request a scenario `gate`s until it is released. A held
 * reply is piped intact once released, so a streamed body keeps its framing.
 * `rewrite`, unset by default, changes the path a request is forwarded with.
 */
export function recordingProxy(server: string) {
  const seen: Upstream[] = [];
  const gates = new Set<Gate>();
  const made: Gate[] = [];
  let clock = 0;
  const target = new URL(server);
  const listener = createServer((incoming: IncomingMessage, outgoing: ServerResponse) => {
    const path = incoming.url ?? '/';
    const entry: Upstream = { seq: ++clock, method: incoming.method ?? 'GET', path };
    seen.push(entry);
    const sent = proxy.rewrite?.(path) ?? path;
    if (sent !== path) entry.forwarded = sent;
    const body = new Promise<void>((resolve) => {
      if (!/^\/v1\/(?:tenants\/[^/]+\/)?query(?:[/?]|$)/.test(path)) return resolve();
      const chunks: Buffer[] = [];
      incoming.on('data', (chunk: Buffer) => chunks.push(chunk));
      incoming.on('end', () => {
        const query = JSON.parse(Buffer.concat(chunks).toString() || '{}') as { sql?: string; params?: unknown[] };
        entry.sql = query.sql;
        entry.params = query.params ?? [];
        resolve();
      });
    });
    const out = forward({ host: target.hostname, port: target.port, method: incoming.method, path: sent, headers: { ...incoming.headers, host: target.host } }, async (reply) => {
      entry.status = reply.statusCode ?? 502;
      await body;
      const gate = [...gates].find((each) => each.matches(entry));
      if (gate) {
        gates.delete(gate);
        await gate.open(entry);
        if (gate.answer) {
          reply.resume();
          entry.status = gate.answer.status;
          outgoing.writeHead(gate.answer.status, { 'content-type': 'application/problem+json' });
          outgoing.end(JSON.stringify(gate.answer.body));
          entry.done = ++clock;
          return;
        }
      }
      reply.on('end', () => (entry.done = ++clock));
      outgoing.writeHead(entry.status, reply.headers);
      reply.pipe(outgoing);
    });
    out.on('error', () => outgoing.destroy());
    incoming.pipe(out);
  });
  /**
   * Hold the reply of the next request `matches` accepts, answering `answer` in its place when given. Pair every gate
   * with `releaseAll` in a `finally`, so a failed scenario never leaves a
   * reply held for the next one.
   */
  const gate = (matches: (entry: Upstream) => boolean, answer?: Answer) => {
    let release!: () => void;
    let arrive!: (entry: Upstream) => void;
    const released = new Promise<void>((resolve) => (release = resolve));
    const arrived = new Promise<Upstream>((resolve) => (arrive = resolve));
    const held: Gate = {
      matches,
      answer,
      arrived,
      release,
      open: (entry) => {
        arrive(entry);
        return released;
      },
    };
    gates.add(held);
    made.push(held);
    return held;
  };
  /** Release every held reply and drop every gate still waiting for its request. */
  const releaseAll = () => {
    for (const each of made.splice(0)) each.release();
    gates.clear();
  };
  const proxy = { seen, server: listener, gate, releaseAll, rewrite: undefined as ((path: string) => string) | undefined };
  return proxy;
}

export type RecordingProxy = ReturnType<typeof recordingProxy>;

/** The production BFF this harness started: its loopback URL and how to stop it. */
export type Bff = { url: string; stop: () => void };

/**
 * Start the recording proxy to `server`, the production BFF behind it serving
 * `origin`, and a Chromium that maps `origin`'s host to that BFF. Close all
 * three in an `afterAll`, browser first.
 *
 * Rejects when the BFF exits before it listens.
 */
export async function launch({ server, origin }: { server: string; origin: string }): Promise<{ proxy: RecordingProxy; bff: Bff; chrome: Browser }> {
  const proxy = recordingProxy(server);
  await new Promise<void>((resolve) => proxy.server.listen(0, '127.0.0.1', resolve));
  const upstream = `http://127.0.0.1:${(proxy.server.address() as AddressInfo).port}`;
  const port = await new Promise<number>((resolve) => {
    const probe = createServer().listen(0, '127.0.0.1', () => {
      const { port } = probe.address() as AddressInfo;
      probe.close(() => resolve(port));
    });
  });
  const child = spawn('node', ['build/index.js'], {
    env: { ...process.env, HOST: '127.0.0.1', PORT: String(port), ORIGIN: origin, WYRD_SERVER_URL: upstream },
    stdio: ['ignore', 'pipe', 'inherit'],
  });
  let listening = false;
  let stopping = false;
  child.once('exit', (code, signal) => {
    // An exit after startup that this suite did not ask for takes every later journey with it; name it where it happened.
    if (listening && !stopping) console.error(`the BFF (pid ${child.pid}) exited unexpectedly after startup: code ${code}, signal ${signal}`);
  });
  const bff: Bff = {
    url: await new Promise<string>((resolve, reject) => {
      child.stdout.on('data', (chunk: Buffer) => {
        process.stdout.write(chunk);
        if (/listening on/i.test(chunk.toString())) {
          listening = true;
          resolve(`http://127.0.0.1:${port}`);
        }
      });
      child.once('exit', (code) => reject(new Error(`the BFF exited with ${code} before listening`)));
    }),
    stop: () => {
      stopping = true;
      child.kill();
    },
  };
  const chrome = await chromium.launch({ args: [`--host-rules=MAP ${new URL(origin).host} ${new URL(bff.url).host}`] });
  return { proxy, bff, chrome };
}

/** What one upstream query reads: the list, one facet's counts, or a chart. */
export function kind(entry: Upstream): string {
  const sql = entry.sql ?? '';
  const facet = /^SELECT (\w+) AS value, count\(\*\)/.exec(sql);
  if (facet) return `facet:${facet[1]}`;
  // Verify's derived `executions` relation groups inside; only the outer statement's grouping makes a chart.
  const outer = sql.slice(sql.lastIndexOf(') AS ') + 1);
  return / LIMIT 51$/.test(sql) && !/GROUP BY/.test(outer) ? 'list' : 'chart';
}

/**
 * Create a local human User through the tenant's headless admin API key.
 * When `assignments` is empty, creates with a temporary `viewer:all` grant and
 * deletes every resulting binding so the User holds zero grants.
 */
export async function createHumanUser(
  serverUrl: string,
  tenantKey: string,
  adminKey: string,
  username: string,
  password: string,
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
  if (exchanged.status !== 200) {
    throw new Error(`Token exchange failed (${exchanged.status}): ${await exchanged.text()}`);
  }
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
      password,
      assignments: assignments.length ? assignments : [{ role: 'viewer', scope: 'all' }],
    }),
  });
  if (created.status >= 300) {
    throw new Error(`User creation failed (${created.status}): ${await created.text()}`);
  }
  if (!assignments.length) {
    const { principal_id } = (await created.json()) as { principal_id: string };
    const access = await fetch(`${serverUrl}/v1/tenants/${tenantKey}/principals/${principal_id}/access`, {
      headers: { 'x-wyrd-access-token': `Bearer ${access_token}` },
    });
    if (access.status !== 200) {
      throw new Error(`Reading user access failed (${access.status}): ${await access.text()}`);
    }
    const { grants } = (await access.json()) as { grants: Array<{ binding_id: string }> };
    for (const grant of grants) {
      const removed = await fetch(`${serverUrl}/v1/tenants/${tenantKey}/access/bindings/${grant.binding_id}`, {
        method: 'DELETE',
        headers: { 'x-wyrd-access-token': `Bearer ${access_token}`, 'idempotency-key': crypto.randomUUID() },
      });
      if (removed.status !== 200) {
        throw new Error(`Removing binding failed (${removed.status}): ${await removed.text()}`);
      }
    }
  }
  return username;
}

/** Submit the human password sign-in form currently rendered on `page`. */
export async function submitPasswordLogin(page: Page, username: string, password: string): Promise<void> {
  await page.getByLabel('Username').fill(username);
  await page.getByLabel('Password').fill(password);
  await page.getByRole('button', { name: 'Sign in', exact: true }).click();
}
