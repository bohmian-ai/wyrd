/**
 * The MCP App executor against a real Wyrd server: each read the view makes
 * through the server's MCP endpoint answers exactly as the same caller's SDK
 * read does, authorized or refused. Nothing here mocks the server.
 *
 * Skipped unless `WYRD_UI_INTEGRATION=1`; needs `mise run ts:build`,
 * `ts:build:testing` and `build:server`. From the repository root:
 *
 *   mise exec -- scripts/postgres/with-test-postgres.sh -- env WYRD_UI_INTEGRATION=1 \
 *     pnpm --dir crates/wyrd/wyrd-server/wyrd-ui exec vitest run packages/ui/src/lib/mcp.integration.test.ts
 */
import { Client, StreamableHTTPClientTransport } from '@modelcontextprotocol/client';
import { expect, vi } from 'vitest';
import { Bifrost, Cards, TableConfig, WyrdClient } from 'wyrd-ai';
import { z } from 'zod';
import { declared, fixture, serverTest } from '../../../../../../../../sdks/wyrd-sdk-ts/wyrd/tests/support/server.js';
import type { Executor, WireRequest } from './contract.js';
import { mcpExecutor } from './mcp.js';
import { nodeExecutor } from './node.js';

vi.setConfig({ testTimeout: 120_000 });

/** The seeded latency table, and the window its rows fall in. */
const LATENCY = { namespace: 'bifrost.datasets', name: 'ui_latency' } as const;
const RANGE = { from: '2026-10-19T00:00:00Z', to: '2026-10-19T12:00:00Z' };
const SQL = `SELECT at, model, p95 FROM ${LATENCY.namespace}.${LATENCY.name} WHERE at >= $1::timestamptz AND at < $2::timestamptz ORDER BY at, model`;
/** A Bifrost query over tables the principal's grants do not cover. */
const QUERY_FORBIDDEN = 'WYRD_VALA_403_QUERY_FORBIDDEN';

/** An executor running each read as `client` through the server's MCP endpoint, as an MCP App host does. */
async function mcpOver(baseUrl: string, client: WyrdClient): Promise<{ executor: Executor; close(): Promise<void> }> {
  const mcp = new Client({ name: 'wyrd-ui-journey', version: '1.0.0' }, { versionNegotiation: { mode: 'auto' } });
  await mcp.connect(new StreamableHTTPClientTransport(new URL('/mcp', baseUrl), { fetch: client.httpAuth }));
  return { executor: mcpExecutor({ callServerTool: (params, options) => mcp.callTool(params, options) }), close: () => mcp.close() };
}

/** One Model Card and three latency rows, seeded once per file as the administrator. */
const test = serverTest().extend<{ model: ReturnType<typeof declared> }>({
  model: [
    async ({ server }, use) => {
      const writer = await Bifrost.connect({
        table: TableConfig.fromJsonSchema(`${LATENCY.namespace}.${LATENCY.name}`, z.object({ at: z.iso.datetime(), model: z.string(), p95: z.number() }))
      });
      await writer.register();
      for (const [hour, model, p95] of [[1, 'ranker', 120.5], [1, 'reranker', 80.25], [2, 'ranker', 99]] as const)
        writer.insert({ at: `2026-10-19T0${hour}:00:00Z`, model, p95 });
      await writer.flush();
      await writer.shutdown();
      server.flushBifrost();
      const cards = await Cards.connect();
      await use(declared(await cards.declareFromPath(fixture('cards/declare_and_pull/support-model.yaml'))));
    },
    { scope: 'file' }
  ]
});

test('MCP App reads answer as the same caller SDK reads, authorized or refused', async ({ server, model }) => {
  const admin = WyrdClient.connect();
  const sdk = nodeExecutor(admin);
  const mcp = await mcpOver(server.baseUrl, admin);
  /** Run `request` on both surfaces; they must answer identically. */
  const both = async (request: WireRequest) => {
    const [[direct], [tool]] = await Promise.all([sdk.run([request]), mcp.executor.run([request])]);
    expect(tool, request.op).toEqual(direct);
    return direct;
  };
  try {
    const card = await both({ op: 'cards.get_by_ref', card_ref: { kind: model.kind, name: model.name, version: model.version } });
    expect(card).toMatchObject({ ok: true, value: { card: { metadata: { name: 'support-model', uid: model.uid } } } });
    expect(await both({ op: 'bifrost.list_tables' })).toMatchObject({ ok: true });
    const query = await both({ op: 'bifrost.query', sql: SQL, params: [RANGE.from, RANGE.to] });
    expect(query, JSON.stringify(query)).toMatchObject({
      ok: true,
      value: {
        columns: [{ name: 'at' }, { name: 'model' }, { name: 'p95' }],
        rows: [
          [expect.stringMatching(/^2026-10-19T01:00:00/), 'ranker', 120.5],
          [expect.stringMatching(/^2026-10-19T01:00:00/), 'reranker', 80.25],
          [expect.stringMatching(/^2026-10-19T02:00:00/), 'ranker', 99]
        ],
        terminal: { outcome: 'success', row_count: 3 }
      }
    });
    // A cancelled read rejects on both surfaces rather than answering.
    for (const executor of [sdk, mcp.executor])
      await expect(executor.run([{ op: 'bifrost.list_tables' }], AbortSignal.abort())).rejects.toMatchObject({ name: 'AbortError' });
  } finally {
    await mcp.close();
  }

  // A principal without query permission is refused identically on both surfaces.
  const reader = WyrdClient.connect({ credential: server.scopedApiKey('ui_card_reader', ['cards:read']) });
  const readerMcp = await mcpOver(server.baseUrl, reader);
  try {
    const request: WireRequest = { op: 'bifrost.query', sql: SQL, params: [RANGE.from, RANGE.to] };
    const [[direct], [tool]] = await Promise.all([nodeExecutor(reader).run([request]), readerMcp.executor.run([request])]);
    expect(tool).toEqual(direct);
    expect(direct).toMatchObject({ ok: false, problem: { code: QUERY_FORBIDDEN } });
  } finally {
    await readerMcp.close();
  }
});
