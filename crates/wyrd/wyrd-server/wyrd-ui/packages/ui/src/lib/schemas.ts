/**
 * The catalog components' input and action schemas, declared once.
 *
 * `scripts/catalog.ts` emits these as `catalog.json` with `z.toJSONSchema`;
 * view validation, the BFF load endpoint, and hosts parse with the same
 * values, so only these schemas define what a document or intent may carry.
 */
import { z } from 'zod';
import type { CardKind, CardRef, CardSummary } from 'wyrd-ai';

/**
 * The twelve registrable Card kinds of the architecture kind catalog, in its
 * order. The generated union still names Policy and Source, which the catalog
 * removed; every other generated kind must appear here.
 */
export const CARD_KINDS = [
  'Data',
  'Model',
  'Artifact',
  'Experiment',
  'Prompt',
  'Agent',
  'Mcp',
  'Service',
  'Audit',
  'Verifier',
  'Trigger',
  'Operator',
  'Repository'
] as const satisfies readonly CardKind[];
const everyKind: Exclude<CardKind, 'Policy' | 'Source'> extends (typeof CARD_KINDS)[number] ? true : never = true;
void everyKind;

/** Lifecycle statuses an inventory may filter by; a deleted Card is never listed. */
export const CARD_STATUSES = ['active', 'pending', 'deprecated', 'failed', 'expired'] as const satisfies readonly CardSummary['status'][];

/** An exact version such as 1.4.2, never a range or "latest". */
const exactVersion = z.string().regex(/^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$/, 'an exact version such as 1.4.2');

/** An exact Card reference: a full version pin, never a range or "latest". */
export const CardRefSchema = z
  .object({
    kind: z.enum(CARD_KINDS),
    name: z.string().min(1),
    version: exactVersion,
    uid: z.string().min(1).nullish()
  })
  .strict() satisfies z.ZodType<CardRef>;

/** An RFC 3339 instant with an explicit offset. */
const instant = z.iso.datetime({ offset: true });

/** An absolute time range; `from` precedes `to`. */
export const AbsoluteRangeSchema = z
  .object({ from: instant, to: instant })
  .strict()
  .refine((range) => Date.parse(range.from) < Date.parse(range.to), {
    message: 'from must precede to',
    path: ['to']
  });

/** A range relative to when the view loads, such as `{"last": "6h"}`. */
export const RelativeRangeSchema = z
  .object({ last: z.string().regex(/^[1-9]\d{0,4}[mhd]$/, 'up to five digits of minutes, hours, or days, such as 6h') })
  .strict();

/** A view or panel time range. */
export const RangeSchema = z.union([AbsoluteRangeSchema, RelativeRangeSchema]);

/** A result column named by a chart definition. */
const column = z.string().min(1);

/** Fields every chart type shares. */
const chartFields = {
  title: z.string().min(1).optional(),
  sql: z.string().min(1).max(65_536),
  unit: z.string().min(1).optional(),
  range: RangeSchema.optional()
};

/**
 * A chart definition: REQ-025 fields plus an optional range.
 *
 * The SQL runs unchanged. A range-aware chart reads `$1`/`$2` as the range's
 * RFC 3339 bounds and `$3` as the bucket interval, casting them in SQL.
 */
export const ChartInputSchema = z.discriminatedUnion('type', [
  z.object({ type: z.literal('timeseries'), ...chartFields, x: column, y: z.array(column).min(1), series: column.optional(), mark: z.enum(['line', 'bar']).optional() }).strict(),
  z.object({ type: z.literal('bar'), ...chartFields, x: column, y: z.array(column).min(1) }).strict(),
  z.object({ type: z.literal('stat'), ...chartFields, y: z.array(column).length(1).optional() }).strict(),
  z.object({ type: z.literal('table'), ...chartFields }).strict()
]);

/** A `cards.list` version-page continuation: the opaque `next_cursor` of the page before. */
const versionCursor = z.string().min(1).max(1000);

/** The input of `CardHeader`: one exact Card plus the host's tabs; `chooser` opens the version chooser on its page, absent `cursor` the first. */
export const CardHeaderInputSchema = z
  .object({
    cardRef: CardRefSchema,
    tabs: z
      .array(z.object({ id: z.string().min(1), label: z.string().min(1) }).strict())
      .max(12)
      .optional(),
    tab: z.string().min(1).optional(),
    chooser: z.object({ cursor: versionCursor.optional() }).strict().optional()
  })
  .strict();

/** Inventory filters; each maps onto the `cards.list` request field of the same meaning. */
const inventoryFilters = {
  /**
   * One word with no spaces, quotes or operators matches names containing it,
   * ignoring case; anything else is the metadata query itself (labels.team = "search").
   */
  query: z.string().max(4096).optional(),
  kind: z.enum(CARD_KINDS).optional(),
  status: z.enum(CARD_STATUSES).optional(),
  include_prerelease: z.boolean().optional()
};

/** A `cards.list` continuation: the opaque `next_cursor` of the page before. */
const inventoryCursor = z.string().min(1).max(1000);

/** The input of `CardInventory`: filters and the page; absent `cursor` is the first page. */
export const CardInventoryInputSchema = z.object({ ...inventoryFilters, cursor: inventoryCursor.optional() }).strict();

/** The input of an exact-Card detail component. */
export const CardDetailInputSchema = z.object({ cardRef: CardRefSchema }).strict();

/** The input of `CardFacts`: one exact Card; `yaml` shows the whole returned Card as YAML instead. */
export const CardFactsInputSchema = z.object({ cardRef: CardRefSchema, yaml: z.boolean().optional() }).strict();

/** One exact Prompt Card. */
const promptRef = CardRefSchema.extend({ kind: z.literal('Prompt') });

/** The input of a Prompt component. */
export const PromptInputSchema = z.object({ cardRef: promptRef }).strict();

/** The input of a Verifier component: one exact Verifier Card. */
export const VerifierInputSchema = z.object({ cardRef: CardRefSchema.extend({ kind: z.literal('Verifier') }) }).strict();

/** A `cards.related` continuation: the opaque `next_cursor` of the page before. */
const relatedCursor = z.string().min(1).max(1000);

/** The input of a related-Card panel: its exact Card and the page; absent `cursor` is the first page. */
const relatedPage = <T extends z.ZodRawShape>(schema: z.ZodObject<T>) => schema.extend({ cursor: relatedCursor.optional() }).strict();

/** The input of `RelationshipList`: its exact Card, the page and, when given, the only kinds of referencing Cards it lists. */
export const RelationshipListInputSchema = CardDetailInputSchema.extend({
  cursor: relatedCursor.optional(),
  kinds: z.array(z.enum(CARD_KINDS)).min(1).max(CARD_KINDS.length).optional()
}).strict();

/** Show the next page of a related-Card panel. */
const moreRelated = {
  description: "Show the next page of related Cards, continuing from this page's server cursor; Back returns to this one.",
  input: z.object({ cursor: relatedCursor }).strict(),
  completion: 'host-navigation'
} as const;

/** The Show choices of the Repositories index: every row, ready ones, registered ones that start nothing, and repositories with no Card. */
export const REPOSITORY_SHOWS = ['all', 'ready', 'inactive', 'undeclared'] as const;
const repositoryFilters = {
  query: z.string().max(200).optional(),
  show: z.enum(REPOSITORY_SHOWS).optional(),
  /** The opaque `next_cursor` of the page before this one; absent for the first page. */
  cursor: z.string().min(1).max(1000).optional()
};

/** The input of `RepositoryIndex`: the search text, the Show choice and the page. */
export const RepositoryIndexInputSchema = z.object(repositoryFilters).strict();

/** The input of `RepositoryPolicy`: one exact Repository Card, which declaration text to show and, when open, the version chooser's page. */
export const RepositoryPolicyInputSchema = z
  .object({
    cardRef: CardRefSchema.extend({ kind: z.literal('Repository') }),
    declaration: z.enum(['yaml', 'toml']).optional(),
    chooser: z.object({ cursor: versionCursor.optional() }).strict().optional()
  })
  .strict();

/** A pull request's provider identity: the provider web host and the stable base repository id. */
const pullRequestIdentity = { host: z.string().min(1).max(255), repository_id: z.string().min(1).max(64) };

/**
 * One pull request of one Repository Card, by the Card name a host routes by
 * and its number, and when known its provider identity and one exact review
 * set: what a link to its reviews names. A link without the identity is
 * resolved once through the Repository Card.
 */
export const PullRequestRefSchema = z
  .object({ repository: z.string().min(1).max(200), number: z.number().int().min(1), ...pullRequestIdentity, generation: z.string().min(1).max(64) })
  .partial({ host: true, repository_id: true, generation: true })
  .strict();

/** The input of `RepositoryDeclare`: the provider's stable id of one reachable repository. */
export const RepositoryDeclareInputSchema = z.object({ repositoryId: z.string().min(1).max(64) }).strict();

/** The input of `GithubIntegration`: the tenant has one connection, so nothing. */
export const GithubIntegrationInputSchema = z.object({}).strict();

/** One invocation attempt of a step: its fan-out item and repeat iteration, each null when the step has none, and the one-based attempt. */
export const ProducerSchema = z
  .object({ item_index: z.number().int().min(0).nullish(), iteration_index: z.number().int().min(0).nullish(), attempt: z.number().int().min(1) })
  .strict();

/** What an execution view shows beyond the execution itself; every field is shareable selection state. */
const executionSelection = {
  /** The selected graph node: `input:`, `step:` or `req:` plus its id, or `task:` plus the id of a reported waiting task whose kind is unknown without the definition; `outputs` for every retained output; `report` for the code review report the server selects; `none` for no selection. Absent, a judged execution selects its first failed requirement. */
  node: z.string().min(1).max(300).optional(),
  /** The selected invocation attempt of the selected step. */
  producer: ProducerSchema.optional(),
  /** The publication of that attempt to read, by its name. */
  output: z.string().min(1).max(300).optional(),
  /** Read the completed records (steps, checks, provenance) as well. */
  details: z.boolean().optional(),
  /** The report finding open in the report, or the one a step value opened from it returns to. */
  finding: z.string().min(1).max(512).optional()
};

/** The input of `VerificationExecution`: one exact execution, its selection, and the page cursors to continue from. */
export const ExecutionInputSchema = z
  .object({
    executionId: z.string().min(1).max(200),
    ...executionSelection,
    invocations: z.string().min(1).max(4096).optional(),
    publications: z.string().min(1).max(4096).optional(),
    /** Continue the open finding's other reviewers from this cursor. */
    feedback: z.string().min(1).max(2048).optional(),
    /** The selected session source's page: the index of its first member in the recorded source, a multiple of 50. */
    members: z.number().int().min(0).multipleOf(50).optional()
  })
  .strict();

/**
 * The input of `VersionDiff`: one exact Prompt, the page of its versions
 * (absent `cursor` is the first) and, once the reader chose one, the exact
 * counterpart to compare with, by its own UID when known. Absent, nothing
 * is compared.
 */
export const VersionDiffInputSchema = z
  .object({ cardRef: promptRef, cursor: versionCursor.optional(), otherVersion: exactVersion.optional(), otherUid: z.string().min(1).optional() })
  .strict()
  .refine((input) => input.otherUid === undefined || input.otherVersion !== undefined, { message: 'names the counterpart chosen by otherVersion', path: ['otherUid'] })
  .refine((input) => input.otherVersion !== input.cardRef.version, { message: 'must differ from cardRef.version', path: ['otherVersion'] });

/** Show one page of a Card family's versions. */
const moreVersions = {
  description: "Show this page of the Card family's versions, continuing from a server cursor; absent, the first page. Back returns to the page before.",
  input: z.object({ cursor: versionCursor.optional() }).strict(),
  completion: 'host-navigation'
} as const;

/** Open one exact Card version. */
const openCard = {
  description: 'Open this exact Card version.',
  input: z.object({ card_ref: CardRefSchema }).strict(),
  completion: 'host-navigation'
} as const;

/** Open the tenant's GitHub connection settings. */
const openConnection = { description: "Open the tenant's GitHub connection settings.", input: z.object({}).strict(), completion: 'host-navigation' } as const;

/** Show how to declare a reachable repository that has no Card. */
const declareRepository = {
  description: 'Show how to declare a Repository Card for this reachable GitHub repository.',
  input: z.object({ repository_id: z.string().min(1).max(64) }).strict(),
  completion: 'host-navigation'
} as const;

/** A bind value: JSON null, boolean, number, or string. */
const queryParam = z.union([z.null(), z.boolean(), z.number(), z.string()]);

/** Wyrd ownership columns every canonical signal table carries, with the subject identity stamped beside its Card UID. */
const OWNERSHIP = ['workload_card_uid', 'subject_card_uid', 'subject_kind', 'subject_name', 'subject_version', 'run_id'] as const;
/** Resource labels the signal tables promote; kept apart from Wyrd ownership. */
const RESOURCE = ['service_name', 'service_version', 'service_namespace', 'deployment_environment', 'scope_name'] as const;

/** Trace and span ids, filtered by their lowercase hex text. */
export const IDS = ['trace_id', 'span_id'] as const;

/** Span columns a filter may name. */
const SPAN_FILTERS = [
  'name', 'kind', 'status_code', ...RESOURCE, 'gen_ai_operation_name', 'gen_ai_provider_name', 'gen_ai_request_model',
  'gen_ai_conversation_id', 'http_request_method', 'http_route', 'http_response_status_code', 'url_path', 'exception_type',
  'is_exception', ...OWNERSHIP
] as const;

/**
 * One row per accepted Verifier execution of every origin, as retained: its
 * input record, the result its latest checkpoint selected (a direct
 * execution's only one), and its status. A queued execution's `status` is its
 * newest retained status row (`running`, `retrying`, `waiting`, `pending`,
 * `completed`, `cancelled`, `timed_out` or `errored`) and `pending` before
 * any; a status row lost with its process leaves the older one standing. A
 * direct execution is never queued: `completed` once its result is visible,
 * else `not recorded`.
 */
// A range read binds its range first, so `$1` there is the range start. An execution's states and result are
// recorded after its input, so the joins read from that start on, with an hour of slack for clocks, and never
// the tenant's whole history.
// ponytail: states and results stay unbounded above, since work accepted in the range may end any time later.
const SINCE = "$1::timestamptz - INTERVAL '1 hour'";
/**
 * The execution population over one source predicate: `events` selects the
 * status and checkpoint rows, `results` (empty or ending in AND) narrows the
 * selected result, and `inputs` (empty or a WHERE) the input records. Range,
 * identity and binding reads share this one status and result selection.
 * `repository` is the subject's Card name when the subject is a Repository
 * Card, so one family matches across its versions and never another kind
 * sharing the name.
 */
const executionSource = (events: string, results: string, inputs: string) =>
  '(SELECT i.execution_id, i.recorded_at, i.verifier_card_uid, i.binding_id, i.group_id, i.origin, i.run_id, ' +
  'i.subject_kind, i.subject_name, i.subject_version, i.subject_card_uid, i.workload_card_uid, ' +
  "CASE WHEN i.subject_kind = 'Repository' THEN i.subject_name END AS repository, i.service_name, i.service_version, i.deployment_environment, " +
  'r.result_id, r.verdict, r.started_at, r.ended_at, r.window_start, r.window_end, ' +
  "CASE WHEN i.origin = 'direct' THEN CASE WHEN r.result_id IS NOT NULL THEN 'completed' ELSE 'not recorded' END ELSE coalesce(s.status, 'pending') END AS status " +
  'FROM bifrost.verification.execution_inputs i ' +
  // Rows of one instant have no recorded order; the event id only makes the choice repeatable.
  `LEFT JOIN (
    SELECT execution_id,
      last_value(status ORDER BY occurred_at, event_id)
        FILTER (WHERE event = 'status') AS status,
      last_value(value -> 'terminal' ->> 'result_id' ORDER BY sequence, event_id)
        FILTER (WHERE event = 'checkpoint') AS result_id
    FROM bifrost.verification.execution_events
    WHERE ${events} AND event IN ('status', 'checkpoint')
    GROUP BY execution_id
  ) s ON s.execution_id = i.execution_id ` +
  `LEFT JOIN bifrost.verification.results r ON r.execution_id = i.execution_id AND ${results}(i.origin = 'direct' OR r.result_id = s.result_id)${inputs}) AS executions`;
export const EXECUTIONS = executionSource(`occurred_at >= ${SINCE}`, `r.ended_at >= ${SINCE} AND `, '');

/**
 * The same population for exactly the executions `ids` names, such as
 * `$1, $2`: one identity lookup with no time window, so an execution of any
 * age keeps its recorded status and selected result.
 */
export const executionsById = (ids: string): string => executionSource(`execution_id IN (${ids})`, '', ` WHERE i.execution_id IN (${ids})`);

/**
 * The same population for the executions whose selected result completed in
 * the range, `$1` inclusive to `$2` exclusive, whenever they were admitted:
 * each result's finish time bounds the scan, and the input, status and
 * checkpoint reads are limited to those executions. `inputs`, empty or
 * starting with AND, narrows the input records further. A row whose
 * `result_id` is null has no selected result in range; a queued execution's
 * unselected retry never counts as its outcome.
 */
export const executionsCompleted = (inputs = ''): string => {
  const ids = 'SELECT execution_id FROM bifrost.verification.results WHERE ended_at >= $1::timestamptz AND ended_at < $2::timestamptz';
  return executionSource(`execution_id IN (${ids})`, 'r.ended_at >= $1::timestamptz AND r.ended_at < $2::timestamptz AND ', ` WHERE i.execution_id IN (${ids})${inputs}`);
};

/** The same population for every execution of one binding, `binding` its placeholder: the whole retained history, never a guessed window. */
export const executionsOfBinding = (binding: string): string =>
  executionSource(`execution_id IN (SELECT execution_id FROM bifrost.verification.execution_inputs WHERE binding_id = ${binding})`, '', ` WHERE i.binding_id = ${binding}`);

/** Execution columns only the pull request review record holds: read through {@link withReviews}, and only by a read that names one. */
export const REVIEW_COLUMNS = ['pull_request', 'review_set', 'head', 'policy', 'pr_repository', 'pr_host', 'pr_repository_id', 'pr_number'] as const;

/**
 * `source` (an `executions` population) with each execution's frozen pull
 * request review record: its Repository policy name and number as one label,
 * the generation that admitted it, the head it reviewed, the policy version,
 * and the provider identity a link names. Another origin reads nulls.
 */
export const withReviews = (source: string): string =>
  '(SELECT executions.*, ' +
  "p.repository_policy_ref['name'] || '#' || CAST(p.pr_number AS VARCHAR) AS pull_request, p.generation AS review_set, p.head_sha AS head, " +
  "p.repository_policy_ref['name'] || '@' || p.repository_policy_ref['version'] AS policy, " +
  "p.repository_policy_ref['name'] AS pr_repository, p.host AS pr_host, p.repository_id AS pr_repository_id, p.pr_number " +
  `FROM ${source} LEFT JOIN bifrost.github.pull_request_reviews p ON p.execution_id = executions.execution_id AND p.verifier_card_uid = executions.verifier_card_uid) AS executions`;

/**
 * The Observe signals and their canonical tables, and Verify's `executions`:
 * one row per accepted Verifier execution, read from {@link EXECUTIONS}. `traces` lists root spans,
 * one row per trace; `spans` lists every span. `filters` are the scalar,
 * non-payload columns a WHERE clause or facet may name; `columns` are a
 * list's defaults and `more` the other columns it may show, such as metric
 * histogram, summary and exemplar structures. Every name is a current
 * canonical column.
 */
export const SIGNALS = {
  traces: {
    table: 'bifrost.traces.spans',
    time: 'start_time_unix_nano',
    columns: ['start_time_unix_nano', 'name', 'service_name', 'duration_nano', 'status_code'],
    filters: SPAN_FILTERS,
    more: []
  },
  spans: {
    table: 'bifrost.traces.spans',
    time: 'start_time_unix_nano',
    columns: ['start_time_unix_nano', 'name', 'service_name', 'duration_nano', 'status_code'],
    filters: SPAN_FILTERS,
    more: []
  },
  logs: {
    table: 'bifrost.logs.records',
    time: 'time_unix_nano',
    columns: ['time_unix_nano', 'severity_text', 'service_name', 'body_text', 'exception_type'],
    filters: ['severity_number', 'severity_text', 'event_name', ...RESOURCE, 'exception_type', 'is_exception', ...OWNERSHIP, ...IDS],
    more: []
  },
  metrics: {
    table: 'bifrost.metrics.points',
    time: 'time_unix_nano',
    columns: ['time_unix_nano', 'metric_name', 'metric_type', 'unit', 'int_value', 'double_value'],
    filters: ['metric_name', 'metric_type', 'unit', 'aggregation_temporality', 'is_monotonic', ...RESOURCE, ...OWNERSHIP],
    more: [
      'start_time_unix_nano', 'histogram_count', 'histogram_sum', 'histogram_min', 'histogram_max', 'bucket_counts', 'explicit_bounds',
      'exponential_scale', 'exponential_zero_count', 'exponential_zero_threshold', 'positive_buckets', 'negative_buckets',
      'summary_count', 'summary_sum', 'quantile_values', 'exemplars'
    ]
  },
  executions: {
    table: EXECUTIONS,
    time: 'recorded_at',
    columns: ['recorded_at', 'verifier_card_uid', 'subject_name', 'run_id', 'group_id', 'service_name', 'status', 'verdict'],
    filters: [
      'status', 'verdict', 'verifier_card_uid', 'service_name', 'subject_name', 'run_id', 'group_id', 'repository', 'origin', 'binding_id', 'subject_kind', 'subject_version',
      'subject_card_uid', 'workload_card_uid', 'service_version', 'deployment_environment', 'execution_id', 'result_id', 'pull_request', 'review_set'
    ],
    more: ['ended_at', 'pull_request', 'review_set', 'head', 'policy']
  }
} as const;

/** An Observe signal. */
export type Signal = keyof typeof SIGNALS;
const SignalSchema = z.enum(['traces', 'spans', 'logs', 'metrics', 'executions']);

/** Columns a list of `signal` may show: its defaults, every filter column, then its other columns. */
export function signalColumns(signal: Signal): readonly string[] {
  return [...new Set([...SIGNALS[signal].columns, ...SIGNALS[signal].filters, ...SIGNALS[signal].more])];
}

/**
 * Columns that order a list's rows sharing the sort value and event time:
 * each row's unique identity.
 */
export const TIES: Record<Signal, readonly string[]> = {
  traces: ['trace_id', 'span_id'],
  spans: ['trace_id', 'span_id'],
  logs: ['wyrd_row_id'],
  metrics: ['wyrd_row_id'],
  executions: ['execution_id']
};

/** Columns a list of `signal` sorts by on the server: its default and filter columns but its ids. Recorded metric points keep their newest-first order. */
export function sortColumns(signal: Signal): readonly string[] {
  if (signal === 'metrics') return [];
  return [...new Set<string>([...SIGNALS[signal].columns, ...SIGNALS[signal].filters])].filter((column) => !(IDS as readonly string[]).includes(column));
}

/** A list's server order: one sortable column and its direction; absent, event time newest first. */
export const ListSortSchema = z.object({ column: z.string().min(1), desc: z.boolean() }).strict();
export type ListSort = z.infer<typeof ListSortSchema>;

/** The list's applied order: the sort, else event time newest first. */
export function listSort(signal: Signal, sort?: ListSort): ListSort {
  return sort ?? { column: SIGNALS[signal].time, desc: true };
}

/** The columns a page cursor holds, in order: the sort column, event time, then the ties. */
export function cursorColumns(signal: Signal, sort?: ListSort): readonly string[] {
  const { column } = listSort(signal, sort);
  const time = SIGNALS[signal].time;
  return [...(column === time ? [] : [column]), time, ...TIES[signal]];
}

/** One page cursor: the cursor columns' values of the row a page starts after or ends before. */
const cursor = z.array(queryParam).min(1).max(8);

/**
 * One pull request by its provider identity and number, and, for a pinned
 * link, one exact review generation. `history` continues the review history
 * after one generation and `members` the selected review's members after
 * one member, each as that row's cursor values.
 */
export const ReviewSetsInputSchema = z
  .object({ ...pullRequestIdentity, number: z.number().int().min(1), generation: z.string().min(1).max(64).optional(), history: cursor.optional(), members: cursor.optional() })
  .strict();

/** One WHERE clause: a column equal to a bound value, or with `not`, distinct from it. A null value matches an unset column. */
export const FilterSchema = z.object({ column: z.string().min(1), value: queryParam, not: z.boolean().optional() }).strict();

/** Clauses ANDed into every read of one signal. */
const where = z.array(FilterSchema).max(32);

/*
 * The Verify search grammar: one SQL WHERE expression over the derived
 * execution population. No server table validates that population's rows,
 * so only this closed grammar over its fixed fields is accepted, and the SQL
 * emitted is assembled from fixed identifier and operator tables with every
 * literal a typed bind. No token text ever reaches SQL. It lives beside the
 * population it reads because the catalog generator loads this module alone.
 */
/** The fields an execution expression may name: the population's own columns, computed status and nullable verdict included. */
export const EXECUTION_FIELDS = [
  'execution_id', 'recorded_at', 'verifier_card_uid', 'binding_id', 'group_id', 'origin', 'run_id', 'subject_kind', 'subject_name',
  'subject_version', 'subject_card_uid', 'workload_card_uid', 'repository', 'service_name', 'service_version', 'deployment_environment',
  'result_id', 'verdict', 'started_at', 'ended_at', 'window_start', 'window_end', 'status'
] as const;

/** The fields holding instants: their literals are timestamps with a zone, bound as `timestamptz`. */
const TIME_FIELDS: readonly string[] = ['recorded_at', 'started_at', 'ended_at', 'window_start', 'window_end'];

/** The most UTF-8 bytes an expression may hold, counted before trimming. */
export const EXECUTION_WHERE_BYTES = 8192;

/** Comparison operators as written, and the SQL each emits. */
const COMPARE: Readonly<Record<string, string>> = { '=': '=', '!=': '<>', '<>': '<>', '<': '<', '<=': '<=', '>': '>', '>=': '>=' };

type Token =
  | { readonly kind: 'word'; readonly text: string }
  | { readonly kind: 'string'; readonly text: string }
  | { readonly kind: 'number' }
  | { readonly kind: 'symbol'; readonly text: string };

/** One parsed field test; `field` is an {@link EXECUTION_FIELDS} entry and `values` the literals in source order. */
type Test =
  | { readonly test: 'compare'; readonly field: string; readonly op: string; readonly values: readonly [string] }
  | { readonly test: 'null'; readonly field: string; readonly not: boolean; readonly values: readonly [] }
  | { readonly test: 'in'; readonly field: string; readonly not: boolean; readonly values: readonly string[] }
  | { readonly test: 'between'; readonly field: string; readonly not: boolean; readonly values: readonly [string, string] }
  | { readonly test: 'like'; readonly field: string; readonly not: boolean; readonly op: 'LIKE' | 'ILIKE'; readonly values: readonly [string] };

/** The expression in postfix order: tests and the connectives over them, so neither parsing nor emitting recurses. */
type Step = Test | 'AND' | 'OR' | 'NOT';

/** A parsed, typed execution expression; only {@link executionSql} turns it into SQL. */
export interface ExecutionWhere {
  readonly steps: readonly Step[];
}

/** Why an expression is refused, as a field message. */
export class ExecutionWhereError extends Error {}

function refuse(message: string): never {
  throw new ExecutionWhereError(message);
}

const WORD = /[A-Za-z_][A-Za-z0-9_]*/y;
const NUMBER = /[0-9]+(\.[0-9]+)?([eE][+-]?[0-9]+)?/y;
const SYMBOL = /<=|>=|<>|!=|[=<>(),]/y;

/** Split `text` into tokens once, refusing comments, delimiters, parameters, quoted or qualified names and anything unrecognised. */
function tokenize(text: string): Token[] {
  const tokens: Token[] = [];
  let at = 0;
  const match = (pattern: RegExp) => {
    pattern.lastIndex = at;
    return pattern.exec(text)?.[0];
  };
  while (at < text.length) {
    const char = text[at];
    if (/\s/.test(char)) {
      at += 1;
      continue;
    }
    if (text.startsWith('--', at) || text.startsWith('/*', at)) refuse('comments are not allowed');
    if (char === ';') refuse('one expression only: statement delimiters are not allowed');
    if (char === '$' || char === '?' || char === ':') refuse('supplied parameters are not allowed; write literal values');
    if (char === '"' || char === '`' || char === '[') refuse('quoted names are not allowed');
    if (char === '.') refuse('qualified names are not allowed');
    if (char === "'") {
      let value = '';
      let end = at + 1;
      for (;;) {
        const quote = text.indexOf("'", end);
        if (quote < 0) refuse('a quoted value is not closed');
        value += text.slice(end, quote);
        if (text[quote + 1] !== "'") {
          end = quote + 1;
          break;
        }
        value += "'";
        end = quote + 2;
      }
      tokens.push({ kind: 'string', text: value });
      at = end;
      continue;
    }
    const word = match(WORD);
    if (word) {
      if (text[at + word.length] === '.') refuse('qualified names are not allowed');
      tokens.push({ kind: 'word', text: word.toLowerCase() });
      at += word.length;
      continue;
    }
    const number = match(NUMBER);
    if (number) {
      tokens.push({ kind: 'number' });
      at += number.length;
      continue;
    }
    const symbol = match(SYMBOL);
    if (symbol) {
      tokens.push({ kind: 'symbol', text: symbol });
      at += symbol.length;
      continue;
    }
    refuse(`unsupported syntax at ${JSON.stringify(text.slice(at, at + 12))}`);
  }
  return tokens;
}

const KEYWORDS = new Set(['and', 'or', 'not', 'is', 'null', 'in', 'between', 'like', 'ilike', 'true', 'false']);
const ZONED = /^(\d{4})-(\d{2})-(\d{2})[T ](\d{2}):(\d{2})(?::(\d{2})(?:\.\d{1,9})?)?(?:Z|[+-](\d{2})(?::?(\d{2}))?)$/i;

/** Whether `value` is a timestamp with a zone that the server's `timestamptz` cast reads: a real calendar day, time and offset. */
function zoned(value: string): boolean {
  const parts = ZONED.exec(value);
  if (!parts) return false;
  const [year, month, day, hour, minute, second, offsetHour, offsetMinute] = parts.slice(1).map((part) => Number(part ?? 0));
  const leap = year % 4 === 0 && (year % 100 !== 0 || year % 400 === 0);
  const days = [31, leap ? 29 : 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31][month - 1];
  return year >= 1 && days !== undefined && day >= 1 && day <= days && hour <= 23 && minute <= 59 && second <= 59 && offsetHour <= 15 && offsetMinute <= 59;
}

/** A recursive-free reader of one expression's tokens. */
class Reader {
  at = 0;
  readonly tokens: readonly Token[];
  constructor(tokens: readonly Token[]) {
    this.tokens = tokens;
  }

  peek(offset = 0): Token | undefined {
    return this.tokens[this.at + offset];
  }

  /** Whether the next token is the keyword or symbol `text`; consumed when it is. */
  take(text: string): boolean {
    const next = this.peek();
    if (next && (next.kind === 'word' || next.kind === 'symbol') && next.text === text) {
      this.at += 1;
      return true;
    }
    return false;
  }

  expect(text: string, what: string): void {
    if (!this.take(text)) refuse(`expected ${what}`);
  }

  /** One literal for `field`: quoted text, or for a time field a quoted timestamp with a zone. */
  literal(field: string): string {
    const next = this.peek();
    if (next?.kind === 'word' && next.text === 'select') refuse('subqueries are not allowed');
    if (next?.kind === 'word' && next.text === 'null') refuse(`compare ${field} with NULL using IS NULL or IS NOT NULL`);
    if (next?.kind !== 'string') refuse(`${field} compares with a quoted ${TIME_FIELDS.includes(field) ? 'timestamp' : 'text value'}`);
    this.at += 1;
    const value = (next as { text: string }).text;
    if (TIME_FIELDS.includes(field) && !zoned(value)) refuse(`${field} compares with a timestamp with a zone, such as '2026-12-01T00:00:00Z'`);
    return value;
  }

  /** One field test, the field name already next. */
  test(): Test {
    const name = this.peek() as Extract<Token, { kind: 'word' }>;
    this.at += 1;
    if (this.peek()?.kind === 'symbol' && (this.peek() as { text: string }).text === '(') refuse(`functions are not allowed: ${name.text}`);
    const field = EXECUTION_FIELDS.find((each) => each === name.text);
    if (!field) refuse(KEYWORDS.has(name.text) || name.text === 'select' ? `unexpected ${name.text.toUpperCase()}` : `${name.text} is not an execution field`);
    const fieldName = field as string;
    const op = this.peek();
    if (op?.kind === 'symbol' && COMPARE[op.text]) {
      this.at += 1;
      return { test: 'compare', field: fieldName, op: COMPARE[op.text], values: [this.literal(fieldName)] };
    }
    if (this.take('is')) {
      const not = this.take('not');
      this.expect('null', 'NULL after IS');
      return { test: 'null', field: fieldName, not, values: [] };
    }
    const not = this.take('not');
    if (this.take('in')) {
      this.expect('(', '( after IN');
      const values = [this.literal(fieldName)];
      while (this.take(',')) values.push(this.literal(fieldName));
      this.expect(')', ') closing IN');
      return { test: 'in', field: fieldName, not, values };
    }
    if (this.take('between')) {
      const low = this.literal(fieldName);
      this.expect('and', 'AND in BETWEEN');
      return { test: 'between', field: fieldName, not, values: [low, this.literal(fieldName)] };
    }
    const like = this.take('like') ? 'LIKE' : this.take('ilike') ? 'ILIKE' : undefined;
    if (like) {
      if (TIME_FIELDS.includes(fieldName)) refuse(`${like} patterns match text, and ${fieldName} is a timestamp`);
      return { test: 'like', field: fieldName, not, op: like, values: [this.literal(fieldName)] };
    }
    return refuse(`expected a comparison after ${fieldName}`);
  }
}

/** Connective precedence: NOT binds tightest, then AND, then OR. */
const PRECEDENCE = { NOT: 3, AND: 2, OR: 1 } as const;

/**
 * Parse one execution expression: blank (after trimming) is none, anything
 * longer than {@link EXECUTION_WHERE_BYTES} UTF-8 bytes before trimming is
 * refused, and every token must be consumed. Nested expressions are read with
 * an explicit operator stack, so depth costs no call stack.
 *
 * # Errors
 * Throws {@link ExecutionWhereError} naming why the expression is refused.
 */
export function parseExecutionWhere(text: string): ExecutionWhere | undefined {
  if (new TextEncoder().encode(text).length > EXECUTION_WHERE_BYTES) refuse(`at most ${EXECUTION_WHERE_BYTES} UTF-8 bytes`);
  if (!text.trim()) return undefined;
  const reader = new Reader(tokenize(text));
  const steps: Step[] = [];
  const stack: ('AND' | 'OR' | 'NOT' | '(')[] = [];
  let operand = true;
  while (reader.peek()) {
    const next = reader.peek()!;
    if (operand) {
      if (reader.take('not')) stack.push('NOT');
      else if (reader.take('(')) stack.push('(');
      else if (next.kind === 'word' && next.text === 'select') refuse('subqueries are not allowed');
      else if (next.kind === 'word') {
        steps.push(reader.test());
        operand = false;
      } else refuse('expected a field test');
      continue;
    }
    const connective = reader.take('and') ? 'AND' : reader.take('or') ? 'OR' : undefined;
    if (connective) {
      while (stack.length && stack.at(-1) !== '(' && PRECEDENCE[stack.at(-1) as 'AND'] >= PRECEDENCE[connective]) steps.push(stack.pop() as Step);
      stack.push(connective);
      operand = true;
    } else if (reader.take(')')) {
      while (stack.length && stack.at(-1) !== '(') steps.push(stack.pop() as Step);
      if (!stack.pop()) refuse('unbalanced )');
    } else refuse('unexpected text after a complete test');
  }
  if (operand) refuse('the expression ends before its last test');
  while (stack.length) {
    const top = stack.pop()!;
    if (top === '(') refuse('unbalanced (');
    steps.push(top);
  }
  return { steps };
}

/** The refusal message of `text`, or `undefined` when it parses. */
export function executionWhereProblem(text: string | undefined): string | undefined {
  try {
    if (text !== undefined) parseExecutionWhere(text);
    return undefined;
  } catch (error) {
    if (error instanceof ExecutionWhereError) return error.message;
    throw error;
  }
}

/**
 * The SQL of a parsed expression, every literal bound through `bind` in
 * source order and a time field's cast to `timestamptz`. Identifiers and
 * operators come from fixed tables. Built from postfix steps with an
 * explicit stack.
 */
export function executionSql(where: ExecutionWhere, bind: (value: string) => string): string {
  const stack: string[] = [];
  for (const step of where.steps) {
    if (step === 'NOT') stack.push(`NOT (${stack.pop()})`);
    else if (step === 'AND' || step === 'OR') {
      const right = stack.pop();
      stack.push(`(${stack.pop()} ${step} ${right})`);
    } else {
      const value = (literal: string) => (TIME_FIELDS.includes(step.field) ? `${bind(literal)}::timestamptz` : bind(literal));
      const not = 'not' in step && step.not ? 'NOT ' : '';
      if (step.test === 'compare') stack.push(`${step.field} ${step.op} ${value(step.values[0])}`);
      else if (step.test === 'null') stack.push(`${step.field} IS ${not}NULL`);
      else if (step.test === 'in') stack.push(`${step.field} ${not}IN (${step.values.map(value).join(', ')})`);
      else if (step.test === 'between') stack.push(`${step.field} ${not}BETWEEN ${value(step.values[0])} AND ${value(step.values[1])}`);
      else stack.push(`${step.field} ${not}${step.op} ${value(step.values[0])}`);
    }
  }
  return stack[0];
}

/**
 * One SQL predicate over the signal table's own columns, ANDed with `where`.
 * The server validates and normalizes it before any read that uses it; blank
 * means no extra predicate.
 */
const whereSql = z.string().max(8192);

/**
 * Check a predicate over `executions` against the execution grammar: its rows
 * are derived, so no server table validates one. Other signals' predicates
 * stay the server's to validate.
 */
function executionPredicate(input: { readonly signal: Signal; readonly where_sql?: string }, context: z.RefinementCtx) {
  const problem = input.signal === 'executions' ? executionWhereProblem(input.where_sql) : undefined;
  if (problem) context.addIssue({ code: 'custom', path: ['where_sql'], message: problem });
}

/** Refuse a column the signal does not offer, naming the field. */
function knownColumns(signal: Signal, names: readonly string[], allowed: readonly string[], path: PropertyKey[], context: z.RefinementCtx) {
  names.forEach((name, index) => {
    if (!allowed.includes(name)) context.addIssue({ code: 'custom', path: [...path, index], message: `${name} is not a ${signal} column` });
  });
}

/** Lowercase hex trace and span identities, as the signal tables' binary ids read. */
const traceId = z.string().regex(/^[0-9a-f]{32}$/, '32 lowercase hex digits');
const spanId = z.string().regex(/^[0-9a-f]{16}$/, '16 lowercase hex digits');

/** The input of `FacetRail`: value counts of `facets` under the list's own WHERE and range. */
export const FacetRailInputSchema = z
  .object({
    signal: SignalSchema,
    where: where.optional(),
    where_sql: whereSql.optional(),
    facets: z.array(z.string().min(1)).min(1).max(12),
    range: RangeSchema.optional()
  })
  .strict()
  .superRefine((input, context) => {
    executionPredicate(input, context);
    knownColumns(input.signal, input.facets, SIGNALS[input.signal].filters, ['facets'], context);
    knownColumns(input.signal, (input.where ?? []).map((each) => each.column), SIGNALS[input.signal].filters, ['where'], context);
  });

/** List fields shared by both `RecordTable` sources. */
const listFields = {
  range: RangeSchema.optional(),
  groupBy: z.string().min(1).optional(),
  live: z.boolean().optional(),
  limit: z.number().int().min(1).max(500).optional()
};

/**
 * The input of `RecordTable`: one signal under WHERE and range, or authored
 * read-only SQL run unchanged with `$1`/`$2` bound to the range.
 */
export const RecordTableInputSchema = z.union([
  z
    .object({
      signal: SignalSchema,
      where: where.optional(),
      where_sql: whereSql.optional(),
      columns: z.array(z.string().min(1)).min(1).max(24).optional(),
      sort: ListSortSchema.optional(),
      after: cursor.optional(),
      before: cursor.optional(),
      ...listFields
    })
    .strict()
    .superRefine((input, context) => {
      executionPredicate(input, context);
      const columns = signalColumns(input.signal);
      if (input.sort) knownColumns(input.signal, [input.sort.column], sortColumns(input.signal), ['sort', 'column'], context);
      if (input.after && input.before) context.addIssue({ code: 'custom', path: ['before'], message: 'a page reads after or before one row, not both' });
      const page = input.after ? 'after' : 'before';
      const keys = input.after ?? input.before;
      if (keys && keys.length !== cursorColumns(input.signal, input.sort).length)
        context.addIssue({ code: 'custom', path: [page], message: `a cursor holds ${cursorColumns(input.signal, input.sort).join(', ')}` });
      knownColumns(input.signal, input.columns ?? [], columns, ['columns'], context);
      knownColumns(input.signal, (input.where ?? []).map((each) => each.column), SIGNALS[input.signal].filters, ['where'], context);
      if (input.groupBy !== undefined) knownColumns(input.signal, [input.groupBy], input.columns ?? SIGNALS[input.signal].columns, ['groupBy'], context);
    }),
  z.object({ sql: z.string().min(1).max(65_536), ...listFields }).strict()
]);

/** The input of `TraceWaterfall`: one exact trace; `spanId` marks the selected span. Range is navigation context only. */
export const TraceWaterfallInputSchema = z.object({ traceId, spanId: spanId.optional(), range: RangeSchema.optional() }).strict();

/** One log record's exact identity: its event instant and server-stamped row id (hex). */
export const LogKeySchema = z.object({ time_unix_nano: z.string().min(1), wyrd_row_id: z.string().min(1) }).strict();

/** The input of `RecordDetail`: one exact span, or one log record. */
export const RecordDetailInputSchema = z.union([z.object({ traceId, spanId }).strict(), z.object({ log: LogKeySchema }).strict()]);

/**
 * Built-in stats over the canonical tables. Span and log stats honour `where`;
 * `invocations` counts `invoke_agent` operations; `logs` counts log records and
 * `log_errors` those of severity ERROR or above; `tokens` (token-unit usage),
 * `calls` and `cost` read `bifrost.gateway.calls`.
 */
export const STATS = ['traces', 'spans', 'errors', 'duration_p95', 'invocations', 'logs', 'log_errors', 'tokens', 'calls', 'cost'] as const;

/** Whether a strip reads log records: its `where` then names log columns. */
export const logStats = (stats: readonly string[]) => stats.some((stat) => stat === 'logs' || stat === 'log_errors');

/** The input of `StatStrip`: up to five stats under one range and an optional Wyrd ownership scope. */
export const StatStripInputSchema = z
  .object({
    stats: z.array(z.enum(STATS)).min(1).max(5),
    scope: z.object({ column: z.enum(['workload_card_uid', 'subject_card_uid']), uid: z.string().min(1) }).strict().optional(),
    where: where.optional(),
    where_sql: whereSql.optional(),
    range: RangeSchema.optional()
  })
  .strict()
  .superRefine((input, context) => {
    const logs = logStats(input.stats);
    knownColumns(logs ? 'logs' : 'spans', (input.where ?? []).map((each) => each.column), SIGNALS[logs ? 'logs' : 'spans'].filters, ['where'], context);
    const filtered = !!input.where?.length || !!input.where_sql?.trim();
    if (logs && filtered && input.stats.some((stat) => !logStats([stat])))
      context.addIssue({ code: 'custom', path: ['stats'], message: 'one strip filters either log records or spans, not both' });
    const gateway = input.stats.some((stat) => stat === 'tokens' || stat === 'calls' || stat === 'cost');
    if (input.where?.length && gateway)
      context.addIssue({ code: 'custom', path: ['where'], message: 'span filters do not apply to gateway tokens, calls or cost' });
    if (input.where_sql?.trim() && gateway)
      context.addIssue({ code: 'custom', path: ['where_sql'], message: 'span predicates do not apply to gateway tokens, calls or cost' });
  });

/** A filter a facet or detail field asks the host to apply. */
const filterIntent = z.object({ signal: SignalSchema, column: z.string().min(1), value: queryParam, not: z.boolean().optional() }).strict();
/** One exact span, as a navigation target. */
const spanRef = z.object({ trace_id: traceId, span_id: spanId.optional() }).strict();

/** Exact executed SQL and its typed binds, as a navigation target. */
const executedQuery = z.object({ sql: z.string().min(1), params: z.array(queryParam) }).strict();

/** How an action's completion becomes observable. */
type Completion = 'host-navigation' | 'view-range' | 'host-action';

/** One action a component emits, with its input schema and completion. */
interface ActionSpec {
  readonly description: string;
  readonly input: z.ZodType;
  readonly completion: Completion;
}

/** One catalog component's declaration. */
interface ComponentSpec {
  readonly description: string;
  readonly input: z.ZodType;
  readonly states: readonly string[];
  readonly emits: Readonly<Record<string, ActionSpec>>;
}

/** Every catalog component, by name. Primitives and shell components are not here. */
export const components = {
  Chart: {
    description:
      'One chart over read-only SQL: timeseries, bar, stat, or table, with title, source caption, ' +
      'Open in Query, and in-chart errors. $1/$2 bind the range as RFC 3339 strings and $3 the bucket.',
    input: ChartInputSchema,
    states: ['populated', 'empty', 'denied', 'error', 'loading'],
    emits: {
      'chart.range': {
        description: 'A time-series brush selected this absolute range for the whole view.',
        input: AbsoluteRangeSchema,
        completion: 'view-range'
      },
      'chart.open_in_query': {
        description: 'Open the exact executed SQL and its typed binds in Query.',
        input: executedQuery,
        completion: 'host-navigation'
      }
    }
  },
  CardHeader: {
    description:
      'An exact Card version: name, kind, lifecycle status, uid copy, tabs, the primary action and, once opened, a chooser of one page of its family\'s versions, highest SemVer precedence first.',
    input: CardHeaderInputSchema,
    states: ['populated', 'denied', 'error', 'loading'],
    emits: {
      'card.version': {
        description: 'Show another exact version of this Card.',
        input: z.object({ card_ref: CardRefSchema }).strict(),
        completion: 'host-navigation'
      },
      'card.versions': moreVersions,
      'card.tab': {
        description: 'Show one of the host-supplied tabs.',
        input: z.object({ tab: z.string().min(1) }).strict(),
        completion: 'host-navigation'
      },
      'card.open_in_observe': {
        description: "Open this Card's telemetry in Observe.",
        input: z.object({ card_ref: CardRefSchema }).strict(),
        completion: 'host-navigation'
      }
    }
  },
  CardInventory: {
    description:
      'Every registered Card version cards.list returns, in registration order: kind, name, version, status, uid and update time, ' +
      'filtered by kind, lifecycle status, prerelease and a name or metadata query (labels., annotations.), paged by server cursor.',
    input: CardInventoryInputSchema,
    states: ['populated', 'empty', 'denied', 'error', 'loading'],
    emits: {
      'cards.filter': {
        description: 'Read the inventory again under these filters, from its first page.',
        input: z.object(inventoryFilters).strict(),
        completion: 'host-navigation'
      },
      'cards.more': {
        description: "Show the next page, continuing from this page's server cursor; Back returns to this one.",
        input: z.object({ cursor: inventoryCursor }).strict(),
        completion: 'host-navigation'
      },
      'card.open': openCard
    }
  },
  CardFacts: {
    description: "An exact Card's server-managed facts (uid, status, hashes, labels, annotations, origin), or the whole returned Card as YAML.",
    input: CardFactsInputSchema,
    states: ['populated', 'denied', 'error', 'loading'],
    emits: {}
  },
  RelationshipList: {
    description:
      "An exact Card's server-derived relationships: each exact outbound Card reference, then one page of the readable Cards referencing it, of the given kinds when named, paged by server cursor.",
    input: RelationshipListInputSchema,
    states: ['populated', 'empty', 'denied', 'error', 'loading'],
    emits: { 'card.open': openCard, 'related.more': moreRelated }
  },
  ArtifactTable: {
    description: 'The files registration recorded for one exact Card version: relative path, size, SHA-256 digest and content type.',
    input: CardDetailInputSchema,
    states: ['populated', 'empty', 'denied', 'error', 'loading'],
    emits: {}
  },
  PromptMessages: {
    description:
      "An exact Prompt as authored: provider, model and response format, then the portable system text and messages, or the native format's body unchanged.",
    input: PromptInputSchema,
    states: ['populated', 'denied', 'error', 'loading'],
    emits: {}
  },
  PromptVariables: {
    description: "The text and media variables the server's Prompt compiler derived from an exact Prompt (status.prompt).",
    input: PromptInputSchema,
    states: ['populated', 'empty', 'denied', 'error', 'loading'],
    emits: {}
  },
  UsedBy: {
    description:
      'One page of the exact readable Agents whose spec references an exact Prompt, from its server-derived inbound relationships, paged by server cursor.',
    input: relatedPage(PromptInputSchema),
    states: ['populated', 'empty', 'denied', 'error', 'loading'],
    emits: { 'card.open': openCard, 'related.more': moreRelated }
  },
  VersionDiff: {
    description:
      "One page of a Prompt family's versions, highest SemVer precedence first, and, once the reader chooses one, the authored differences from that exact version: provider, model, system text, messages, settings, response format and derived variables.",
    input: VersionDiffInputSchema,
    states: ['populated', 'denied', 'error', 'loading'],
    emits: {
      'prompt.compare': {
        description: 'Compare the Prompt with this other exact registered version, by its UID when given.',
        input: z.object({ other_version: exactVersion, other_uid: z.string().min(1).optional() }).strict(),
        completion: 'host-navigation'
      },
      'card.versions': moreVersions
    }
  },
  VerifierDefinition: {
    description:
      'An exact Verifier as declared: its description, the read-only graph of its inputs, steps, attached and whole-Verifier requirements with their declared dependencies, and the authored declaration of the selected node. No execution state.',
    input: VerifierInputSchema,
    states: ['populated', 'denied', 'error', 'loading'],
    emits: {}
  },
  RunsOn: {
    description:
      "One page of the readable Services and Agents referencing an exact Verifier version, from its server-derived inbound relationships, with each binding that pins it, its subject and when it runs, paged by server cursor.",
    input: relatedPage(VerifierInputSchema),
    states: ['populated', 'empty', 'denied', 'error', 'loading'],
    emits: { 'card.open': openCard, 'related.more': moreRelated }
  },
  RepositoryIndex: {
    description:
      "Repository Cards joined to the GitHub repositories the tenant's connection reaches, by provider repository id: registration, GitHub access and automatic verification as separate facts, with search and a Show choice.",
    input: RepositoryIndexInputSchema,
    states: ['populated', 'denied', 'error', 'loading'],
    emits: {
      'repository.filter': { description: 'Replace the search text and Show choice, or open the next page of the same filter.', input: z.object(repositoryFilters).strict(), completion: 'host-navigation' },
      'card.open': openCard,
      'repository.declare': declareRepository,
      'connection.open': openConnection
    }
  },
  RepositoryPolicy: {
    description:
      "One exact Repository Card version: whether it is the selected policy, GitHub access and automatic verification from its server-derived status, its exact Verifier bindings, its read-only declaration as Card YAML or a wyrd.toml projection and, once opened, a chooser of one page of its versions, highest SemVer precedence first.",
    input: RepositoryPolicyInputSchema,
    states: ['populated', 'denied', 'error', 'loading'],
    emits: {
      'card.version': { description: 'View another exact version of this Repository; selection does not change.', input: z.object({ card_ref: CardRefSchema }).strict(), completion: 'host-navigation' },
      'card.versions': moreVersions,
      'card.open': openCard,
      'repository.declaration': { description: 'Show the declaration as Card YAML or as a wyrd.toml projection.', input: z.object({ declaration: z.enum(['yaml', 'toml']) }).strict(), completion: 'host-navigation' },
      'connection.open': openConnection
    }
  },
  ReviewSets: {
    description:
      "One pull request by its provider identity: its retained review generations newest first, 50 per page, the latest or one pinned generation selected, and that generation's frozen members 50 per page, each with its own recorded admission, execution status, verdict and failed requirements. A generation has no combined verdict.",
    input: ReviewSetsInputSchema,
    states: ['populated', 'empty', 'denied', 'error', 'loading'],
    emits: {
      'review_set.open': {
        description:
          'Show one exact review generation of this pull request, or with no generation follow the latest; `history` continues the review history and `members` the generation\'s members after the given row.',
        input: z.object({ generation: z.string().min(1).max(64).optional(), history: cursor.optional(), members: cursor.optional() }).strict(),
        completion: 'host-navigation'
      },
      'record.open': { description: 'Open one exact member execution.', input: z.object({ execution_id: z.string().min(1).max(200) }).strict(), completion: 'host-navigation' },
      'report.open': { description: "Open one settled member execution with its code review report selected; the report is read there, not here.", input: z.object({ execution_id: z.string().min(1).max(200) }).strict(), completion: 'host-navigation' },
      'card.open': openCard
    }
  },
  RepositoryDeclare: {
    description: 'One reachable GitHub repository with no Repository Card: its three separate facts and the wyrd.toml and command that declare it.',
    input: RepositoryDeclareInputSchema,
    states: ['populated', 'denied', 'error', 'loading'],
    emits: {}
  },
  GithubIntegration: {
    description:
      "The tenant's one GitHub App connection: state, installation, App and host, the repositories it reaches beside their Repository Cards, connect, manage access on GitHub, and a confirmed disconnect.",
    input: GithubIntegrationInputSchema,
    states: ['populated', 'denied', 'error', 'loading'],
    emits: {
      'github.connect': { description: 'Start connecting this tenant to GitHub; the host continues on GitHub.', input: z.object({}).strict(), completion: 'host-action' },
      'github.disconnect': { description: 'Disconnect this tenant from GitHub, after the reader confirmed.', input: z.object({}).strict(), completion: 'host-action' },
      'card.open': openCard,
      'repository.declare': declareRepository
    }
  },
  VerificationExecution: {
    description:
      "One exact verification execution: its lifecycle status and verdict, the graph of the Verifier it ran coloured by recorded state, " +
      'and an inspector for the selected step, requirement, input, session member or retained output. Every part is read and refused on its own.',
    input: ExecutionInputSchema,
    states: ['populated', 'denied', 'error', 'loading'],
    emits: {
      'execution.select': {
        description: 'Show this node, invocation attempt, output and details; absent fields clear that part of the selection.',
        input: z.object(executionSelection).strict(),
        completion: 'host-navigation'
      },
      'execution.page': {
        description: "Read another page: the next one after the server's opaque cursor, or the selected session source's members from one recorded index.",
        input: z.union([
          z.object({ invocations: z.string().min(1) }).strict(),
          z.object({ publications: z.string().min(1) }).strict(),
          z.object({ feedback: z.string().min(1) }).strict(),
          z.object({ members: z.number().int().min(0).multipleOf(50) }).strict()
        ]),
        completion: 'host-navigation'
      },
      'execution.open': {
        description: 'Open another exact execution, such as a session member.',
        input: z.object({ execution_id: z.string().min(1) }).strict(),
        completion: 'host-navigation'
      },
      'execution.cancel': {
        description: 'Cancel this execution through the existing cancel operation; the host reports the outcome and reads the status again.',
        input: z.object({ execution_id: z.string().min(1) }).strict(),
        completion: 'host-action'
      },
      'approval.decide': {
        description:
          'Approve or reject one exact pending approval occurrence of this execution through the existing decision operation; the host reports the receipt or refusal and reads the status again.',
        input: z.object({ execution_id: z.string().min(1), approval_id: z.string().min(1), decision: z.enum(['approved', 'rejected']), reason: z.string().min(1).max(4096).optional() }).strict(),
        completion: 'host-action'
      },
      'finding.feedback': {
        description:
          "Save the reader's own assessment of one finding of the selected report through the existing feedback operation; the host reports the saved revision or refusal and reads the feedback again. It never changes the report, verdict or GitHub delivery.",
        input: z
          .object({
            execution_id: z.string().min(1),
            target: z.object({ step: z.string().min(1), item: z.number().int().nonnegative().optional(), finding: z.string().min(1).max(512) }).strict(),
            assessment: z.enum(['correct', 'incorrect', 'not_actionable']),
            note: z.string().max(2000).optional(),
            expected_revision: z.number().int().positive().optional()
          })
          .strict(),
        completion: 'host-action'
      },
      'publication.download': {
        description: 'Download one retained file of a publication through the host.',
        input: z.object({ step_id: z.string().min(1), name: z.string().min(1), producer: ProducerSchema, path: z.string().min(1).optional() }).strict(),
        completion: 'host-navigation'
      },
      'record.open': { description: 'Open the exact trace an input names, read with the viewer\'s current permissions.', input: spanRef, completion: 'host-navigation' },
      'pull_request.open': { description: 'Open the reviews of the pull request this execution was admitted for, pinned to its own review generation when it was recorded.', input: PullRequestRefSchema, completion: 'host-navigation' },
      'card.open': openCard
    }
  },
  StatStrip: {
    description:
      'One to five recorded numbers with a sparkline each, from built-in reads of bifrost.traces.spans, ' +
      'bifrost.logs.records and bifrost.gateway.calls, optionally scoped to one workload_card_uid or subject_card_uid.',
    input: StatStripInputSchema,
    states: ['populated', 'empty', 'denied', 'error', 'loading'],
    emits: {}
  },
  FacetRail: {
    description: "Value counts of a signal's columns under the list's own WHERE and range; a value asks the host to filter by it.",
    input: FacetRailInputSchema,
    states: ['populated', 'empty', 'denied', 'error', 'loading'],
    emits: {
      'facet.filter': {
        description: 'Add this column and value to the WHERE clause; a null value means unset.',
        input: filterIntent,
        completion: 'host-navigation'
      }
    }
  },
  RecordTable: {
    description:
      'Typed rows of one signal (traces as root spans with span and error counts, spans, logs, metric points, or Verifier executions with their retained status and recorded verdict) ' +
      'or of authored SQL, newest first or sorted by a column, paged by keyset cursor, with optional grouping and live mode that pauses while inspected.',
    input: RecordTableInputSchema,
    states: ['populated', 'empty', 'denied', 'error', 'loading', 'live'],
    emits: {
      'record.open': {
        description: 'Open one trace or span, one log record by its exact identity, or one exact Verifier execution.',
        input: z.union([spanRef, z.object({ log: LogKeySchema }).strict(), z.object({ execution_id: z.string().min(1).max(200) }).strict()]),
        completion: 'host-navigation'
      },
      'pull_request.open': {
        description: "Open the review sets of the pull request an execution row names, pinned to that row's review set when the list read it.",
        input: PullRequestRefSchema,
        completion: 'host-navigation'
      },
      'record.open_in_query': {
        description: "Open the list's exact executed SQL and its typed binds in Query.",
        input: executedQuery,
        completion: 'host-navigation'
      },
      'record.sort': {
        description: 'Read the list again ordered by this column, from its first page.',
        input: ListSortSchema,
        completion: 'host-navigation'
      },
      'record.page': {
        description: 'Read the page after the last row shown, or before the first, in the same order.',
        input: z.union([z.object({ after: cursor }).strict(), z.object({ before: cursor }).strict()]),
        completion: 'host-navigation'
      }
    }
  },
  TraceWaterfall: {
    description: 'Every retained span of one exact trace as a timed tree, collapsed below two levels; a span asks the host to select it.',
    input: TraceWaterfallInputSchema,
    states: ['populated', 'empty', 'denied', 'error', 'loading'],
    emits: {
      'trace.select': { description: 'Select this span of the trace.', input: spanRef.required(), completion: 'host-navigation' }
    }
  },
  RecordDetail: {
    description: 'One exact span or log record: messages, attributes, events, exception and the raw row.',
    input: RecordDetailInputSchema,
    states: ['populated', 'empty', 'denied', 'error', 'loading'],
    emits: {
      'record.filter': { description: 'Filter the list by this field, or with not, exclude it.', input: filterIntent, completion: 'host-navigation' },
      'record.logs': { description: 'Show the log records of this span.', input: spanRef.required(), completion: 'host-navigation' },
      'record.open': { description: "Open this log record's trace and span.", input: spanRef, completion: 'host-navigation' }
    }
  }
} as const satisfies Record<string, ComponentSpec>;

/** The name of a catalog component. */
export type ComponentName = keyof typeof components;

/** A validated chart definition. */
export type ChartInput = z.infer<typeof ChartInputSchema>;
/** A validated `CardHeader` input. */
export type CardHeaderInput = z.infer<typeof CardHeaderInputSchema>;
/** A validated `CardInventory` input. */
export type CardInventoryInput = z.infer<typeof CardInventoryInputSchema>;
/** A validated exact-Card detail input. */
export type CardDetailInput = z.infer<typeof CardDetailInputSchema>;
export type RelationshipListInput = z.infer<typeof RelationshipListInputSchema>;
/** A validated `CardFacts` input. */
export type CardFactsInput = z.infer<typeof CardFactsInputSchema>;
/** A validated `RepositoryIndex` input. */
export type RepositoryIndexInput = z.infer<typeof RepositoryIndexInputSchema>;
/** A validated `RepositoryPolicy` input. */
export type RepositoryPolicyInput = z.infer<typeof RepositoryPolicyInputSchema>;
/** A validated `RepositoryDeclare` input. */
export type RepositoryDeclareInput = z.infer<typeof RepositoryDeclareInputSchema>;
/** A link to one pull request's reviews. */
export type PullRequestRef = z.infer<typeof PullRequestRefSchema>;
/** One pull request whose review generations are read. */
export type ReviewSetsInput = z.infer<typeof ReviewSetsInputSchema>;
/** A validated `GithubIntegration` input. */
export type GithubIntegrationInput = z.infer<typeof GithubIntegrationInputSchema>;
/** A validated `VerificationExecution` input. */
export type ExecutionInput = z.infer<typeof ExecutionInputSchema>;
/** A validated `VersionDiff` input. */
export type VersionDiffInput = z.infer<typeof VersionDiffInputSchema>;
/** A view or panel range. */
export type Range = z.infer<typeof RangeSchema>;
/** One WHERE clause. */
export type Filter = z.infer<typeof FilterSchema>;
/** One log record's exact identity. */
export type LogKey = z.infer<typeof LogKeySchema>;
/** A validated `StatStrip` input. */
export type StatStripInput = z.infer<typeof StatStripInputSchema>;
/** A validated `FacetRail` input. */
export type FacetRailInput = z.infer<typeof FacetRailInputSchema>;
/** A validated `RecordTable` input. */
export type RecordTableInput = z.infer<typeof RecordTableInputSchema>;
/** A validated `TraceWaterfall` input. */
export type TraceWaterfallInput = z.infer<typeof TraceWaterfallInputSchema>;
/** A validated `RecordDetail` input. */
export type RecordDetailInput = z.infer<typeof RecordDetailInputSchema>;
/** A built-in stat. */
export type Stat = (typeof STATS)[number];
/** An absolute range with RFC 3339 bounds. */
export type AbsoluteRange = z.infer<typeof AbsoluteRangeSchema>;

/**
 * A panel's place on the view's 12-column grid of 40px rows, in whole units.
 * Components never see it: they fill whatever box the view gives them.
 */
export const LayoutSchema = z
  .object({
    x: z.number().int().min(0).max(11),
    y: z.number().int().min(0),
    w: z.number().int().min(1).max(12),
    h: z.number().int().min(1).max(48)
  })
  .strict()
  .refine((layout) => layout.x + layout.w <= 12, { message: 'x + w must not exceed 12 columns', path: ['w'] });

/** A grid position and size; see `LayoutSchema`. */
export type Layout = z.infer<typeof LayoutSchema>;

/** One placed panel; its `input` is validated against its component's schema at load. */
export const PanelSchema = z
  .object({ id: z.string().min(1), component: z.string().min(1), input: z.unknown(), layout: LayoutSchema.optional() })
  .strict();

/** The catalog every view document is validated against. */
export const CATALOG_ID = 'wyrd.ui/v1';
/** The view-document format version. */
export const VIEW_VERSION = 'wyrd.view/v1';

/**
 * A view document: catalog panels under one range, resolved once per load so
 * every panel reads the same bounds. A panel that fails validation fails alone.
 */
export const ViewDocumentSchema = z
  .object({
    version: z.literal(VIEW_VERSION),
    catalogId: z.literal(CATALOG_ID),
    title: z.string().min(1).optional(),
    range: RangeSchema,
    panels: z
      .array(PanelSchema)
      .min(1)
      .max(24)
      .refine((panels) => new Set(panels.map((panel) => panel.id)).size === panels.length, 'panel ids must be unique')
  })
  .strict();

/** A document-valid view; panel inputs are still unvalidated. */
export type ViewDocument = z.infer<typeof ViewDocumentSchema>;
