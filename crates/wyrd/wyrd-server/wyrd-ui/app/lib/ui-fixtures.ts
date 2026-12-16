/**
 * Representative component data for the development-only gallery at
 * `/_gallery`. Shapes follow the real wire types; values are synthetic, and
 * every import is a production `wyrd-ai-ui` export.
 */
import type { CardTypes, VerificationExecutionState } from 'wyrd-ai';
import type { CardRef, Executor, QueryResult, RegisteredCard, StackedSeries } from 'wyrd-ai-ui';
import type { ChartInput } from 'wyrd-ai-ui/loaders';

/** A terminal for a complete result of `rows` rows. */
export function terminal(rows: number, outcome: 'success' | 'degraded' = 'success'): QueryResult['terminal'] {
  return {
    outcome,
    query_class: 'interactive',
    row_count: rows,
    warnings: outcome === 'degraded' ? ['live_tail_unavailable'] : [],
    source_completion: []
  };
}

export const series: QueryResult = {
  columns: [
    { name: 'at', data_type: 'Timestamp(Microsecond, None)', nullable: false },
    { name: 'model', data_type: 'Utf8', nullable: false },
    { name: 'p95', data_type: 'Float64', nullable: true }
  ],
  rows: [
    ['2026-10-20T10:00:00', 'a', 120],
    ['2026-10-20T10:00:00', 'b', 80],
    ['2026-10-20T11:00:00', 'a', 140],
    ['2026-10-20T11:00:00', 'b', null]
  ],
  terminal: terminal(4)
};

/** A day of hourly p95 for two models, for drawing a realistic plot. */
export const day: QueryResult = {
  columns: series.columns,
  rows: Array.from({ length: 24 }, (_, hour) => {
    const at = `2026-10-20T${String(hour).padStart(2, '0')}:00:00`;
    return [
      [at, 'reranker', 180 + Math.round(60 * Math.sin(hour / 3)) + (hour % 5) * 7],
      [at, 'embedder', 90 + Math.round(25 * Math.cos(hour / 4)) + (hour % 3) * 5]
    ];
  }).flat(),
  terminal: terminal(48)
};
export const timeseries: ChartInput = { type: 'timeseries', title: 'Latency', sql: 'SELECT at, model, p95 FROM t WHERE at >= $1::timestamptz AND at < $2::timestamptz', unit: 'ms', x: 'at', y: ['p95'], series: 'model' };
export const card = { kind: 'Model', name: 'ranker', version: '1.4.2' } as const satisfies CardRef;
/** When the fixture executor's exact Card reads say each Card was registered. */
export const REGISTERED = '2026-10-19T14:02:00Z';
/** An exact Card read's answer: the Card and its server-recorded times. */
export const exact = (card: RegisteredCard) => ({ card, created_at: REGISTERED, updated_at: REGISTERED });
export const registered = {
  apiVersion: 'wyrd/v1',
  kind: 'Model',
  metadata: { name: 'ranker', version: '1.4.2', uid: 'card_01HX' },
  spec: {}
} as unknown as RegisteredCard;
export const summary = (version: string, status = 'active', kind = 'Model', name = 'ranker') =>
  ({
    version,
    status,
    name,
    kind,
    card_uid: `card_${kind}_${name}_${version}`,
    spec_hash: 'sha256:0f3a',
    artifact_hash: null,
    created_at: '2026-10-19T14:02:00Z',
    updated_at: '2026-10-20T09:15:00Z'
  }) as never;

/** Two versions of one portable Prompt, an Agent using the newer one, and a native-format Prompt keeping an extension field. */
export const PROMPT = { kind: 'Prompt', name: 'support-reply', version: '1.1.0' } as const satisfies CardRef;
export const AGENT = { kind: 'Agent', name: 'support', version: '1.0.0' } as const satisfies CardRef;
export const SERVICE = { kind: 'Service', name: 'support-api', version: '1.0.0' } as const satisfies CardRef;
export const NATIVE = { kind: 'Prompt', name: 'native-reply', version: '1.0.0' } as const satisfies CardRef;
/** The Cards referencing each fixture Card, by UID: what `cards.related` inbound and a lookup's `inbound_refs` answer, never part of a Card read. */
const referencing = new Map<string, readonly CardRef[]>();
/** `card`, recorded as referenced by `inbound`. */
const referencedBy = (card: RegisteredCard, inbound: readonly CardRef[]) => (referencing.set(card.metadata.uid ?? '', inbound), card);
const promptCard = (version: string, spec: object, variables: string[], inbound: CardRef[]) =>
  referencedBy({
    apiVersion: 'wyrd/v1',
    kind: 'Prompt',
    metadata: { name: PROMPT.name, version, uid: `card_prompt_${version}`, labels: { team: 'support' }, spec_hash: `sha256:${version}` },
    spec,
    relationships: { outbound_refs: [] },
    status: { phase: 'active', prompt: { variables, media_variables: [] } }
  } as unknown as RegisteredCard, inbound);
export const prompts: Record<string, RegisteredCard> = {
  '1.0.0': promptCard('1.0.0', { provider: 'openai', model: 'gpt-5', system: 'You answer support tickets.', messages: [{ role: 'user', content: 'Ticket: {{ticket}}' }] }, ['ticket'], []),
  '1.1.0': promptCard(
    '1.1.0',
    {
      provider: 'openai',
      model: 'gpt-5',
      system: 'You answer support tickets.\nCite the policy section you rely on.',
      messages: [{ role: 'user', content: 'Ticket: {{ticket}}\nTone: {{tone}}' }],
      response_format: 'verdict'
    },
    ['ticket', 'tone'],
    [AGENT]
  )
};
export const nativePrompt = {
  apiVersion: 'wyrd/v1',
  kind: 'Prompt',
  metadata: { name: NATIVE.name, version: NATIVE.version, uid: 'card_native' },
  spec: { provider: 'openai', model: 'gpt-5', format: 'responses', body: { input: [{ role: 'user', content: 'Ticket: {{ticket}}' }], future_knob: true } },
  relationships: { outbound_refs: [] },
  status: { phase: 'active', prompt: { variables: ['ticket'], media_variables: [] } }
} as unknown as RegisteredCard;
export const agent = referencedBy(
  {
    apiVersion: 'wyrd/v1',
    kind: 'Agent',
    metadata: { name: AGENT.name, version: AGENT.version, uid: 'card_agent' },
    spec: { execution_route: { kind: 'wyrd_gateway', deployment: 'primary' }, prompt: PROMPT },
    relationships: { outbound_refs: [{ ref: PROMPT }] },
    status: { phase: 'active' }
  } as unknown as RegisteredCard,
  [SERVICE]
);
/**
 * Verifiers as registered: an ordinary one with parallel steps, a fan-in, a gated and retried step and both
 * requirement positions, in two versions; a session judgment over group sources; and a drift check.
 */
export const VERIFIER = { kind: 'Verifier', name: 'ticket-policy', version: '1.1.0' } as const satisfies CardRef;
export const SESSION_VERIFIER = { kind: 'Verifier', name: 'session-quality', version: '1.0.0' } as const satisfies CardRef;
export const DRIFT_VERIFIER = { kind: 'Verifier', name: 'latency-drift', version: '1.0.0' } as const satisfies CardRef;
const verifierCard = (ref: CardRef, spec: object, inbound: CardRef[] = []) =>
  referencedBy({
    apiVersion: 'wyrd/v1',
    kind: 'Verifier',
    metadata: { name: ref.name, version: ref.version, uid: `card_verifier_${ref.name}_${ref.version}` },
    spec,
    relationships: { outbound_refs: [] },
    status: { phase: 'active' }
  } as unknown as RegisteredCard, inbound);
const hasAnswer = { id: 'has-answer', statement: 'The ticket carries an answer', check: { kind: 'assert', path: 'inputs.ticket.answer', operator: 'is_non_empty' } };
export const verifiers: Record<string, RegisteredCard> = {
  'ticket-policy@1.0.0': verifierCard({ ...VERIFIER, version: '1.0.0' }, { description: 'A support ticket carries an answer.', inputs: { ticket: { type: 'json' } }, requirements: [hasAnswer] }),
  'ticket-policy@1.1.0': verifierCard(
    VERIFIER,
    {
      description: 'A support ticket follows the refund policy.',
      inputs: { ticket: { type: 'json', schema: { type: 'object' } }, photo: { type: 'media', formats: ['png', 'jpeg'] } },
      steps: [
        { id: 'read-photo', action: { kind: 'extract', from: 'inputs.photo' } },
        { id: 'score', action: { kind: 'code', entrypoint: 'score', inputs: { ticket: 'inputs.ticket' }, source: { inline: 'def score(ticket): ...' } }, retries: 2, timeout_seconds: 30 },
        {
          id: 'classify',
          action: { kind: 'agent', agent: AGENT, inputs: { ticket: 'inputs.ticket', photo_text: 'steps.read-photo.output.text' } },
          when: { path: 'steps.read-photo.status', operator: 'equals', expected: 'succeeded' },
          requirements: [{ id: 'classified', statement: 'The ticket has exactly one label', check: { kind: 'assert', path: 'steps.classify.output.label', operator: 'is_non_empty' } }]
        },
        { id: 'summarise', action: { kind: 'code', entrypoint: 'summarise', inputs: { label: 'steps.classify.output.label', units: 'steps.score.output.units' }, source: { inline: 'def summarise(label, units): ...' } }, depends_on: ['read-photo'] }
      ],
      requirements: [
        { id: 'policy-followed', statement: 'The reply follows the refund policy for its label', check: { kind: 'agent', agent: AGENT, inputs: { summary: 'steps.summarise.output.summary' } } },
        hasAnswer
      ]
    },
    [SERVICE]
  ),
  'session-quality@1.0.0': verifierCard(SESSION_VERIFIER, {
    description: 'Every reply in a session passed its refund check.',
    inputs: { outcomes: 'verifiers.ticket-policy.requirements.policy-followed.outcome', tickets: 'verifiers.ticket-policy.inputs.ticket' },
    requirements: [{ id: 'all-passed', statement: 'No reply in the session failed', check: { kind: 'assert', each: 'inputs.outcomes[*]', operator: 'equals', expected: 'passed' } }]
  }),
  'latency-drift@1.0.0': verifierCard(DRIFT_VERIFIER, {
    inputs: { latency: { type: 'samples', features: ['latency_ms'] } },
    requirements: [{ id: 'latency-stable', statement: 'Latency stays within its fitted baseline', check: { kind: 'drift', on: 'inputs.latency', method: 'Psi', signal: { kind: 'feature', name: 'latency_ms' }, condition: { kind: 'window', size: 100 } } }]
  })
};
/** The Service binding the newer ticket-policy version: once on itself, explicitly, and once on a component, on a schedule. */
export const service = {
  apiVersion: 'wyrd/v1',
  kind: 'Service',
  metadata: { name: SERVICE.name, version: SERVICE.version, uid: 'card_service' },
  spec: {
    service_type: 'agent',
    verified_by: [{ verifier: VERIFIER }, { verifier: { ...VERIFIER, version: '1.0.0' }, runs_on: { kind: 'group_end', after: '10m' } }],
    components: [{ alias: 'agent', ref: AGENT, verified_by: [{ verifier: VERIFIER, runs_on: { kind: 'schedule', cron: '0 * * * *', tz: 'Europe/Berlin' } }] }]
  },
  relationships: { outbound_refs: [{ ref: AGENT, alias: 'agent' }, { ref: VERIFIER }] },
  status: { phase: 'active' }
} as unknown as RegisteredCard;
export const REPOSITORY = { kind: 'Repository', name: 'payments-api', version: '1.4.0' } as const satisfies CardRef;
/** The tenant's GitHub connection: three reachable repositories, one of them with no Repository Card. */
export const connection = {
  host: 'github.com',
  app: { id: 4242, slug: 'wyrd-verify' },
  state: 'active',
  installation_id: 41822907,
  repositories: [
    { repository_id: '718204331', full_name: 'acme/payments-api' },
    { repository_id: '733019442', full_name: 'acme/docs-site' },
    { repository_id: '741660215', full_name: 'acme/web-checkout' }
  ],
  connected_at: '2026-10-01T09:00:00Z',
  updated_at: '2026-11-09T11:20:00Z'
} as const;
const pullRequest = { runs_on: { kind: 'pull_request' } };
const binds = (name: string, version: string) => ({ verifier: { kind: 'Verifier', name, version }, ...pullRequest });
/** One Repository Card version; `selected` is the family's selected policy, binding `selectedBindings` Verifiers, and `fullName` is set only while the connection reaches it. */
const repositoryCard = (name: string, version: string, selected: string, selectedBindings: number, repositoryId: string, fullName: string | null, verifiedBy: object[]) =>
  ({
    apiVersion: 'wyrd/v1',
    kind: 'Repository',
    metadata: { name, version, uid: `card_repository_${name}_${version}` },
    spec: { provider: 'github', host: 'github.com', repository_id: repositoryId, verified_by: verifiedBy },
    relationships: { outbound_refs: [] },
    status: { phase: 'active', repository: { selected: version === selected, selected_version: selected, selected_bindings: selectedBindings, full_name: fullName } }
  }) as unknown as RegisteredCard;
/** Repository Cards: ready, access removed on GitHub, and a selected policy that binds nothing. */
export const repositories: Record<string, RegisteredCard> = Object.fromEntries(
  [
    repositoryCard('payments-api', '1.4.0', '1.4.0', 2, '718204331', 'acme/payments-api', [binds('pr-review', '1.3.0'), binds('dependency-audit', '0.4.0')]),
    repositoryCard('payments-api', '1.3.0', '1.4.0', 2, '718204331', 'acme/payments-api', [binds('pr-review', '1.3.0')]),
    repositoryCard('ledger', '1.1.0', '1.1.0', 1, '702551908', null, [binds('pr-review', '1.3.0')]),
    repositoryCard('ledger', '1.0.0', '1.1.0', 1, '702551908', null, [binds('pr-review', '1.2.0')]),
    repositoryCard('docs-site', '0.3.0', '0.3.0', 0, '733019442', 'acme/docs-site', []),
    repositoryCard('docs-site', '0.2.0', '0.3.0', 0, '733019442', 'acme/docs-site', [binds('pr-review', '1.2.0')])
  ].map((each) => [`${each.metadata.name}@${each.metadata.version}`, each])
);
/** The files registration recorded for the Model. */
export const artifacts = {
  artifacts: [
    { relative_path: 'weights/model.bin', size_bytes: 4_404_019, sha256: 'n4bQgYhMfWWaL+qgxVrQFaO/TxsrC4Is0V1sFbDwCgg=', content_type: 'application/octet-stream' },
    { relative_path: 'README.md', size_bytes: 812, sha256: 'LCa0a2j/xo/5m0U8HTBBNBNCLXBkg7+g+YpeiGJm564=', content_type: null }
  ]
};
/** One row per version across kinds, as the inventory lists them. */
export const inventory = [
  summary('1.0.0', 'active', 'Prompt', 'support-reply'),
  summary('1.1.0', 'active', 'Prompt', 'support-reply'),
  summary('1.0.0', 'active', 'Agent', 'support'),
  summary('1.4.1', 'deprecated'),
  summary('1.4.2', 'pending'),
  summary('2.0.0-rc.1', 'failed', 'Data', 'tickets')
];
export const denied = { code: 'WYRD_AUTH_403_FORBIDDEN', title: 'Forbidden', status: 403 };
export const notFound = { code: 'WYRD_REGISTRY_404_CARD_NOT_FOUND', title: 'Card not found', status: 404 };
export const RANGE = { from: '2026-10-20T00:00:00Z', to: '2026-10-20T12:00:00Z' };

const col = (name: string, data_type = 'Utf8', nullable = true) => ({ name, data_type, nullable });
const result = (columns: QueryResult['columns'], rows: unknown[][]): QueryResult => ({ columns, rows, terminal: terminal(rows.length) });
const NS = 'Timestamp(Nanosecond, Some("UTC"))';
export const TRACE = '4bf92f3577b34da6a3ce929d0e0e4736';

/** Root spans, as the traces list reads them: shown columns, then trace_id and span_id. */
export const traces = result(
  [col('start_time_unix_nano', NS, false), col('name', 'Utf8', false), col('service_name'), col('duration_nano', 'Int64', false), col('status_code', 'Int32', false), col('trace_id', 'Utf8', false), col('span_id', 'Utf8', false)],
  [
    ['2026-10-20T11:58:01.120000000+00:00', 'invoke_agent support', 'agent-api', 2_840_000_000, 2, TRACE, '00f067aa0ba902b7'],
    ['2026-10-20T11:57:44.004000000+00:00', 'POST /v1/answer', 'agent-api', 612_000_000, 1, 'a3ce929d0e0e47364bf92f3577b34da6', '53995c3f42cd8ad8'],
    ['2026-10-20T11:56:12.500000000+00:00', 'chat gpt-5', null, 95_000_000, 0, '0e0e47364bf92f3577b34da6a3ce929d', 'b9c7c989f97918e1']
  ]
);
/**
 * Spans as the spans list reads them, for grouping and naming proof: an
 * ordinary HTTP span with no GenAI attribute, a name that reads like a status
 * on an ok span, an unset service beside the literal text "∅", and two
 * durations that both read "1ms".
 */
export const spans = result(
  [col('start_time_unix_nano', NS, false), col('name', 'Utf8', false), col('service_name'), col('duration_nano', 'Int64', false), col('status_code', 'Int32', false), col('trace_id', 'Utf8', false), col('span_id', 'Utf8', false)],
  [
    ['2026-10-20T11:58:02.450000001+00:00', 'GET /search', 'search', 1_000_000, 2, TRACE, 'c1d2e3f405060708'],
    ['2026-10-20T11:58:02.400000000+00:00', 'execute_tool search', 'agent-api', 900_000_000, 2, TRACE, 'b9c7c989f97918e1'],
    ['2026-10-20T11:58:01.130000000+00:00', 'chat gpt-5', 'agent-api', 1_200_000_000, 1, TRACE, '53995c3f42cd8ad8'],
    ['2026-10-20T11:57:44.004000000+00:00', 'status.error', '∅', 1_000_400, 1, 'a3ce929d0e0e47364bf92f3577b34da6', '53995c3f42cd8ad9'],
    ['2026-10-20T11:57:40.000000000+00:00', 'POST /v1/checkout/orders/{order_id}/payment-intents/confirm-with-a-very-long-route', null, 612_000_000, 0, '0e0e47364bf92f3577b34da6a3ce929d', 'b9c7c989f97918e2']
  ]
);

/** Log records as the logs list reads them: shown columns, then the record key; 120 rows so pages and the read limit show. */
export const logs = result(
  [col('time_unix_nano', NS, false), col('severity_text'), col('service_name'), col('body_text'), col('exception_type'), col('trace_id'), col('span_id'), col('wyrd_row_id', 'Utf8', false), col('severity_number', 'Int32')],
  Array.from({ length: 120 }, (_, index) => {
    const at = `2026-10-20T11:${String(59 - Math.floor(index / 2)).padStart(2, '0')}:${index % 2 ? '10' : '40'}.518000000+00:00`;
    const error = index % 9 === 4;
    return [
      at,
      error ? 'ERROR' : index % 3 === 0 ? 'WARN' : 'INFO',
      index % 4 === 0 ? null : 'search',
      error ? 'search timed out after 1412ms while waiting for the upstream index shard to answer' : `/search answered in ${200 + index}ms`,
      error ? 'TimeoutError' : null,
      index % 5 === 0 ? null : TRACE,
      index % 5 === 0 ? null : 'b9c7c989f97918e1',
      `019a0000000070008000${String(index).padStart(12, '0')}`,
      error ? 17 : index % 3 === 0 ? 13 : 9
    ];
  })
);

/** Metric points as the metrics list reads them: a sum keeps its integer, a gauge its double; the other is null. */
export const points = result(
  [col('time_unix_nano', NS, false), col('metric_name', 'Utf8', false), col('metric_type', 'Utf8', false), col('unit'), col('int_value', 'Int64'), col('double_value', 'Float64')],
  [
    ['2026-10-20T11:58:00.000000000+00:00', 'ui.requests', 'sum', '1', 7, null],
    ['2026-10-20T11:58:00.000000000+00:00', 'ui.load', 'gauge', null, null, 0.5]
  ]
);

/** Authored SQL whose aliases collide with canonical columns; its values are only what it returned. */
export const AUTHORED_SQL = 'SELECT name, status_code, duration_nano FROM vala.datasets.checks WHERE at >= $1::timestamptz AND at < $2::timestamptz';
export const authored = result(
  [col('name'), col('status_code', 'Int64'), col('duration_nano', 'Int64')],
  [
    ['refund policy cited', 2, 1_500_000_000],
    ['answer grounded', 0, 3]
  ]
);

/** Span and error counts of the listed traces. */
export const traceCounts = result([col('trace_id'), col('spans', 'Int64'), col('errors', 'Int64')], [[TRACE, 6, 1], ['a3ce929d0e0e47364bf92f3577b34da6', 3, 0]]);

/** One trace: a root, two children, a grandchild with an error, and a span whose parent was not retained. */
export const trace = result(
  [col('span_id'), col('parent_span_id'), col('name'), col('service_name'), col('start_time_unix_nano', NS), col('duration_nano', 'Int64'), col('status_code', 'Int32')],
  [
    ['00f067aa0ba902b7', null, 'invoke_agent support', 'agent-api', '2026-10-20T11:58:01.120000000+00:00', 2_840_000_000, 2],
    ['53995c3f42cd8ad8', '00f067aa0ba902b7', 'chat gpt-5', 'agent-api', '2026-10-20T11:58:01.130000000+00:00', 1_200_000_000, 1],
    ['b9c7c989f97918e1', '00f067aa0ba902b7', 'execute_tool search', 'agent-api', '2026-10-20T11:58:02.400000000+00:00', 900_000_000, 2],
    ['c1d2e3f405060708', 'b9c7c989f97918e1', 'GET /search', 'search', '2026-10-20T11:58:02.450000001+00:00', 800_000_000, 2],
    ['0102030405060708', 'ffffffffffffffff', 'late span', 'search', '2026-10-20T11:58:03.000000000+00:00', 10_000_000, 0]
  ]
);

/** One stored span, whole: recorded GenAI messages beside other attributes, an event and an exception. */
export const spanRow = result(
  [col('trace_id'), col('span_id'), col('name'), col('start_time_unix_nano', NS), col('duration_nano', 'Int64'), col('status_code', 'Int32'), col('service_name'), col('attributes', 'Variant'), col('events', 'List'), col('exception_type'), col('exception_message'), col('exception_stacktrace')],
  [
    [
      TRACE, 'b9c7c989f97918e1', 'execute_tool search', '2026-10-20T11:58:02.400000000+00:00', 900_000_000, 2, 'agent-api',
      {
        'gen_ai.system_instructions': [{ type: 'text', content: 'You answer support tickets. Cite the policy section you rely on.' }],
        'gen_ai.input.messages': [
          { role: 'user', parts: [{ type: 'text', content: 'refund? I bought the blender 20 days ago.' }] },
          { role: 'tool', parts: [{ type: 'tool_call_response', id: 'call_1', response: { order: 'A-4471', days_since: 20 } }] }
        ],
        'gen_ai.tool.name': 'search',
        'gen_ai.request.model': 'gpt-5',
        'gen_ai.usage.input_tokens': 1912,
        'server.address': 'search.internal'
      },
      [{ name: 'retry', attributes: {} }],
      'TimeoutError', 'search timed out', null
    ]
  ]
);
/** The same span with no attributes, events or exception recorded. */
export const bareSpan = result(spanRow.columns, [[...spanRow.rows[0].slice(0, 7), {}, [], null, null, null]]);

/** One stored log record, whole. */
export const logRow = result(
  [col('time_unix_nano', NS), col('observed_time_unix_nano', NS), col('wyrd_request_id'), col('wyrd_row_id'), col('severity_number', 'Int32'), col('severity_text'), col('service_name'), col('body', 'Variant'), col('trace_id'), col('span_id'), col('attributes', 'Variant'), col('exception_type')],
  [['2026-10-20T11:58:02.410000000+00:00', '2026-10-20T11:58:02.411000000+00:00', 'req_01', '019a0000000070008000000000000001', 17, 'ERROR', 'search', 'search timed out', TRACE, 'b9c7c989f97918e1', { 'http.route': '/search', latency_ms: 1412 }, null]]
);
export const LOG = { time_unix_nano: '2026-10-20T11:58:02.410000000+00:00', wyrd_row_id: '019a0000000070008000000000000001' };

/** Verifier Card UIDs the execution rows name, and the names a host read for them. */
export const VERIFIER_UIDS = { policy: '01a1e602-c0e3-7880-ad65-f29c521418cb', drift: '01a1e602-cb7f-7c63-bc0c-f6b307a7147e' } as const;
export const verifierLabels = { [VERIFIER_UIDS.policy]: 'ticket-policy@1.1.0', [VERIFIER_UIDS.drift]: 'latency-drift@1.0.0' };
/** Executions, as the Verify list reads them: shown columns, then execution_id. Completed with each verdict, a recorded cancel, a direct execution with no result, completed before its result row is visible, and one waiting. */
export const executions = result(
  [col('recorded_at', 'Timestamp(µs, "+00:00")'), col('verifier_card_uid'), col('subject_name'), col('run_id'), col('group_id'), col('service_name'), col('status'), col('verdict'), col('execution_id'), col('pull_request'), col('review_set'), col('head'), col('policy'), col('pr_repository'), col('pr_host'), col('pr_repository_id'), col('pr_number', 'Int64')],
  [
    ['2026-10-20T11:58:02.412000Z', VERIFIER_UIDS.policy, 'support-agent', '01a1e602-c9a9-7d0b-a028-5acc7427195f', null, 'support-api', 'completed', 'failed', 'exec_failed', 'payments-api#482', '01a1e7a0-5b1c-7d2e-9c41-0f6d2b7a9e11', '9f2c1ab0c4', 'payments-api@1.4.0', 'payments-api', 'github.com', '718204331', 482],
    ['2026-10-20T11:57:41.000000Z', VERIFIER_UIDS.policy, 'support-agent', '01a1e602-c7e4-7396-97d9-a8f9dfc2cde9', 'conversation-7', 'support-api', 'completed', 'passed', 'exec_passed', 'payments-api#482', '01a1e7a0-5b1c-7d2e-9c41-0f6d2b7a9e11', '9f2c1ab0c4', 'payments-api@1.4.0', 'payments-api', 'github.com', '718204331', 482],
    ['2026-10-20T11:40:00.000000Z', VERIFIER_UIDS.drift, 'latency-model', null, null, null, 'completed', 'inconclusive', 'exec_inconclusive', null, null, null, null, null, null, null, null],
    ['2026-10-20T11:31:10.000000Z', VERIFIER_UIDS.drift, 'latency-model', null, null, null, 'cancelled', null, 'exec_cancelled', null, null, null, null, null, null, null, null],
    ['2026-10-20T11:30:00.000000Z', VERIFIER_UIDS.policy, 'support-agent', null, null, 'support-api', 'not recorded', null, 'exec_open', null, null, null, null, null, null, null, null],
    ['2026-10-20T11:29:00.000000Z', VERIFIER_UIDS.policy, 'support-agent', null, null, 'support-api', 'completed', null, 'exec_lagging', null, null, null, null, null, null, null, null],
    ['2026-10-20T11:28:00.000000Z', VERIFIER_UIDS.policy, 'support-agent', null, null, 'support-api', 'waiting', null, 'exec_waiting', null, null, null, null, null, null, null, null]
  ]
);
/** Executions per bucket by verdict and by Verifier, as the two Verify charts read them. */
export const executionsByVerdict = result(
  [col('at', NS), col('verdict'), col('executions', 'Int64')],
  [['2026-10-20T10:00:00Z', 'passed', 4], ['2026-10-20T10:00:00Z', 'failed', 1], ['2026-10-20T11:00:00Z', 'passed', 6], ['2026-10-20T11:00:00Z', 'inconclusive', 1], ['2026-10-20T11:00:00Z', 'no verdict', 2]]
);
export const executionsByVerifier = result(
  [col('at', NS), col('verifier'), col('executions', 'Int64')],
  [['2026-10-20T10:00:00Z', VERIFIER_UIDS.policy, 5], ['2026-10-20T11:00:00Z', VERIFIER_UIDS.policy, 6], ['2026-10-20T11:00:00Z', VERIFIER_UIDS.drift, 3]]
);

/** Facet counts: largest first, with a null value. */
export const facet = result([col('value'), col('n', 'Int64')], [['agent-api', 42], ['search', 7], [null, 3]]);
/** The OTLP severity number each fixture severity text records. */
const SEVERITIES: Readonly<Record<string, number>> = { INFO: 9, WARN: 13, ERROR: 17 };
/** Facet `value, n` rows by grouped column; span names read past the ten shown. */
function facetRows(column: string, executions: boolean): unknown[][] {
  if (executions) {
    if (column === 'status') return [['completed', 4], ['cancelled', 1], ['not recorded', 1], ['waiting', 1]];
    if (column === 'verdict') return [[null, 2], ['failed', 1], ['inconclusive', 1], ['passed', 1]];
    if (column === 'verifier_card_uid') return [[VERIFIER_UIDS.policy, 3], [VERIFIER_UIDS.drift, 2]];
    if (column === 'run_id') return [['run_refund', 4], [null, 2]];
    if (column === 'group_id') return [[null, 5], ['ticket-4821', 1]];
    return facet.rows.map((row) => [...row]);
  }
  if (column === 'status_code') return [[1, 187], [2, 6], [0, 1]];
  if (column === 'severity_text') return [['INFO', 810], ['WARN', 352], ['ERROR', 38]];
  if (column === 'name') return Array.from({ length: 11 }, (_, index) => [`span ${index + 1}`, 200 - index * 9]);
  return facet.rows.map((row) => [...row]);
}

/** A stat or overview read grouped per bucket and over the range: `buckets` rows, then one range row of 128 per value (cost: per currency). */
function wholeFor(sql: string): QueryResult {
  if (sql.includes('(at, currency), (currency)')) {
    const value = [...sql.matchAll(/ AS (s\d+)/g)][0][1];
    return result(
      [col('whole', 'Int32'), col('at', NS), col(value, 'Decimal128(38, 12)'), col('currency')],
      [...costBuckets.rows.map((row) => [0, ...row]), ...costs.rows.map(([amount, currency]) => [1, null, amount, currency])]
    );
  }
  const names = [...(sql.match(/^SELECT grouping\(at\) AS whole, at, (.*?) FROM \(/)?.[1] ?? '').matchAll(/ AS (\w+)/g)].map((match) => match[1]);
  return result(
    [col('whole', 'Int32'), col('at', NS), ...names.map((name) => col(name, 'Int64'))],
    [...buckets.rows.map(([at, value]) => [0, at, ...names.map(() => value)]), [1, null, ...names.map(() => 128)]]
  );
}
/** One stat total and its buckets. */
export const total = (value: unknown) => result([col('value', 'Int64')], [[value]]);
export const buckets = result([col('at', NS), col('value', 'Int64')], [['2026-10-20T10:00:00Z', 4], ['2026-10-20T11:00:00Z', 9], ['2026-10-20T12:00:00Z', 6]]);
export const costBuckets = result(
  [col('at', NS), col('value', 'Decimal128(38, 12)'), col('currency')],
  [['2026-10-20T10:00:00Z', '0.400000000000', 'EUR'], ['2026-10-20T10:00:00Z', '0.100000000000', 'USD'], ['2026-10-20T11:00:00Z', '0.850000000000', 'EUR'], ['2026-10-20T11:00:00Z', '0.320000000000', 'USD']]
);
export const costs = result([col('value', 'Decimal128(38, 12)'), col('currency')], [['1.250000000000', 'EUR'], ['0.420000000000', 'USD']]);

/** The fixture answering one Observe read, chosen by its fixed SQL shape. */
export function observeAnswer(sql: string): QueryResult | undefined {
  if (sql.startsWith('SELECT grouping(at) AS whole')) return wholeFor(sql);
  const faceted = sql.match(/^SELECT (\w+) AS value, (?:count\(\*\)|approx_distinct\(trace_id\)) AS n(, max\(severity_number\) AS severity_number)? FROM /);
  if (faceted) {
    const rows = facetRows(faceted[1], sql.includes(') AS executions'));
    if (!faceted[2]) return result([col('value'), col('n', 'Int64')], rows);
    return result([col('value'), col('n', 'Int64'), col('severity_number', 'Int32')], rows.map(([value, n]) => [value, n, SEVERITIES[String(value)] ?? null]));
  }
  // The trace overview's charts read the bucket rows per named value, and its totals 128 per value.
  const traceChart = sql.match(/^SELECT date_bin\(\$\d+::interval, start_time_unix_nano\) AS at, (.*?) FROM bifrost\.traces\.spans /)?.[1];
  if (traceChart) {
    const names = [...traceChart.matchAll(/ AS (\w+)/g)].map((match) => match[1]);
    return result([col('at', NS), ...names.map((name) => col(name, 'Int64'))], buckets.rows.map(([at, value]) => [at, ...names.map(() => value)]));
  }
  const traceTotals = sql.match(/^SELECT ((?:count\(\*\) AS spans, approx_distinct|approx_percentile_cont\(duration_nano, 0\.95\) \/ 1e6 AS p95_ms).*?) FROM bifrost\.traces\.spans /)?.[1];
  if (traceTotals) {
    const names = [...traceTotals.matchAll(/ AS (\w+)/g)].map((match) => match[1]);
    return result(names.map((name) => col(name, 'Int64')), [names.map(() => 128)]);
  }
  if (sql.includes(') AS executions')) {
    if (sql.startsWith('WITH counts AS (')) return result(
      [col('at', NS), col('verifier'), col('place', 'UInt64'), col('verifiers', 'UInt64'), col('executions', 'Int64')],
      executionsByVerifier.rows.map(([at, uid, n]) => [at, uid, uid === VERIFIER_UIDS.policy ? 1 : 2, 2, n])
    );
    return sql.includes(' AS verdict, ') ? executionsByVerdict : sql.includes(' AS verifier, ') ? executionsByVerifier : executions;
  }
  if (sql === AUTHORED_SQL) return authored;
  if (sql.includes("AS parent_span_id FROM bifrost.traces.spans")) return spans;
  if (sql.includes("encode(span_id, 'hex') AS span_id FROM bifrost.traces.spans")) return traces;
  if (sql.includes("encode(wyrd_row_id, 'hex') AS wyrd_row_id") && sql.includes('FROM bifrost.logs.records')) return logs;
  if (sql.includes('FROM bifrost.metrics.points') && !sql.includes(' AS n FROM')) return points;
  if (sql.includes('AS spans, count(*) FILTER')) return traceCounts;
  if (sql.includes("encode(parent_span_id, 'hex')")) return trace;
  if (sql.startsWith('SELECT * FROM bifrost.logs.records')) return logRow;
  if (sql.startsWith('SELECT * FROM bifrost.traces.spans')) return spanRow;
  if (sql.includes(' AS n FROM')) return facet;
  if (sql.includes('AS at,')) return sql.includes(', currency FROM') ? costBuckets : buckets;
  if (sql.includes(', currency FROM')) return costs;
  if (sql.startsWith('SELECT') && sql.includes(' AS value FROM')) return total(128);
  return undefined;
}

/** A response with nothing in it: no rows, list items, files, relationships or variables. */
function emptied(value: unknown): unknown {
  const object = value as Record<string, unknown>;
  if ('rows' in object) return { ...(object as unknown as QueryResult), rows: [], terminal: terminal(0) };
  if ('items' in object) return { items: [], next_cursor: null };
  if ('artifacts' in object) return { artifacts: [] };
  if ('card' in object && 'created_at' in object) return { ...object, card: emptied(object.card) };
  if ('metadata' in object) return { ...object, relationships: { outbound_refs: [] }, status: { phase: 'active', prompt: { variables: [], media_variables: [] } } };
  return value;
}

/** Execution ids the fixtures answer: running, settled, a session judgment, a drift judgment, and one waiting for input and approvals. */
export const EXECUTIONS = { running: 'exec_running', settled: 'exec_settled', session: 'exec_session', drift: 'exec_drift', approval: 'exec_approval', reviewed: 'exec_reviewed' } as const;
const produced = (step_id: string, attempt = 1, item_index: number | null = null, iteration_index: number | null = null) => ({ step_id, attempt, item_index, iteration_index });
const judged = (id: string, outcome: CardTypes.RequirementOutcome, statement: string, extra: object = {}) => ({ id, outcome, statement, reason: outcome === 'passed' ? null : `${id} did not hold`, ...extra });
/** The drift judgment `exec_drift` recorded: one drifted feature, one stable, one without a score. */
export const driftReport = {
  method: 'Psi',
  verdict: 'Drift',
  features: {
    latency_ms: { feature: 'latency_ms', score: 0.31, threshold: 0.25, verdict: 'Drift' },
    tokens: { feature: 'tokens', score: 0.04, threshold: 0.25, verdict: 'NoDrift' },
    cost: { feature: 'cost', score: null, threshold: null, verdict: 'Inconclusive' }
  }
} as unknown as CardTypes.DriftReport;
const resultOf = (execution_id: string, verifier: CardRef, verdict: string, requirements: object[]) => ({ execution_id, verifier, subject: SERVICE, run_id: 'run_01', outcome: { verdict, requirements } });
const settledRequirements = [
  judged('classified', 'passed', 'The ticket has exactly one label', { step: 'classify', actual: 'refund' }),
  judged('policy-followed', 'failed', 'The reply follows the refund policy for its label', { citations: [{ slot: 'ticket', locator: { kind: 'lines', start: 4, end: 9 } }, { slot: 'reply' }], rejected_citations: [{ citation: { slot: 'ticket', locator: { page: 3 } }, reason: 'slot ticket has no location {"page":3}' }], data: { label: 'refund' } }),
  judged('has-answer', 'passed', 'The ticket carries an answer')
];
/** Recorded status by execution id; three session members follow the four named executions. */
export const executionStatus = {
  exec_running: { execution_id: 'exec_running', status: 'running', dispatches: [] },
  exec_settled: { execution_id: 'exec_settled', status: 'completed', dispatches: [], result: resultOf('exec_settled', VERIFIER, 'failed', settledRequirements) },
  exec_reviewed: { execution_id: 'exec_reviewed', status: 'completed', dispatches: [], result: resultOf('exec_reviewed', VERIFIER, 'failed', settledRequirements) },
  exec_session: {
    execution_id: 'exec_session',
    status: 'completed',
    dispatches: [],
    group_id: 'session-42',
    group: { sources: { outcomes: { reference: 'verifiers.ticket-policy.requirements.policy-followed.outcome', execution_ids: ['exec_settled', 'exec_m2', 'exec_gone'] }, tickets: { reference: 'verifiers.ticket-policy.inputs.ticket', execution_ids: ['exec_settled', 'exec_m2', 'exec_gone'] } } },
    result: resultOf('exec_session', SESSION_VERIFIER, 'failed', [judged('all-passed', 'failed', 'No reply in the session failed', { actual: ['failed', 'passed'] })])
  },
  exec_drift: { execution_id: 'exec_drift', status: 'completed', dispatches: [], result: resultOf('exec_drift', DRIFT_VERIFIER, 'failed', [judged('latency-stable', 'failed', 'Latency stays within its fitted baseline', { detail: { drift: driftReport } })]) },
  exec_m2: { execution_id: 'exec_m2', status: 'completed', dispatches: [], result: resultOf('exec_m2', VERIFIER, 'passed', []) },
  exec_approval: {
    execution_id: 'exec_approval',
    status: 'waiting',
    dispatches: [],
    waiting: ['eval_report'],
    input_waits: [{ task_id: 'compare', slots: ['eval_report'] }],
    approvals: [
      { approval_id: 'apo_release_0', step_id: 'release', item: 0, iteration: null, message: 'Promote item 0 of refund-classifier?', status: 'pending', actor_id: null, decided_at: null, reason: null },
      { approval_id: 'apo_release_1', step_id: 'release', item: 1, iteration: null, message: 'Promote item 1 of refund-classifier?', status: 'approved', actor_id: 'pr_ana', decided_at: '2026-10-20T11:40:00Z', reason: 'reviewed the diff' },
      { approval_id: 'apo_review_0', step_id: 'review', item: null, iteration: 0, message: 'Reviewed?', status: 'rejected', actor_id: 'pr_bo', decided_at: '2026-10-20T11:41:00Z', reason: null },
      { approval_id: 'apo_review_1', step_id: 'review', item: null, iteration: 1, message: 'Reviewed again?', status: 'pending', actor_id: null, decided_at: null, reason: null }
    ]
  }
} as unknown as Record<string, VerificationExecutionState>;
const action = (producer: ReturnType<typeof produced>, status: string, speculation = 'none', reason: string | null = null) => ({ state: 'action', producer, status, speculation, reason });
/** Recorded invocations by execution id: retries, a started step, and requirement judgments. */
export const invocations = {
  exec_running: [action(produced('read-photo'), 'succeeded'), action(produced('score'), 'failed', 'none', 'timed out'), action(produced('score', 2), 'succeeded'), { state: 'started', producer: produced('classify'), speculation: 'none' }],
  exec_approval: [action(produced('gather'), 'succeeded'), { state: 'started', producer: produced('audit'), speculation: 'none' }],
  exec_settled: [
    action(produced('read-photo'), 'succeeded'),
    action(produced('score'), 'failed', 'none', 'timed out'),
    action(produced('score', 2), 'succeeded'),
    action(produced('classify'), 'succeeded'),
    action(produced('summarise'), 'succeeded'),
    { state: 'requirement', producer: produced('policy-followed'), outcome: 'failed', speculation: 'none', reason: 'policy-followed did not hold' }
  ]
} as unknown as Record<string, CardTypes.ExecutionInvocation[]>;
/** Retained outputs by execution id: JSON, a file and a directory, each tied to its producing attempt. */
export const publications = {
  exec_running: [{ name: 'text', kind: 'json', producer: produced('read-photo'), speculation: 'none' }],
  exec_settled: [
    { name: 'text', kind: 'json', producer: produced('read-photo'), speculation: 'none' },
    { name: 'units', kind: 'json', producer: produced('score', 2), speculation: 'none' },
    { name: 'report', kind: 'file', producer: produced('summarise'), speculation: 'none' },
    { name: 'tree', kind: 'directory', producer: produced('summarise'), speculation: 'none' }
  ]
} as unknown as Record<string, CardTypes.PublicationSummary[]>;
const SHA = '9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08';
const bodies: Record<string, object> = {
  text: { kind: 'json', value: { text: '<script>alert(1)</script> refund requested' } },
  units: { kind: 'json', value: { units: 3 } },
  report: { kind: 'file', manifest: { directories: [], files: [{ path: 'report', sha256: SHA, size_bytes: 9 }] } },
  binary: { kind: 'file', manifest: { directories: [], files: [{ path: 'binary', sha256: SHA, size_bytes: 12 }] } },
  big: { kind: 'file', manifest: { directories: [], files: [{ path: 'big', sha256: SHA, size_bytes: 70_000 }] } },
  tree: { kind: 'directory', manifest: { directories: ['nested'], files: [{ path: 'a.md', sha256: SHA, size_bytes: 4 }, { path: 'nested/b.md', sha256: SHA, size_bytes: 2048 }] } }
};
/** The completed records of `exec_settled`. */
export const executionDetails = {
  ...resultOf('exec_settled', VERIFIER, 'failed', settledRequirements.map((each) => ({ ...each, check: { kind: 'assert', operator: 'is_non_empty' }, provenance: null, tool_calls: [] }))),
  outcome: {
    verdict: 'failed',
    requirements: settledRequirements.map((each) => ({ ...each, check: { kind: 'assert', operator: 'is_non_empty' } })),
    steps: [{ id: 'score', status: 'succeeded', attempts: 2, duration_ms: 1840 }, { id: 'classify', status: 'succeeded', attempts: 1, duration_ms: 920, provenance: { agent: AGENT } }]
  }
} as unknown as CardTypes.VerificationDetails;
const HEAD = '9f2c1ab'.padEnd(40, '0');
const refundSource = ['def refund(order, days):', '    """Refund an order inside the policy window."""', '    window = 31', '    if days <= window:', '        return order.total', '    return 0', ''].join('\n');
const at = (start_line: number, end_line = start_line, path = 'src/refund.py') => ({ path, commit: HEAD, start_line, end_line });
/** The code review report `exec_reviewed` delivered from its `review` step: one finding placed inline with a suggestion, one whose anchor the server refused. */
export const reviewReport = {
  format: 'code_review',
  version: 1,
  summary: 'The refund window disagrees with the 30-day policy.',
  coverage: { complete: false, limitations: ['tests/ was not read'] },
  findings: [
    {
      id: 'refund-window',
      title: 'Refund window is 31 days, policy says 30',
      severity: 'high',
      confidence: 'high',
      explanation: 'The window constant admits refunds one day past the policy.',
      locations: [at(3)],
      evidence: [at(4, 5)],
      remediation: { explanation: 'Use the policy value.', suggested_edit: { location: at(3), replacement: '    window = 30' } }
    },
    { id: 'docstring', title: 'Docstring omits the window', severity: 'low', confidence: 'medium', explanation: 'Readers cannot see the window length.', locations: [at(40, 41)], evidence: [], remediation: null }
  ]
};
/** The completed records of `exec_reviewed`, with the review the server selected and placed. */
export const reviewedDetails = {
  ...resultOf('exec_reviewed', VERIFIER, 'failed', settledRequirements.map((each) => ({ ...each, check: { kind: 'assert', operator: 'is_non_empty' }, provenance: null, tool_calls: [] }))),
  outcome: {
    verdict: 'failed',
    requirements: settledRequirements.map((each) => ({ ...each, check: { kind: 'assert', operator: 'is_non_empty' } })),
    steps: [
      { id: 'read', status: 'succeeded', attempts: 1, duration_ms: 120, output: { files: { 'src/refund.py': refundSource } } },
      { id: 'review', status: 'succeeded', attempts: 1, duration_ms: 4200, output: reviewReport }
    ]
  },
  review: {
    state: 'selected',
    source: { step: 'review', item: null },
    findings: [
      {
        id: 'refund-window',
        comment: { placement: 'inline', suggestion: true },
        anchors: [
          { index: 0, role: 'location', source: { state: 'retained', step: 'read', pointer: '/files/src~1refund.py', first_line: 1, changed: true } },
          { index: 0, role: 'evidence', source: { state: 'retained', step: 'read', pointer: '/files/src~1refund.py', first_line: 1, changed: false } },
          { index: 0, role: 'suggested_edit', source: { state: 'retained', step: 'read', pointer: '/files/src~1refund.py', first_line: 1, changed: true } }
        ]
      },
      { id: 'docstring', comment: { placement: 'refused', reason: 'anchor_out_of_range' }, anchors: [{ index: 0, role: 'location', source: { state: 'refused', reason: 'anchor_out_of_range' } }] }
    ]
  }
} as unknown as CardTypes.VerificationDetails;
const feedbackOf = (assessment: CardTypes.FindingAssessment, principal_id: string, revision: number, note: string | null) => ({
  assessment,
  author: { principal_kind: 'user', principal_id },
  created_at: '2026-10-20T12:01:00Z',
  updated_at: '2026-10-20T12:05:00Z',
  note,
  result_id: 'res_reviewed',
  revision,
  target: { step: 'review', item: null, finding: 'refund-window' }
});
/** Feedback on `refund-window`: the reader's own, at revision 2, and one other reviewer's. */
export const findingFeedback = { mine: feedbackOf('correct', 'usr_reader', 2, 'Policy doc says 30.'), others: [feedbackOf('not_actionable', 'usr_lead', 1, null)], next_cursor: null } as unknown as CardTypes.FindingFeedbackPage;
/** One pull request's retained reviews: the latest after a push, and the earlier one it superseded. */
export const REVIEW = {
  repository: 'payments-api',
  host: 'github.com',
  repository_id: '718204331',
  number: 482,
  latest: '01a1e7a0-5b1c-7d2e-9c41-0f6d2b7a9e11',
  earlier: '01a1e79f-2a40-7b93-8e15-6c0b1d4f7a22'
} as const;
/** The flat review rows: one per member execution, each repeating its generation's frozen facts. */
const reviewRows = [
  [REVIEW.latest, '2026-10-20T11:57:40.000000Z', '9f2c1ab'.padEnd(40, '0'), 'Refund window follows the 30-day policy', 'acme/payments-api', 'synchronize'],
  [REVIEW.earlier, '2026-10-20T11:28:00.000000Z', '41d07be'.padEnd(40, '0'), 'Refund window', 'acme/payments-api', 'fresh_review']
];
const reviewMembers: Record<string, unknown[][]> = {
  [REVIEW.latest]: [
    [VERIFIER_UIDS.drift, JSON.stringify({ kind: 'Verifier', name: 'latency-drift', version: '1.0.0', uid: VERIFIER_UIDS.drift }), 'exec_passed', 'reserved', null, null],
    [VERIFIER_UIDS.policy, JSON.stringify({ kind: 'Verifier', name: 'ticket-policy', version: '1.1.0', uid: VERIFIER_UIDS.policy }), 'exec_failed', 'reserved', null, null]
  ],
  [REVIEW.earlier]: [
    [VERIFIER_UIDS.drift, JSON.stringify({ kind: 'Verifier', name: 'latency-drift', version: '1.0.0', uid: VERIFIER_UIDS.drift }), 'exec_waiting', 'reserved', null, null],
    [VERIFIER_UIDS.policy, JSON.stringify({ kind: 'Verifier', name: 'ticket-policy', version: '1.1.0', uid: VERIFIER_UIDS.policy }), 'exec_cancelled', 'refused', 'WYRD_VERIFICATION_429_ADMISSION_LIMITED', 'The tenant admitted its execution limit.']
  ]
};
const reviewExecutions: Record<string, unknown[]> = {
  exec_failed: ['exec_failed', VERIFIER_UIDS.policy, 'completed', 'failed', 'res_failed'],
  exec_passed: ['exec_passed', VERIFIER_UIDS.drift, 'completed', 'passed', 'res_passed'],
  exec_cancelled: ['exec_cancelled', VERIFIER_UIDS.policy, 'errored', null, null],
  exec_waiting: ['exec_waiting', VERIFIER_UIDS.drift, 'waiting', null, null]
};
const reviewOutputs: Record<string, string> = {
  res_failed: JSON.stringify([{ id: 'policy-followed', outcome: 'failed' }, { id: 'tone', outcome: 'passed' }]),
  res_passed: JSON.stringify([{ id: 'latency-stable', outcome: 'passed' }])
};
const FACTS = [col('generation'), col('observed_at', 'Timestamp(µs, "+00:00")'), col('head_sha'), col('title'), col('full_name'), col('admission_cause')];
/** The pull request reads: its review history, one review's members, their executions by id, their failed requirements and one execution's review row. */
function reviewAnswer(sql: string, params: readonly unknown[]): QueryResult | undefined {
  if (sql.includes('FROM bifrost.github.pull_request_reviews')) {
    const mine = params[0] === REVIEW.host && params[1] === REVIEW.repository_id && params[2] === REVIEW.number;
    if (sql.startsWith("SELECT repository_policy_ref['name']")) {
      const generation = Object.entries(reviewMembers).find(([, rows]) => rows.some((row) => row[2] === params[3]))?.[0];
      return result([col('repository'), col('generation')], mine && generation ? [[REVIEW.repository, generation]] : []);
    }
    if (sql.includes('GROUP BY')) return result(FACTS, mine ? reviewRows : []);
    const facts = reviewRows.find((row) => row[0] === params[3]);
    const rows = mine && facts ? (reviewMembers[String(params[3])] ?? []).map((member) => [...facts, ...member]) : [];
    return result([...FACTS, col('verifier_card_uid'), col('verifier_ref', 'Struct'), col('execution_id'), col('admission_disposition'), col('refusal_code'), col('refusal_message')], rows);
  }
  if (sql.startsWith('SELECT execution_id, verifier_card_uid, status')) {
    const rows = [...new Set(params)].flatMap((id) => (reviewExecutions[String(id)] ? [reviewExecutions[String(id)]] : []));
    return result([col('execution_id'), col('verifier_card_uid'), col('status'), col('verdict'), col('result_id')], rows);
  }
  if (!sql.includes('FROM bifrost.verification.execution_outputs WHERE result_id IN')) return undefined;
  const rows = params.flatMap((id) => (reviewOutputs[String(id)] ? [[id, null, reviewOutputs[String(id)]]] : []));
  return result([col('result_id'), col('execution_id'), col('requirements')], rows);
}

const executionMissing = { code: 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND', title: 'Execution not found', status: 404 };
/** Retained metadata rows the execution loader reads, by the SQL's distinguishing text. */
function executionAnswer(sql: string, params: readonly unknown[]): QueryResult | undefined {
  const id = String(params[0]);
  if (sql.startsWith('SELECT binding_id'))
    return result([col('binding_id'), col('result_id'), col('window_start', NS), col('window_end', NS), col('ended_at', NS)], [['bind_01', 'res_drift', '2026-10-20T10:00:00Z', '2026-10-20T11:00:00Z', '2026-10-20T11:00:05Z']]);
  if (sql.startsWith('SELECT executions.execution_id'))
    return result(
      [col('execution_id'), col('ended_at', NS), col('window_start', NS), col('window_end', NS), col('requirements')],
      [0.31, 0.22, 0.12, 0.08].map((score, back) => [
        back === 0 ? 'exec_drift' : `exec_drift_${back}`,
        `2026-10-20T${11 - back}:00:05Z`,
        `2026-10-20T${10 - back}:00:00Z`,
        `2026-10-20T${11 - back}:00:00Z`,
        JSON.stringify([{ id: 'latency-stable', detail: { drift: { features: { latency_ms: { score }, tokens: { score: 0.04 }, cost: { score: null } } } } }])
      ])
    );
  if (sql.startsWith('SELECT execution_id, status, verdict FROM')) {
    const rows = params.flatMap((member) => {
      const recorded = (executionStatus as Record<string, { status: string; result?: { outcome: { verdict: string } } }>)[String(member)];
      return recorded ? [[member, recorded.status, recorded.result?.outcome.verdict ?? null]] : [];
    });
    return result([col('execution_id'), col('status'), col('verdict')], rows);
  }
  if (sql.includes(') AS executions')) return undefined;
  if (sql.startsWith('SELECT verifier_card_uid')) return result([col('verifier_card_uid')], executionStatus[id] ? [[verifiers['ticket-policy@1.1.0'].metadata.uid]] : []);
  if (sql.startsWith('SELECT to_json(inputs)')) return result([col('inputs')], [[JSON.stringify({ ticket: { answer: 'Refund issued' }, photo: null })]]);
  return undefined;
}

/** Fixture executors by the state each makes every panel reach: rows kept or emptied, refused, failed, or never answered. */
export const stateExecutors: Record<'populated' | 'empty' | 'denied' | 'error' | 'loading', Executor> = {
  populated: { run: (requests) => fixtureExecutor.run(requests) },
  empty: {
    run: (requests) =>
      fixtureExecutor.run(requests).then((results) =>
        results.map((each) => (each.ok ? { ok: true, value: emptied(each.value) } : each))
      ) as never
  },
  denied: { run: (requests) => Promise.resolve(requests.map(() => ({ ok: false, problem: denied }))) as never },
  error: { run: (requests) => Promise.resolve(requests.map(() => ({ ok: false, problem: { code: 'WYRD_VALA_413_QUERY_RESULT_TOO_LARGE', title: 'Query result too large', status: 413 } }))) as never },
  loading: { run: () => new Promise(() => {}) }
};

/** The fixtures behind another GitHub connection state: suspended, not connected, or whatever `view` says. */
export function connectionExecutor(view: { readonly state: 'suspended' | 'not_connected' }): Executor {
  const value = { ...connection, repositories: [], ...view, ...(view.state === 'not_connected' ? { installation_id: undefined } : {}) };
  return {
    run: (requests) =>
      Promise.all(
        requests.map(async (request) => {
          if (request.op === 'github.get_connection') return { ok: true, value };
          if (request.op === 'cards.repositories') return { ok: true, value: repositoryListing(request, value.repositories) };
          return (await fixtureExecutor.run([request]))[0];
        })
      ) as never
  };
}

/** A live executor: each traces list read after the first delivers one more new trace. */
export function liveExecutor(): Executor {
  let reads = 0;
  return {
    run: (requests) =>
      fixtureExecutor.run(requests).then((results) =>
        results.map((each, index) => {
          const { sql = '', params = [] } = requests[index] as { sql?: string; params?: unknown[] };
          if (each.ok && sql.includes('AS spans'))
            return { ok: true, value: { ...traceCounts, rows: params.map((id) => traceCounts.rows.find((row) => row[0] === id) ?? [id, 1, 0]) } };
          if (!each.ok || !sql.includes("AS span_id FROM bifrost.traces.spans") || sql.includes('AS parent_span_id FROM bifrost.traces.spans')) return each;
          const fresh = Array.from({ length: reads++ }, (_, n) => ['2026-10-20T11:59:30.000000000+00:00', `GET /health ${n + 1}`, 'agent-api', 4_000_000, 1, (n + 1).toString(16).padStart(32, 'f'), (n + 1).toString(16).padStart(16, 'e')]);
          return { ok: true, value: { ...traces, rows: [...fresh, ...traces.rows] } };
        })
      ) as never
  };
}

/** The fixture Card an exact reference reads, if any. */
function cardByRef(ref: CardRef): RegisteredCard | undefined {
  if (ref.kind === 'Agent') return agent;
  if (ref.kind === 'Verifier') return verifiers[`${ref.name}@${ref.version}`];
  if (ref.kind === 'Service') return service;
  if (ref.kind === 'Repository') return repositories[`${ref.name}@${ref.version}`];
  if (ref.name === NATIVE.name) return nativePrompt;
  if (ref.kind === 'Prompt') return prompts[ref.version];
  return registered;
}

/** A `cards.lookup` answer over the fixtures: each found ref and UID once, as the server summarizes it. */
export function lookup(request: CardTypes.CardLookupRequest): CardTypes.CardLookupResponse {
  const item = (ref: CardRef, card: RegisteredCard) => ({
    card: { ...(summary(ref.version, 'active', ref.kind, ref.name) as object), card_uid: card.metadata.uid } as CardTypes.CardSummary,
    ...(request.include_spec ? { spec: card.spec as CardTypes.CardLookupItem['spec'] } : {}),
    ...(request.include_inbound ? { inbound_refs: [...(referencing.get(card.metadata.uid ?? '') ?? [])] } : {})
  });
  const byRef = (request.refs ?? []).flatMap((ref) => {
    const card = cardByRef(ref);
    return card ? [item(ref, card)] : [];
  });
  // The executions fixtures name Verifiers by these UIDs, as the Verifier listing summarizes them.
  const listed: Record<string, string> = { [VERIFIER_UIDS.policy]: 'ticket-policy@1.1.0', [VERIFIER_UIDS.drift]: 'latency-drift@1.0.0' };
  const byUid = (request.uids ?? []).flatMap((uid) => {
    const card = Object.values(verifiers).find((each) => each.metadata.uid === uid) ?? verifiers[listed[uid]];
    return card ? [{ ...item({ kind: 'Verifier', name: card.metadata.name, version: card.metadata.version ?? '' }, card), card: { ...(summary(card.metadata.version ?? '', 'active', 'Verifier', card.metadata.name) as object), card_uid: uid } as CardTypes.CardSummary }] : [];
  });
  return { items: [...byRef, ...byUid] };
}

/** A `cards.related` answer over the fixtures: the root's edges of the asked direction and kinds, looked up as `lookup` does, on one page. */
export function related(request: CardTypes.RelatedCardsRequest): CardTypes.RelatedCardsResponse {
  const root = cardByRef(request.card_ref);
  const ends = request.direction === 'inbound' ? (referencing.get(root?.metadata.uid ?? '') ?? []) : (root?.relationships?.outbound_refs ?? []).map((edge) => edge.ref);
  const refs = ends.filter((ref) => !request.kinds?.length || request.kinds.includes(ref.kind));
  return { items: lookup({ refs, include_spec: request.include_spec, include_inbound: request.include_inbound }).items, next_cursor: null };
}

/** A `cards.repositories` answer over the fixture Repository Cards joined to `reach`, graded as the server grades them; undeclared rows only when the reader may read the connection. */
export function repositoryListing(
  request: CardTypes.ListRepositoriesRequest,
  reach: readonly { repository_id: string; full_name: string }[],
  undeclaredIncluded = true
): CardTypes.ListRepositoriesResponse {
  const families = new Map<string, RegisteredCard[]>();
  for (const card of Object.values(repositories)) families.set(card.metadata.name, [...(families.get(card.metadata.name) ?? []), card]);
  const declared = [...families].map(([name, cards]): CardTypes.RepositoryEntry => {
    const selected = (cards[0].status as { repository?: { selected_version?: string } }).repository?.selected_version;
    const newest = cards.map((card) => card.metadata.version ?? '').sort((a, b) => b.localeCompare(a, undefined, { numeric: true }))[0];
    const repositoryId = (cards[0].spec as { repository_id: string }).repository_id;
    const fullName = reach.find((each) => each.repository_id === repositoryId)?.full_name;
    const selectedCard = cards.find((card) => card.metadata.version === selected);
    const bindings = ((selectedCard?.spec as { verified_by?: unknown[] } | undefined)?.verified_by ?? []).length;
    const readiness = selected === undefined ? 'unselected' : !fullName ? 'inactive' : bindings === 0 ? 'none' : 'ready';
    return { name, repository_id: repositoryId, full_name: fullName ?? null, versions: cards.length, selected_version: selected ?? null, opens: selected ?? newest, bindings, readiness };
  });
  const undeclared = (undeclaredIncluded ? reach : [])
    .filter((each) => !declared.some((row) => row.repository_id === each.repository_id))
    .map((each): CardTypes.RepositoryEntry => ({ name: null, repository_id: each.repository_id, full_name: each.full_name, versions: 0, selected_version: null, opens: null, bindings: 0, readiness: 'undeclared' }));
  const rows = [...declared.sort((a, b) => (a.name ?? '').localeCompare(b.name ?? '')), ...undeclared.sort((a, b) => (a.full_name ?? '').localeCompare(b.full_name ?? ''))];
  const shows = { ready: ['ready'], inactive: ['inactive', 'none', 'unselected'], undeclared: ['undeclared'] } as const;
  const text = request.query?.toLowerCase();
  const kept = rows.filter(
    (row) =>
      (!text || `${row.name ?? ''} ${row.full_name ?? ''}`.toLowerCase().includes(text)) &&
      (!request.show || request.show === 'all' || (shows[request.show] as readonly string[]).includes(row.readiness)) &&
      (!request.repository_id || row.repository_id === request.repository_id) &&
      (!request.reachable || row.full_name)
  );
  return { items: kept.slice(0, request.limit ?? 50), next_cursor: null, total: rows.length, undeclared_included: undeclaredIncluded };
}

/** One family's summaries in the order a `cards.list` request asks for: registration order, or highest version first. */
function inOrder(request: { order?: string | null }, items: { version: string }[]): never[] {
  const ordered = request.order === 'version_desc' ? items.toSorted((a, b) => b.version.localeCompare(a.version, undefined, { numeric: true })) : items;
  return ordered as never[];
}

/** An executor serving the fixtures above, for views rendered without a server. */
export const fixtureExecutor: Executor = {
  run: (requests) =>
    Promise.resolve(
      requests.map((request) => {
        switch (request.op) {
          case 'cards.get_by_ref': {
            const found = cardByRef(request.card_ref);
            return found ? { ok: true, value: exact(found) } : { ok: false, problem: notFound };
          }
          case 'cards.lookup':
            return { ok: true, value: lookup(request) };
          case 'cards.related':
            return { ok: true, value: related(request) };
          case 'cards.repositories':
            return { ok: true, value: repositoryListing(request, connection.repositories) };
          case 'cards.list':
            if (request.kind === 'Repository')
              return {
                ok: true,
                value: {
                  items: inOrder(
                    request,
                    Object.values(repositories)
                      .filter((each) => request.name == null || each.metadata.name === request.name)
                      .map((each) => summary(each.metadata.version ?? '', 'active', 'Repository', each.metadata.name))
                  ),
                  next_cursor: null
                }
              };
            if (request.kind === 'Prompt' && request.name === PROMPT.name)
              return { ok: true, value: { items: inOrder(request, [summary('1.0.0', 'active', 'Prompt', PROMPT.name), summary('1.1.0', 'active', 'Prompt', PROMPT.name)]), next_cursor: null } };
            if (request.kind === 'Verifier' && request.name === VERIFIER.name)
              return { ok: true, value: { items: inOrder(request, [summary('1.0.0', 'active', 'Verifier', VERIFIER.name), summary('1.1.0', 'active', 'Verifier', VERIFIER.name)]), next_cursor: null } };
            if (request.kind === 'Verifier' && request.name == null)
              return {
                ok: true,
                value: {
                  items: [
                    { ...(summary('1.1.0', 'active', 'Verifier', 'ticket-policy') as object), card_uid: VERIFIER_UIDS.policy },
                    { ...(summary('1.0.0', 'active', 'Verifier', 'latency-drift') as object), card_uid: VERIFIER_UIDS.drift }
                  ],
                  next_cursor: null
                }
              };
            if (request.kind === 'Verifier' && typeof request.name === 'string') return { ok: true, value: { items: [summary('1.0.0', 'active', 'Verifier', request.name)], next_cursor: null } };
            if (request.name === NATIVE.name) return { ok: true, value: { items: [summary('1.0.0', 'active', 'Prompt', NATIVE.name)], next_cursor: null } };
            if (request.name !== undefined) return { ok: true, value: { items: [summary('1.4.2'), summary('1.4.1', 'deprecated')], next_cursor: null } };
            return { ok: true, value: { items: request.cursor ? inventory.slice(3) : inventory.slice(0, 3), next_cursor: request.cursor ? null : 'page-2' } };
          case 'github.get_connection':
            return { ok: true, value: connection };
          case 'cards.list_artifacts':
            return { ok: true, value: artifacts };
          case 'cards.get_by_uid': {
            const found = Object.values(verifiers).find((each) => each.metadata.uid === request.card_uid);
            return found ? { ok: true, value: found } : { ok: false, problem: notFound };
          }
          case 'verification.get_execution':
            return executionStatus[request.execution_id] ? { ok: true, value: executionStatus[request.execution_id] } : { ok: false, problem: executionMissing };
          case 'verification.list_invocations':
            return { ok: true, value: { execution_id: request.execution_id, history: { acknowledged: (invocations[request.execution_id] ?? []).length, pending: 0, failed: 0 }, status: executionStatus[request.execution_id]?.status, items: invocations[request.execution_id] ?? [], next_cursor: null } };
          case 'verification.list_publications':
            return { ok: true, value: { execution_id: request.execution_id, items: publications[request.execution_id] ?? [], next_cursor: null } };
          case 'verification.get_execution_details':
            return request.execution_id === 'exec_settled' ? { ok: true, value: executionDetails } : request.execution_id === 'exec_reviewed' ? { ok: true, value: reviewedDetails } : { ok: false, problem: executionMissing };
          case 'verification.get_finding_feedback':
            return request.execution_id === 'exec_reviewed' && request.finding === 'refund-window' ? { ok: true, value: findingFeedback } : { ok: true, value: { mine: null, others: [], next_cursor: null } };
          case 'verification.get_publication':
            return bodies[request.name]
              ? { ok: true, value: { ...bodies[request.name], name: request.name, producer: { step_id: request.step_id, attempt: request.attempt, item_index: request.item_index ?? null, iteration_index: request.iteration_index ?? null } } }
              : { ok: false, problem: { code: 'WYRD_VERIFICATION_404_PUBLICATION_NOT_FOUND', title: 'Publication not found', status: 404 } };
          case 'verification.read_publication_text':
            return { ok: true, value: { text: request.name === 'report' ? '# Report\n<img src=x onerror=alert(1)>' : null, truncated: false } };
          case 'bifrost.query': {
            const recorded = reviewAnswer(request.sql, request.params ?? []) ?? executionAnswer(request.sql, request.params ?? []);
            if (recorded) return { ok: true, value: recorded };
            // Honour bound $1/$2 like the server, so a brushed range visibly narrows the plot.
            const observed = observeAnswer(request.sql);
            if (observed) return { ok: true, value: observed };
            const [from, to] = request.params ?? [];
            if (typeof from !== 'string' || typeof to !== 'string') return { ok: true, value: day };
            const rows = day.rows.filter((row) => Date.parse(`${row[0]}Z`) >= Date.parse(from) && Date.parse(`${row[0]}Z`) < Date.parse(to));
            return { ok: true, value: { ...day, rows, terminal: terminal(rows.length) } };
          }
          default:
            return { ok: false, problem: denied };
        }
      })
    ) as never
};

/** The Overview signals a fixture read belongs to, by the table it scans. */
type OverviewSignal = 'traces' | 'logs';

/**
 * The Observe Overview's reads over one 24-hour range: `checkout` sends nine
 * root spans in production, one failing, and `inventory` serves nine of its
 * own, two distinct traced Services; `ledger` sends logs. Each signal named in `refuse` answers its reads
 * with that problem instead, and `empty` answers every read with no rows.
 * `late` moves every trace record to that instant.
 */
export function overviewExecutor(refuse: Partial<Record<OverviewSignal, { code: string; title: string; status: number }>> = {}, empty = false, late?: string): Executor {
  const at = late ?? '2026-10-20T01:00:00.000000000+00:00';
  const n = (name: string) => col(name, 'Int64');
  const f = (name: string) => col(name, 'Float64');
  const rows = (...each: unknown[][]) => (empty ? [] : each);
  const answer = (sql: string): QueryResult => {
    if (sql.includes('bifrost.logs.records')) return result([n('error_logs'), n('records')], [empty ? [0, 0] : [1, 2]]);
    if (sql.includes('count(DISTINCT service_name)')) return result([n('services')], [[empty ? 0 : 2]]);
    if (sql.startsWith('SELECT DISTINCT service_name')) return result([col('service_name')], rows(['checkout'], ['inventory']));
    if (sql.startsWith('SELECT DISTINCT deployment_environment')) return result([col('deployment_environment')], rows(['production']));
    if (sql.includes('AS environment')) return result([col('at', NS), col('environment'), n('requests')], rows([at, 'production', 9]));
    if (sql.includes('AS p50,')) return result([col('at', NS), f('p50'), f('p95')], rows([at, 100, 110]));
    if (sql.includes('AS at,')) return result([col('at', NS), f('error_rate')], rows([at, 11.1]));
    if (sql.includes('AS p50_ms')) return result([n('requests'), n('errors'), f('error_rate'), f('p50_ms'), f('p95_ms')], [empty ? [0, 0, null, null, null] : [9, 1, 11.1, 100, 1200]]);
    if (sql.includes('status_message'))
      return result(
        [col('trace_id'), col('span_id'), col('name'), col('service_name'), col('deployment_environment'), col('start_time_unix_nano', NS), f('duration_ms'), col('status_message')],
        rows(['e'.repeat(30) + '08', 'a000000000000008', 'POST /checkout', 'checkout', 'production', at, 100, 'failed POST /checkout'])
      );
    if (sql.includes('GROUP BY service_name'))
      return result(
        [col('service_name'), col('service_version'), col('deployment_environment'), n('requests'), n('errors'), f('error_rate'), f('p95_ms')],
        rows(['checkout', 'v1.0.0', 'production', 9, 1, 11.1, 110], ['inventory', 'v3.2.0', 'production', 9, 0, 0, 20])
      );
    throw new Error(`overviewExecutor has no answer for ${sql}`);
  };
  return {
    run: (requests) =>
      Promise.resolve(
        requests.map((request) => {
          if (request.op !== 'bifrost.query') return { ok: false, problem: { code: 'WYRD_SPEC_400_VALIDATION', title: 'Unexpected read', status: 400 } };
          const problem = refuse[request.sql.includes('bifrost.logs.records') ? 'logs' : 'traces'];
          return problem ? { ok: false, problem } : { ok: true, value: answer(request.sql) };
        })
      ) as never
  };
}

/** Six days of accepted bytes in three series: the fifth day is partial and the sixth is not counted yet. */
export const STACKED = {
  slots: Array.from({ length: 6 }, (_, d) => Date.UTC(2026, 10, 20 + d)),
  series: [
    { key: 'traces', label: 'Traces', values: [4e9, 5e9, 3e9, 6e9, 2e9, null] },
    { key: 'logs', label: 'Logs', values: [1e9, 1e9, 2e9, 1e9, 1e9, null] },
    { key: 'custom_data', label: 'Custom data', values: [0, 3e9, 0, 0, 0, null] }
  ] satisfies StackedSeries[],
  partial: 4
};
