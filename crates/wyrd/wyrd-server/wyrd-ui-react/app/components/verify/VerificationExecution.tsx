/**
 * React port of `VerificationExecution.svelte`.
 *
 * One exact verification execution: its lifecycle status beside its verdict,
 * the graph of the Verifier it ran marked with recorded state, and an
 * inspector for the selected step, requirement, input or retained output.
 * Every part renders or refuses on its own; a refused part never hides
 * another. Selection, paging, opening and cancelling are host actions.
 */
import { useState, type ReactNode } from 'react';
import type { CardTypes } from 'wyrd-ai';
import type { ActionProps } from 'wyrd-ai-ui/contract';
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
  type Part,
  type VerificationExecutionProps,
} from 'wyrd-ai-ui/execution';
import { fmtBytes, fmtCardRef, fmtDuration, fmtShortId, fmtYaml } from 'wyrd-ai-ui/format';
import type { ExecutionInput } from 'wyrd-ai-ui/loaders';
import { CodeReviewReport } from './CodeReviewReport';
import { ActionButton, ActionNote, Code, EmptyState, Panel, StatusMark } from './parts';
import { VerifierGraph } from './VerifierGraph';

type Selection = Pick<ExecutionInput, 'node' | 'producer' | 'output' | 'details' | 'finding'>;
type Producer = CardTypes.Producer;

const DRIFT_WORDS: Record<CardTypes.DriftVerdict, string> = { NoDrift: 'no drift', Drift: 'drift', Inconclusive: 'inconclusive' };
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
/** The most characters of one JSON or text value a preview draws. */
const PREVIEW = 65_536;

const where = (producer: Producer) =>
  [producer.item_index == null ? '' : `item ${producer.item_index}`, producer.iteration_index == null ? '' : `iteration ${producer.iteration_index}`, `attempt ${producer.attempt}`].filter(Boolean).join(' · ');
const recorded = (each: CardTypes.ExecutionInvocation) => (each.state === 'action' ? each.status : each.state === 'requirement' ? each.outcome.replace('_', ' ') : 'started');
const pick = (producer: Producer) => ({ item_index: producer.item_index ?? null, iteration_index: producer.iteration_index ?? null, attempt: producer.attempt });
const locator = (value: CardTypes.Locator) => fmtYaml(value).trim().replace(/\n\s*/g, ' ');

/** A value as bounded JSON text; `cut` says how much was left out. */
function bounded(value: unknown) {
  const whole = typeof value === 'string' ? value : (JSON.stringify(value, null, 2) ?? 'null');
  return { text: whole.slice(0, PREVIEW), cut: Math.max(0, whole.length - PREVIEW) };
}

function value(label: string, content: unknown, code = typeof content !== 'string') {
  const shown = bounded(content);
  return (
    <div className="field">
      <span className="label">{label}</span>
      {/* A value is shown as JSON; text marked as code is YAML this page formatted. */}
      {code ? <Code text={shown.text} language={typeof content === 'string' ? 'yaml' : 'json'} /> : <pre>{shown.text}</pre>}
      {shown.cut > 0 && (
        <p className="hint">
          Preview stops at {fmtBytes(PREVIEW)}; {fmtBytes(shown.cut)} more is retained.
        </p>
      )}
    </div>
  );
}

function fact(label: string, text: string | null | undefined) {
  return text ? (
    <div className="fact">
      <dt>{label}</dt>
      <dd>{text}</dd>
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

export function VerificationExecution({ input, result, actions = {}, onaction }: VerificationExecutionProps & ActionProps) {
  // The host owns selection through `input`; a choice shows at once and holds until the host answers with new props.
  const [chosen, setChosen] = useState<{ readonly from: ExecutionInput; readonly value: Selection }>();
  /** The reason typed for each pending occurrence, by approval id. */
  const [reasons, setReasons] = useState<Record<string, string>>({});
  /** The occurrence the last decision was sent for: the host's answer belongs to it alone, whatever is selected since. */
  const [decidedFor, setDecidedFor] = useState<string>();

  // While the host is still answering a selection, an older answer arriving does not replace the newer choice.
  const selection: Selection =
    chosen && (chosen.from === input || actions['execution.select']?.state === 'pending') ? chosen.value : { node: input.node, producer: input.producer, output: input.output, details: input.details, finding: input.finding };
  /** Whether the loaded selection-specific parts (output body, members, accepted input, drift context) belong to the selection shown. */
  const current =
    selection.node === input.node &&
    selection.output === input.output &&
    selection.finding === input.finding &&
    !selection.producer === !input.producer &&
    (!selection.producer || !input.producer || sameProducer({ step_id: '', ...selection.producer }, input.producer));
  const loaded = current && result.state === 'populated' ? result.data : undefined;
  /** Show `next`, keeping completed details and the open finding unless it names its own, so a step opened from a finding can return to it. */
  function select(next: Selection) {
    const chosenValue = Object.fromEntries(Object.entries({ details: selection.details, finding: selection.finding, ...next }).filter(([, each]) => each !== undefined && each !== false)) as Selection;
    setChosen({ from: input, value: chosenValue });
    onaction?.({ name: 'execution.select', input: chosenValue });
  }

  if (result.state === 'loading') return <EmptyState state="loading" title={`Loading execution ${input.executionId}`} />;
  if (result.state === 'empty') return null;
  if (result.state !== 'populated') return <EmptyState state={result.state} problem={result.problem} />;

  const data = result.data;
  const status = data.status;
  const definition = data.definition.state === 'populated' ? data.definition.data : undefined;
  const items = data.invocations?.state === 'populated' ? data.invocations.data.items : [];
  const outputs = data.publications?.state === 'populated' ? data.publications.data.items : [];
  const states = definition ? executionStates(definition.graph, status, items) : undefined;
  const declared = definition ? definition.graph.requirements.length + definition.graph.steps.reduce((sum, step) => sum + step.requirements.length, 0) : 0;
  const judged = new Set(status.result?.outcome.requirements.map((each) => each.id)).size;
  const [type, id] = (selection.node ?? '').split(/:(.*)/s) as [keyof typeof WORDS | 'outputs' | 'report' | '', string];

  /** The authored block of the selected node, exactly as the spec carries it. */
  const block = (() => {
    if (!definition || !id) return undefined;
    const steps = definition.spec.steps ?? [];
    if (type === 'input') return definition.spec.inputs?.[id] === undefined ? undefined : { [id]: definition.spec.inputs[id] };
    if (type === 'step') return steps.find((step) => step.id === id);
    return [...(definition.spec.requirements ?? []), ...steps.flatMap((step) => step.requirements ?? [])].find((each) => each.id === id);
  })();

  /** Steps that recorded an invocation, in recorded order; the only steps known when the definition is unavailable. */
  const ran = [...new Set(items.filter((each) => each.state !== 'requirement').map((each) => each.producer.step_id))];
  /** Every approval occurrence the execution reached, in step order, read from its status alone. */
  const approvals = status.approvals ?? [];
  /** Steps known without the definition: those that recorded an invocation, then those that reached an approval. */
  const reached = [...new Set([...ran, ...approvals.map((each) => each.step_id)])];
  /** Whether `step` of this unfinished execution waits for a decision. */
  const awaiting = (step: string) => !settled(status.status) && approvals.some((each) => each.step_id === step && each.status === 'pending');
  /** Inputs this unfinished execution started without and still waits for. */
  const missing = missingInputs(status);
  /** The inputs each task reports waiting for, by step or requirement ID. */
  const waits = inputWaits(status);
  /** Requirements judged in the result or by a settled invocation, each once, in recorded order; the only requirements known when the definition is unavailable. */
  const judgedIds = [...new Set([...(status.result?.outcome.requirements.map((each) => each.id) ?? []), ...items.flatMap((each) => (each.state === 'requirement' ? [each.producer.step_id] : []))])];
  /** Waiting tasks known by no recorded invocation, approval or judgment; without the definition their kind is unknown. */
  const waitingOnly = [...waits.keys()].filter((task) => !reached.includes(task) && !judgedIds.includes(task));
  const attempts = type === 'step' ? attemptsOf(items, id) : [];
  const attempt = attempts.find((each) => selection.producer && sameProducer(each.producer, selection.producer)) ?? attempts.at(-1);
  const produced = attempt ? outputs.filter((each) => sameProducer(each.producer, attempt.producer)) : [];
  const judgments = type === 'req' ? (status.result?.outcome.requirements.filter((each) => each.id === id) ?? []) : [];
  /** Without a judgment in the result, the requirement's settled invocations are what was recorded of it. */
  const progress = type === 'req' && !judgments.length ? requirementAttempts(items, id) : [];
  const completed = data.details?.state === 'populated' ? data.details.data.outcome : undefined;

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

  function drift(report: CardTypes.DriftReport, requirement: string) {
    const check = declaredCheck(requirement);
    const context = loaded?.drift;
    const history = context?.state === 'populated' ? context.data.history : [];
    const features = Object.values(report.features).sort((a, b) => Number(b.verdict === 'Drift') - Number(a.verdict === 'Drift') || a.feature.localeCompare(b.feature));
    return (
      <div className="field" data-drift>
        <span className="label">Drift</span>
        <dl>
          {fact('Method', report.method)}
          {fact('Recorded verdict', DRIFT_WORDS[report.verdict])}
          {context?.state === 'populated' && fact('Window', context.data.window_start && context.data.window_end ? `${context.data.window_start} → ${context.data.window_end}` : 'no window recorded')}
        </dl>
        {context && refused(context, 'Window and history')}
        {/* The baseline is what the exact Verifier declares; a current Card status is never read for it. */}
        {check?.kind === 'drift' && <div data-declared>{value('Declared baseline and condition', fmtYaml({ signal: check.signal, ...(check.profile ? { profile: check.profile } : {}), condition: check.condition }).trim(), true)}</div>}
        <div className="scroll" role="region" aria-label="Drift features" tabIndex={0}>
          <table>
            <thead>
              <tr>
                <th>Feature</th>
                <th>Verdict</th>
                <th>Score</th>
                <th>Threshold</th>
                <th>Recorded</th>
              </tr>
            </thead>
            <tbody>
              {features.map((feature) => {
                const points = history
                  .map((point) => ({ score: point.scores[feature.feature], current: point.execution_id === input.executionId }))
                  .filter((point): point is { score: number; current: boolean } => typeof point.score === 'number');
                const top = Math.max(feature.threshold ?? 0, ...points.map((point) => point.score), Number.MIN_VALUE);
                const y = (score: number) => 22 - (score / top) * 20;
                const x = (index: number) => 4 + (index / (points.length - 1)) * 112;
                return (
                  <tr key={feature.feature} data-feature={feature.feature}>
                    <td>{feature.feature}</td>
                    <td>
                      <StatusMark value={DRIFT_WORDS[feature.verdict]} />
                    </td>
                    <td>{feature.score ?? '—'}</td>
                    <td>{feature.threshold ?? '—'}</td>
                    <td>
                      {points.length > 1 ? (
                        <svg className="spark" viewBox="0 0 120 24" width="120" height="24" role="img" aria-label={`${feature.feature}: ${points.length} recorded scores, this window marked`}>
                          {feature.threshold != null && <line className="threshold" x1="0" x2="120" y1={y(feature.threshold)} y2={y(feature.threshold)} />}
                          <polyline points={points.map((point, index) => `${x(index)},${y(point.score)}`).join(' ')} />
                          {points.map((point, index) => point.current && <circle key={index} className="current" cx={x(index)} cy={y(point.score)} r="3" />)}
                        </svg>
                      ) : (
                        <span className="muted">{context?.state === 'populated' ? 'no earlier result' : '—'}</span>
                      )}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      </div>
    );
  }

  function publication(part: Part<CardTypes.Publication>, step: string) {
    const body = part.state === 'populated' ? part.data : undefined;
    return (
      <div className="field" data-preview={selection.output}>
        <span className="label">Output {selection.output}</span>
        {refused(part, 'Output')}
        {body &&
          (body.kind === 'json' ? (
            value('JSON', body.value)
          ) : (
            <>
              <div className="scroll" role="region" aria-label={`Files of ${body.name}`} tabIndex={0}>
                <table>
                  <thead>
                    <tr>
                      <th>Path</th>
                      <th>Size</th>
                      <th>SHA-256</th>
                      <th></th>
                    </tr>
                  </thead>
                  <tbody>
                    {body.manifest.files.length ? (
                      body.manifest.files.map((file) => (
                        <tr key={file.path}>
                          <td>{file.path}</td>
                          <td>{fmtBytes(file.size_bytes)}</td>
                          <td title={file.sha256}>{fmtShortId(file.sha256)}</td>
                          <td>
                            <button
                              type="button"
                              className="open"
                              disabled={off('publication.download')}
                              onClick={() => onaction?.({ name: 'publication.download', input: { step_id: step, name: body.name, producer: pick(body.producer), ...(body.kind === 'directory' ? { path: file.path } : {}) } })}
                            >
                              Download
                            </button>
                          </td>
                        </tr>
                      ))
                    ) : (
                      <tr>
                        <td colSpan={4} className="muted">
                          No file is retained under this name.
                        </td>
                      </tr>
                    )}
                  </tbody>
                </table>
              </div>
              <ActionNote state={act('publication.download')} />
              {loaded?.text && (
                /* Text is shown as text: Markdown is its source, and markup never becomes elements. */
                <div data-text>
                  {refused(loaded.text, 'File text')}
                  {loaded.text.state === 'populated' && (loaded.text.data.text === null ? <p className="hint">This file is not UTF-8 text. Download it to read it.</p> : value('Text', loaded.text.data.text))}
                </div>
              )}
            </>
          ))}
      </div>
    );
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
          <dd>{[input.executionId, `step ${each.step_id}`, each.item == null ? '' : `item ${each.item}`, each.iteration == null ? '' : `iteration ${each.iteration}`].filter(Boolean).join(' · ')}</dd>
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
          !settled(status.status) &&
          (onaction && act('approval.decide')?.state !== 'unavailable' && act('approval.decide')?.state !== 'denied' ? (
            <>
              <label className="field">
                Reason (optional)
                <textarea
                  rows={2}
                  maxLength={4096}
                  value={reasons[each.approval_id] ?? ''}
                  onChange={(event) => setReasons({ ...reasons, [each.approval_id]: event.target.value })}
                  disabled={off('approval.decide')}
                />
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

  const pull = status.pull_request;
  const repository = data.review?.repository ?? (status.result?.subject.kind === 'Repository' ? status.result.subject.name : undefined);
  const generation = data.review?.generation;
  const delivery = status.github_delivery;

  let inspector: ReactNode;
  if (type === 'outputs') {
    const cursor = data.publications?.state === 'populated' ? data.publications.data.next_cursor : undefined;
    inspector = (
      <Panel title="All retained outputs" note="Every publication, each with the invocation that produced it">
        {outputs.length ? (
          <div className="scroll flush" role="region" aria-label="Retained outputs" tabIndex={0}>
            <table>
              <thead>
                <tr>
                  <th>Name</th>
                  <th>Step</th>
                  <th>Invocation</th>
                  <th>Kind</th>
                  <th>Disposition</th>
                </tr>
              </thead>
              <tbody>
                {outputs.map((each) => (
                  <tr key={`${each.producer.step_id}/${where(each.producer)}/${each.name}`}>
                    <td>
                      <button type="button" className="open" onClick={() => select({ node: `step:${each.producer.step_id}`, producer: pick(each.producer), output: each.name })}>
                        {each.name}
                      </button>
                    </td>
                    <td>{each.producer.step_id}</td>
                    <td>{where(each.producer)}</td>
                    <td>{each.kind}</td>
                    <td>{each.speculation === 'none' ? '—' : each.speculation}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        ) : data.publications?.state === 'populated' ? (
          <p className="hint">No output is retained for this execution.</p>
        ) : data.publications?.state === 'empty' ? (
          <p className="hint">{data.publications.reason}</p>
        ) : null}
        {cursor && (
          <button type="button" className="open more" disabled={off('execution.page')} onClick={() => onaction?.({ name: 'execution.page', input: { publications: cursor } })}>
            Next page of outputs
          </button>
        )}
      </Panel>
    );
  } else if (type && type !== 'report' && id) {
    const agent = type === 'req' ? judge(id) : undefined;
    const members = loaded?.members;
    const accepted = loaded?.inputs?.state === 'populated' ? loaded.inputs.data : undefined;
    const trace = accepted && typeof accepted === 'object' && 'trace_id' in accepted && typeof accepted.trace_id === 'string' ? accepted.trace_id : undefined;
    const readers = [...waits].filter(([, slots]) => slots.includes(id)).map(([task]) => (definition?.graph.requirements.some((each) => each.id === task) ? `${task} is judged` : `${task} starts`));
    inspector = (
      <Panel title={`${WORDS[type]} ${id}`} note={type === 'req' ? 'Recorded judgment' : type === 'step' ? 'Recorded invocations' : type === 'task' ? 'Reported wait' : 'Recorded input'}>
        {type === 'input' && missing.includes(id) && (
          <p className="note box waitnote" data-waiting-input>
            Not provided yet. The execution started without it{readers.length ? `; ${readers.join(' and ')} when it arrives` : ''}.
          </p>
        )}
        {type === 'step' && approvals.filter((each) => each.step_id === id).map(approval)}
        {type !== 'input' && waits.has(id) && !attempts.length && (
          <p className="note box waitnote" data-waiting-input>
            Waiting for input <b className="mono">{waits.get(id)?.join(', ')}</b>. The execution started without it; this {type === 'req' ? 'requirement is judged' : type === 'step' ? 'step starts' : 'task runs'} when the evidence is provided. Nothing here is
            judged until then.
          </p>
        )}
        {type === 'step' ? (
          <>
            {attempts.length > 1 && (
              <div className="attempts" role="radiogroup" aria-label={`Invocations of ${id}`}>
                {attempts.map((each) => (
                  <button key={where(each.producer)} type="button" role="radio" aria-checked={each === attempt} onClick={() => select({ node: selection.node, producer: pick(each.producer) })}>
                    {where(each.producer)} · {recorded(each)}
                  </button>
                ))}
              </div>
            )}
            {attempt ? (
              <>
                <dl data-producer={where(attempt.producer)}>
                  {fact('Invocation', where(attempt.producer))}
                  {fact('Recorded', recorded(attempt))}
                  {fact('Reason', 'reason' in attempt ? attempt.reason : undefined)}
                  {fact('Disposition', attempt.speculation === 'none' ? undefined : attempt.speculation)}
                </dl>
                <div className="field">
                  <span className="label">Outputs of this invocation</span>
                  {produced.length ? (
                    <table>
                      <thead>
                        <tr>
                          <th>Name</th>
                          <th>Kind</th>
                          <th></th>
                        </tr>
                      </thead>
                      <tbody>
                        {produced.map((each) => (
                          <tr key={each.name}>
                            <td>{each.name}</td>
                            <td>{each.kind}</td>
                            <td>
                              <button type="button" className="open" aria-pressed={selection.output === each.name} onClick={() => select({ node: selection.node, producer: pick(attempt.producer), output: each.name })}>
                                Preview
                              </button>
                            </td>
                          </tr>
                        ))}
                      </tbody>
                    </table>
                  ) : data.publications?.state === 'populated' ? (
                    <p className="hint">
                      This invocation retained no output.{' '}
                      {!selection.details && settled(status.status) && (
                        <>
                          <button type="button" className="open" onClick={() => select({ ...selection, details: true })}>
                            Load completed details
                          </button>{' '}
                          to inspect step return values.
                        </>
                      )}
                    </p>
                  ) : data.publications?.state === 'empty' ? (
                    <p className="hint">{data.publications.reason}</p>
                  ) : null}
                </div>
                {loaded?.publication && selection.output && publication(loaded.publication, id)}
              </>
            ) : (
              data.invocations?.state === 'populated' && <p className="hint">{settled(status.status) ? 'No invocation of this step was recorded.' : 'No invocation of this step is recorded yet.'}</p>
            )}
            {completed?.steps
              .filter((each) => each.id === id)
              .map((step) => (
                <div key={step.id} className="field" data-details>
                  <span className="label">Completed record</span>
                  <dl>
                    {fact('Final status', step.status)}
                    {fact('Attempts', String(step.attempts))}
                    {fact('Duration', fmtDuration(step.duration_ms))}
                    {fact('Reason', step.reason)}
                    {fact('Tool calls', step.tool_calls?.length ? String(step.tool_calls.length) : undefined)}
                  </dl>
                  {step.provenance && value('Executed by', fmtYaml(step.provenance), true)}
                  {step.output !== undefined ? (
                    <>
                      <p className="hint">Final step output · the completed step's captured value, separate from invocation publications.</p>
                      {value('Final step output', step.output)}
                    </>
                  ) : (
                    <p className="hint">The completed record contains no captured step output.</p>
                  )}
                </div>
              ))}
          </>
        ) : type === 'req' ? (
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
              judgments.map((each, index) => (
                <div key={index} className="judgment" data-outcome={each.outcome}>
                  <dl>
                    <div className="fact">
                      <dt>Outcome</dt>
                      <dd>
                        <StatusMark value={each.outcome} />
                      </dd>
                    </div>
                    {fact('Statement', each.statement)}
                    {fact('Reason', each.reason)}
                    {fact('Judged', [each.step ? `step ${each.step}` : '', each.item_index == null ? '' : `item ${each.item_index}`, each.iteration_index == null ? '' : `iteration ${each.iteration_index}`].filter(Boolean).join(' · '))}
                  </dl>
                  {each.actual !== undefined && value('Actual', each.actual)}
                  {each.data && value('Data', each.data)}
                  {each.citations && each.citations.length > 0 && (
                    <div className="field">
                      <span className="label">Evidence</span>
                      <ul className="cites">
                        {each.citations.map((cite, at) => (
                          <li key={at}>
                            <span className="mono">{cite.slot}</span> {locator(cite.locator)}
                          </li>
                        ))}
                      </ul>
                    </div>
                  )}
                  {each.detail?.drift && drift(each.detail.drift, each.id)}
                </div>
              ))
            ) : progress.length ? (
              progress.map((each) => (
                <div key={where(each.producer)} className="judgment" data-outcome={each.outcome} data-producer={where(each.producer)}>
                  <dl>
                    <div className="fact">
                      <dt>Outcome</dt>
                      <dd>
                        <StatusMark value={each.outcome} />
                      </dd>
                    </div>
                    {fact('Reason', each.reason)}
                    {fact('Invocation', where(each.producer))}
                    {fact('Disposition', each.speculation === 'none' ? undefined : each.speculation)}
                  </dl>
                </div>
              ))
            ) : (
              <p className="hint">{settled(status.status) ? 'No judgment of this requirement was recorded.' : 'Not judged yet.'}</p>
            )}
            {completed?.requirements
              .filter((each) => each.id === id)
              .map((each, index) => (
                <div key={index} className="field" data-details>
                  <span className="label">Completed record</span>
                  {value('Check', fmtYaml(each.check), true)}
                  {each.provenance && value('Executed by', fmtYaml(each.provenance), true)}
                  {each.tool_calls && each.tool_calls.length > 0 && value('Tool calls', each.tool_calls)}
                </div>
              ))}
          </>
        ) : members ? (
          <>
            {members.problem && (
              <p className="muted">
                Statuses unavailable: {members.problem.title} ({members.problem.code})
              </p>
            )}
            <ol className="members flush" aria-label={`Members of ${id}`} start={members.offset + 1}>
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
            <ActionNote state={act('execution.open')} />
          </>
        ) : loaded?.inputs ? (
          <>
            {refused(loaded.inputs, 'Accepted input')}
            {loaded.inputs.state === 'populated' && (
              <>
                {value('Accepted', accepted ?? null)}
                {trace && (
                  <>
                    <button type="button" className="open" disabled={off('record.open')} onClick={() => onaction?.({ name: 'record.open', input: { trace_id: trace } })}>
                      Open trace {fmtShortId(trace)}
                    </button>
                    <ActionNote state={act('record.open')} />
                  </>
                )}
              </>
            )}
          </>
        ) : null}
        {block !== undefined && (
          <details>
            <summary>Declaration</summary>
            <Code text={fmtYaml(block)} language="yaml" />
          </details>
        )}
      </Panel>
    );
  } else {
    inspector = (
      <Panel title="Inspector">
        <p className="hint">Select an input, step or requirement in the graph, or open all retained outputs.</p>
      </Panel>
    );
  }

  const invocations = data.invocations?.state === 'populated' ? data.invocations.data : undefined;

  return (
    <div className="execution">
      <h1 className="sr-only">Execution {status.execution_id}</h1>
      <Panel
        title="Execution"
        note={status.execution_id}
        tools={
          <>
            <button type="button" className="tool" aria-pressed={selection.node === 'outputs'} onClick={() => select({ node: 'outputs' })}>
              All retained outputs
            </button>
            {status.result && (
              <button type="button" className="tool" aria-pressed={type === 'report'} onClick={() => select({ node: 'report' })}>
                Code review report
              </button>
            )}
            <button type="button" className="tool" aria-pressed={!!selection.details} onClick={() => select({ ...selection, details: !selection.details })}>
              {selection.details ? 'Hide completed details' : 'Load completed details'}
            </button>
            {!settled(status.status) ? (
              <ActionButton
                label="Cancel execution"
                state={act('execution.cancel')}
                disabled={!onaction}
                onClick={() => {
                  if (!off('execution.cancel')) onaction?.({ name: 'execution.cancel', input: { execution_id: status.execution_id } });
                }}
              />
            ) : (
              <ActionNote state={act('execution.cancel')} />
            )}
          </>
        }
      >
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
              {!settled(status.status) && approvals.some((each) => each.status === 'pending') && (
                <span className="tag" data-blocked="awaiting_approval">
                  waiting for approval
                </span>
              )}
            </dd>
          </div>
          <div className="fact">
            <dt>Verdict</dt>
            <dd data-verdict={status.result?.outcome.verdict ?? ''}>
              {status.result ? <StatusMark value={status.result.outcome.verdict} badge /> : <span className="muted">{settled(status.status) ? 'no recorded verdict' : 'none while running'}</span>}
            </dd>
          </div>
          {definition && (
            <div className="fact">
              <dt>Judged</dt>
              <dd>
                {judged} of {declared} requirements
              </dd>
            </div>
          )}
          <div className="fact">
            <dt>Verifier</dt>
            <dd>
              {definition ? (
                <button type="button" className="open" disabled={off('card.open')} title={fmtCardRef(definition.ref)} onClick={() => onaction?.({ name: 'card.open', input: { card_ref: definition.ref } })}>
                  {definition.ref.name}@{definition.ref.version}
                </button>
              ) : (
                <span className="muted">not available</span>
              )}
            </dd>
          </div>
          {pull && (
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
                <span className="muted">head {pull.head.sha.slice(0, 7)}</span>
              </dd>
            </div>
          )}
          {delivery && (
            <div className="fact">
              <dt>GitHub delivery</dt>
              <dd data-github-delivery={delivery.status}>
                <StatusMark value={delivery.status} label={delivery.status === 'pending' ? 'pending' : undefined} />
                {delivery.reason && <span className="muted"> {DELIVERY_REASONS[delivery.reason]}</span>}
                {delivery.problems && delivery.problems.length > 0 && (
                  <ul className="problems" aria-label="Findings listed in the Check summary">
                    {delivery.problems.map((problem) => (
                      <li key={problem.finding}>
                        <span className="mono">{problem.finding}</span> <span className="muted">{ANCHOR_PROBLEMS[problem.reason]}</span>
                      </li>
                    ))}
                  </ul>
                )}
              </dd>
            </div>
          )}
          {fact('Run', status.result?.run_id)}
          {fact('Session', status.group_id)}
          {fact('Owner Card', status.owner_card_uid)}
        </dl>
        {status.error && (
          <p className="failure" role="note" aria-label="Execution error">
            <span aria-hidden="true">✕</span> <strong>Execution error</strong> {status.error.code}: {status.error.message}
          </p>
        )}
        {definition?.spec.description && <p className="description">{definition.spec.description}</p>}
        <ActionNote state={act('card.open')} />
      </Panel>
      {decided?.state === 'success' ? (
        <p className="banner ok" role="status" data-decision-notice>
          {decided.message}
        </p>
      ) : decided?.state === 'error' || decided?.state === 'denied' ? (
        <p className="banner warn" role="status" data-decision-notice>
          {decided.problem.title} <span className="mono small muted">{decided.problem.code}</span>
        </p>
      ) : null}

      {type === 'report' && (
        <Panel title="Code review report" note="Selected from this execution's completed step outputs">
          {loaded?.details?.state === 'populated' ? (
            <CodeReviewReport
              details={loaded.details.data}
              finding={selection.finding}
              feedback={loaded.feedback}
              actions={actions}
              onaction={onaction}
              onselect={(next) => select({ ...next, producer: undefined, output: undefined, finding: next.finding })}
            />
          ) : loaded?.details?.state === 'empty' ? (
            <p className="hint">{loaded.details.reason}</p>
          ) : !loaded ? (
            <p className="hint" role="status">
              Reading the completed details…
            </p>
          ) : null}
        </Panel>
      )}

      {definition && states ? (
        <VerifierGraph key={fmtCardRef(definition.ref)} graph={definition.graph} states={states} selected={selection.node?.includes(':') ? selection.node : ''} onSelect={(key) => select({ node: key || 'none' })} />
      ) : (
        <Panel title="Graph" note="The Verifier this execution ran">
          {refused(data.definition, 'Verifier definition')}
          {judgedIds.length + reached.length + waitingOnly.length > 0 && (
            <div className="recorded" role="group" aria-label="Recorded without the definition">
              <p className="hint">Recorded requirements and invocations stay selectable. Declared order and edges need the definition.</p>
              {judgedIds.map((requirement) => {
                const mark = requirementState(status, items, requirement);
                return (
                  <button key={requirement} type="button" className="tool" aria-pressed={selection.node === `req:${requirement}`} onClick={() => select({ node: `req:${requirement}` })}>
                    <span className="label">Requirement</span> {requirement} <span className="muted">{mark.word ?? mark.value.replace('_', ' ')}</span>
                  </button>
                );
              })}
              {reached.map((step) => {
                const last = attemptsOf(items, step).at(-1);
                return (
                  <button key={step} type="button" className="tool" aria-pressed={selection.node === `step:${step}`} onClick={() => select({ node: `step:${step}` })}>
                    <span className="label">Step</span> {step} {awaiting(step) ? <StatusMark value="awaiting_approval" /> : last ? <span className="muted">{recorded(last)}</span> : null}
                  </button>
                );
              })}
              {waitingOnly.map((task) => (
                <button key={task} type="button" className="tool" aria-pressed={selection.node === `task:${task}`} onClick={() => select({ node: `task:${task}` })}>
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
          {invocations.history.pending + invocations.history.failed} history events are not yet retained; recorded progress and outputs below are current.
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
      {data.publications && data.publications.state !== 'empty' && refused(data.publications, 'Retained outputs')}
      {data.details && refused(data.details, 'Completed details')}

      {selection.finding && type !== 'report' && (
        <p className="hint">
          <button type="button" className="open" onClick={() => select({ node: 'report', finding: selection.finding })}>
            Back to finding {selection.finding}
          </button>
        </p>
      )}
      {inspector}
      <ActionNote state={act('execution.select')} />
    </div>
  );
}
