// Live companion to pg_protected_disclosure. Both bound clients and the
// fixture's control strings arrive on stdin. Never print rows or credentials.
import { readFileSync } from 'node:fs';
import { WyrdClient } from 'wyrd-ai';
import { rowsCsv } from 'wyrd-ai-ui/loaders';
import { nodeExecutor } from 'wyrd-ai-ui/node';

class ControlFailure extends Error {}

function requireControl(condition, message) {
  if (!condition) throw new ControlFailure(message);
}

// Match tenant-query-api's bounded read and the CSV and JSON payloads in
// Workbench. Query has a terminal row count and no continuation cursor.
async function exportsFor(executor, sql, count, label) {
  const [reply] = await executor.run([
    { op: 'bifrost.query', sql, params: [], row_limit: 100, max_rows: 100, profile: true },
  ]);
  requireControl(reply.ok, label + ' query refused');
  const result = reply.value;
  requireControl(result.terminal.outcome === 'success', label + ' query incomplete');
  requireControl(result.terminal.row_count === count && result.rows.length === count, label + ' row count');
  const columns = result.columns.map((column) => column.name);
  requireControl(columns.length > 0, label + ' missing schema');
  return [
    rowsCsv(result, columns),
    JSON.stringify({ columns: result.columns, rows: result.rows }),
  ];
}

async function check() {
  const { operator, customer, prompt, response, privateLog, publicLog } = JSON.parse(readFileSync(0, 'utf8'));
  const markers = [prompt, response, privateLog, publicLog];
  requireControl(markers.every((value) => typeof value === 'string' && value.length > 0)
    && new Set(markers).size === markers.length, 'distinct controls required');
  for (const options of [operator, customer]) {
    for (const field of ['serverUrl', 'grpcUrl', 'credential']) {
      requireControl(typeof options[field] === 'string' && options[field].length > 0, 'missing connection input');
    }
  }
  const admin = nodeExecutor(WyrdClient.connect(operator));
  const reader = nodeExecutor(WyrdClient.connect(customer));
  const logs = `SELECT body_text, to_json(body) AS structured_body, to_json(attributes) AS fields,
    to_json(resource_attributes) AS resource_fields, to_json(scope_attributes) AS scope_fields,
    exception_message, exception_stacktrace FROM bifrost.logs.records`;
  const gateway = `SELECT to_json(request_payload) AS request, to_json(response_payload) AS response
    FROM bifrost.gateway.calls`;
  for (const text of await exportsFor(admin, logs, 1, 'operator log')) {
    requireControl(text.includes(privateLog) && !text.includes(publicLog), 'operator log control');
  }
  for (const text of await exportsFor(admin, gateway, 1, 'operator gateway')) {
    requireControl(text.includes(prompt) && text.includes(response), 'operator gateway controls');
  }
  const customerLogs = await exportsFor(reader, logs, 1, 'customer log');
  const customerCalls = await exportsFor(reader, gateway, 0, 'customer gateway');
  for (const text of customerLogs) requireControl(text.includes(publicLog), 'customer log control');
  for (const text of [...customerLogs, ...customerCalls]) {
    requireControl(![prompt, response, privateLog].some((marker) => text.includes(marker)), 'private export content');
  }
}

try {
  await check();
} catch (error) {
  // SDK exceptions can carry remote diagnostics. Only report local assertion labels.
  console.error(error instanceof ControlFailure ? error.message : 'Protected export fixture failed during setup or query');
  process.exitCode = 1;
}
