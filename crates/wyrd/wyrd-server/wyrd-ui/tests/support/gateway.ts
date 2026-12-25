/**
 * Real Gateway calls for browser journeys: a local provider the server
 * dispatches to, and the deployments and calls that reach it.
 */
import { createServer } from 'node:http';
import type { AddressInfo } from 'node:net';
import { expect } from 'vitest';
import type { TenantApi } from './board';

/** Tokens the provider bills for every answer. */
const USAGE = { prompt_tokens: 11, completion_tokens: 4, total_tokens: 15 };

export type Provider = {
  /** Store a deployment serving any model from this provider, or only `models`. */
  readonly deploy: (api: TenantApi, name: string, models?: readonly string[]) => Promise<void>;
  readonly close: () => Promise<void>;
};

/** Start a provider that answers every chat completion, except for a model named `z-down`, which fails. */
export async function startProvider(): Promise<Provider> {
  const server = createServer((request, response) => {
    let body = '';
    request.on('data', (chunk) => {
      body += chunk;
    });
    request.on('end', () => {
      const { model } = JSON.parse(body) as { model: string };
      const down = model === 'z-down';
      response.writeHead(down ? 503 : 200, { 'content-type': 'application/json' });
      response.end(
        JSON.stringify(
          down
            ? { error: { message: 'down' } }
            : {
                id: 'chatcmpl-1',
                object: 'chat.completion',
                created: 1,
                model,
                choices: [{ index: 0, message: { role: 'assistant', content: 'ok' }, finish_reason: 'stop' }],
                usage: USAGE,
              },
        ),
      );
    });
  });
  await new Promise<void>((resolve) => server.listen(0, '127.0.0.1', resolve));
  const { port } = server.address() as AddressInfo;
  return {
    deploy: async (api, name, models) => {
      await api.ok('PUT', `/admin/gateway/provider-deployments/${name}`, {
        name,
        adapter: { openai_compatible: { base_url: `http://127.0.0.1:${port}/v1` } },
        auth: 'none',
        capabilities: ['chat_completions'],
        ...(models && { models }),
      });
    },
    close: () => new Promise((resolve) => server.close(() => resolve())),
  };
}

/** Call `model` through the public Gateway with `key`, else as the tenant's administrator, adding `extra` to the request; the status and any error code. */
export async function callModel(api: TenantApi, model: string, key = api.tenant.adminKey, extra: Readonly<Record<string, unknown>> = {}): Promise<{ readonly status: number; readonly code?: string }> {
  const response = await fetch(`${api.fixture.server}/v1/chat/completions`, {
    method: 'POST',
    headers: { authorization: `Bearer ${key}`, 'content-type': 'application/json' },
    body: JSON.stringify({ model, messages: [{ role: 'user', content: 'hi' }], max_tokens: 16, ...extra }),
  });
  const { error } = (await response.json()) as { error?: { code?: string } };
  return { status: response.status, code: error?.code };
}

/** Run `work` for every item, `width` at a time. */
export async function each<T>(items: readonly T[], width: number, work: (item: T) => Promise<unknown>): Promise<void> {
  const queue = [...items];
  await Promise.all(
    Array.from({ length: width }, async () => {
      for (let item = queue.shift(); item !== undefined; item = queue.shift()) await work(item);
    }),
  );
}

/** Wait until `count` calls of `deployment` are recorded and readable. */
export async function callsRecorded(api: TenantApi, deployment: string, count: number): Promise<void> {
  const to = Math.ceil(Date.now() / 3_600_000) * 3_600_000;
  const window = { from: new Date(to - 24 * 3_600_000).toISOString(), to: new Date(to).toISOString() };
  await expect
    .poll(
      async () => {
        const { counts } = await api.ok('POST', '/admin/gateway/usage/summary', { ...window, deployment, section: 'counts' });
        return (counts as { requests: number }).requests;
      },
      { timeout: 45_000, interval: 250, message: `${count} recorded calls of ${deployment}` },
    )
    .toBe(count);
}
