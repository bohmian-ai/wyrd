/**
 * One exact verification execution as a workbench.
 *
 * A compact summary of its lifecycle status beside its verdict, then one mode
 * at a time: the code review report when the server selected one, the
 * pipeline (the graph of the Verifier it ran beside an inspector for one
 * input, step or requirement), every requirement's judgment, and everything
 * the execution retained. Every part renders or refuses on its own; a refused
 * part never hides another.
 *
 * The host loads the compact execution and the parts the link selects, and
 * passes each read part here, read, empty or refused; a part it read is never
 * read again here. A part the link did not select is read on demand through
 * `useResource` (a publication preview, a finding's feedback), or by selecting
 * what needs it. Selection, paging, opening and cancelling are host actions.
 */
import { useEffect, useMemo, useRef, useState, type CSSProperties, type KeyboardEvent, type PointerEvent, type ReactNode } from 'react';
import type { CardTypes } from 'wyrd-ai';
import type { ActionProps, Loaded } from 'wyrd-ai-ui/contract';
import {
  MEMBER_READS,
  attemptsOf,
  executionStates,
  inputWaits,
  missingInputs,
  requirementAttempts,
  requirementState,
  sameProducer,
  settled,
  type DriftContext,
  type ExecutionData,
  type NodeState,
  type Part,
} from 'wyrd-ai-ui/execution';
import { fmtBytes, fmtCardRef, fmtDuration, fmtShortId, fmtYaml } from 'wyrd-ai-ui/format';
import type { ExecutionInput } from 'wyrd-ai-ui/loaders';
import type { NodeRead } from '~/routes/tenant-verify-execution-api';
import { InputFileCard, PublicationPreview, useResource, type InputFile } from './artifacts';
import { CodeReviewReport } from './CodeReviewReport';
import { DriftView, PayloadView, VerdictView, isReviewReport } from './PayloadView';
import { ActionButton, ActionNote, Code, Disclosure, EmptyState, Panel, StatusMark, Tabs } from './parts';
import { VerifierGraph } from './VerifierGraph';

/** The page's modes. Which are offered depends on whether the execution carries a code review report. */
export type ExecutionTab = 'review' | 'pipeline' | 'requirements' | 'artifacts';
/** The inspector's tabs. An input and a requirement use `output` (their value or judgment) and `declaration` only. */
export type InspectorView = 'output' | 'inputs' | 'artifacts' | 'declaration';
/** What the link selects. Every field is optional; an absent one takes the page's default. */
export interface ExecutionSelection extends Pick<ExecutionInput, 'node' | 'producer' | 'output' | 'details' | 'finding' | 'feedback' | 'members'> {
  readonly tab?: ExecutionTab;
  readonly view?: InspectorView;
}

interface VerificationExecutionProps extends ActionProps {
  readonly executionId: string;
  /** This execution's page path; its resource routes hang off it. */
  readonly base: string;
  readonly result: Loaded<ExecutionData>;
  readonly selection: ExecutionSelection;
  /** Whether the link turned completed details off (`details=0`). */
  readonly detailsOff?: boolean;
  /** Show this selection: a host navigation that reads nothing again. */
  readonly onselect: (next: ExecutionSelection) => void;
  /** Wrap the workbench in the host's frame, given the status line's text (`<n> nodes · <selected node>`). */
  readonly renderFrame?: (status: string, body: ReactNode) => ReactNode;
}

type Producer = CardTypes.Producer;

/** Why a recorded GitHub delivery did not finish, or why its Check shows no report. */
const DELIVERY_REASONS: Record<CardTypes.GithubDeliveryReason, string> = {
  superseded: 'a newer source superseded it',
  access_removed: 'repository access was removed',
  github_refused: 'GitHub refused the write',
  github_unavailable: 'GitHub stayed unavailable through every retry',
  report_ambiguous: 'more than one code review report, so none is shown',
  report_invalid: 'the code review report is invalid, so it is not shown',
};
/** Why a finding's anchor was listed in the Check summary instead of inline. */
const ANCHOR_PROBLEMS: Record<CardTypes.AnchorProblemReason, string> = {
  anchor_commit_mismatch: 'anchor names another commit',
  anchor_path_unknown: 'no such file in the change',
  anchor_source_unavailable: 'file source not retained',
  anchor_out_of_range: 'lines beyond the file',
};
const WORDS = { input: 'Input', step: 'Step', req: 'Requirement', task: 'Task' } as const;
/** Recorded values that count as a failure when choosing where the pipeline opens. */
const FAILED = ['failed', 'errored', 'timed_out'];

/** A publication as a list draws it: its summary, or what its own read says of one the shown page lacks. */
type Shown = Pick<CardTypes.PublicationSummary, 'kind' | 'name' | 'producer'> & Partial<Pick<CardTypes.PublicationSummary, 'speculation'>>;

const where = (producer: Producer) =>
  [producer.item_index == null ? '' : `item ${producer.item_index}`, producer.iteration_index == null ? '' : `iteration ${producer.iteration_index}`, `attempt ${producer.attempt}`].filter(Boolean).join(' · ');
const recorded = (each: CardTypes.ExecutionInvocation) => (each.state === 'action' ? each.status : each.state === 'requirement' ? each.outcome.replace('_', ' ') : 'started');
const pick = (producer: Producer) => ({ item_index: producer.item_index ?? null, iteration_index: producer.iteration_index ?? null, attempt: producer.attempt });
const locator = (value: CardTypes.Locator) => fmtYaml(value).trim().replace(/\n\s*/g, ' ');
const sizeOf = (value: unknown) => fmtBytes((JSON.stringify(value) ?? '').length);
/** A long recorded id, shortened for a summary row; the whole id stays in its title. */
const shortId = (id: string | null | undefined) =>
  id ? (
    <span className="mono" title={id}>
      {fmtShortId(id)}
    </span>
  ) : undefined;

function fact(label: string, content: ReactNode) {
  return content ? (
    <div className="fact">
      <dt>{label}</dt>
      <dd>{content}</dd>
    </div>
  ) : null;
}

function refused(part: Part<unknown>, what: string) {
  if (part.state === 'empty')
    return (
      <p className="hint" data-part={what}>
        {part.reason}
      </p>
    );
  if (part.state !== 'populated')
    return (
      <div data-part={what}>
        <EmptyState state={part.state} title={`${what}: ${part.problem.title}`} problem={part.problem} />
      </div>
    );
  return null;
}

/** One accepted input declaration: an inline JSON value as its value, a file as its preview card, an Artifact as its Card and path, anything else as declared, with the way to a trace it names. */
function AcceptedInput({ base, slot, value, actions = {}, onaction }: { base: string; slot: string; value: unknown } & ActionProps) {
  const declared = value !== null && typeof value === 'object' ? (value as { kind?: unknown; value?: unknown; trace_id?: unknown; artifact?: unknown; path?: unknown }) : undefined;
  const trace = typeof declared?.trace_id === 'string' ? declared.trace_id : undefined;
  const open = actions['record.open'];
  if (declared?.kind === 'file' && typeof (declared as Partial<InputFile>).sha256 === 'string') return <InputFileCard base={base} slot={slot} file={declared as InputFile} />;
  if (declared?.kind === 'artifact' && declared.artifact !== null && typeof declared.artifact === 'object') {
    const artifact = declared.artifact as CardTypes.CardRef;
    const card = actions['card.open'];
    return (
      <div className="filecard" data-input-artifact={slot}>
        <div className="filecard-head">
          <span className="tag">{artifact.kind}</span>
          <span className="mono name">
            {artifact.name}@{artifact.version}
          </span>
          {typeof declared.path === 'string' && <span className="muted mono">{declared.path}</span>}
          <span className="push" />
          <button type="button" className="open" disabled={!onaction || card?.state === 'pending' || card?.state === 'unavailable'} title={fmtCardRef(artifact)} onClick={() => onaction?.({ name: 'card.open', input: { card_ref: artifact } })}>
            Open Card →
          </button>
        </div>
        <ActionNote state={card} />
      </div>
    );
  }
  return (
    <>
      <PayloadView value={declared?.kind === 'json' && 'value' in declared ? declared.value : (value ?? null)} />
      {trace && (
        <>
          <button type="button" className="open" disabled={!onaction || open?.state === 'pending' || open?.state === 'unavailable'} onClick={() => onaction?.({ name: 'record.open', input: { trace_id: trace } })}>
            Open trace {fmtShortId(trace)}
          </button>
          <ActionNote state={open} />
        </>
      )}
    </>
  );
}

const nodeHref = (base: string, node: string, members?: number) => `${base}/node?${new URLSearchParams({ node, ...(members ? { members: String(members) } : {}) })}`;

/** What an input node reads on its own: a session source's pinned members, or the accepted value when completed details do not carry it. */
function FetchedInput({ base, slot, members: offset, final, actions = {}, onaction }: { base: string; slot: string; members?: number; final: boolean } & ActionProps) {
  const { data } = useResource<NodeRead>(nodeHref(base, `input:${slot}`, offset), { keep: (read) => final && !read.problem, auto: true });
  return <InputRead base={base} slot={slot} data={data} actions={actions} onaction={onaction} />;
}

/** An input node's own read, from the host's load or {@link FetchedInput}; pending until it arrives. */
function InputRead({ base, slot, data, actions = {}, onaction }: { base: string; slot: string; data: NodeRead | undefined } & ActionProps) {
  const off = (name: string) => !onaction || actions[name]?.state === 'pending' || actions[name]?.state === 'unavailable';
  if (!data)
    return (
      <p className="hint" role="status">
        Reading input {slot}…
      </p>
    );
  if (data.problem) return <EmptyState state="error" title={`Input: ${data.problem.title}`} problem={data.problem} />;
  const members = data.members;
  if (members)
    return (
      <>
        {members.problem && (
          <p className="muted">
            Statuses unavailable: {members.problem.title} ({members.problem.code})
          </p>
        )}
        <ol className="members" aria-label={`Members of ${slot}`} start={members.offset + 1}>
          {members.page.map((member, index) => (
            <li key={index}>
              <button type="button" className="open" disabled={off('execution.open')} onClick={() => onaction?.({ name: 'execution.open', input: { execution_id: member.execution_id } })}>
                {member.execution_id}
              </button>
              {member.status !== undefined ? (
                <>
                  <StatusMark value={member.status} />
                  {member.verdict && <StatusMark value={member.verdict} badge />}
                </>
              ) : (
                !members.problem && <span className="muted">no retained execution</span>
              )}
            </li>
          ))}
        </ol>
        {members.total > members.page.length && (
          <p className="pager">
            <span className="muted">
              Members {members.offset + 1}–{members.offset + members.page.length} of {members.total}
            </span>
            <button type="button" className="open" disabled={off('execution.page') || members.offset === 0} onClick={() => onaction?.({ name: 'execution.page', input: { members: Math.max(0, members.offset - MEMBER_READS) } })}>
              Previous members
            </button>
            <button
              type="button"
              className="open"
              disabled={off('execution.page') || members.offset + members.page.length >= members.total}
              onClick={() => onaction?.({ name: 'execution.page', input: { members: members.offset + MEMBER_READS } })}
            >
              Next members
            </button>
          </p>
        )}
        <ActionNote state={actions['execution.open']} />
      </>
    );
  if (!data.inputs) return <p className="hint">No accepted value is recorded for this input.</p>;
  return refused(data.inputs, 'Accepted input') ?? <AcceptedInput base={base} slot={slot} value={data.inputs.state === 'populated' ? data.inputs.data : null} actions={actions} onaction={onaction} />;
}

/** A drift judgment with its binding's recorded history, read for this requirement alone. */
function DriftEvidence({ base, requirement, final, report, executionId }: { base: string; requirement: string; final: boolean; report: CardTypes.DriftReport; executionId: string }) {
  const { data } = useResource<NodeRead>(nodeHref(base, `req:${requirement}`), { keep: (read) => final && !read.problem, auto: true });
  const context: Part<DriftContext> | undefined = !data
    ? undefined
    : data.problem
      ? { state: 'error', problem: data.problem }
      : (data.drift ?? { state: 'empty', reason: 'No drift history was read for this requirement.' });
  return <DriftView report={report} context={context} executionId={executionId} />;
}

export function VerificationExecution({ executionId, base, result, selection, detailsOff = false, actions = {}, onaction, onselect, renderFrame = (_, body) => body }: VerificationExecutionProps) {
  /** The reason typed for each pending occurrence, by approval id. */
  const [reasons, setReasons] = useState<Record<string, string>>({});
  /** The occurrence the last decision was sent for: the host's answer belongs to it alone, whatever is selected since. */
  const [decidedFor, setDecidedFor] = useState<string>();
  /** The graph's share of the pipeline's width, and whether it takes all of it. */
  const [split, setSplit] = useState(48);
  const [expanded, setExpanded] = useState(false);
  /** The pipeline's left column: the node list, or the Verifier's graph. */
  const [mode, setMode] = useState<'list' | 'graph'>('list');
  const pipeline = useRef<HTMLDivElement>(null);
  /** Ends the splitter drag in progress, when there is one. */
  const endDrag = useRef<(() => void) | undefined>(undefined);
  useEffect(() => () => endDrag.current?.(), []);

  /**
   * What every row and the inspector look up by step or node, built once per
   * result: no row scans the invocations, steps or requirements again. Durations
   * and the longest of them come from the completed record alone, so one scale
   * serves every row and untimed nodes draw no bar.
   */
  const index = useMemo(() => {
    const loaded = result.state === 'populated' ? result.data : undefined;
    const graph = loaded?.definition.state === 'populated' ? loaded.definition.data.graph : undefined;
    const items = loaded?.invocations?.state === 'populated' ? loaded.invocations.data.items : [];
    const steps = (loaded?.details?.state === 'populated' ? loaded.details.data.outcome.steps : undefined) ?? [];
    const byStep = new Map<string, (typeof items)[number][]>();
    for (const item of items) {
      const group = byStep.get(item.producer.step_id);
      if (group) group.push(item);
      else byStep.set(item.producer.step_id, [item]);
    }
    const attempts = new Map([...byStep].map(([step, group]) => [step, attemptsOf(group, step)]));
    const durations = new Map<string, number>(steps.flatMap((step) => (Number.isFinite(step.duration_ms) ? [[`step:${step.id}`, step.duration_ms]] : [])));
    const judged = loaded?.status.result?.outcome.requirements ?? [];
    const last = new Map(judged.map((each) => [each.id, each]));
    /** Each requirement's own judgments, so a requirement's state reads only its own records. */
    const judgedBy = new Map<string, (typeof judged)[number][]>();
    for (const each of judged) {
      const own = judgedBy.get(each.id);
      if (own) own.push(each);
      else judgedBy.set(each.id, [each]);
    }
    /** Recorded state by node key. A step that recorded no invocation (a direct run records none) reads its completed record instead. */
    const states: Record<string, NodeState> | undefined = graph &&
      loaded && {
        ...executionStates(graph, loaded.status, items),
        ...Object.fromEntries(steps.filter((step) => !attempts.has(step.id)).map((step) => [`step:${step.id}`, { value: step.status }])),
      };
    return {
      attempts,
      byStep,
      judgedBy,
      kinds: new Map(graph ? [...graph.steps, ...graph.steps.flatMap((step) => step.requirements), ...graph.requirements].map((each) => [each.key, each.kind]) : []),
      records: new Map(steps.map((step) => [step.id, step])),
      durations,
      longest: Math.max(0, ...durations.values()),
      last,
      states,
    };
  }, [result]);
  const attemptsAt = (step: string) => index.attempts.get(step) ?? [];
  /**
   * One requirement's recorded state without the definition's states: given
   * only that requirement's judgments and invocations, so a row never scans
   * every judgment and invocation of the execution.
   */
  const requirementMark = (id: string): NodeState => {
    if (result.state !== 'populated') return { value: 'not judged' };
    const status = result.data.status;
    const own = status.result && { ...status.result, outcome: { ...status.result.outcome, requirements: index.judgedBy.get(id) ?? [] } };
    return requirementState({ ...status, result: own }, index.byStep.get(id) ?? [], id);
  };

  if (result.state === 'loading') return renderFrame('', <EmptyState state="loading" title={`Loading execution ${executionId}`} />);
  if (result.state === 'empty') return renderFrame('', null);
  if (result.state !== 'populated') return renderFrame('', <EmptyState state={result.state} problem={result.problem} />);

  const data = result.data;
  const status = data.status;
  const final = settled(status.status);
  const definition = data.definition.state === 'populated' ? data.definition.data : undefined;
  const graph = definition?.graph;
  const items = data.invocations?.state === 'populated' ? data.invocations.data.items : [];
  const outputs = data.publications?.state === 'populated' ? data.publications.data.items : [];
  const details = data.details?.state === 'populated' ? data.details.data : undefined;
  const completed = details?.outcome;
  const judgedAll = status.result?.outcome.requirements ?? [];
  const declared = graph ? graph.requirements.length + graph.steps.reduce((sum, step) => sum + step.requirements.length, 0) : 0;
  const judged = new Set(judgedAll.map((each) => each.id)).size;

  /** Steps that recorded an invocation, in recorded order; the only steps known when the definition is unavailable. */
  const ran = [...new Set(items.filter((each) => each.state !== 'requirement').map((each) => each.producer.step_id))];
  /** Every approval occurrence the execution reached, in step order, read from its status alone. */
  const approvals = status.approvals ?? [];
  /** Steps known without the definition: those that recorded an invocation, then those that reached an approval. */
  const reached = [...new Set([...ran, ...approvals.map((each) => each.step_id)])];
  /** Whether `step` of this unfinished execution waits for a decision. */
  const pending = new Set(approvals.flatMap((each) => (each.status === 'pending' ? [each.step_id] : [])));
  const awaiting = (step: string) => !final && pending.has(step);
  /** Inputs this unfinished execution started without and still waits for. */
  const missing = missingInputs(status);
  /** The inputs each task reports waiting for, by step or requirement ID. */
  const waits = inputWaits(status);
  /** Requirements judged in the result or by a settled invocation, each once, in recorded order; the only requirements known when the definition is unavailable. */
  const judgedIds = [...new Set([...judgedAll.map((each) => each.id), ...items.flatMap((each) => (each.state === 'requirement' ? [each.producer.step_id] : []))])];
  /** Waiting tasks known by no recorded invocation, approval or judgment; without the definition their kind is unknown. */
  const known = new Set([...reached, ...judgedIds]);
  const waitingOnly = [...waits.keys()].filter((task) => !known.has(task));

  const states = index.states;
  /** Every node in pipeline order: inputs, steps, then requirements. Prev and Next walk it. */
  const order = graph
    ? [...graph.inputs, ...graph.steps, ...graph.steps.flatMap((step) => step.requirements), ...graph.requirements].map((each) => each.key)
    : [...reached.map((step) => `step:${step}`), ...judgedIds.map((each) => `req:${each}`), ...waitingOnly.map((task) => `task:${task}`)];
  /** Where the pipeline opens: the first failed node, else the first step, else the first requirement. The inspector is never empty. */
  const firstFailed = states ? undefined : judgedAll.find((each) => each.outcome === 'failed');
  const failing = states ? order.find((key) => FAILED.includes(states[key]?.value ?? '')) : firstFailed && `req:${firstFailed.id}`;
  const opening = failing ?? order.find((key) => key.startsWith('step:')) ?? order.find((key) => key.startsWith('req:')) ?? order[0];
  // `none` is an explicit deselection: no node opens in its place.
  const node = selection.node === 'none' ? '' : selection.node?.includes(':') ? selection.node : (opening ?? '');
  const [type, id] = node.split(/:(.*)/s) as [keyof typeof WORDS | '', string];

  const review = details?.review ?? undefined;
  const reported = review?.state === 'selected' || review?.state === 'invalid' || review?.state === 'ambiguous';
  const reportValue = review?.state === 'selected' ? index.records.get(review.source.step)?.output : undefined;
  const report = (review?.state === 'selected' && review.source.item != null && Array.isArray(reportValue) ? reportValue[review.source.item] : reportValue) as unknown;
  const stepOutputs = (completed?.steps ?? []).filter((each) => each.output !== undefined);
  const requirementRows = graph ? [...graph.steps.flatMap((step) => step.requirements), ...graph.requirements] : judgedIds.map((each) => ({ key: `req:${each}`, id: each, kind: '', statement: '', step: undefined }));

  const tabs: { id: ExecutionTab; label: string; count?: number | string }[] = [
    ...(reported ? [{ id: 'review' as const, label: 'Review', ...(isReviewReport(report) ? { count: report.findings.length } : {}) }] : []),
    { id: 'pipeline', label: 'Pipeline' },
    ...(reported ? [] : [{ id: 'requirements' as const, label: 'Requirements', count: requirementRows.length }]),
    { id: 'artifacts', label: 'Artifacts & Outputs', count: `${outputs.length + stepOutputs.length}${data.publications?.state === 'populated' && data.publications.data.next_cursor ? '+' : ''}` },
  ];
  /** A link that names a tab opens it; one that names only a node opens the pipeline; otherwise the report when there is one. */
  const wanted = selection.tab ?? (selection.node === 'outputs' ? 'artifacts' : selection.node?.includes(':') ? 'pipeline' : reported ? 'review' : 'pipeline');
  const tab = tabs.some((each) => each.id === wanted) ? wanted : 'pipeline';

  /**
   * Open the report on `finding`. The link names the report itself, so a reload reads it again whether or not
   * the execution reviewed a pull request.
   */
  const toReview = (finding?: string) => onselect({ tab: 'review', node: 'report', finding });
  /** Show `next` in this tab, keeping the open finding, so a step opened from a finding can return to it. */
  const select = (next: ExecutionSelection) => onselect({ tab, finding: selection.finding, ...next });

  /** The authored block of the selected node, exactly as the spec carries it. */
  const block = (() => {
    if (!definition || !id) return undefined;
    const steps = definition.spec.steps ?? [];
    if (type === 'input') return definition.spec.inputs?.[id] === undefined ? undefined : { [id]: definition.spec.inputs[id] };
    if (type === 'step') return steps.find((step) => step.id === id);
    return [...(definition.spec.requirements ?? []), ...steps.flatMap((step) => step.requirements ?? [])].find((each) => each.id === id);
  })();

  const attempts = type === 'step' ? attemptsAt(id) : [];
  const attempt = attempts.find((each) => selection.producer && sameProducer(each.producer, selection.producer)) ?? attempts.at(-1);
  /** The invocation whose outputs the step shows: the one the link names, even when its record is on another invocation page, else the shown attempt. */
  const producer = type === 'step' ? (selection.producer ? { ...selection.producer, step_id: id } : attempt?.producer) : undefined;
  /** The publication the link names on this step: its summary on the shown publication page, else its own read, so no page hides it. */
  const chosen: Shown | undefined =
    type === 'step' && selection.output && selection.producer
      ? (outputs.find((each) => each.name === selection.output && sameProducer(each.producer, { ...selection.producer!, step_id: id })) ??
        (data.publication?.state === 'populated' ? { kind: data.publication.data.kind, name: data.publication.data.name, producer: data.publication.data.producer } : undefined))
      : undefined;
  /** `list` with the chosen publication, which it lacks when another page holds it. */
  const listed = (list: readonly Shown[]): readonly Shown[] => (!chosen || list.some((each) => each.name === chosen.name && sameProducer(each.producer, chosen.producer)) ? list : [...list, chosen]);
  /** The named publication's own refusal when no shown page holds its summary, so its failed read is never dropped with the card it would fill. */
  const unshown = chosen || !data.publication || !selection.output ? null : refused(data.publication, 'Output');
  const produced = producer ? listed(outputs.filter((each) => sameProducer(each.producer, producer))) : [];
  const artifacts = listed(outputs);
  const judgments = type === 'req' ? (index.judgedBy.get(id) ?? []) : [];
  /** Without a judgment in the result, the requirement's settled invocations are what was recorded of it. */
  const progress = type === 'req' && !judgments.length ? requirementAttempts(index.byStep.get(id) ?? [], id) : [];

  /** The check a requirement declares in the exact Verifier this execution ran, whole-Verifier or attached to a step. */
  const declaredCheck = (requirement: string) => [...(definition?.spec.requirements ?? []), ...(definition?.spec.steps ?? []).flatMap((step) => step.requirements ?? [])].find((each) => each.id === requirement)?.check;

  /** The exact Agent Card a requirement's check declares as its judge, when it names one rather than declaring the Agent inline. */
  function judge(requirement: string): CardTypes.CardRef | undefined {
    const check = declaredCheck(requirement);
    const agent = check?.kind === 'agent' ? check.agent : undefined;
    return typeof agent === 'object' && 'kind' in agent && agent.kind === 'Agent' && 'version' in agent ? (agent as CardTypes.CardRef) : undefined;
  }

  const act = (name: string) => actions[name];
  /** The host's answer to the last decision, shown once for the page. */
  const decided = actions['approval.decide'];
  const off = (name: string) => !onaction || act(name)?.state === 'pending' || act(name)?.state === 'unavailable';

  function decide(occurrence: CardTypes.ApprovalOccurrenceState, decision: CardTypes.ApprovalDecision) {
    if (off('approval.decide')) return;
    setDecidedFor(occurrence.approval_id);
    const reason = reasons[occurrence.approval_id]?.trim();
    onaction?.({ name: 'approval.decide', input: { execution_id: status.execution_id, approval_id: occurrence.approval_id, decision, ...(reason ? { reason } : {}) } });
  }

  /**
   * Drag the splitter: the graph's share follows the pointer, within bounds that keep both sides usable.
   * The splitter captures the pointer, so the drag ends on release, cancel, lost capture or unmount, whichever comes first.
   */
  function drag(event: PointerEvent<HTMLDivElement>) {
    event.preventDefault();
    const box = pipeline.current?.getBoundingClientRect();
    if (!box) return;
    endDrag.current?.();
    const handle = event.currentTarget;
    const pointer = event.pointerId;
    const ends = ['pointerup', 'pointercancel', 'lostpointercapture'] as const;
    const move = (at: globalThis.PointerEvent) => setSplit(Math.max(28, Math.min(70, Math.round(((at.clientX - box.left) / box.width) * 100))));
    const done = () => {
      endDrag.current = undefined;
      handle.removeEventListener('pointermove', move);
      for (const end of ends) handle.removeEventListener(end, done);
      if (handle.hasPointerCapture(pointer)) handle.releasePointerCapture(pointer);
    };
    handle.setPointerCapture(pointer);
    handle.addEventListener('pointermove', move);
    for (const end of ends) handle.addEventListener(end, done);
    endDrag.current = done;
  }

  function approval(each: CardTypes.ApprovalOccurrenceState) {
    const mine = decidedFor === each.approval_id;
    return (
      <div key={each.approval_id} className="approval" data-approval={each.approval_id}>
        <div className="approval-head">
          <span className="label">Human approval</span>
          <span data-approval-status>
            <StatusMark value={each.status === 'pending' ? 'waiting' : each.status} label={each.status === 'pending' ? 'pending' : undefined} badge />
          </span>
        </div>
        <p className="prose">{each.message}</p>
        <dl className="dkv">
          <dt>Occurrence</dt>
          <dd>{each.approval_id}</dd>
          <dt>For</dt>
          <dd>{[executionId, `step ${each.step_id}`, each.item == null ? '' : `item ${each.item}`, each.iteration == null ? '' : `iteration ${each.iteration}`].filter(Boolean).join(' · ')}</dd>
          {each.status === 'pending' && (
            <>
              <dt>Expires</dt>
              <dd>with this execution · at its deadline, on cancellation, or when newer work supersedes it</dd>
            </>
          )}
          {each.actor_id && (
            <>
              <dt>Decided</dt>
              <dd>
                {each.status} by {each.actor_id} at {each.decided_at}
                {each.reason ? ` · “${each.reason}”` : ''}
              </dd>
            </>
          )}
        </dl>
        {each.status === 'pending' &&
          !final &&
          (onaction && act('approval.decide')?.state !== 'unavailable' && act('approval.decide')?.state !== 'denied' ? (
            <>
              <label className="field">
                Reason (optional)
                <textarea rows={2} maxLength={4096} value={reasons[each.approval_id] ?? ''} onChange={(event) => setReasons({ ...reasons, [each.approval_id]: event.target.value })} disabled={off('approval.decide')} />
              </label>
              <div className="decide">
                <ActionButton variant="primary" label="Approve" disabled={off('approval.decide')} onClick={() => decide(each, 'approved')} />
                <ActionButton label="Reject" disabled={off('approval.decide')} onClick={() => decide(each, 'rejected')} />
                {mine && act('approval.decide')?.state === 'pending' && (
                  <span className="small muted" role="status">
                    Submitting for {each.approval_id}…
                  </span>
                )}
              </div>
            </>
          ) : act('approval.decide')?.state === 'denied' ? (
            <p className="note" data-viewer-note>
              You can read this approval. Approving or rejecting needs approve on this Verifier and read on its Repository.
            </p>
          ) : (
            <p className="note" data-viewer-note>
              You can read this approval. This view cannot submit a decision; open the execution in Wyrd to approve or reject.
            </p>
          ))}
      </div>
    );
  }

  /** One retained publication: what it is, where it came from, and its click-to-load preview. `linked` adds the way to its producing step. */
  const artifact = (each: Shown, linked: boolean) => {
    const named = selection.output === each.name && selection.node === `step:${each.producer.step_id}` && (!selection.producer || sameProducer(each.producer, selection.producer));
    return (
      <div key={`${each.producer.step_id}/${where(each.producer)}/${each.name}`} className="artifact" data-artifact={each.name}>
        <div className="artifact-head">
          <b className="mono">{each.name}</b>
          <span className="tag">{each.kind}</span>
          {each.speculation && each.speculation !== 'none' && <span className="tag">{each.speculation}</span>}
          <span className="muted mono small">
            {each.producer.step_id} · {where(each.producer)}
          </span>
          <span className="push" />
          {linked && (
            <button type="button" className="open" onClick={() => select({ tab: 'pipeline', node: `step:${each.producer.step_id}`, producer: pick(each.producer), output: each.name, view: 'artifacts' })}>
              Producer step →
            </button>
          )}
        </div>
        {named && data.publication && (data.publication.state !== 'populated' || data.publication.data.kind === 'json') ? (
          (refused(data.publication, 'Output') ?? <PayloadView value={data.publication.state === 'populated' && data.publication.data.kind === 'json' ? data.publication.data.value : null} />)
        ) : (
          <PublicationPreview base={base} summary={each} open={named && !data.publication} loaded={named && data.publication ? { publication: data.publication, ...(data.text && { text: data.text }) } : undefined} />
        )}
      </div>
    );
  };

  /** What completed details say when they hold nothing to draw here. */
  const readDetails = status.result ? (
    <button type="button" className="open" onClick={() => onselect({ ...selection, details: true })}>
      Read completed details
    </button>
  ) : null;
  const noDetails = data.details ? (
    refused(data.details, 'Completed details')
  ) : detailsOff ? (
    <p className="hint">Completed details are turned off for this link (details=0). {readDetails}</p>
  ) : (
    <p className="hint">Completed details were not read. {readDetails}</p>
  );

  const position = order.indexOf(node);
  const views: { id: InspectorView; label: string; count?: number }[] =
    type === 'step'
      ? [
          { id: 'output', label: 'Output' },
          { id: 'inputs', label: 'Inputs' },
          { id: 'artifacts', label: 'Artifacts', count: produced.length },
          { id: 'declaration', label: 'Declaration' },
        ]
      : [
          { id: 'output', label: type === 'req' ? 'Judgment' : type === 'input' ? 'Value / Preview' : 'Recorded' },
          { id: 'declaration', label: 'Declaration' },
        ];
  const wantedView = selection.view ?? (selection.output ? 'artifacts' : 'output');
  const view = views.some((each) => each.id === wantedView) ? wantedView : 'output';
  const declaration = block !== undefined ? <Code text={fmtYaml(block)} language="yaml" label="Declaration" /> : <p className="hint">{definition ? 'The Verifier declares nothing under this name.' : 'The declaration needs the Verifier definition, which is not available.'}</p>;

  /** A step the link does not name yet: selecting it reads its attempts and retained outputs. */
  const readStep = (
    <button type="button" className="open" onClick={() => select({ node })}>
      Read this step's invocations and outputs
    </button>
  );
  let content: ReactNode = null;
  if (type === 'step') {
    const record = index.records.get(id);
    const declaredStep = graph?.steps.find((each) => each.key === node);
    const feeds = (graph?.edges ?? []).filter((edge) => edge.target === node);
    content =
      view === 'output' ? (
        <>
          {record ? (
            <div className="field" data-details>
              <dl>
                {fact('Final status', <StatusMark value={record.status} />)}
                {fact('Attempts', String(record.attempts))}
                {fact('Duration', fmtDuration(record.duration_ms))}
                {fact('Reason', record.reason)}
                {fact('Tool calls', record.tool_calls?.length ? String(record.tool_calls.length) : undefined)}
              </dl>
              {record.output !== undefined ? (
                <PayloadView value={record.output} onreview={reported ? () => toReview(selection.finding) : undefined} />
              ) : (
                <p className="hint">The completed record contains no captured step output.</p>
              )}
            </div>
          ) : completed ? (
            <p className="hint">The completed record holds no entry for this step.</p>
          ) : !final ? (
            <p className="hint">{attempt ? `Recorded so far: ${recorded(attempt)}. ` : ''}A step's output is recorded when the execution completes.</p>
          ) : (
            noDetails
          )}
          {declaredStep && declaredStep.requirements.length > 0 && (
            <div className="field">
              <span className="label">Requirements on this step · {declaredStep.requirements.length}</span>
              <ul className="rows">
                {declaredStep.requirements.map((each) => (
                  <li key={each.key}>
                    <button type="button" className="open" onClick={() => select({ node: each.key })}>
                      {each.id}
                    </button>
                    {states?.[each.key] && <StatusMark value={states[each.key].value} label={states[each.key].word} />}
                    <span className="muted">{each.statement}</span>
                  </li>
                ))}
              </ul>
            </div>
          )}
        </>
      ) : view === 'inputs' ? (
        feeds.length ? (
          feeds.map((edge) => {
            const [from, name] = edge.source.split(/:(.*)/s);
            const upstream = index.records.get(name);
            const last = attemptsAt(name).at(-1);
            const published = last ? outputs.filter((each) => sameProducer(each.producer, last.producer)) : [];
            return (
              <div key={`${edge.source}/${edge.label ?? ''}`} className="feed" data-feed={edge.source}>
                <div className="artifact-head">
                  <span className="tag">{from === 'input' ? 'execution input' : 'step output'}</span>
                  <b className="mono">{name}</b>
                  {edge.label && <span className="muted mono small">as {edge.label}</span>}
                  <span className="push" />
                  <button type="button" className="open" onClick={() => select({ node: edge.source })}>
                    Open {from === 'input' ? 'input' : 'producer'} →
                  </button>
                </div>
                {from === 'input' ? (
                  completed?.evidence[name] !== undefined ? (
                    <Disclosure summary="Accepted value">
                      <AcceptedInput base={base} slot={name} value={completed.evidence[name]} actions={actions} onaction={onaction} />
                    </Disclosure>
                  ) : (
                    <p className="hint">{missing.includes(name) ? 'Not provided yet.' : 'Open the input to read its accepted value.'}</p>
                  )
                ) : (
                  <>
                    {upstream?.output !== undefined ? (
                      <Disclosure summary={`Output of ${name} · ${sizeOf(upstream.output)}`}>
                        <PayloadView value={upstream.output} onreview={reported ? () => toReview(selection.finding) : undefined} />
                      </Disclosure>
                    ) : (
                      <p className="hint">{completed ? 'No output of this step is captured.' : 'Its output is recorded when the execution completes.'}</p>
                    )}
                    {published.map((each) => artifact(each, false))}
                  </>
                )}
              </div>
            );
          })
        ) : (
          <p className="hint">{graph ? 'This step declares no input: it reads no execution input and no other step.' : 'Inputs need the Verifier definition, which is not available.'}</p>
        )
      ) : view === 'artifacts' ? (
        <>
          {unshown}
          {produced.map((each) => artifact(each, false))}
          {data.publications?.state === 'populated'
            ? !produced.length && !unshown && <p className="hint">{attempt ? 'This invocation retained no artifact. Its returned value is under Output.' : 'No invocation of this step is recorded, so it retained no artifact.'}</p>
            : data.publications
              ? refused(data.publications, 'Retained outputs')
              : !produced.length && readStep}
        </>
      ) : (
        <>
          {declaration}
          <div className="field">
            <span className="label">Invocation history · {attempts.length}</span>
            {attempts.length ? (
              <div className="scroll" role="region" aria-label={`Invocations of ${id}`} tabIndex={0}>
                <table>
                  <thead>
                    <tr>
                      <th>Invocation</th>
                      <th>Recorded</th>
                      <th>Disposition</th>
                      <th>Reason</th>
                    </tr>
                  </thead>
                  <tbody>
                    {attempts.map((each) => (
                      <tr key={where(each.producer)} data-producer={where(each.producer)} aria-selected={each === attempt}>
                        <td>
                          <button type="button" className="open" onClick={() => select({ node, producer: pick(each.producer), view })}>
                            {where(each.producer)}
                          </button>
                        </td>
                        <td>{recorded(each)}</td>
                        <td>{each.speculation === 'none' ? '—' : each.speculation}</td>
                        <td>{('reason' in each && each.reason) || '—'}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            ) : !data.invocations ? (
              readStep
            ) : data.invocations.state === 'empty' ? (
              <p className="hint">{data.invocations.reason}</p>
            ) : (
              data.invocations.state === 'populated' && <p className="hint">{final ? 'No invocation of this step was recorded.' : 'No invocation of this step is recorded yet.'}</p>
            )}
          </div>
          {record?.provenance && (
            <div className="field">
              <span className="label">Executed by</span>
              <Code text={fmtYaml(record.provenance)} language="yaml" />
            </div>
          )}
          {record?.tool_calls && record.tool_calls.length > 0 && (
            <Disclosure summary={`Tool calls · ${record.tool_calls.length}`}>
              <PayloadView value={record.tool_calls} />
            </Disclosure>
          )}
        </>
      );
  } else if (type === 'req') {
    const agent = judge(id);
    const check = declaredCheck(id);
    const records = completed?.requirements.filter((each) => each.id === id) ?? [];
    content =
      view === 'declaration' ? (
        <>
          {declaration}
          {records.map((each, index) => (
            <div key={index} className="field" data-details>
              {each.provenance && (
                <>
                  <span className="label">Executed by</span>
                  <Code text={fmtYaml(each.provenance)} language="yaml" />
                </>
              )}
              {each.tool_calls && each.tool_calls.length > 0 && (
                <Disclosure summary={`Tool calls · ${each.tool_calls.length}`}>
                  <PayloadView value={each.tool_calls} />
                </Disclosure>
              )}
            </div>
          ))}
        </>
      ) : (
        <>
          {agent && (
            <p className="judge">
              <span className="label">Judged by</span>
              <button type="button" className="open" disabled={off('card.open')} title={fmtCardRef(agent)} onClick={() => onaction?.({ name: 'card.open', input: { card_ref: agent } })}>
                {agent.name}@{agent.version}
              </button>
            </p>
          )}
          {judgments.length ? (
            judgments.map((each, index) => {
              const scope = [each.step ? `step ${each.step}` : '', each.item_index == null ? '' : `item ${each.item_index}`, each.iteration_index == null ? '' : `iteration ${each.iteration_index}`].filter(Boolean).join(' · ');
              return (
                <div key={index} className="judgment" data-outcome={each.outcome}>
                  <VerdictView judgment={each} check={check} onreview={reported ? () => toReview(selection.finding) : undefined} findings={isReviewReport(report) ? report.findings.length : undefined} />
                  {scope && (
                    <p className="hint">
                      Judged on {scope}.{' '}
                      {each.step && (
                        <button type="button" className="open" onClick={() => select({ node: `step:${each.step}` })}>
                          Open step →
                        </button>
                      )}
                    </p>
                  )}
                  {each.data && (
                    <div className="field">
                      <span className="label">Data</span>
                      <PayloadView value={each.data} />
                    </div>
                  )}
                  {each.citations && each.citations.length > 0 && (
                    <div className="field">
                      <span className="label">
                        Evidence · {each.citations.length} {each.citations.length === 1 ? 'citation' : 'citations'}
                      </span>
                      <ul className="cites flex flex-col gap-2">
                        {each.citations.map((cite, at) => (
                          <li key={at} className="border-l-2 border-[var(--evidence)] bg-[var(--surface-2)] px-3 py-2">
                            {cite.quote && <p className="m-0 mb-1 font-sans text-[13px] text-[var(--text)]">{cite.quote}</p>}
                            <span className="muted">
                              {cite.slot}
                              {cite.locator ? ` · ${locator(cite.locator)}` : ''}
                            </span>
                          </li>
                        ))}
                      </ul>
                    </div>
                  )}
                  {each.detail?.drift &&
                    (data.drift ? (
                      <DriftView report={each.detail.drift} context={data.drift} executionId={executionId} />
                    ) : (
                      <DriftEvidence base={base} requirement={each.id} final={final} report={each.detail.drift} executionId={executionId} />
                    ))}
                </div>
              );
            })
          ) : progress.length ? (
            progress.map((each) => {
              const outcome: string = each.state === 'requirement' ? each.outcome : 'status' in each && typeof each.status === 'string' ? each.status : 'started';
              return (
                <div key={where(each.producer)} className="judgment" data-outcome={outcome} data-producer={where(each.producer)}>
                  <dl>
                    {fact('Outcome', <StatusMark value={outcome} />)}
                    {fact('Reason', 'reason' in each ? each.reason : undefined)}
                    {fact('Invocation', where(each.producer))}
                    {fact('Disposition', each.speculation === 'none' ? undefined : each.speculation)}
                  </dl>
                </div>
              );
            })
          ) : (
            <p className="hint">{final ? 'No judgment of this requirement was recorded.' : 'Not judged yet.'}</p>
          )}
        </>
      );
  } else if (type === 'input') {
    const readers = [...waits].filter(([, slots]) => slots.includes(id)).map(([task]) => (graph?.requirements.some((each) => each.id === task) ? `${task} is judged` : `${task} starts`));
    const source = status.group?.sources?.[id] !== undefined;
    /** The host already read this input: its member page, or its accepted value. */
    const loadedInput: NodeRead | undefined = source ? data.members && { members: data.members } : data.inputs && { inputs: data.inputs };
    content =
      view === 'declaration' ? (
        declaration
      ) : (
        <>
          {missing.includes(id) && (
            <p className="note box waitnote" data-waiting-input>
              Not provided yet. The execution started without it{readers.length ? `; ${readers.join(' and ')} when it arrives` : ''}.
            </p>
          )}
          {!source && completed?.evidence[id] !== undefined ? (
            <AcceptedInput base={base} slot={id} value={completed.evidence[id]} actions={actions} onaction={onaction} />
          ) : (
            !missing.includes(id) &&
            (loadedInput ? (
              <InputRead base={base} slot={id} data={loadedInput} actions={actions} onaction={onaction} />
            ) : (
              <FetchedInput key={`${id}/${selection.members ?? 0}`} base={base} slot={id} members={selection.members} final={final} actions={actions} onaction={onaction} />
            ))
          )}
        </>
      );
  }

  const inspector = type ? (
    <section className="inspector" aria-label={`${WORDS[type]} ${id}`} data-inspect={node}>
      {/* One row: the node's name, its views and the stepper. Its kind and state are on its row in the list or graph. */}
      <header className="insp-head [&>.tabs]:mr-auto [&>.tabs]:self-stretch [&>.tabs]:border-b-0!">
        <div className="insp-title">
          <h2 title={id}>{id}</h2>
        </div>
        {type !== 'task' && <Tabs small label={`${WORDS[type]} ${id}`} tabs={views} value={view} onChange={(next) => select({ node, producer: selection.producer, output: next === 'artifacts' ? selection.output : undefined, view: next })} />}
        <span className="stepper" role="group" aria-label="Walk the pipeline">
          <span className="muted small mono at">
            {position + 1} / {order.length}
          </span>
          <button type="button" className="tool" aria-label="Previous node" disabled={position <= 0} title={position > 0 ? order[position - 1] : undefined} onClick={() => select({ node: order[position - 1] })}>
            ↑
          </button>
          <button type="button" className="tool" aria-label="Next node" disabled={position < 0 || position >= order.length - 1} title={order[position + 1]} onClick={() => select({ node: order[position + 1] })}>
            ↓
          </button>
        </span>
      </header>
      {type === 'step' && approvals.filter((each) => each.step_id === id).map(approval)}
      {type !== 'input' && waits.has(id) && !attempts.length && (
        <p className="note box waitnote" data-waiting-input>
          Waiting for input <b className="mono">{waits.get(id)?.join(', ')}</b>. The execution started without it; this {type === 'req' ? 'requirement is judged' : type === 'step' ? 'step starts' : 'task runs'} when the evidence is provided. Nothing here is judged
          until then.
        </p>
      )}
      {type !== 'task' && (
        <>
          <div className="insp-body" role="tabpanel" data-view={view}>
            {attempts.length > 1 && attempt && (
              <label className="attempt">
                <span className="label">Invocation</span>
                <select
                  aria-label={`Invocation of ${id}`}
                  value={where(attempt.producer)}
                  onChange={(event) => {
                    const next = attempts.find((each) => where(each.producer) === event.target.value);
                    if (next) select({ node, producer: pick(next.producer), view });
                  }}
                >
                  {attempts.map((each) => (
                    <option key={where(each.producer)} value={where(each.producer)}>
                      {where(each.producer)} · {recorded(each)}
                    </option>
                  ))}
                </select>
                <span className="muted small">{attempts.length} recorded</span>
              </label>
            )}
            {content}
          </div>
        </>
      )}
      <ActionNote state={act('card.open')} />
    </section>
  ) : (
    <section className="inspector" aria-label="Inspector">
      <p className="hint">{final ? 'This execution recorded no input, step or requirement to inspect.' : 'Nothing is recorded yet. Refresh to read the execution again.'}</p>
    </section>
  );

  const { durations, longest } = index;
  const GROUP_WORDS = { input: 'Inputs', step: 'Steps', req: 'Requirements', task: 'Waiting tasks' } as const;
  const markOf = (key: string): { value: string; word?: string } | undefined => {
    const [kindOf, name] = key.split(/:(.*)/s) as [keyof typeof WORDS, string];
    if (kindOf === 'step' && awaiting(name)) return { value: 'awaiting_approval' };
    if (states?.[key]) return states[key];
    if (kindOf === 'req') return requirementMark(name);
    if (kindOf === 'task') return { value: 'awaiting_input' };
    const last = kindOf === 'step' ? attemptsAt(name).at(-1) : undefined;
    return last ? { value: recorded(last) } : undefined;
  };
  const kindLabel = (key: string) => index.kinds.get(key) || (key.startsWith('req:') ? 'requirement' : key.split(':')[0]);
  /** Up and Down walk the list as Prev and Next do, keeping focus on the selected row. */
  const walk = (event: KeyboardEvent<HTMLDivElement>) => {
    const step = event.key === 'ArrowDown' ? 1 : event.key === 'ArrowUp' ? -1 : 0;
    const next = step && position >= 0 ? order[position + step] : undefined;
    if (!next) return;
    event.preventDefault();
    event.currentTarget.querySelectorAll<HTMLElement>('[role="option"]')[position + step]?.focus();
    select({ node: next });
  };
  /** The grouped list, built only while it is the pipeline's view. */
  function nodeList() {
    if (!order.length) return <p className="hint">{final ? 'This execution recorded no input, step or requirement.' : 'Nothing is recorded yet. Refresh to read the execution again.'}</p>;
    return (
      <div className="nodes" role="listbox" aria-label="Pipeline nodes" onKeyDown={walk}>
        {order.map((key, at) => {
          const [kindOf, name] = key.split(/:(.*)/s) as [keyof typeof GROUP_WORDS, string];
          const heading = at === 0 || !order[at - 1].startsWith(`${kindOf}:`);
          const mark = markOf(key);
          const ms = durations.get(key);
          return (
            <div key={key} role="presentation">
              {heading && (
                <div className="nodes-head" role="presentation">
                  <span>{GROUP_WORDS[kindOf]}</span>
                  <span>State</span>
                  <span className="axis">{kindOf === 'step' && longest > 0 ? <>0 – {fmtDuration(longest)}</> : null}</span>
                  <span className="num">Time</span>
                </div>
              )}
              <button type="button" role="option" className="node" aria-selected={key === node} onClick={() => select({ node: key })}>
                <span className="nm" title={name}>
                  {name} <span className="muted small">{kindLabel(key)}</span>
                </span>
                <span>{mark ? <StatusMark value={mark.value} label={mark.word} /> : <span className="muted small">not recorded</span>}</span>
                <span className="track" aria-hidden="true">
                  {ms !== undefined && longest > 0 && <i style={{ width: `${Math.max(1, (ms / longest) * 100)}%` }} />}
                </span>
                <span className="num mono small">{ms !== undefined ? fmtDuration(ms) : '—'}</span>
              </button>
            </div>
          );
        })}
      </div>
    );
  }

  const invocations = data.invocations?.state === 'populated' ? data.invocations.data : undefined;
  const pull = status.pull_request;
  const repository = data.review?.repository ?? (status.result?.subject.kind === 'Repository' ? status.result.subject.name : undefined);
  const generation = data.review?.generation;
  const delivery = status.github_delivery;

  return renderFrame(
    `${order.length} nodes${id ? ` · ${id}` : ''}`,
    <div className="execution" data-frame>
      <section className="xhead" aria-label="Execution">
        <div className="xtitle">
          <h1 title={`Execution ${status.execution_id}`}>{definition?.ref.name ?? status.result?.verifier.name ?? 'Execution'}</h1>
          {status.result && (
            <span className="muted small" title={fmtCardRef(status.result.subject)}>
              judging{' '}
              <span className="text-[var(--text)]">
                {status.result.subject.name} @ {status.result.subject.version}
              </span>
            </span>
          )}
          <span className="muted mono small">execution {fmtShortId(status.execution_id)}</span>
        </div>
        <dl className="summary">
          <div className="fact">
            <dt>Status</dt>
            <dd data-execution-status={status.status}>
              <StatusMark value={status.status} badge />
              {missing.length > 0 && (
                <span className="tag" data-blocked="awaiting_input">
                  waiting for input <b>{missing.join(', ')}</b>
                </span>
              )}
              {!final && approvals.some((each) => each.status === 'pending') && (
                <span className="tag" data-blocked="awaiting_approval">
                  waiting for approval
                </span>
              )}
            </dd>
          </div>
          <div className="fact">
            <dt>Verdict</dt>
            <dd data-verdict={status.result?.outcome.verdict ?? ''}>{status.result ? <StatusMark value={status.result.outcome.verdict} badge /> : <span className="muted">{final ? 'no recorded verdict' : 'none while running'}</span>}</dd>
          </div>
          {definition && fact('Judged', `${judged} of ${declared} requirements`)}
          <div className="fact">
            <dt>Verifier</dt>
            <dd>
              {!definition ? (
                <span className="muted">not available</span>
              ) : !onaction || act('card.open')?.state === 'unavailable' ? (
                <span title={fmtCardRef(definition.ref)}>{definition.ref.name}</span>
              ) : (
                <button type="button" className="open" disabled={off('card.open')} title={fmtCardRef(definition.ref)} onClick={() => onaction?.({ name: 'card.open', input: { card_ref: definition.ref } })}>
                  {definition.ref.name}
                </button>
              )}
            </dd>
          </div>
          {pull ? (
            <div className="fact">
              <dt>Pull request</dt>
              <dd>
                {repository ? (
                  <button
                    type="button"
                    className="open"
                    disabled={off('pull_request.open')}
                    title={generation ? `Open review ${generation}` : 'Open its reviews'}
                    onClick={() => onaction?.({ name: 'pull_request.open', input: { repository, number: pull.number, host: pull.host, repository_id: pull.repository_id, ...(generation ? { generation } : {}) } })}
                  >
                    {repository}#{pull.number}
                  </button>
                ) : (
                  `#${pull.number}`
                )}{' '}
                <span className="muted mono">@ {pull.head.sha.slice(0, 7)}</span>
              </dd>
            </div>
          ) : (
            fact('Run', shortId(status.result?.run_id))
          )}
          {delivery && (
            <div className="fact">
              <dt>GitHub</dt>
              <dd data-github-delivery={delivery.status} title={delivery.problems?.map((problem) => `${problem.finding}: ${ANCHOR_PROBLEMS[problem.reason]}`).join('\n')}>
                <StatusMark value={delivery.status} label={delivery.status === 'pending' ? 'pending' : undefined} />
                {delivery.reason && <span className="muted"> {DELIVERY_REASONS[delivery.reason]}</span>}
                {delivery.problems && delivery.problems.length > 0 && <span className="muted"> · {delivery.problems.length} in summary only</span>}
              </dd>
            </div>
          )}
          {fact('Session', shortId(status.group_id))}
          {fact('Owner Card', shortId(status.owner_card_uid))}
        </dl>
        {status.error && (
          <p className="failure" role="note" aria-label="Execution error">
            <span aria-hidden="true">✕</span> <strong>Execution error</strong> {status.error.code}: {status.error.message}
          </p>
        )}
        {definition?.spec.description && (
          <p className="description" title={definition.spec.description}>
            {definition.spec.description}
          </p>
        )}
        <ActionNote state={act('pull_request.open')} />
      </section>
      {decided?.state === 'success' ? (
        <p className="banner ok" role="status" data-decision-notice>
          {decided.message}
        </p>
      ) : decided?.state === 'error' || decided?.state === 'denied' ? (
        <p className="banner warn" role="status" data-decision-notice>
          {decided.problem.title} <span className="mono small muted">{decided.problem.code}</span>
        </p>
      ) : null}

      {/* The views, then the pipeline's own List and Graph, in one row above the work area. */}
      <div className="flex flex-none items-center border-b border-[var(--border-soft)] pr-3 pl-2 [&>.tabs]:self-stretch [&>.tabs]:border-b-0! [&>.tabs:first-child>button]:p-2!">
        <Tabs label="Execution views" tabs={tabs} value={tab} onChange={(next) => onselect({ ...selection, tab: next, ...(next === 'artifacts' && !data.publications ? { node: 'outputs' } : {}) })} />
        {tab === 'pipeline' && (
          <span className="ml-auto [&>.tabs]:border-b-0!">
            <Tabs small label="Pipeline view" tabs={[{ id: 'list', label: 'List' }, { id: 'graph', label: 'Graph' }]} value={mode} onChange={setMode} />
          </span>
        )}
      </div>

      {tab === 'review' && details && (
        <CodeReviewReport
          base={base}
          details={details}
          finding={selection.finding}
          feedbackCursor={selection.feedback}
          delivery={
            delivery && (
              <span className="tag" data-github-delivery={delivery.status} title={delivery.reason ? DELIVERY_REASONS[delivery.reason] : undefined}>
                GitHub delivery <b>{delivery.status.replaceAll('_', ' ')}</b>
              </span>
            )
          }
          actions={actions}
          onaction={onaction}
          onfinding={toReview}
          onstep={(step) => onselect({ tab: 'pipeline', node: `step:${step}`, finding: selection.finding, details: true })}
        />
      )}

      {tab === 'pipeline' && (
        <>
          {selection.finding && reported && (
            <p className="hint">
              <button type="button" className="open" onClick={() => toReview(selection.finding)}>
                ← Back to finding {selection.finding}
              </button>
            </p>
          )}
          <div className="pipeline" ref={pipeline} data-expanded={expanded && mode === 'graph' ? 'true' : undefined} style={{ '--split': `${split}%` } as CSSProperties}>
            <div className="pipe-graph">
              {mode === 'list' ? (
                nodeList()
              ) : graph && states ? (
                <VerifierGraph
                  key={`${fmtCardRef(definition.ref)}/${expanded}`}
                  graph={graph}
                  states={states}
                  selected={node}
                  onSelect={(key) => select({ node: key || 'none' })}
                  tools={
                    <button type="button" className="tool" aria-pressed={!expanded} title="Toggle stacked full-width or side-by-side layout" onClick={() => setExpanded(!expanded)}>
                      {expanded ? 'Side-by-side' : 'Stack'}
                    </button>
                  }
                />
              ) : (
                <Panel title="Graph" note="The Verifier this execution ran">
                  {refused(data.definition, 'Verifier definition')}
                  {order.length > 0 && (
                    <div className="recorded" role="group" aria-label="Recorded without the definition">
                      <p className="hint">Recorded requirements and invocations stay selectable. Declared order and edges need the definition.</p>
                      {judgedIds.map((requirement) => {
                        const mark = requirementMark(requirement);
                        return (
                          <button key={requirement} type="button" className="tool" aria-pressed={node === `req:${requirement}`} onClick={() => select({ node: `req:${requirement}` })}>
                            <span className="label">Requirement</span> {requirement} <span className="muted">{mark.word ?? mark.value.replace('_', ' ')}</span>
                          </button>
                        );
                      })}
                      {reached.map((step) => {
                        const last = attemptsAt(step).at(-1);
                        return (
                          <button key={step} type="button" className="tool" aria-pressed={node === `step:${step}`} onClick={() => select({ node: `step:${step}` })}>
                            <span className="label">Step</span> {step} {awaiting(step) ? <StatusMark value="awaiting_approval" /> : last ? <span className="muted">{recorded(last)}</span> : null}
                          </button>
                        );
                      })}
                      {waitingOnly.map((task) => (
                        <button key={task} type="button" className="tool" aria-pressed={node === `task:${task}`} onClick={() => select({ node: `task:${task}` })}>
                          <span className="label">Task</span> {task} <StatusMark value="awaiting_input" /> <b className="mono">{waits.get(task)?.join(', ')}</b>
                        </button>
                      ))}
                    </div>
                  )}
                </Panel>
              )}
              {data.invocations && refused(data.invocations, 'Recorded progress')}
              {invocations && invocations.history.pending + invocations.history.failed > 0 && (
                <p className="hint" data-part="history">
                  {invocations.history.pending + invocations.history.failed} history events are not yet retained; recorded progress and outputs are current.
                </p>
              )}
              {invocations?.next_cursor && (
                <p className="hint">
                  Showing {invocations.items.length} recorded invocation attempts; states above cover this page only.{' '}
                  <button type="button" className="open" disabled={off('execution.page')} onClick={() => onaction?.({ name: 'execution.page', input: { invocations: invocations.next_cursor } })}>
                    Next page of recorded progress
                  </button>
                </p>
              )}
              {final && !completed && noDetails}
            </div>
            <div className="splitter" role="separator" aria-orientation="vertical" aria-label="Resize the graph and the inspector" onPointerDown={drag} />
            <div className="pipe-inspector">{inspector}</div>
          </div>
        </>
      )}

      {tab === 'requirements' && (
        <Panel title="Requirements" note={definition ? `${judged} of ${declared} judged` : 'Recorded judgments'}>
          {requirementRows.length ? (
            <div className="scroll flush" role="region" aria-label="Requirements" tabIndex={0}>
              <table>
                <thead>
                  <tr>
                    <th>Requirement</th>
                    <th>Outcome</th>
                    <th>Check</th>
                    <th>On</th>
                    <th>Statement</th>
                    <th>Reason</th>
                  </tr>
                </thead>
                <tbody>
                  {requirementRows.map((each) => {
                    const mark = states?.[each.key] ?? requirementMark(each.id);
                    const last = index.last.get(each.id);
                    return (
                      <tr key={each.key} data-requirement={each.id}>
                        <td>
                          <button type="button" className="open" onClick={() => onselect({ tab: 'pipeline', node: each.key })}>
                            {each.id}
                          </button>
                        </td>
                        <td>
                          <StatusMark value={mark.value} label={mark.word} />
                        </td>
                        <td>{each.kind || '—'}</td>
                        <td>{each.step ?? 'whole Verifier'}</td>
                        <td className="wrap">{each.statement || last?.statement || '—'}</td>
                        <td className="wrap">{last?.reason || '—'}</td>
                      </tr>
                    );
                  })}
                </tbody>
              </table>
            </div>
          ) : (
            <p className="hint">{definition ? 'This Verifier declares no requirement.' : 'No requirement is recorded yet.'}</p>
          )}
        </Panel>
      )}

      {tab === 'artifacts' && (
        <>
          <Panel title="Retained artifacts" note="Every publication, with the invocation that produced it. Previews load when asked for.">
            {unshown}
            {artifacts.map((each) => artifact(each, true))}
            {data.publications?.state === 'populated'
              ? !artifacts.length && !unshown && <p className="hint">No artifact is retained for this execution.</p>
              : data.publications
                ? refused(data.publications, 'Retained outputs')
                : !artifacts.length && (
                    <button type="button" className="open" onClick={() => onselect({ ...selection, tab: 'artifacts', node: 'outputs' })}>
                      Read retained outputs
                    </button>
                  )}
            {data.publications?.state === 'populated' && data.publications.data.next_cursor && (
              <button type="button" className="open more" disabled={off('execution.page')} onClick={() => onaction?.({ name: 'execution.page', input: { publications: data.publications?.state === 'populated' ? data.publications.data.next_cursor : undefined } })}>
                Next page of artifacts
              </button>
            )}
          </Panel>
          <Panel title="Step outputs" note="Each completed step's returned value, separate from its publications">
            {stepOutputs.length
              ? stepOutputs.map((step) => (
                  <div key={step.id} className="artifact" data-step-output={step.id}>
                    <div className="artifact-head">
                      <b className="mono">{step.id}</b>
                      <StatusMark value={step.status} />
                      <span className="muted small">{sizeOf(step.output)}</span>
                      <span className="push" />
                      <button type="button" className="open" onClick={() => onselect({ tab: 'pipeline', node: `step:${step.id}` })}>
                        Open step →
                      </button>
                    </div>
                    <Disclosure summary="Value">
                      <PayloadView value={step.output} onreview={reported ? () => toReview(selection.finding) : undefined} />
                    </Disclosure>
                  </div>
                ))
              : (completed && <p className="hint">No completed step captured an output.</p>) || noDetails}
          </Panel>
        </>
      )}
      <ActionNote state={act('execution.page')} />
    </div>
  );
}
