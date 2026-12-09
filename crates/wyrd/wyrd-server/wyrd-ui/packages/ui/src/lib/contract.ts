/**
 * The read contract shared by loaders, executors, and components.
 *
 * Every domain type comes from the generated `wyrd-ai` wire types; these
 * imports are type-only, so no browser entry point loads the Node SDK.
 */
import type {
  ArtifactInventoryResponse,
  BoundedQueryResult,
  CardRef,
  CardTypes,
  CardSummary,
  GithubConnectionView,
  ListCardsRequest,
  ListCardsResponse,
  QueryParam,
  QueryProfileHistoryEntry,
  RegisteredCard,
  TableDescription,
  VerificationExecutionState
} from 'wyrd-ai';

import problems from './problems.json' with { type: 'json' };

export type {
  ArtifactInventoryResponse,
  CardRef,
  CardSummary,
  GithubConnectionView,
  QueryColumn,
  QueryExecutionProfile,
  QueryParam,
  QueryProfileHistoryEntry,
  RegisteredCard
} from 'wyrd-ai';

/** One file registration recorded for a Card version. */
export type StoredArtifactEntry = ArtifactInventoryResponse['artifacts'][number];

/**
 * The stable Wyrd error a refused or failed read reports. Upstream reads keep
 * their own projection; local failures carry the full canonical problem.
 */
export interface Problem {
  readonly code: string;
  readonly title: string;
  readonly status?: number;
  readonly detail?: string;
  readonly type?: string;
  readonly details?: unknown;
  readonly remediation?: string;
}

/**
 * A canonical problem, generated from the Rust error catalog by
 * `scripts/catalog.ts`, with this failure's safe context as `detail`.
 */
export function wyrdProblem(kind: keyof typeof problems, detail: string): Problem {
  return { ...structuredClone(problems[kind]), detail };
}

/** The closed set of existing domain reads a loader may plan. */
export type WireRequest =
  | { readonly op: 'cards.get_by_ref'; readonly card_ref: CardRef }
  | ({ readonly op: 'cards.list' } & ListCardsRequest)
  | { readonly op: 'cards.list_artifacts'; readonly card_ref: CardRef }
  | {
      readonly op: 'bifrost.query';
      readonly sql: string;
      readonly params?: readonly QueryParam[];
      readonly deadline_ms?: number;
      readonly max_rows?: number;
      readonly max_bytes?: number;
      /** Most rows the server produces: the statement's outermost LIMIT, applied before it runs. */
      readonly row_limit?: number;
      /** Ask the server to snapshot and retain this execution's profile on its terminal. */
      readonly profile?: boolean;
    }
  /** The retained profile of one earlier profiled query, by its request id. */
  | { readonly op: 'bifrost.query_profile'; readonly request_id: string }
  /** The readable tables: every one, or with any selection field one page in `namespace.name` byte order. */
  | ({ readonly op: 'bifrost.list_tables' } & CardTypes.ListTablesQuery)
  | { readonly op: 'bifrost.describe_table'; readonly namespace: string; readonly name: string }
  | { readonly op: 'bifrost.validate_predicate'; readonly namespace: string; readonly name: string; readonly expression: string }
  | { readonly op: 'verification.get_execution'; readonly execution_id: string }
  /** The tenant's redacted GitHub App connection and the repositories it reaches. */
  | { readonly op: 'github.get_connection' }
  /** One Card by kind and server-minted UID: the existing `cards/by-uid` read, for an execution that retains only its Verifier's UID. */
  | { readonly op: 'cards.get_by_uid'; readonly kind: CardRef['kind']; readonly card_uid: string }
  /** The caller's readable Card versions counted per kind, and the newest registrations: the `cards/inventory` read. */
  | { readonly op: 'cards.inventory' }
  /** Many Cards by exact ref or UID in one registry statement: the `cards/lookup` read. */
  | ({ readonly op: 'cards.lookup' } & CardTypes.CardLookupRequest)
  /** One page of the Cards related to one exact Card, in one registry statement: the `cards/related` read. */
  | ({ readonly op: 'cards.related' } & CardTypes.RelatedCardsRequest)
  /** One page of Repository families with selection, access and bindings: the `cards/repositories` read. */
  | ({ readonly op: 'cards.repositories' } & CardTypes.ListRepositoriesRequest)
  | { readonly op: 'verification.get_execution_details'; readonly execution_id: string }
  /** The reader's own assessment of one finding of the selected report and one page of other authors'. */
  | ({ readonly op: 'verification.get_finding_feedback'; readonly execution_id: string } & CardTypes.FindingFeedbackQuery)
  | ({ readonly op: 'verification.list_invocations'; readonly execution_id: string } & CardTypes.ExecutionPageQuery)
  | ({ readonly op: 'verification.list_publications'; readonly execution_id: string } & CardTypes.ExecutionPageQuery)
  | ({ readonly op: 'verification.get_publication'; readonly execution_id: string; readonly step_id: string; readonly name: string } & CardTypes.PublicationSelector)
  | ({ readonly op: 'verification.read_publication_text'; readonly execution_id: string; readonly step_id: string; readonly name: string; readonly max_bytes: number } & CardTypes.PublicationSelector)
  /** One page of the Runs the caller may read, latest revision first filtered, sorted then paged by the server. */
  | ({ readonly op: 'experiments.search_runs' } & CardTypes.RunQuery)
  /** One Run in full: its associations, hardware state and native table outputs. */
  | { readonly op: 'experiments.get_run'; readonly run_id: string }
  /** One page of one metric's recorded samples. */
  | ({ readonly op: 'experiments.metric_history'; readonly run_id: string; readonly name: string } & CardTypes.MetricHistoryQuery)
  /** One page of a Run's stored output files, from its current Artifact bindings and the object inventory. */
  | ({ readonly op: 'experiments.run_files'; readonly run_id: string } & CardTypes.RunFilesQuery)
  /** One bounded preview of one stored Card file through the Artifact reader. */
  | ({ readonly op: 'cards.preview_file' } & CardTypes.CardFilePreviewRequest);

/** The leading bytes of one retained publication file as text; `text` is null when they are not UTF-8 text. */
export interface PublicationText {
  readonly text: string | null;
  /** Whether the file holds more than the bytes asked for. */
  readonly truncated: boolean;
}

/**
 * One page of a tracking read as JSON carries it. A recorded integer beyond
 * the safe range reads as the nearest double here.
 */
export interface TrackingPage<T> {
  readonly items: readonly T[];
  readonly next_cursor?: string;
  readonly recording: CardTypes.Recording;
}

/** A complete bounded query result: positional rows, returned only after a valid terminal. */
export type QueryResult = BoundedQueryResult;

/** One authorized table as `bifrost.list_tables` lists it. */
export interface TableListing {
  readonly tables: readonly { readonly namespace: string; readonly name: string; readonly status: string }[];
}

/** A table description as JSON carries it: the exact table version stays the server's decimal string. */
export type TableDescriptionWire = Omit<TableDescription, 'table_version'> & { readonly table_version: string };

/**
 * One exact Card as the server's exact read returns it: the envelope and its
 * server-recorded registration and update times, which the envelope itself
 * does not carry.
 */
export interface CardRead {
  readonly card: RegisteredCard;
  readonly created_at: string;
  readonly updated_at: string;
}

/** The response each read produces, keyed by its operation. */
export interface WireResponses {
  'cards.get_by_ref': CardRead;
  'cards.list': ListCardsResponse;
  'cards.list_artifacts': ArtifactInventoryResponse;
  'bifrost.query': QueryResult;
  'bifrost.query_profile': QueryProfileHistoryEntry;
  'bifrost.list_tables': TableListing;
  'bifrost.describe_table': TableDescriptionWire;
  'bifrost.validate_predicate': { readonly expression: string };
  'verification.get_execution': VerificationExecutionState;
  'github.get_connection': GithubConnectionView;
  'cards.get_by_uid': RegisteredCard;
  'cards.inventory': CardTypes.CardInventoryResponse;
  'cards.lookup': CardTypes.CardLookupResponse;
  'cards.related': CardTypes.RelatedCardsResponse;
  'cards.repositories': CardTypes.ListRepositoriesResponse;
  'verification.get_execution_details': CardTypes.VerificationDetails;
  'verification.get_finding_feedback': CardTypes.FindingFeedbackPage;
  'verification.list_invocations': CardTypes.InvocationPage;
  'verification.list_publications': CardTypes.PublicationPage;
  'verification.get_publication': CardTypes.Publication;
  'verification.read_publication_text': PublicationText;
  'experiments.search_runs': TrackingPage<CardTypes.RunSummary>;
  'experiments.get_run': CardTypes.RunRecord;
  'experiments.metric_history': TrackingPage<CardTypes.MetricPoint>;
  'experiments.run_files': TrackingPage<CardTypes.RunFile>;
  'cards.preview_file': CardTypes.CardFilePreview;
}

/** One read's outcome: its response, or the structured refusal or failure. */
export type WireResult<R extends WireRequest = WireRequest> =
  | { readonly ok: true; readonly value: WireResponses[R['op']] }
  | { readonly ok: false; readonly problem: Problem };

/**
 * Runs reads for one viewer; the only code that holds a credential or transport.
 *
 * Results are positional with `requests`. Aborting `signal` cancels active
 * work where the transport supports it.
 */
export interface Executor {
  run<const R extends readonly WireRequest[]>(
    requests: R,
    signal?: AbortSignal
  ): Promise<{ -readonly [K in keyof R]: WireResult<R[K]> }>;
}

/** What a data component renders, from props alone. */
export type Loaded<T> =
  | { readonly state: 'loading' }
  | { readonly state: 'populated'; readonly data: T }
  | { readonly state: 'empty'; readonly data: T; readonly reason: string }
  | { readonly state: 'denied'; readonly problem: Problem }
  | { readonly state: 'error'; readonly problem: Problem };

/** A component's typed request to its host; never a handler, tool name, or URL. */
export interface ActionIntent {
  readonly name: string;
  readonly input: unknown;
}

/** The host-reported state of one action, keyed by action name in component props. */
export type ActionState =
  | { readonly state: 'pending' }
  | { readonly state: 'success'; readonly message?: string }
  | { readonly state: 'denied'; readonly problem: Problem }
  | { readonly state: 'error'; readonly problem: Problem }
  | { readonly state: 'unavailable'; readonly reason: string };

/** Map a refused or failed read onto its component state. */
export function failed(problem: Problem): Extract<Loaded<never>, { state: 'denied' | 'error' }> {
  const status = problem.status ?? Number(/_(\d{3})_/.exec(problem.code)?.[1]);
  return status === 401 || status === 403 ? { state: 'denied', problem } : { state: 'error', problem };
}

/** Action props every interactive component takes from its host. */
export interface ActionProps {
  /** The host-reported state of each action, by action name. */
  readonly actions?: Readonly<Record<string, ActionState>>;
  /** Receives each typed intent; absent, the component's actions are unavailable. */
  readonly onaction?: (intent: ActionIntent) => void;
}

/** The URL a routing host gives a navigation intent, or undefined where it routes none. */
export type IntentLink = (intent: ActionIntent) => string | undefined;

/**
 * How a component renders one navigation: a real link where the host's
 * `link` routes the intent, so the browser preloads it on hover, else a
 * button that emits it to `onaction`.
 */
export function navigation(intent: ActionIntent, link: IntentLink | undefined, onaction: ActionProps['onaction'], disabled = false) {
  const href = link?.(intent);
  return href ? { tag: 'a', attrs: { href } } : { tag: 'button', attrs: { type: 'button', disabled: disabled || !onaction, onclick: () => onaction?.(intent) } };
}
