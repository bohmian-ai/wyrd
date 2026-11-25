/**
 * Real OTLP/HTTP JSON evidence for the Observe journeys: one exported trace,
 * log record and pair of metrics per call, sent through the server's stock
 * ingest endpoints, and one repository policy declared from a checkout.
 * Test-only; it runs inside the integration lane.
 */
import { copyFileSync, cpSync, mkdirSync, mkdtempSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import type { CardRef, Cards } from 'wyrd-ai';
import { fixture } from '../../../../../../sdks/wyrd-sdk-ts/wyrd/tests/support/server';

/**
 * Declare `policies/<policy>.toml` of the repository declaration fixtures as
 * the `wyrd.toml` of a checkout whose origin is `fullName` on GitHub `host`,
 * and answer the declared Repository Card.
 */
export async function declarePolicy(cards: Cards, host: string, fullName: string, policy: string): Promise<CardRef> {
  const checkout = mkdtempSync(join(tmpdir(), 'wyrd-ui-checkout-'));
  cpSync(fixture('cards/repository_declaration'), checkout, { recursive: true });
  mkdirSync(join(checkout, '.git'));
  writeFileSync(join(checkout, '.git/config'), `[remote "origin"]\n\turl = http://${host}/${fullName}.git\n`);
  copyFileSync(join(checkout, `policies/${policy}.toml`), join(checkout, 'wyrd.toml'));
  return (await cards.declareFromPath(join(checkout, 'wyrd.toml'))).root;
}

/** An OTLP/HTTP JSON attribute list. */
const attrs = (values: Record<string, string>) => Object.entries(values).map(([key, value]) => ({ key, value: { stringValue: value } }));
/** Nanoseconds since the epoch of an instant, as OTLP JSON spells them. */
export const nanos = (iso: string, extra = 0n) => String(BigInt(Date.parse(iso)) * 1_000_000n + extra);

/**
 * Export one trace (a root, a child, an erroring grandchild), one log record
 * on the grandchild, and an integer sum and a double gauge, as `apiKey`, over
 * the stock OTLP/HTTP JSON endpoints, then publish them.
 */
export async function seedSignals(server: { baseUrl: string; flushBifrost(): void }, apiKey: string, ids: { trace: string; service: string; subject?: string }) {
  const resource = { attributes: attrs({ 'service.name': ids.service }) };
  const scope = { name: 'wyrd-ui-journey' };
  const span = (spanId: string, parentSpanId: string, name: string, start: string, ms: number, code: number, attributes: Record<string, string> = {}) => ({
    traceId: ids.trace,
    spanId,
    ...(parentSpanId ? { parentSpanId } : {}),
    name,
    kind: 1,
    startTimeUnixNano: nanos(start, 7n),
    endTimeUnixNano: String(BigInt(nanos(start, 7n)) + BigInt(ms) * 1_000_000n),
    status: { code },
    attributes: attrs(attributes)
  });
  const exports = {
    '/v1/traces': {
      resourceSpans: [
        {
          resource,
          scopeSpans: [
            {
              scope,
              spans: [
                span('00f067aa0ba902b7', '', 'invoke_agent support', '2026-10-19T03:00:00Z', 900, 0, { 'gen_ai.operation.name': 'invoke_agent' }),
                span('53995c3f42cd8ad8', '00f067aa0ba902b7', 'chat ranker', '2026-10-19T03:00:00.100Z', 400, 1, { 'gen_ai.input.messages': '[{"role":"user","parts":[{"type":"text","content":"refund?"}]}]' }),
                span('b9c7c989f97918e1', '53995c3f42cd8ad8', 'execute_tool search', '2026-10-19T03:00:00.200Z', 100, 2, ids.subject ? { 'wyrd.card_uid': ids.subject } : {})
              ]
            }
          ]
        }
      ]
    },
    '/v1/logs': {
      resourceLogs: [
        {
          resource,
          scopeLogs: [
            {
              scope,
              logRecords: [
                {
                  timeUnixNano: nanos('2026-10-19T03:00:00.250Z', 11n),
                  observedTimeUnixNano: nanos('2026-10-19T03:00:00.251Z'),
                  severityNumber: 17,
                  severityText: 'ERROR',
                  body: { stringValue: 'search timed out' },
                  traceId: ids.trace,
                  spanId: 'b9c7c989f97918e1'
                }
              ]
            }
          ]
        }
      ]
    },
    '/v1/metrics': {
      resourceMetrics: [
        {
          resource,
          scopeMetrics: [
            {
              scope,
              metrics: [
                { name: 'ui.requests', unit: '1', sum: { aggregationTemporality: 2, isMonotonic: true, dataPoints: [{ asInt: '7', timeUnixNano: nanos('2026-10-19T03:00:00Z') }] } },
                { name: 'ui.load', unit: '1', gauge: { dataPoints: [{ asDouble: 0.5, timeUnixNano: nanos('2026-10-19T03:00:00Z') }] } }
              ]
            }
          ]
        }
      ]
    }
  };
  for (const [path, body] of Object.entries(exports)) await exportOtlp(server, apiKey, path, body);
  server.flushBifrost();
}

/** Thirteen numbered values; index `n` reads `${prefix}-0n`. */
const numbered = (prefix: string, n: number) => `${prefix}-${String(n).padStart(2, '0')}`;

/**
 * Two hours after {@link seedSignals}' evidence, in another stat bucket: one
 * OK root span per trace of fourteen, and fourteen INFO log records, so the
 * error stats record nothing in that bucket. Every facet but the severity and
 * status counts more than eleven values: `svc-00` twice and `svc-01`…`svc-12`
 * once each tie by value; the fourteenth span and log carry no HTTP status,
 * exception type or event name. Exported as `apiKey`, then published.
 */
export async function seedPopulated(server: { baseUrl: string; flushBifrost(): void }, apiKey: string) {
  const each = Array.from({ length: 14 }, (_, n) => n);
  const service = (n: number) => numbered('svc', n % 13);
  const resource = (n: number) => ({ attributes: attrs({ 'service.name': service(n) }) });
  const scope = { name: 'wyrd-ui-journey' };
  const start = (n: number) => nanos(`2026-10-19T05:00:${String(n).padStart(2, '0')}Z`);
  const spans = each.map((n) => ({
    resource: resource(n),
    scopeSpans: [
      {
        scope,
        spans: [
          {
            traceId: `${'c'.repeat(30)}${String(n).padStart(2, '0')}`,
            spanId: `${'d'.repeat(14)}${String(n).padStart(2, '0')}`,
            name: numbered('op', n),
            kind: 1,
            startTimeUnixNano: start(n),
            endTimeUnixNano: String(BigInt(start(n)) + 10_000_000n),
            status: { code: 1 },
            attributes: [
              ...(n < 13 ? [{ key: 'http.response.status_code', value: { intValue: String(200 + n) } }] : []),
              ...(n < 12 ? attrs({ 'gen_ai.operation.name': numbered('gen', n) }) : [])
            ]
          }
        ]
      }
    ]
  }));
  const logs = each.map((n) => ({
    resource: resource(n),
    scopeLogs: [
      {
        scope,
        logRecords: [
          {
            timeUnixNano: start(n),
            observedTimeUnixNano: start(n),
            severityNumber: 9,
            severityText: 'INFO',
            ...(n < 13 ? { eventName: numbered('event', n) } : {}),
            body: { stringValue: `step ${n}` },
            attributes: n < 13 ? attrs({ 'exception.type': numbered('Err', n) }) : []
          }
        ]
      }
    ]
  }));
  await exportOtlp(server, apiKey, '/v1/traces', { resourceSpans: spans });
  await exportOtlp(server, apiKey, '/v1/logs', { resourceLogs: logs });
  server.flushBifrost();
}

/** POST one OTLP/HTTP JSON export as `apiKey`; anything but 200 throws with the server's answer. */
export async function exportOtlp(server: { baseUrl: string }, apiKey: string, path: string, body: unknown, headers: Record<string, string> = {}) {
  const response = await fetch(new URL(path, server.baseUrl), {
    method: 'POST',
    headers: { 'content-type': 'application/json', 'x-wyrd-api-key': apiKey, ...headers },
    body: JSON.stringify(body)
  });
  if (response.status !== 200) throw new Error(`${path} answered ${response.status}: ${await response.text()}`);
}

/** The window {@link seedOverview}'s evidence falls in, and its 15-minute buckets. */
export const OVERVIEW_RANGE = { from: '2026-10-20T00:00:00.000Z', to: '2026-10-20T06:00:00.000Z' };

/**
 * Observe Overview evidence over {@link OVERVIEW_RANGE}, as `apiKey`, then
 * published. `checkout` v1.0.0 in production sends nine root spans of 100 ms
 * at 01:00, each with a nested `checkout` server span and an `inventory`
 * child, the last root failing; its first trace is exported twice. `checkout`
 * v1.1.0 in staging sends one failing 1000 ms root at 03:00. `inventory`
 * never sends a root. `ledger` sends only logs (one ERROR, one INFO) and
 * `meter` only a metric point. Pooled root latency is p50 100 ms; a mean of
 * per-environment medians would read 550 ms.
 */
export async function seedOverview(server: { baseUrl: string; flushBifrost(): void }, apiKey: string) {
  const resource = (service: string, version: string, environment: string) => ({
    attributes: attrs({ 'service.name': service, 'service.version': version, 'deployment.environment': environment })
  });
  const scope = { name: 'wyrd-ui-overview' };
  const span = (trace: string, spanId: string, parent: string, name: string, start: string, ms: number, code: number) => ({
    traceId: trace,
    spanId,
    ...(parent ? { parentSpanId: parent } : {}),
    name,
    kind: 2,
    startTimeUnixNano: nanos(start),
    endTimeUnixNano: String(BigInt(nanos(start)) + BigInt(ms) * 1_000_000n),
    status: { code, ...(code === 2 ? { message: `failed ${name}` } : {}) }
  });
  const trace = (n: number) => `${'e'.repeat(30)}${String(n).padStart(2, '0')}`;
  const second = (n: number) => `2026-10-20T01:00:${String(n).padStart(2, '0')}Z`;
  const production = Array.from({ length: 9 }, (_, n) => n);
  const checkout = production.flatMap((n) => [
    span(trace(n), `a${'0'.repeat(13)}${String(n).padStart(2, '0')}`, '', 'POST /checkout', second(n), 100, n === 8 ? 2 : 1),
    span(trace(n), `b${'0'.repeat(13)}${String(n).padStart(2, '0')}`, `a${'0'.repeat(13)}${String(n).padStart(2, '0')}`, 'checkout.handle', second(n), 80, 1)
  ]);
  const inventory = production.map((n) => span(trace(n), `c${'0'.repeat(13)}${String(n).padStart(2, '0')}`, `b${'0'.repeat(13)}${String(n).padStart(2, '0')}`, 'GET /stock', second(n), 20, 1));
  const traces = {
    resourceSpans: [
      { resource: resource('checkout', 'v1.0.0', 'production'), scopeSpans: [{ scope, spans: checkout }] },
      { resource: resource('inventory', 'v3.2.0', 'production'), scopeSpans: [{ scope, spans: inventory }] },
      { resource: resource('checkout', 'v1.1.0', 'staging'), scopeSpans: [{ scope, spans: [span(trace(9), 'a000000000000009', '', 'POST /checkout', '2026-10-20T03:00:00Z', 1000, 2)] }] }
    ]
  };
  await exportOtlp(server, apiKey, '/v1/traces', traces);
  // A retried export of the first trace's root: one observed root, never two requests.
  await exportOtlp(server, apiKey, '/v1/traces', { resourceSpans: [{ resource: resource('checkout', 'v1.0.0', 'production'), scopeSpans: [{ scope, spans: [checkout[0]] }] }] });
  const log = (severityNumber: number, severityText: string, at: string) => ({ timeUnixNano: nanos(at), observedTimeUnixNano: nanos(at), severityNumber, severityText, body: { stringValue: severityText } });
  await exportOtlp(server, apiKey, '/v1/logs', {
    resourceLogs: [{ resource: resource('ledger', 'v0.4.0', 'production'), scopeLogs: [{ scope, logRecords: [log(17, 'ERROR', '2026-10-20T02:00:00Z'), log(9, 'INFO', '2026-10-20T02:05:00Z')] }] }]
  });
  await exportOtlp(server, apiKey, '/v1/metrics', {
    resourceMetrics: [
      { resource: resource('meter', 'v2.0.0', 'production'), scopeMetrics: [{ scope, metrics: [{ name: 'meter.load', unit: '1', gauge: { dataPoints: [{ asDouble: 0.5, timeUnixNano: nanos('2026-10-20T04:00:00Z') }] } }] }] }
    ]
  });
  server.flushBifrost();
}
