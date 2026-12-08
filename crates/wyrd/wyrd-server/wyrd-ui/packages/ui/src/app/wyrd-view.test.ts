// @vitest-environment jsdom
/**
 * The built `ui://wyrd/view` MCP App behind a real ext-apps AppBridge: it
 * reads only through the host's `tools/call` with the catalog's tool names
 * and bound arguments, isolates an invalid panel, and follows the host theme.
 */
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { AppBridge, PostMessageTransport } from '@modelcontextprotocol/ext-apps/app-bridge';
import { expect, onTestFinished, test, vi } from 'vitest';

/** The single-file MCP App the package build emits. */
const ARTIFACT = join(import.meta.dirname, '../../dist/wyrd-view.html');

const RANGE = { from: '2026-10-19T00:00:00Z', to: '2026-10-19T12:00:00Z' };
const card = { kind: 'Model', name: 'ranker', version: '1.4.2' };
const registered = { apiVersion: 'wyrd/v1', kind: 'Model', metadata: { name: 'ranker', version: '1.4.2', uid: 'card_01HX' }, spec: {} };
const timeseries = { type: 'timeseries', title: 'Latency', sql: 'SELECT at, model, p95 FROM t WHERE at >= $1::timestamptz AND at < $2::timestamptz', unit: 'ms', x: 'at', y: ['p95'], series: 'model' };
const series = {
  columns: [
    { name: 'at', data_type: 'Timestamp(Microsecond, None)', nullable: false },
    { name: 'model', data_type: 'Utf8', nullable: false },
    { name: 'p95', data_type: 'Float64', nullable: true }
  ],
  rows: [
    ['2026-10-19T01:00:00', 'a', 120],
    ['2026-10-19T01:00:00', 'b', 80],
    ['2026-10-19T02:00:00', 'a', 140]
  ],
  terminal: { outcome: 'success', query_class: 'interactive', row_count: 3, warnings: [], source_completion: [] }
};

/**
 * Load the built artifact into an iframe behind a real AppBridge, answer its
 * `tools/call` with `answer`, deliver `doc` as the tool result, and return
 * the iframe's document and the tool calls it made.
 */
async function appBridgeView(doc: unknown, answer: (name: string, args: Record<string, unknown>) => Record<string, unknown>) {
  const iframe = document.createElement('iframe');
  document.body.append(iframe);
  const view = iframe.contentWindow as Window & typeof globalThis;
  // jsdom's postMessage leaves `event.source` unset, which ext-apps requires;
  // deliver each message between the two windows with its real source. The
  // host window is the iframe's parent: Vitest's `window` global is not it.
  const host = view.parent as typeof view;
  const deliver = (target: typeof view, source: Window) => (data: unknown) =>
    void setTimeout(() => target.dispatchEvent(new target.MessageEvent('message', { data, source })));
  const hostPost = host.postMessage;
  view.postMessage = deliver(view, host);
  host.postMessage = deliver(host, view);
  // jsdom has no ResizeObserver or matchMedia, and its windows lack structuredClone; every real host provides them.
  const matchMedia = (media: string) => ({ media, matches: false, addEventListener() {}, removeEventListener() {} });
  Object.assign(view, { ResizeObserver: class { observe() {} unobserve() {} disconnect() {} }, structuredClone, matchMedia });
  // ext-apps traces every message at debug level on both sides.
  const quiet = [view.console, console].map((each) => vi.spyOn(each, 'debug').mockImplementation(() => {}));
  const calls: { name: string; arguments: Record<string, unknown> }[] = [];
  const bridge = new AppBridge(null, { name: 'wyrd-test-host', version: '1.0.0' }, { serverTools: {} }, { hostContext: { theme: 'dark' } });
  bridge.oncalltool = async (params) => {
    const args = params.arguments ?? {};
    calls.push({ name: params.name, arguments: args });
    return { content: [], structuredContent: answer(params.name, args) };
  };
  onTestFinished(async () => {
    await bridge.close();
    iframe.remove();
    host.postMessage = hostPost;
    for (const spy of quiet) spy.mockRestore();
  });
  const initialized = new Promise<void>((resolve) => (bridge.oninitialized = () => resolve()));
  await bridge.connect(new PostMessageTransport(view, view));
  view.document.open();
  view.document.write(readFileSync(ARTIFACT, 'utf8'));
  view.document.close();
  await initialized;
  await bridge.sendToolResult({ content: [], structuredContent: doc as Record<string, unknown> });
  return { document: view.document, calls, bridge };
}

test('the built MCP App reads through catalog tools, isolates an invalid panel and follows the host theme', async () => {
  const doc = {
    version: 'wyrd.view/v1',
    catalogId: 'wyrd.ui/v1',
    title: 'Ranker',
    range: RANGE,
    panels: [
      { id: 'header', component: 'CardHeader', input: { cardRef: card } },
      { id: 'latency', component: 'Chart', input: timeseries },
      { id: 'invalid', component: 'Chart', input: { type: 'stat' } }
    ]
  };
  const app = await appBridgeView(doc, (name) => {
    if (name === 'cards.get') return { card: registered, created_at: '2026-10-19T00:00:00Z', updated_at: '2026-10-19T00:00:00Z' };
    return series;
  });
  await vi.waitFor(() => expect(app.document.querySelector('[data-panel="latency"] svg')).not.toBeNull());
  expect(app.document.documentElement.dataset.mode).toBe('dark');
  expect(app.document.querySelector('h2')?.textContent).toBe('Ranker');
  await vi.waitFor(() => expect(app.document.querySelector('[data-panel="header"]')?.textContent).toContain('ranker'));
  // The invalid panel shows its validation problem and issues no read; its siblings render.
  expect(app.document.querySelector('[data-panel="invalid"]')?.textContent).toContain('WYRD_SPEC_400_VALIDATION');
  expect(app.document.querySelector('[data-panel="invalid"]')?.textContent).toContain('Chart input.sql');
  // Exactly one call per valid panel, by catalog tool name; the closed version chooser lists no versions.
  expect(app.calls).toHaveLength(2);
  expect(app.calls.find((call) => call.name === 'cards.get')?.arguments).toEqual({ card_ref: card });
  expect(app.calls.find((call) => call.name === 'bifrost.query')?.arguments).toEqual({ sql: timeseries.sql, params: [RANGE.from, RANGE.to] });

  app.bridge.setHostContext({ theme: 'light' });
  await vi.waitFor(() => expect(app.document.documentElement.dataset.mode).toBe('light'));
  expect(app.document.documentElement.classList.contains('dark')).toBe(false);
  app.bridge.setHostContext({ theme: 'dark' });
  await vi.waitFor(() => expect(app.document.documentElement.dataset.mode).toBe('dark'));
});
