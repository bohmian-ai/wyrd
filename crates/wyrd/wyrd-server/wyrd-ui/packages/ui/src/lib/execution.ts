/**
 * Exact verification execution loader: the execution's recorded status, the
 * declared graph of the Verifier it ran, its bounded invocation and
 * publication pages, and whatever the selected node needs. Each part is read
 * and refused on its own; nothing is recomputed, awaited or resubmitted.
 */
import type { CardTypes, VerificationExecutionState } from 'wyrd-ai';
import { failed, wyrdProblem, type CardRead, type CardRef, type Executor, type Loaded, type Problem, type PublicationText, type QueryResult, type WireRequest, type WireResult } from './contract.js';
import { fmtBytes } from './format.js';
import { executionsById, executionsOfBinding, type ExecutionInput } from './schemas.js';
import { definitionGraph, type DefinitionGraph } from './verifier.js';

interface Context {
  readonly executor: Executor;
  readonly signal?: AbortSignal;
  /** A host that opens on the code review report: with no node selected, a judged pull request execution selects `report`. */
  readonly report?: boolean;
}

/** One part of an execution: read, refused, or not available for a stated reason. */
export type Part<T> = Extract<Loaded<T>, { state: 'populated' | 'denied' | 'error' }> | { readonly state: 'empty'; readonly reason: string };

/** The exact Verifier an execution ran, as registered. */
export interface ExecutionDefinition {
  readonly ref: CardRef;
  readonly spec: CardTypes.VerifierSpec;
  readonly graph: DefinitionGraph;
}

/** One pinned member of a session source slot: its recorded status and selected verdict, both absent when no execution evidence of it is readable. */
export interface SessionMember {
  readonly execution_id: string;
  readonly status?: string;
  readonly verdict?: string | null;
}

/** One page of a session source slot's pinned members, in the recorded order. */
export interface SessionMembers {
  /** The index of the page's first member in the recorded source. */
  readonly offset: number;
  /** How many members the source pinned. */
  readonly total: number;
  readonly page: readonly SessionMember[];
  /** Why the page's statuses could not be read; the recorded members stay listed. */
  readonly problem?: Problem;
}

/** One recorded drift result of the same binding. */
export interface DriftPoint {
  readonly execution_id: string;
  readonly ended_at: string;
  readonly window_start: string | null;
  readonly window_end: string | null;
  /** Recorded score per feature; null where the feature was inconclusive or absent. */
  readonly scores: Readonly<Record<string, number | null>>;
}

/** The recorded window of a drift judgment and its binding's bounded history, oldest first. */
export interface DriftContext {
  readonly window_start: string | null;
  readonly window_end: string | null;
  readonly history: readonly DriftPoint[];
}

/** What `VerificationExecution` renders. */
export interface ExecutionData {
  readonly status: VerificationExecutionState;
  readonly definition: Part<ExecutionDefinition>;
  /** Recorded progress, read for unfinished results, a selected step/history page, or navigation without a readable definition. */
  readonly invocations?: Part<CardTypes.InvocationPage>;
  /** Retained outputs, read only when the outputs or a step are selected. */
  readonly publications?: Part<CardTypes.PublicationPage>;
  /** Completed records, read when asked for or when the report is selected. */
  readonly details?: Part<CardTypes.VerificationDetails>;
  /** Feedback on the open finding, read only when the selected report holds it. */
  readonly feedback?: Part<CardTypes.FindingFeedbackPage>;
  /** The selected publication's body or manifest. */
  readonly publication?: Part<CardTypes.Publication>;
  /** The selected file publication's text, when it is one file within the preview bound. */
  readonly text?: Part<PublicationText>;
  /** One page of the pinned members of the selected session source slot. */
  readonly members?: SessionMembers;
  /** The accepted input declarations, read when an input is selected. */
  readonly inputs?: Part<unknown>;
  /** The drift context of the selected drift requirement. */
  readonly drift?: Part<DriftContext>;
  /** The Repository Card and review generation a pull request execution's review record names; absent for other origins and until that record is readable. */
  readonly review?: { readonly repository: string; readonly generation: string };
}

/** Props of `VerificationExecution`. */
export interface VerificationExecutionProps {
  readonly input: ExecutionInput;
  readonly result: Loaded<ExecutionData>;
}

/** The most invocations or publications one page reads; the server's own maximum. */
export const EXECUTION_PAGE = 200;
/** The session members one page shows, each status read in one summary query. */
export const MEMBER_READS = 50;
/** The most earlier results a drift history reads. */
export const DRIFT_HISTORY = 30;
/** The most bytes of one retained file read for a text preview. */
export const TEXT_PREVIEW = 65_536;

const TERMINAL: readonly VerificationExecutionState['status'][] = ['completed', 'cancelled', 'timed_out', 'errored'];
/** Whether the execution has reached a terminal lifecycle status. */
export const settled = (status: VerificationExecutionState['status']) => TERMINAL.includes(status);

const part = <T>(read: WireResult, value: (value: never) => T = (each) => each as T): Part<T> =>
  read.ok ? { state: 'populated', data: value(read.value as never) } : failed(read.problem);

/** The server's answer for an execution that ran directly: it has a result and no queued record, so no progress or outputs. */
const NOT_QUEUED = 'WYRD_VERIFICATION_404_EXECUTION_NOT_FOUND';

const VERIFIER_UID = 'SELECT verifier_card_uid FROM bifrost.verification.execution_inputs WHERE execution_id = $1 LIMIT 1';
/** The pull request review row of one execution: the policy's Card name a host routes by and the generation that admitted it. */
const REVIEW =
  "SELECT repository_policy_ref['name'] AS repository, generation FROM bifrost.github.pull_request_reviews " +
  'WHERE host = $1 AND repository_id = $2 AND pr_number = $3 AND execution_id = $4 LIMIT 1';
const INPUTS = 'SELECT to_json(inputs) AS inputs FROM bifrost.verification.execution_inputs WHERE execution_id = $1 LIMIT 1';
/** The execution's binding and the window and finish of the result its checkpoint selected. */
const DRIFT_ROW = `SELECT binding_id, result_id, window_start, window_end, ended_at FROM ${executionsById('$1')}`;
/** The binding's executions that finished with a selected result by the cutoff, newest first, and the judgments each recorded. */
const DRIFT_ROWS =
  'SELECT executions.execution_id, executions.ended_at, executions.window_start, executions.window_end, to_json(o.output -> \'requirements\') AS requirements ' +
  `FROM ${executionsOfBinding('$1')} LEFT JOIN bifrost.verification.execution_outputs o ON o.result_id = executions.result_id ` +
  `WHERE executions.binding_id = $1 AND executions.result_id IS NOT NULL AND executions.ended_at <= $2::timestamptz ORDER BY executions.ended_at DESC, executions.execution_id LIMIT ${DRIFT_HISTORY}`;

/** A Variant column arrives as JSON text or as the value itself. */
function json(value: unknown): unknown {
  if (typeof value !== 'string') return value;
  try {
    return JSON.parse(value);
  } catch {
    return value;
  }
}

const text = (value: unknown) => (value === null || value === undefined ? null : String(value));

/** The Verifier an execution ran: the result's exact reference, else the retained UID through the existing UID Card read. */
async function readDefinition(state: VerificationExecutionState, one: (request: WireRequest) => Promise<WireResult>): Promise<Part<ExecutionDefinition>> {
  let read: WireResult;
  if (state.result) read = await one({ op: 'cards.get_by_ref', card_ref: state.result.verifier });
  else {
    const metadata = await one({ op: 'bifrost.query', sql: VERIFIER_UID, params: [state.execution_id], max_rows: 1 });
    if (!metadata.ok) return failed(metadata.problem);
    const uid = (metadata.value as QueryResult).rows[0]?.[0];
    if (typeof uid !== 'string')
      return { state: 'empty', reason: 'The Verifier this execution runs is not yet visible in retained metadata. Refresh to read it again.' };
    read = await one({ op: 'cards.get_by_uid', kind: 'Verifier', card_uid: uid });
  }
  if (!read.ok) return failed(read.problem);
  // The exact read answers with the Card and its times; the UID read with the Card alone.
  const card = state.result ? (read.value as CardRead).card : (read.value as CardTypes.RegisteredCard);
  if (card.kind !== 'Verifier') return { state: 'error', problem: wyrdProblem('validation', `${card.metadata.name}@${card.metadata.version} is a ${card.kind} Card, not a Verifier`) };
  const spec = card.spec as CardTypes.VerifierSpec;
  const ref = { kind: 'Verifier', name: card.metadata.name, version: card.metadata.version, uid: card.metadata.uid } as CardRef;
  return { state: 'populated', data: { ref, spec, graph: definitionGraph(spec) } };
}

/**
 * The recorded window of the result this execution's checkpoint selected, and
 * the earlier executions of its binding that finished by that result's end,
 * each by its own selected result: never whichever result was produced last.
 */
async function readDrift(id: string, requirement: string, one: (request: WireRequest) => Promise<WireResult>): Promise<Part<DriftContext>> {
  const own = await one({ op: 'bifrost.query', sql: DRIFT_ROW, params: [id], max_rows: 1 });
  if (!own.ok) return failed(own.problem);
  const row = (own.value as QueryResult).rows[0];
  if (!row || row[1] === null) return { state: 'empty', reason: 'The retained result of this execution is not yet visible. Refresh to read it again.' };
  const [binding, window_start, window_end, ended] = [text(row[0]), text(row[2]), text(row[3]), text(row[4])];
  if (binding === null || ended === null) return { state: 'populated', data: { window_start, window_end, history: [] } };
  const rows = await one({ op: 'bifrost.query', sql: DRIFT_ROWS, params: [binding, ended], max_rows: DRIFT_HISTORY });
  if (!rows.ok) return failed(rows.problem);
  const history = (rows.value as QueryResult).rows.map((each): DriftPoint => {
    const requirements = json(each[4]) as readonly CardTypes.RequirementResult[] | null;
    const features = requirements?.find((judged) => judged.id === requirement)?.detail?.drift?.features ?? {};
    return {
      execution_id: String(each[0]),
      ended_at: String(each[1]),
      window_start: text(each[2]),
      window_end: text(each[3]),
      scores: Object.fromEntries(Object.entries(features).map(([name, feature]) => [name, feature.score]))
    };
  });
  return { state: 'populated', data: { window_start, window_end, history: history.reverse() } };
}

/**
 * Read one publication of one producer attempt, then the text of a single
 * retained file within {@link TEXT_PREVIEW}. A larger file is never read; a
 * directory is only its manifest.
 */
async function readPublication(
  selector: { readonly execution_id: string; readonly step_id: string; readonly name: string } & CardTypes.PublicationSelector,
  one: (request: WireRequest) => Promise<WireResult>
): Promise<{ publication: Part<CardTypes.Publication>; text?: Part<PublicationText> }> {
  const publication = part<CardTypes.Publication>(await one({ op: 'verification.get_publication', ...selector }));
  if (publication.state !== 'populated' || publication.data.kind !== 'file' || publication.data.manifest.files.length !== 1) return { publication };
  if (publication.data.manifest.files[0].size_bytes > TEXT_PREVIEW)
    return { publication, text: { state: 'empty', reason: `This file is larger than the ${fmtBytes(TEXT_PREVIEW)} preview bound. Download it to read it.` } };
  return { publication, text: part<PublicationText>(await one({ op: 'verification.read_publication_text', ...selector, max_bytes: TEXT_PREVIEW })) };
}

/**
 * Load one exact execution. A refused or missing status ends the load with
 * that outcome and no further read. Otherwise the definition is read, the
 * invocation page only when a step or history page is selected, no result
 * is recorded yet, or the definition cannot name the recorded steps. The
 * selection adds only what it names: the publication page for
 * the outputs or a step, completed details when asked for or the report is selected and the
 * execution has a result, the open finding's feedback, one publication, one page of one source slot's members, the
 * accepted inputs, one drift requirement's recorded context, or a pull
 * request execution's Repository Card name. A host context with `report`
 * opens a judged pull request execution on its report instead. The returned
 * input carries the selection actually shown.
 */
export async function loadExecution(input: ExecutionInput, context: Context): Promise<VerificationExecutionProps> {
  const one = async (request: WireRequest) => (await context.executor.run([request], context.signal))[0] as WireResult;
  const id = input.executionId;
  const status = await one({ op: 'verification.get_execution', execution_id: id });
  if (!status.ok) return { input, result: failed(status.problem) };
  const state = status.value as VerificationExecutionState;
  // A judged execution opens on its first failed requirement until the reader selects something, or nothing.
  const first = input.node === undefined ? state.result?.outcome.requirements.find((each) => each.outcome === 'failed') : undefined;
  if (input.node === undefined && context.report && state.pull_request && state.result) input = { ...input, node: 'report' };
  else if (first) input = { ...input, node: `req:${first.id}` };
  const [type, node] = (input.node ?? '').split(/:(.*)/s);
  const slot = type === 'input' ? state.group?.sources[node] : undefined;
  const pull = state.pull_request;
  const drifted = type === 'req' && state.result?.outcome.requirements.some((each) => each.id === node && each.detail?.drift);

  const absent = (read: WireResult) => !read.ok && read.problem.code === NOT_QUEUED;
  const finding = type === 'report' ? input.finding : undefined;
  const defined = readDefinition(state, one);
  const detailed =
    !input.details && type !== 'report'
      ? undefined
      : !state.result
        ? Promise.resolve({ state: 'empty', reason: 'Details are recorded when the execution completes with a visible result.' } as const)
        : one({ op: 'verification.get_execution_details', execution_id: id }).then((read) => part<CardTypes.VerificationDetails>(read));
  const [definition, invocations, publications, details, feedback, selected, members, inputs, drift, review] = await Promise.all([
    defined,
    defined.then(async (definition) => {
      if (state.result && type !== 'step' && !input.invocations && definition.state === 'populated') return undefined;
      const read = await one({ op: 'verification.list_invocations', execution_id: id, limit: EXECUTION_PAGE, ...(input.invocations ? { cursor: input.invocations } : {}) });
      // An attempted read of a direct run's progress is empty, never unread, so no view offers to read it again.
      return absent(read) ? ({ state: 'empty', reason: 'This execution ran directly and records no invocation progress.' } as const) : part<CardTypes.InvocationPage>(read);
    }),
    type === 'outputs' || type === 'step'
      ? one({ op: 'verification.list_publications', execution_id: id, limit: EXECUTION_PAGE, ...(input.publications ? { cursor: input.publications } : {}) }).then(
          (read): Part<CardTypes.PublicationPage> => (absent(read) ? { state: 'empty', reason: 'This execution ran directly and retains no outputs.' } : part<CardTypes.PublicationPage>(read))
        )
      : undefined,
    detailed,
    // The open finding's feedback waits only on the details that say whether the report holds it.
    finding ? detailed?.then((details) => readFeedback(id, details, finding, input.feedback, one)) : undefined,
    type === 'step' && input.producer && input.output ? readPublication({ execution_id: id, step_id: node, name: input.output, ...input.producer }, one) : undefined,
    slot ? readMembers(slot.execution_ids, input.members ?? 0, one) : undefined,
    type === 'input' && !slot
      ? one({ op: 'bifrost.query', sql: INPUTS, params: [id], max_rows: 1 }).then(
          (read): Part<unknown> =>
            !read.ok
              ? failed(read.problem)
              : (read.value as QueryResult).rows[0]
                ? { state: 'populated', data: (json((read.value as QueryResult).rows[0][0]) as Record<string, unknown> | null)?.[node] }
                : { state: 'empty', reason: 'The accepted inputs of this execution are not yet visible. Refresh to read them again.' }
        )
      : undefined,
    drifted ? readDrift(id, node, one) : undefined,
    // A pull request's status names it by provider identity; its review row names the policy and the generation that admitted it.
    pull
      ? one({ op: 'bifrost.query', sql: REVIEW, params: [pull.host, pull.repository_id, pull.number, id], max_rows: 1 }).then((read) => {
          const [repository, generation] = read.ok ? ((read.value as QueryResult).rows[0] ?? []) : [];
          return typeof repository === 'string' && typeof generation === 'string' ? { repository, generation } : undefined;
        })
      : undefined
  ]);
  return {
    input,
    result: {
      state: 'populated',
      data: { status: state, definition, ...(invocations && { invocations }), ...(publications && { publications }), ...(details && { details }), ...(feedback && { feedback }), ...selected, ...(members && { members }), ...(inputs && { inputs }), ...(drift && { drift }), ...(review && { review }) }
    }
  };
}

/**
 * One page of a session source's pinned members from `offset`, in the recorded
 * order, with their statuses and verdicts from one identity read of the
 * shared execution source: at most {@link MEMBER_READS} bound IDs, never one
 * read per member. A member the read does not return has no readable
 * execution evidence and stays listed without a status.
 */
async function readMembers(ids: readonly string[], offset: number, one: (request: WireRequest) => Promise<WireResult>): Promise<SessionMembers> {
  const start = offset < ids.length ? offset : 0;
  const shown = ids.slice(start, start + MEMBER_READS);
  const pinned = [...new Set(shown)];
  const members = { offset: start, total: ids.length };
  if (!pinned.length) return { ...members, page: [] };
  const sql = `SELECT execution_id, status, verdict FROM ${executionsById(pinned.map((_, index) => `$${index + 1}`).join(', '))}`;
  const read = await one({ op: 'bifrost.query', sql, params: pinned, max_rows: pinned.length });
  if (!read.ok) return { ...members, page: shown.map((execution_id) => ({ execution_id })), problem: read.problem };
  const summaries = new Map((read.value as QueryResult).rows.map((row) => [String(row[0]), { status: String(row[1]), verdict: text(row[2]) }]));
  return { ...members, page: shown.map((execution_id) => ({ execution_id, ...summaries.get(execution_id) })) };
}

/**
 * Feedback on `finding` of the report the server selected in `details`; none
 * when details are unread or the report does not hold that finding, so an
 * unknown finding never reads another's feedback. `cursor` continues other
 * reviewers from the page before.
 */
async function readFeedback(
  id: string,
  details: Part<CardTypes.VerificationDetails> | undefined,
  finding: string,
  cursor: string | undefined,
  one: (request: WireRequest) => Promise<WireResult>
): Promise<Part<CardTypes.FindingFeedbackPage> | undefined> {
  const review = details?.state === 'populated' ? details.data.review : undefined;
  if (review?.state !== 'selected' || !review.findings.some((each) => each.id === finding)) return undefined;
  const { step, item } = review.source;
  return part<CardTypes.FindingFeedbackPage>(await one({ op: 'verification.get_finding_feedback', execution_id: id, step, ...(item == null ? {} : { item }), finding, ...(cursor ? { cursor } : {}) }));
}

/**
 * A recorded state as its node shows it: the `EXECUTION_MARKS` value its glyph,
 * word and tone come from, the words that replace that word when items differ,
 * and whether it recedes.
 */
export interface NodeState {
  readonly value: string;
  readonly word?: string;
  readonly dim?: boolean;
  /** The node waits on something outside the execution: an input not provided yet or a pending approval. */
  readonly wait?: boolean;
}

type Invocation = CardTypes.ExecutionInvocation;
/** The identity of one invocation without its attempt: its step, item and iteration. */
const slotKey = (producer: CardTypes.Producer) => `${producer.item_index ?? ''}/${producer.iteration_index ?? ''}`;
/** Whether two producers name the same step, item, iteration and attempt. */
export const sameProducer = (a: CardTypes.Producer, b: Omit<CardTypes.Producer, 'step_id'> & { step_id?: string }) =>
  (b.step_id === undefined || a.step_id === b.step_id) && a.attempt === b.attempt && (a.item_index ?? null) === (b.item_index ?? null) && (a.iteration_index ?? null) === (b.iteration_index ?? null);

/** The last record of each invocation attempt of `step`, in first-seen order. */
export function attemptsOf(items: readonly Invocation[], step: string): Invocation[] {
  const last = new Map<string, Invocation>();
  for (const item of items) if (item.producer.step_id === step) last.set(`${slotKey(item.producer)}/${item.producer.attempt}`, item);
  return [...last.values()];
}

/** One state for several recorded values: the value they share, else a failure, counted, when any failed. */
function together(values: readonly string[]): Pick<NodeState, 'value' | 'word'> {
  if (new Set(values).size === 1) return { value: values[0] };
  const failed = values.filter((value) => value === 'failed').length;
  return { value: failed ? 'failed' : values[0], word: `${failed} of ${values.length} failed` };
}

/**
 * The deferred inputs each task of an unfinished execution waits for, by step
 * or whole-Verifier requirement ID, as its status reports them. A settled
 * execution, or a retained state recorded before tasks reported waits, has none.
 */
export function inputWaits(status: VerificationExecutionState): ReadonlyMap<string, readonly string[]> {
  return new Map(settled(status.status) ? [] : (status.input_waits ?? []).map((each) => [each.task_id, each.slots]));
}

/** Inputs an unfinished execution started without and still waits for: its parked summary and every slot a task reports, in name order. */
export function missingInputs(status: VerificationExecutionState): string[] {
  return settled(status.status) ? [] : [...new Set([...(status.waiting ?? []), ...[...inputWaits(status).values()].flat()])].sort();
}

/**
 * The recorded state of every input, step and requirement node, by node key.
 * In an unfinished execution, a missing input is not provided yet, and a step
 * with a pending approval occurrence waits for approval. A step with no
 * recorded invocation reads its latest decided occurrence, else waits for
 * input when the status reports it waiting for one, else, once settled, is
 * `not recorded`: a direct run records no invocations, so the compact status
 * cannot tell a step that ran from one that never did. Otherwise a
 * step reads the last attempt of each of its items and iterations; a requirement
 * reads the compact result, else its recorded requirement attempts. Nothing
 * here positions or sizes a node.
 */
export function executionStates(graph: DefinitionGraph, status: VerificationExecutionState, items: readonly Invocation[]): Record<string, NodeState> {
  const done = settled(status.status);
  const idle: NodeState = { value: done ? 'not recorded' : 'not started', dim: done };
  const states: Record<string, NodeState> = {};
  const waits = inputWaits(status);
  // Grouped once, so no node scans every invocation, approval or judgment.
  const byStep = groupBy(items, (item) => item.producer.step_id);
  const approvals = groupBy(status.approvals ?? [], (each) => each.step_id);
  const judged = status.result && groupBy(status.result.outcome.requirements, (each) => each.id);
  for (const slot of missingInputs(status)) states[`input:${slot}`] = { value: 'not provided', wait: true };
  for (const step of graph.steps) {
    const latest = new Map<string, Invocation>();
    for (const item of attemptsOf(byStep.get(step.id) ?? [], step.id)) if ((latest.get(slotKey(item.producer))?.producer.attempt ?? 0) <= item.producer.attempt) latest.set(slotKey(item.producer), item);
    const last = [...latest.values()];
    const speculation = last.find((item) => item.speculation !== 'none')?.speculation;
    const dim = speculation === 'discarded' || speculation === 'blocked';
    const occurrences = approvals.get(step.id) ?? [];
    if (!done && occurrences.some((each) => each.status === 'pending')) states[step.key] = { value: 'awaiting_approval', wait: true };
    else if (last.length === 0 && occurrences.length) states[step.key] = { value: occurrences.at(-1)!.status };
    else if (last.length === 0 && waits.has(step.id)) states[step.key] = { value: 'awaiting_input', wait: true };
    else if (last.length === 0) states[step.key] = idle;
    else if (last.some((item) => item.state === 'started')) states[step.key] = done ? { value: 'not finished', dim: true } : { value: 'running', dim };
    else {
      const recorded = last.map((item) => (item.state === 'action' ? item.status : item.state === 'requirement' ? item.outcome : 'started'));
      states[step.key] = { ...together(recorded), dim };
    }
  }
  for (const requirement of [...graph.steps.flatMap((step) => step.requirements), ...graph.requirements])
    states[requirement.key] = judgedState(judged?.get(requirement.id), byStep.get(requirement.id) ?? [], requirement.id, waits, done);
  return states;
}

/** `values` by `key`, each group in recorded order. */
function groupBy<T>(values: readonly T[], key: (value: T) => string): Map<string, T[]> {
  const groups = new Map<string, T[]>();
  for (const value of values) {
    const group = groups.get(key(value));
    if (group) group.push(value);
    else groups.set(key(value), [value]);
  }
  return groups;
}

/**
 * The recorded state of one requirement, with or without its definition: its
 * judgments in the selected result, else its settled requirement invocations,
 * else waiting for input when the status reports it waiting for one, else not judged.
 */
export function requirementState(status: VerificationExecutionState, items: readonly Invocation[], id: string): NodeState {
  return judgedState(
    status.result?.outcome.requirements.filter((each) => each.id === id),
    items,
    id,
    inputWaits(status),
    settled(status.status),
  );
}

/** {@link requirementState} from that requirement's own judgments (undefined without a result), the invocations to search, the status's waits and whether it settled. */
function judgedState(judged: readonly { readonly outcome: string }[] | undefined, items: readonly Invocation[], id: string, waits: ReadonlyMap<string, readonly string[]>, done: boolean): NodeState {
  const recorded = judged?.length ? judged.map((each) => each.outcome) : requirementAttempts(items, id).map((item) => item.outcome);
  if (recorded.length) return together(recorded);
  return waits.has(id) ? { value: 'awaiting_input', wait: true } : { value: 'not judged', dim: done };
}

/** The settled requirement invocations of `id`, one per item, iteration and attempt, in first-seen order. */
export const requirementAttempts = (items: readonly Invocation[], id: string) => attemptsOf(items, id).flatMap((item) => (item.state === 'requirement' ? [item] : []));

/** A refused part's problem, for callers that only report it. */
export const refusal = (part: Part<unknown> | undefined): Problem | undefined => (part?.state === 'denied' || part?.state === 'error' ? part.problem : undefined);
