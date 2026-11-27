// Example analytics queries over bifrost.traces.spans, each with the bounded result the server would return.
// Column names and types are the table's canonical fields; values are illustrative.

export const RANGE = { label: 'Last 6 hours', from: '2026-11-24T08:00:00Z', to: '2026-11-24T14:00:00Z', bucket: '15 minutes' };

const terminal = (row_count) => ({
  outcome: 'success',
  query_class: 'interactive',
  row_count,
  warnings: [],
  source_completion: [
    { source: 'iceberg', outcome: 'complete' },
    { source: 'hot_sealed', outcome: 'complete' },
    { source: 'live_tail', outcome: 'complete' },
  ],
});
const result = (columns, rows) => ({ columns, rows, terminal: terminal(rows.length) });
const RANGE_WHERE = `WHERE start_time_unix_nano >= CAST($1 AS TIMESTAMP)
  AND start_time_unix_nano <  CAST($2 AS TIMESTAMP)`;

export const EXAMPLES = [
  {
    id: 'by-service',
    title: 'Latency and errors by service',
    tables: 'traces.spans',
    sql: `SELECT service_name,
       count(*) AS spans,
       count(*) FILTER (WHERE status_code = 2) AS errors,
       approx_percentile_cont(duration_nano, 0.95) / 1e6 AS p95_ms
FROM bifrost.traces.spans
${RANGE_WHERE}
GROUP BY service_name
ORDER BY errors DESC`,
    params: ['2026-11-24T08:00:00Z', '2026-11-24T14:00:00Z'],
    chart: { type: 'bar', x: 'service_name', y: ['p95_ms'], unit: 'ms' },
    result: result(
      [
        { name: 'service_name', data_type: 'Utf8', nullable: true },
        { name: 'spans', data_type: 'Int64', nullable: false },
        { name: 'errors', data_type: 'Int64', nullable: false },
        { name: 'p95_ms', data_type: 'Float64', nullable: true },
      ],
      [["checkout-api",48210,912,412.6],["support-agent",3184,141,2875.4],["ranker-svc",22977,38,96.1],["retrieval",19340,12,58.3],["embeddings",15006,0,31.9],["model-gateway",6402,57,1904.2],["billing-worker",2215,3,212.7],[null,488,0,14.2]],
    ),
  },
  {
    id: 'over-time',
    title: 'p95 latency over time',
    tables: 'traces.spans',
    sql: `SELECT date_bin(CAST($3 AS INTERVAL), start_time_unix_nano) AS bucket,
       service_name,
       approx_percentile_cont(duration_nano, 0.95) / 1e6 AS p95_ms
FROM bifrost.traces.spans
${RANGE_WHERE}
  AND service_name IN ('checkout-api', 'support-agent', 'ranker-svc')
GROUP BY 1, 2
ORDER BY 1, 2`,
    params: ['2026-11-24T08:00:00Z', '2026-11-24T14:00:00Z', '15 minutes'],
    chart: { type: 'timeseries', x: 'bucket', y: ['p95_ms'], series: 'service_name', unit: 'ms' },
    result: result(
      [
        { name: 'bucket', data_type: 'Timestamp(Nanosecond, Some("+00:00"))', nullable: true },
        { name: 'service_name', data_type: 'Utf8', nullable: true },
        { name: 'p95_ms', data_type: 'Float64', nullable: true },
      ],
      [["2026-11-24T08:00:00Z","checkout-api",420.7],["2026-11-24T08:00:00Z","support-agent",2597.7],["2026-11-24T08:00:00Z","ranker-svc",91.1],["2026-11-24T08:15:00Z","checkout-api",389.3],["2026-11-24T08:15:00Z","support-agent",2557.5],["2026-11-24T08:15:00Z","ranker-svc",107.3],["2026-11-24T08:30:00Z","checkout-api",381.3],["2026-11-24T08:30:00Z","support-agent",3505.4],["2026-11-24T08:30:00Z","ranker-svc",85],["2026-11-24T08:45:00Z","checkout-api",355.6],["2026-11-24T08:45:00Z","support-agent",2531.4],["2026-11-24T08:45:00Z","ranker-svc",103.5],["2026-11-24T09:00:00Z","checkout-api",419.5],["2026-11-24T09:00:00Z","support-agent",3014.6],["2026-11-24T09:00:00Z","ranker-svc",106.2],["2026-11-24T09:15:00Z","checkout-api",388.7],["2026-11-24T09:15:00Z","support-agent",2259.2],["2026-11-24T09:15:00Z","ranker-svc",83.5],["2026-11-24T09:30:00Z","checkout-api",435.3],["2026-11-24T09:30:00Z","support-agent",3078],["2026-11-24T09:30:00Z","ranker-svc",84],["2026-11-24T09:45:00Z","checkout-api",455.3],["2026-11-24T09:45:00Z","support-agent",2924.1],["2026-11-24T09:45:00Z","ranker-svc",86.3],["2026-11-24T10:00:00Z","checkout-api",401.5],["2026-11-24T10:00:00Z","support-agent",2985.4],["2026-11-24T10:00:00Z","ranker-svc",108.9],["2026-11-24T10:15:00Z","checkout-api",369.1],["2026-11-24T10:15:00Z","support-agent",2638.3],["2026-11-24T10:15:00Z","ranker-svc",90.9],["2026-11-24T10:30:00Z","checkout-api",360.8],["2026-11-24T10:30:00Z","support-agent",3264.3],["2026-11-24T10:30:00Z","ranker-svc",83.2],["2026-11-24T10:45:00Z","checkout-api",466.3],["2026-11-24T10:45:00Z","support-agent",2440.6],["2026-11-24T10:45:00Z","ranker-svc",83.3],["2026-11-24T11:00:00Z","checkout-api",431.3],["2026-11-24T11:00:00Z","support-agent",2706.8],["2026-11-24T11:00:00Z","ranker-svc",91.7],["2026-11-24T11:15:00Z","checkout-api",455.4],["2026-11-24T11:15:00Z","support-agent",3329.6],["2026-11-24T11:15:00Z","ranker-svc",105.4],["2026-11-24T11:30:00Z","checkout-api",450.5],["2026-11-24T11:30:00Z","support-agent",5862.5],["2026-11-24T11:30:00Z","ranker-svc",91.5],["2026-11-24T11:45:00Z","checkout-api",469],["2026-11-24T11:45:00Z","support-agent",5825.1],["2026-11-24T11:45:00Z","ranker-svc",88.6],["2026-11-24T12:00:00Z","checkout-api",362.7],["2026-11-24T12:00:00Z","support-agent",2664.6],["2026-11-24T12:00:00Z","ranker-svc",100.8],["2026-11-24T12:15:00Z","checkout-api",451.1],["2026-11-24T12:15:00Z","support-agent",3277.5],["2026-11-24T12:15:00Z","ranker-svc",100.7],["2026-11-24T12:30:00Z","checkout-api",413.6],["2026-11-24T12:30:00Z","support-agent",2671.7],["2026-11-24T12:30:00Z","ranker-svc",86.4],["2026-11-24T12:45:00Z","checkout-api",376.3],["2026-11-24T12:45:00Z","support-agent",2694],["2026-11-24T12:45:00Z","ranker-svc",105.8],["2026-11-24T13:00:00Z","checkout-api",468.7],["2026-11-24T13:00:00Z","support-agent",2956.2],["2026-11-24T13:00:00Z","ranker-svc",105.7],["2026-11-24T13:15:00Z","checkout-api",467.5],["2026-11-24T13:15:00Z","support-agent",3141.4],["2026-11-24T13:15:00Z","ranker-svc",104.3],["2026-11-24T13:30:00Z","checkout-api",383.7],["2026-11-24T13:30:00Z","support-agent",3201.8],["2026-11-24T13:30:00Z","ranker-svc",100],["2026-11-24T13:45:00Z","checkout-api",356],["2026-11-24T13:45:00Z","support-agent",3545.4],["2026-11-24T13:45:00Z","ranker-svc",83.3]],
    ),
  },
  {
    id: 'tokens',
    title: 'Token usage by model',
    tables: 'traces.spans',
    sql: `SELECT gen_ai_request_model,
       sum(gen_ai_usage_input_tokens) AS input_tokens,
       sum(gen_ai_usage_output_tokens) AS output_tokens
FROM bifrost.traces.spans
${RANGE_WHERE}
  AND gen_ai_operation_name IS NOT NULL
GROUP BY gen_ai_request_model
ORDER BY input_tokens DESC`,
    params: ['2026-11-24T08:00:00Z', '2026-11-24T14:00:00Z'],
    chart: { type: 'bar', x: 'gen_ai_request_model', y: ['input_tokens'], unit: 'tokens' },
    result: result(
      [
        { name: 'gen_ai_request_model', data_type: 'Utf8', nullable: true },
        { name: 'input_tokens', data_type: 'Int64', nullable: true },
        { name: 'output_tokens', data_type: 'Int64', nullable: true },
      ],
      [["claude-sonnet-5-5",1840221,412880],["claude-haiku-5-5",922410,201377],["claude-opus-5-5",310552,98114],["text-embedding-3-large",611004,null]],
    ),
  },
];

/** bifrost.traces.spans, field for field: the managed envelope, then the canonical span fields. */
const SPAN_COLUMNS = [
  ['workload_card_uid', 'Utf8'], ['subject_card_uid', 'Utf8'], ['run_id', 'Utf8'], ['sub_principal_id', 'Utf8'],
  ['act_principal_id', 'Utf8'], ['wyrd_request_id', 'Utf8'], ['wyrd_ingested_at', 'Timestamp'],
  ["trace_id", "FixedSizeBinary(16)"],
  ["span_id", "FixedSizeBinary(8)"],
  ["parent_span_id", "FixedSizeBinary(8)"],
  ["trace_state", "Utf8"],
  ["flags", "Int64"],
  ["name", "Utf8"],
  ["kind", "Int32"],
  ["start_time_unix_nano", "Timestamp"],
  ["end_time_unix_nano", "Timestamp"],
  ["duration_nano", "Int64"],
  ["status_present", "Boolean"],
  ["status_code", "Int32"],
  ["status_message", "Utf8"],
  ["attributes", "Variant"],
  ["dropped_attributes_count", "Int64"],
  ["events", "List"],
  ["dropped_events_count", "Int64"],
  ["links", "List"],
  ["dropped_links_count", "Int64"],
  ["resource_present", "Boolean"],
  ["resource_attributes", "Variant"],
  ["resource_dropped_attributes_count", "Int64"],
  ["resource_schema_url", "Utf8"],
  ["resource_entity_refs", "List"],
  ["scope_present", "Boolean"],
  ["scope_name", "Utf8"],
  ["scope_version", "Utf8"],
  ["scope_attributes", "Variant"],
  ["scope_dropped_attributes_count", "Int64"],
  ["scope_schema_url", "Utf8"],
  ["service_name", "Utf8"],
  ["gen_ai_operation_name", "Utf8"],
  ["gen_ai_provider_name", "Utf8"],
  ["gen_ai_request_model", "Utf8"],
  ["gen_ai_conversation_id", "Utf8"],
  ["gen_ai_usage_input_tokens", "Int64"],
  ["gen_ai_usage_output_tokens", "Int64"],
  ["service_version", "Utf8"],
  ["deployment_environment", "Utf8"],
  ["service_namespace", "Utf8"],
  ["service_instance_id", "Utf8"],
  ["process_pid", "Int64"],
  ["telemetry_sdk_name", "Utf8"],
  ["telemetry_sdk_language", "Utf8"],
  ["telemetry_sdk_version", "Utf8"],
  ["subject_kind", "Utf8"],
  ["subject_name", "Utf8"],
  ["subject_version", "Utf8"],
  ["http_request_method", "Utf8"],
  ["http_route", "Utf8"],
  ["http_response_status_code", "Int64"],
  ["url_full", "Utf8"],
  ["url_path", "Utf8"],
  ["url_query", "Utf8"],
  ["exception_type", "Utf8"],
  ["exception_message", "Utf8"],
  ["exception_stacktrace", "Utf8"],
  ["is_exception", "Boolean"],
];

/** Tables bifrost.list_tables returns to this tenant, by namespace. Only spans is described here. */
export const CATALOG = [
  { namespace: 'traces', tables: [{ name: 'spans', time: 'start_time_unix_nano', columns: SPAN_COLUMNS }] },
  { namespace: 'logs', tables: [{ name: 'records' }] },
  { namespace: 'metrics', tables: [{ name: 'points' }, { name: 'series' }] },
  { namespace: 'gateway', tables: [{ name: 'calls' }] },
  { namespace: 'verification', tables: [{ name: 'results' }, { name: 'evidence' }, { name: 'execution_inputs' }, { name: 'execution_outputs' }, { name: 'execution_events' }] },
  { namespace: 'drift', tables: [{ name: 'observations' }] },
];
