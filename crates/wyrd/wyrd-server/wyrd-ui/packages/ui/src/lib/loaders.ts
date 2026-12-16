/**
 * Portable loaders: plan reads, run them through the supplied executor, and
 * shape responses into component props. Pure TypeScript; no Node or browser
 * API and no credential, so the same loader runs on every host.
 */
import {
  failed,
  wyrdProblem,
  type ActionIntent,
  type Executor,
  type Loaded,
  type Problem,
  type QueryParam,
  type QueryResult,
  type RegisteredCard,
} from './contract.js';
import type { ZodType } from 'zod';
import { columnIndex } from './plot.js';
import {
  loadFacetRail,
  loadRecordDetail,
  loadRecordTable,
  loadReviewSets,
  loadStatStrip,
  loadTraceWaterfall,
  type FacetRailProps,
  type RecordDetailProps,
  type RecordTableProps,
  type ReviewSetsProps,
  type StatStripProps,
  type TraceWaterfallProps
} from './observe.js';
import {
  readExactCard,
  readVersions,
  loadArtifactTable,
  loadCardFacts,
  loadCardInventory,
  loadPromptMessages,
  loadPromptVariables,
  loadRelationshipList,
  loadUsedBy,
  loadVersionDiff,
  type ArtifactTableProps,
  type CardFactsProps,
  type CardInventoryProps,
  type VersionPage,
  type PromptMessagesProps,
  type PromptVariablesProps,
  type RelationshipListProps,
  type UsedByProps,
  type VersionDiffProps
} from './cards.js';
import { loadRunsOn, loadVerifierDefinition, type RunsOnProps, type VerifierDefinitionProps } from './verifier.js';
import { loadExecution, type VerificationExecutionProps } from './execution.js';
import {
  loadGithubIntegration,
  loadRepositoryDeclare,
  loadRepositoryIndex,
  loadRepositoryPolicy,
  type GithubIntegrationProps,
  type RepositoryDeclareProps,
  type RepositoryIndexProps,
  type RepositoryPolicyProps
} from './repositories.js';
import {
  components,
  type AbsoluteRange,
  type CardHeaderInput,
  type ChartInput,
  type ComponentName,
  type Range
} from './schemas.js';

export * from './contract.js';
export * from './schemas.js';
export * from './observe.js';
export * from './cards.js';
export * from './verifier.js';
export * from './repositories.js';
export * from './execution.js';
export * from './experiment.js';

/** What every loader receives from its host. */
export interface LoadContext {
  readonly executor: Executor;
  /** The view's range, already resolved once for the whole load; a panel's own range wins over it. */
  readonly range?: AbsoluteRange;
  /** Aborted when the panel's input or range changes, it is removed, or its host leaves. */
  readonly signal?: AbortSignal;
}

/** Props of `Chart`. */
export interface ChartProps {
  readonly input: ChartInput;
  /** The exact SQL and binds that ran, for Open in Query; absent before planning. */
  readonly executed?: { readonly sql: string; readonly params: readonly QueryParam[] };
  readonly result: Loaded<QueryResult>;
}

/** Props of `CardHeader`. */
export interface CardHeaderProps {
  readonly input: CardHeaderInput;
  /**
   * The Card, when the server registered it (from the same exact read), and
   * once the chooser is open its page of the family's versions, which has its
   * own state.
   */
  readonly result: Loaded<{ readonly card: RegisteredCard; readonly registered: string; readonly versions?: Loaded<VersionPage> }>;
}

/** Props of each catalog component. */
export interface ComponentProps {
  Chart: ChartProps;
  CardHeader: CardHeaderProps;
  CardInventory: CardInventoryProps;
  CardFacts: CardFactsProps;
  RelationshipList: RelationshipListProps;
  ArtifactTable: ArtifactTableProps;
  PromptMessages: PromptMessagesProps;
  PromptVariables: PromptVariablesProps;
  UsedBy: UsedByProps;
  VersionDiff: VersionDiffProps;
  VerifierDefinition: VerifierDefinitionProps;
  RunsOn: RunsOnProps;
  RepositoryIndex: RepositoryIndexProps;
  RepositoryPolicy: RepositoryPolicyProps;
  ReviewSets: ReviewSetsProps;
  RepositoryDeclare: RepositoryDeclareProps;
  GithubIntegration: GithubIntegrationProps;
  VerificationExecution: VerificationExecutionProps;
  StatStrip: StatStripProps;
  FacetRail: FacetRailProps;
  RecordTable: RecordTableProps;
  TraceWaterfall: TraceWaterfallProps;
  RecordDetail: RecordDetailProps;
}

const UNIT_MS = { m: 60_000, h: 3_600_000, d: 86_400_000 } as const;

/**
 * Resolve `range` against `now`; a view resolves its relative range once per
 * load so every panel reads the same bounds.
 */
export function resolveRange(range: Range, now: number = Date.now()): AbsoluteRange {
  if ('from' in range) return range;
  const amount = Number(range.last.slice(0, -1)) * UNIT_MS[range.last.slice(-1) as keyof typeof UNIT_MS];
  return { from: new Date(now - amount).toISOString(), to: new Date(now).toISOString() };
}

/** Bucket intervals a chart may bind as `$3`, finest first. */
const BUCKETS: readonly [string, number][] = [
  ['1 minute', 60_000],
  ['5 minutes', 300_000],
  ['15 minutes', 900_000],
  ['1 hour', 3_600_000],
  ['6 hours', 21_600_000],
  ['1 day', 86_400_000]
];

/** The finest bucket that keeps `range` at or under 200 points. */
function bucketOf(range: AbsoluteRange): readonly [string, number] {
  const span = Date.parse(range.to) - Date.parse(range.from);
  return BUCKETS.find(([, width]) => span / width <= 200) ?? BUCKETS[BUCKETS.length - 1];
}

/** The interval `range` binds as `$3`. */
export function bucketFor(range: AbsoluteRange): string {
  return bucketOf(range)[0];
}

/** The width in milliseconds of `range`'s `$3` bucket. */
export function bucketWidth(range: AbsoluteRange): number {
  return bucketOf(range)[1];
}

/**
 * The binds an authored chart SQL references: `$1`/`$2` are the range bounds
 * and `$3` the bucket. Only the highest referenced position is bound; the SQL
 * itself is never rewritten.
 */
export function chartParams(sql: string, range: AbsoluteRange | undefined): QueryParam[] | Problem {
  const used = Math.max(0, ...Array.from(sql.matchAll(/\$([1-3])(?!\d)/g), (match) => Number(match[1])));
  if (used === 0) return [];
  if (range === undefined) return wyrdProblem('validation', 'The SQL binds $1..$3 but no range was supplied.');
  return [range.from, range.to, bucketFor(range)].slice(0, used);
}

/** Arrow types a chart may plot as a number. */
const NUMERIC = /^(U?Int\d+|Float\d+|Decimal)/;
/** Arrow types a time-series `x` may hold. */
const TEMPORAL = /^(Timestamp|Date)/;

/** A result that does not match its chart definition. */
function shapeError(detail: string): Loaded<never> {
  return { state: 'error', problem: wyrdProblem('validation', detail) };
}

/**
 * Check `result` against the chart type's shape rules (REQ-025); a mismatch is
 * a panel error, never a blank chart. A duplicated name is checked at the
 * column the plot draws: the first with that name.
 */
export function shapeChart(input: ChartInput, result: QueryResult): Loaded<QueryResult> {
  const need = (name: string, kind: RegExp, role: string): string | undefined => {
    const type = result.columns[columnIndex(result, name)]?.data_type;
    if (type === undefined) return `${role} column "${name}" is not in the result`;
    if (!kind.test(type)) return `${role} column "${name}" is ${type}`;
    return undefined;
  };
  const problems: (string | undefined)[] = [];
  if (input.type === 'timeseries') {
    problems.push(need(input.x, TEMPORAL, 'x'));
    for (const y of input.y) problems.push(need(y, NUMERIC, 'y'));
    if (input.series !== undefined) problems.push(need(input.series, /^(Utf8|LargeUtf8|Utf8View)$/, 'series'));
  } else if (input.type === 'bar') {
    problems.push(need(input.x, /^(Utf8|LargeUtf8|Utf8View)$/, 'x'));
    for (const y of input.y) problems.push(need(y, NUMERIC, 'y'));
  } else if (input.type === 'stat') {
    const y = input.y?.[0] ?? result.columns[0]?.name;
    if (input.y === undefined && result.columns.length !== 1)
      problems.push(`a stat reads one numeric column; the result has ${result.columns.length}`);
    else if (y !== undefined) problems.push(need(y, NUMERIC, 'y'));
    if (result.rows.length > 1) problems.push(`a stat reads one row; the result has ${result.rows.length}`);
  }
  const problem = problems.find((each) => each !== undefined);
  if (problem !== undefined) return shapeError(problem);
  if (result.rows.length === 0) {
    const bound = 'y' in input && input.y ? input.y.join(', ') : 'any column';
    return { state: 'empty', data: result, reason: `The SQL returned no rows for ${bound} in this range.` };
  }
  return { state: 'populated', data: result };
}

/** Load one chart: bind its own range or else the view's, run the authored SQL unchanged, check its shape. */
export async function loadChart(input: ChartInput, context: LoadContext): Promise<ChartProps> {
  const range = input.range ? resolveRange(input.range) : context.range;
  const params = chartParams(input.sql, range);
  if (!Array.isArray(params)) return { input, result: { state: 'error', problem: params } };
  const executed = { sql: input.sql, params };
  const [read] = await context.executor.run([{ op: 'bifrost.query', sql: input.sql, params }], context.signal);
  return { input, executed, result: read.ok ? shapeChart(input, read.value) : failed(read.problem) };
}

/**
 * Load one exact Card and, only while `input.chooser` is open, its page of
 * the versions sharing the Card's resolved kind and name.
 *
 * The page depends on the Card read's resolved name, so a denied or failed
 * Card read issues no listing. A failed page keeps the Card visible with its
 * own versions state.
 */
export async function loadCardHeader(input: CardHeaderInput, context: LoadContext): Promise<CardHeaderProps> {
  const read = await readExactCard(input.cardRef, context);
  if (read.state !== 'populated') return { input, result: read };
  const { card, created_at: registered } = read.data;
  if (!input.chooser) return { input, result: { state: 'populated', data: { card, registered } } };
  const versions = await readVersions({ kind: card.kind, name: card.metadata.name }, input.chooser.cursor, context);
  return { input, result: { state: 'populated', data: { card, registered, versions } } };
}

/** Validation failure of a panel input, naming the component and the failing field. */
export function inputProblem(component: string, issue: { path: readonly PropertyKey[]; message: string }): Problem {
  const field = issue.path.length === 0 ? 'input' : `input.${issue.path.map(String).join('.')}`;
  return wyrdProblem('validation', `${component} ${field}: ${issue.message}`);
}

/** A component's loader, typed by its validated input. */
const LOADERS: {
  [Name in ComponentName]: (input: never, context: LoadContext) => Promise<ComponentProps[Name]>;
} = {
  Chart: loadChart,
  CardHeader: loadCardHeader,
  CardInventory: loadCardInventory,
  CardFacts: loadCardFacts,
  RelationshipList: loadRelationshipList,
  ArtifactTable: loadArtifactTable,
  PromptMessages: loadPromptMessages,
  PromptVariables: loadPromptVariables,
  UsedBy: loadUsedBy,
  VersionDiff: loadVersionDiff,
  VerifierDefinition: loadVerifierDefinition,
  RunsOn: loadRunsOn,
  RepositoryIndex: loadRepositoryIndex,
  RepositoryPolicy: loadRepositoryPolicy,
  ReviewSets: loadReviewSets,
  RepositoryDeclare: loadRepositoryDeclare,
  GithubIntegration: loadGithubIntegration,
  VerificationExecution: loadExecution,
  StatStrip: loadStatStrip,
  FacetRail: loadFacetRail,
  RecordTable: loadRecordTable,
  TraceWaterfall: loadTraceWaterfall,
  RecordDetail: loadRecordDetail
};

/** A panel whose component is in the catalog and whose input passed its schema. */
export interface ValidPanel {
  readonly component: ComponentName;
  readonly input: unknown;
}

/** Validate an untrusted panel against its catalog schema; a `Problem` names the component and field. */
export function validatePanel(component: string, input: unknown): ValidPanel | Problem {
  if (!Object.hasOwn(components, component)) return inputProblem(component, { path: [], message: 'is not in the catalog' });
  const name = component as ComponentName;
  const parsed = components[name].input.safeParse(input);
  return parsed.success ? { component: name, input: parsed.data } : inputProblem(name, parsed.error.issues[0]);
}

/**
 * Validate an untrusted panel input against its catalog schema and run its
 * loader. Returns a `Problem` for an unknown component or invalid input.
 */
export async function loadPanel(
  component: string,
  input: unknown,
  context: LoadContext
): Promise<ComponentProps[ComponentName] | Problem> {
  const panel = validatePanel(component, input);
  if ('code' in panel) return panel;
  return LOADERS[panel.component](panel.input as never, context);
}

/**
 * Validate an untrusted intent against the action schemas its component
 * declares. Hosts call this before acting: only catalog schemas define what
 * an intent may carry.
 */
export function validateIntent(component: ComponentName, intent: ActionIntent): ActionIntent | Problem {
  const emits: Readonly<Record<string, { readonly input: ZodType }>> = components[component].emits;
  if (!Object.hasOwn(emits, intent.name)) return wyrdProblem('validation', `${component} does not emit ${intent.name}`);
  const parsed = emits[intent.name].input.safeParse(intent.input);
  if (!parsed.success) return inputProblem(`${component} ${intent.name}`, parsed.error.issues[0]);
  return { name: intent.name, input: parsed.data };
}
