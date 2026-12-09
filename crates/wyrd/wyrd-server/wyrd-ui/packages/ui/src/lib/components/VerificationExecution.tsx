/**
 * One exact verification execution: its lifecycle status beside its verdict,
 * the graph of the Verifier it ran marked with recorded state, and an
 * inspector for the selected step, requirement, input or retained output.
 * Every part renders or refuses on its own; a refused part never hides
 * another. Selection, paging, opening and cancelling are host actions.
 */
import { useState, type ReactNode } from 'react';
import type { CardTypes } from 'wyrd-ai';
import type { ActionProps } from '../contract.js';
import { MEMBER_READS, attemptsOf, executionStates, inputWaits, missingInputs, requirementAttempts, requirementState, sameProducer, settled, type Part, type SessionMembers, type VerificationExecutionProps } from '../execution.js';
import { fmtBytes, fmtCardRef, fmtDuration, fmtShortId, fmtYaml } from '../format.js';
import type { ExecutionInput } from '../schemas.js';
import Code from './Code.js';
import CodeReviewReport from './CodeReviewReport.js';
import ActionButton from './ActionButton.js';
import ActionNote from './ActionNote.js';
import EmptyState from './EmptyState.js';
import Panel from './Panel.js';
import StatusMark from './StatusMark.js';
import VerifierGraph from './VerifierGraph.js';
import './VerificationExecution.css';

type Selection = Pick<ExecutionInput, 'node' | 'producer' | 'output' | 'details' | 'finding'>;
type Producer = CardTypes.Producer;

const P = 'wyrd-verification-execution';

const DRIFT_WORDS: Record<CardTypes.DriftVerdict, string> = { NoDrift: 'no drift', Drift: 'drift', Inconclusive: 'inconclusive' };
/** Why a recorded GitHub delivery did not finish, or why its Check shows no report. */
const DELIVERY_REASONS: Record<CardTypes.GithubDeliveryReason, string> = {
  superseded: 'a newer source superseded it',
  access_removed: 'repository access was removed',
  github_refused: 'GitHub refused the write',
  github_unavailable: 'GitHub stayed unavailable through every retry',
  report_ambiguous: 'more than one code review report, so none is shown',
  report_invalid: 'the code review report is invalid, so it is not shown'
};
/** Why a finding's anchor was listed in the Check summary instead of inline. */
const ANCHOR_PROBLEMS: Record<CardTypes.AnchorProblemReason, string> = {
  anchor_commit_mismatch: 'anchor names another commit',
  anchor_path_unknown: 'no such file in the change',
  anchor_source_unavailable: 'file source not retained',
  anchor_out_of_range: 'lines beyond the file'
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

export default function VerificationExecution({ input, result, actions = {}, onaction }: VerificationExecutionProps & ActionProps) {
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
    const value = Object.fromEntries(Object.entries({ details: selection.details, finding: selection.finding, ...next }).filter(([, each]) => each !== undefined && each !== false)) as Selection;
    setChosen({ from: input, value });
    onaction?.({ name: 'execution.select', input: value });
  }

  const data = result.state === 'populated' ? result.data : undefined;
  const definition = data?.definition.state === 'populated' ? data.definition.data : undefined;
  const items = data?.invocations?.state === 'populated' ? data.invocations.data.items : [];
  const outputs = data?.publications?.state === 'populated' ? data.publications.data.items : [];
  const states = data && definition ? executionStates(definition.graph, data.status, items) : undefined;
  const declared = definition ? definition.graph.requirements.length + definition.graph.steps.reduce((sum, step) => sum + step.requirements.length, 0) : 0;
  const judged = new Set(data?.status.result?.outcome.requirements.map((each) => each.id)).size;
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
  const approvals = data?.status.approvals ?? [];
  /** Steps known without the definition: those that recorded an invocation, then those that reached an approval. */
  const reached = [...new Set([...ran, ...approvals.map((each) => each.step_id)])];
  /** Whether `step` of this unfinished execution waits for a decision. */
  const awaiting = (step: string) => !!data && !settled(data.status.status) && approvals.some((each) => each.step_id === step && each.status === 'pending');
  /** Inputs this unfinished execution started without and still waits for. */
  const missing = data ? missingInputs(data.status) : [];
  /** The inputs each task reports waiting for, by step or requirement ID. */
  const waits = data ? inputWaits(data.status) : new Map<string, readonly string[]>();
  /** Requirements judged in the result or by a settled invocation, each once, in recorded order; the only requirements known when the definition is unavailable. */
  const judgedIds = [...new Set([...(data?.status.result?.outcome.requirements.map((each) => each.id) ?? []), ...items.flatMap((each) => (each.state === 'requirement' ? [each.producer.step_id] : []))])];
  /** Waiting tasks known by no recorded invocation, approval or judgment; without the definition their kind is unknown. */
  const waitingOnly = [...waits.keys()].filter((task) => !reached.includes(task) && !judgedIds.includes(task));
  const attempts = type === 'step' ? attemptsOf(items, id) : [];
  const attempt = attempts.find((each) => selection.producer && sameProducer(each.producer, selection.producer)) ?? attempts.at(-1);
  const produced = attempt ? outputs.filter((each) => sameProducer(each.producer, attempt.producer)) : [];
  const judgments = type === 'req' ? (data?.status.result?.outcome.requirements.filter((each) => each.id === id) ?? []) : [];
  /** Without a judgment in the result, the requirement's settled invocations are what was recorded of it. */
  const progress = type === 'req' && !judgments.length ? requirementAttempts(items, id) : [];
  const completed = data?.details?.state === 'populated' ? data.details.data.outcome : undefined;

  /** The check a requirement declares in the exact Verifier this execution ran, whole-Verifier or attached to a step. */
  const declaredCheck = (id: string) => [...(definition?.spec.requirements ?? []), ...(definition?.spec.steps ?? []).flatMap((step) => step.requirements ?? [])].find((each) => each.id === id)?.check;

  /** The exact Agent Card a requirement's check declares as its judge, when it names one rather than declaring the Agent inline. */
  function judge(id: string): CardTypes.CardRef | undefined {
    const check = declaredCheck(id);
    const agent = check?.kind === 'agent' ? check.agent : undefined;
    return typeof agent === 'object' && 'kind' in agent && agent.kind === 'Agent' && 'version' in agent ? (agent as CardTypes.CardRef) : undefined;
  }

  const act = (name: string) => actions[name];
  /** The host's answer to the last decision, shown once for the page. */
  const decided = actions['approval.decide'];
  const off = (name: string) => !onaction || act(name)?.state === 'pending' || act(name)?.state === 'unavailable';

  function decide(occurrence: CardTypes.ApprovalOccurrenceState, decision: CardTypes.ApprovalDecision) {
    if (!data || off('approval.decide')) return;
    setDecidedFor(occurrence.approval_id);
    const reason = reasons[occurrence.approval_id]?.trim();
    onaction?.({ name: 'approval.decide', input: { execution_id: data.status.execution_id, approval_id: occurrence.approval_id, decision, ...(reason ? { reason } : {}) } });
  }

  if (result.state !== 'populated' || !data) {
    if (result.state === 'loading') return <EmptyState state="loading" title={`Loading execution ${input.executionId}`} />;
    if (result.state !== 'empty' && result.state !== 'populated') return <EmptyState state={result.state} problem={result.problem} />;
    return null;
  }
  const status = data.status;

  const refused = (part: Part<unknown>, what: string): ReactNode => {
    if (part.state === 'empty') {
      return (
        <p className={`${P}-hint`} data-part={what}>
          {part.reason}
        </p>
      );
    }
    if (part.state !== 'populated') {
      return (
        <div data-part={what}>
          <EmptyState state={part.state} title={`${what}: ${part.problem.title}`} problem={part.problem} />
        </div>
      );
    }
    return null;
  };

  const value = (label: string, content: unknown, code = typeof content !== 'string') => {
    const shown = bounded(content);
    return (
      <div className={`${P}-field`}>
        <span className={`${P}-label`}>{label}</span>
        {/* A value is shown as JSON; text marked as code is YAML this page formatted. */}
        {code ? <Code text={shown.text} language={typeof content === 'string' ? 'yaml' : 'json'} /> : <pre>{shown.text}</pre>}
        {shown.cut > 0 && (
          <p className={`${P}-hint`}>
            Preview stops at {fmtBytes(PREVIEW)}; {fmtBytes(shown.cut)} more is retained.
          </p>
        )}
      </div>
    );
  };

  const fact = (label: string, text: string | null | undefined) =>
    text ? (
      <div className={`${P}-fact`}>
        <dt className={`${P}-dt`}>{label}</dt>
        <dd className={`${P}-dd`}>{text}</dd>
      </div>
    ) : null;

  const drift = (report: CardTypes.DriftReport, requirement: string) => {
    const check = declaredCheck(requirement);
    const context = loaded?.drift;
    const history = context?.state === 'populated' ? context.data.history : [];
    const features = Object.values(report.features).sort((a, b) => Number(b.verdict === 'Drift') - Number(a.verdict === 'Drift') || a.feature.localeCompare(b.feature));
    return (
      <div className={`${P}-field`} data-drift="">
        <span className={`${P}-label`}>Drift</span>
        <dl className={`${P}-dl`}>
          {fact('Method', report.method)}
          {fact('Recorded verdict', DRIFT_WORDS[report.verdict])}
          {context?.state === 'populated' && fact('Window', context.data.window_start && context.data.window_end ? `${context.data.window_start} → ${context.data.window_end}` : 'no window recorded')}
        </dl>
        {context && refused(context, 'Window and history')}
        {/* The baseline is what the exact Verifier declares; a current Card status is never read for it. */}
        {check?.kind === 'drift' && <div data-declared="">{value('Declared baseline and condition', fmtYaml({ signal: check.signal, ...(check.profile ? { profile: check.profile } : {}), condition: check.condition }).trim(), true)}</div>}
        <div className={`${P}-scroll`} role="region" aria-label="Drift features" tabIndex={0}>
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
                const points = history.map((point) => ({ score: point.scores[feature.feature], current: point.execution_id === input.executionId })).filter((point) => typeof point.score === 'number');
                const top = Math.max(feature.threshold ?? 0, ...points.map((point) => point.score as number), Number.MIN_VALUE);
                const y = (score: number) => 22 - (score / top) * 20;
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
                        <svg className={`${P}-spark`} viewBox="0 0 120 24" width="120" height="24" role="img" aria-label={`${feature.feature}: ${points.length} recorded scores, this window marked`}>
                          {feature.threshold !== null && <line className={`${P}-threshold`} x1="0" x2="120" y1={y(feature.threshold)} y2={y(feature.threshold)} />}
                          <polyline points={points.map((point, index) => `${4 + (index / (points.length - 1)) * 112},${y(point.score as number)}`).join(' ')} />
                          {points.map((point, index) => (point.current ? <circle key={index} className={`${P}-current`} cx={4 + (index / (points.length - 1)) * 112} cy={y(point.score as number)} r="3" /> : null))}
                        </svg>
                      ) : (
                        <span className={`${P}-muted`}>{context?.state === 'populated' ? 'no earlier result' : '—'}</span>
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
  };

  const publicationBody = (publication: CardTypes.Publication, step: string) => {
    if (publication.kind === 'json') return value('JSON', publication.value);
    const body = publication;
    const text = loaded?.text;
    return (
      <>
        <div className={`${P}-scroll`} role="region" aria-label={`Files of ${body.name}`} tabIndex={0}>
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
                  <td colSpan={4} className={`${P}-muted`}>
                    No file is retained under this name.
                  </td>
                </tr>
              )}
            </tbody>
          </table>
        </div>
        <ActionNote state={act('publication.download')} />
        {text && (
          // Text is shown as text: Markdown is its source, and markup never becomes elements.
          <div data-text="">
            {refused(text, 'File text')}
            {text.state === 'populated' && (text.data.text === null ? <p className={`${P}-hint`}>This file is not UTF-8 text. Download it to read it.</p> : value('Text', text.data.text))}
          </div>
        )}
      </>
    );
  };

  const publication = (part: Part<CardTypes.Publication>, step: string) => (
    <div className={`${P}-field`} data-preview={selection.output}>
      <span className={`${P}-label`}>Output {selection.output}</span>
      {refused(part, 'Output')}
      {part.state === 'populated' && publicationBody(part.data, step)}
    </div>
  );

  const approval = (each: CardTypes.ApprovalOccurrenceState) => {
    const mine = decidedFor === each.approval_id;
    const answer = act('approval.decide')?.state;
    return (
      <div key={each.approval_id} className={`${P}-approval`} data-approval={each.approval_id}>
        <div className={`${P}-approval-head`}>
          <span className={`${P}-label`}>Human approval</span>
          <span data-approval-status="">
            <StatusMark value={each.status === 'pending' ? 'waiting' : each.status} label={each.status === 'pending' ? 'pending' : undefined} badge />
          </span>
        </div>
        <p className={`${P}-prose`}>{each.message}</p>
        <dl className={`${P}-dl ${P}-dkv`}>
          <dt className={`${P}-dt`}>Occurrence</dt>
          <dd className={`${P}-dd`}>{each.approval_id}</dd>
          <dt className={`${P}-dt`}>For</dt>
          <dd className={`${P}-dd`}>{[input.executionId, `step ${each.step_id}`, each.item == null ? '' : `item ${each.item}`, each.iteration == null ? '' : `iteration ${each.iteration}`].filter(Boolean).join(' · ')}</dd>
          {each.status === 'pending' && (
            <>
              <dt className={`${P}-dt`}>Expires</dt>
              <dd className={`${P}-dd`}>with this execution · at its deadline, on cancellation, or when newer work supersedes it</dd>
            </>
          )}
          {each.actor_id ? (
            <>
              <dt className={`${P}-dt`}>Decided</dt>
              <dd className={`${P}-dd`}>
                {each.status} by {each.actor_id} at {each.decided_at}
                {each.reason ? ` · “${each.reason}”` : ''}
              </dd>
            </>
          ) : null}
        </dl>
        {each.status === 'pending' &&
          !settled(status.status) &&
          (onaction && answer !== 'unavailable' && answer !== 'denied' ? (
            <>
              <label className={`${P}-field`}>
                Reason (optional)
                <textarea
                  className={`${P}-textarea`}
                  rows={2}
                  maxLength={4096}
                  value={reasons[each.approval_id] ?? ''}
                  onChange={(event) => {
                    const text = event.currentTarget.value;
                    setReasons((now) => ({ ...now, [each.approval_id]: text }));
                  }}
                  disabled={off('approval.decide')}
                />
              </label>
              <div className={`${P}-decide`}>
                <ActionButton variant="primary" label="Approve" disabled={off('approval.decide')} onclick={() => decide(each, 'approved')} />
                <ActionButton label="Reject" disabled={off('approval.decide')} onclick={() => decide(each, 'rejected')} />
                {mine && answer === 'pending' && (
                  <span className={`${P}-small ${P}-muted`} role="status">
                    Submitting for {each.approval_id}…
                  </span>
                )}
              </div>
            </>
          ) : answer === 'denied' ? (
            <p className={`${P}-note`} data-viewer-note="">
              You can read this approval. Approving or rejecting needs approve on this Verifier and read on its Repository.
            </p>
          ) : (
            <p className={`${P}-note`} data-viewer-note="">
              You can read this approval. This view cannot submit a decision; open the execution in Wyrd to approve or reject.
            </p>
          ))}
      </div>
    );
  };

  const pullRequest = () => {
    const pull = status.pull_request;
    if (!pull) return null;
    const repository = data.review?.repository ?? (status.result?.subject.kind === 'Repository' ? status.result.subject.name : undefined);
    const generation = data.review?.generation;
    return (
      <div className={`${P}-fact`}>
        <dt className={`${P}-dt`}>Pull request</dt>
        <dd className={`${P}-dd`}>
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
            <>#{pull.number}</>
          )}{' '}
          <span className={`${P}-muted`}>head {pull.head.sha.slice(0, 7)}</span>
        </dd>
      </div>
    );
  };

  const githubDelivery = () => {
    const delivery = status.github_delivery;
    if (!delivery) return null;
    return (
      <div className={`${P}-fact`}>
        <dt className={`${P}-dt`}>GitHub delivery</dt>
        <dd className={`${P}-dd`} data-github-delivery={delivery.status}>
          <StatusMark value={delivery.status} label={delivery.status === 'pending' ? 'pending' : undefined} />
          {delivery.reason ? (
            <>
              {' '}
              <span className={`${P}-muted`}>{DELIVERY_REASONS[delivery.reason]}</span>
            </>
          ) : null}
          {delivery.problems?.length ? (
            <ul className={`${P}-problems`} aria-label="Findings listed in the Check summary">
              {delivery.problems.map((problem) => (
                <li key={problem.finding}>
                  <span className={`${P}-mono`}>{problem.finding}</span> <span className={`${P}-muted`}>{ANCHOR_PROBLEMS[problem.reason]}</span>
                </li>
              ))}
            </ul>
          ) : null}
        </dd>
      </div>
    );
  };

  /** The graph's stand-in when the definition is unavailable: what was recorded stays selectable. */
  const recordedWithoutDefinition = () => (
    <Panel title="Graph" note="The Verifier this execution ran">
      {refused(data.definition, 'Verifier definition')}
      {judgedIds.length + reached.length + waitingOnly.length > 0 && (
        <div className={`${P}-recorded`} role="group" aria-label="Recorded without the definition">
          <p className={`${P}-hint`}>Recorded requirements and invocations stay selectable. Declared order and edges need the definition.</p>
          {judgedIds.map((requirement) => {
            const mark = requirementState(status, items, requirement);
            return (
              <button key={requirement} type="button" className={`${P}-tool`} aria-pressed={selection.node === `req:${requirement}`} onClick={() => select({ node: `req:${requirement}` })}>
                <span className={`${P}-label`}>Requirement</span> {requirement} <span className={`${P}-muted`}>{mark.word ?? mark.value.replace('_', ' ')}</span>
              </button>
            );
          })}
          {reached.map((step) => {
            const last = attemptsOf(items, step).at(-1);
            return (
              <button key={step} type="button" className={`${P}-tool`} aria-pressed={selection.node === `step:${step}`} onClick={() => select({ node: `step:${step}` })}>
                <span className={`${P}-label`}>Step</span> {step} {awaiting(step) ? <StatusMark value="awaiting_approval" /> : last ? <span className={`${P}-muted`}>{recorded(last)}</span> : null}
              </button>
            );
          })}
          {waitingOnly.map((task) => (
            <button key={task} type="button" className={`${P}-tool`} aria-pressed={selection.node === `task:${task}`} onClick={() => select({ node: `task:${task}` })}>
              <span className={`${P}-label`}>Task</span> {task} <StatusMark value="awaiting_input" /> <b className={`${P}-mono`}>{waits.get(task)?.join(', ')}</b>
            </button>
          ))}
        </div>
      )}
    </Panel>
  );

  const stepInspector = () => (
    <>
      {attempts.length > 1 && (
        <div className={`${P}-attempts`} role="radiogroup" aria-label={`Invocations of ${id}`}>
          {attempts.map((each) => (
            <button key={where(each.producer)} type="button" role="radio" aria-checked={each === attempt} onClick={() => select({ node: selection.node, producer: pick(each.producer) })}>
              {where(each.producer)} · {recorded(each)}
            </button>
          ))}
        </div>
      )}
      {attempt ? (
        <>
          <dl className={`${P}-dl`} data-producer={where(attempt.producer)}>
            {fact('Invocation', where(attempt.producer))}
            {fact('Recorded', recorded(attempt))}
            {fact('Reason', 'reason' in attempt ? attempt.reason : undefined)}
            {fact('Disposition', attempt.speculation === 'none' ? undefined : attempt.speculation)}
          </dl>
          <div className={`${P}-field`}>
            <span className={`${P}-label`}>Outputs of this invocation</span>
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
              <p className={`${P}-hint`}>
                This invocation retained no output.
                {!selection.details && settled(status.status) && (
                  <>
                    {' '}
                    <button type="button" className="open" onClick={() => select({ ...selection, details: true })}>
                      Load completed details
                    </button>{' '}
                    to inspect step return values.
                  </>
                )}
              </p>
            ) : data.publications?.state === 'empty' ? (
              <p className={`${P}-hint`}>{data.publications.reason}</p>
            ) : null}
          </div>
          {loaded?.publication && selection.output ? publication(loaded.publication, id) : null}
        </>
      ) : data.invocations?.state === 'populated' ? (
        <p className={`${P}-hint`}>{settled(status.status) ? 'No invocation of this step was recorded.' : 'No invocation of this step is recorded yet.'}</p>
      ) : null}
      {completed &&
        completed.steps
          .filter((each) => each.id === id)
          .map((step) => (
            <div key={step.id} className={`${P}-field`} data-details="">
              <span className={`${P}-label`}>Completed record</span>
              <dl className={`${P}-dl`}>
                {fact('Final status', step.status)}
                {fact('Attempts', String(step.attempts))}
                {fact('Duration', fmtDuration(step.duration_ms))}
                {fact('Reason', step.reason)}
                {fact('Tool calls', step.tool_calls?.length ? String(step.tool_calls.length) : undefined)}
              </dl>
              {step.provenance ? value('Executed by', fmtYaml(step.provenance), true) : null}
              {step.output !== undefined ? (
                <>
                  <p className={`${P}-hint`}>Final step output · the completed step's captured value, separate from invocation publications.</p>
                  {value('Final step output', step.output)}
                </>
              ) : (
                <p className={`${P}-hint`}>The completed record contains no captured step output.</p>
              )}
            </div>
          ))}
    </>
  );

  const requirementInspector = () => {
    const agent = judge(id);
    return (
      <>
        {agent && (
          <p className={`${P}-judge`}>
            <span className={`${P}-label`}>Judged by</span>
            <button type="button" className="open" disabled={off('card.open')} title={fmtCardRef(agent)} onClick={() => onaction?.({ name: 'card.open', input: { card_ref: agent } })}>
              {agent.name}@{agent.version}
            </button>
          </p>
        )}
        {judgments.length ? (
          judgments.map((each, index) => (
            <div key={index} className={`${P}-judgment`} data-outcome={each.outcome}>
              <dl className={`${P}-dl`}>
                <div className={`${P}-fact`}>
                  <dt className={`${P}-dt`}>Outcome</dt>
                  <dd className={`${P}-dd`}>
                    <StatusMark value={each.outcome} />
                  </dd>
                </div>
                {fact('Statement', each.statement)}
                {fact('Reason', each.reason)}
                {fact('Judged', [each.step ? `step ${each.step}` : '', each.item_index == null ? '' : `item ${each.item_index}`, each.iteration_index == null ? '' : `iteration ${each.iteration_index}`].filter(Boolean).join(' · '))}
              </dl>
              {each.actual !== undefined ? value('Actual', each.actual) : null}
              {each.data ? value('Data', each.data) : null}
              {each.citations?.length ? (
                <div className={`${P}-field`}>
                  <span className={`${P}-label`}>Evidence</span>
                  <ul className={`${P}-cites`}>
                    {each.citations.map((cite, at) => (
                      <li key={at}>
                        <span className={`${P}-mono`}>{cite.slot}</span> {cite.locator ? locator(cite.locator) : null}
                      </li>
                    ))}
                  </ul>
                </div>
              ) : null}
              {each.detail?.drift ? drift(each.detail.drift, each.id) : null}
            </div>
          ))
        ) : progress.length ? (
          progress.map((each) => (
            <div key={where(each.producer)} className={`${P}-judgment`} data-outcome={each.outcome} data-producer={where(each.producer)}>
              <dl className={`${P}-dl`}>
                <div className={`${P}-fact`}>
                  <dt className={`${P}-dt`}>Outcome</dt>
                  <dd className={`${P}-dd`}>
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
          <p className={`${P}-hint`}>{settled(status.status) ? 'No judgment of this requirement was recorded.' : 'Not judged yet.'}</p>
        )}
        {completed &&
          completed.requirements
            .filter((each) => each.id === id)
            .map((each, index) => (
              <div key={index} className={`${P}-field`} data-details="">
                <span className={`${P}-label`}>Completed record</span>
                {value('Check', fmtYaml(each.check), true)}
                {each.provenance ? value('Executed by', fmtYaml(each.provenance), true) : null}
                {each.tool_calls?.length ? value('Tool calls', each.tool_calls) : null}
              </div>
            ))}
      </>
    );
  };

  const membersInspector = (members: SessionMembers) => (
    <>
      {members.problem && (
        <p className={`${P}-muted`}>
          Statuses unavailable: {members.problem.title} ({members.problem.code})
        </p>
      )}
      <ol className={`${P}-members flush`} aria-label={`Members of ${id}`} start={members.offset + 1}>
        {members.page.map((member, index) => (
          <li key={index}>
            <button type="button" className="open" disabled={off('execution.open')} onClick={() => onaction?.({ name: 'execution.open', input: { execution_id: member.execution_id } })}>
              {member.execution_id}
            </button>
            {member.status !== undefined ? (
              <>
                <StatusMark value={member.status} />
                {member.verdict ? <StatusMark value={member.verdict} badge /> : null}
              </>
            ) : !members.problem ? (
              <span className={`${P}-muted`}>no retained execution</span>
            ) : null}
          </li>
        ))}
      </ol>
      {members.total > members.page.length && (
        <p className={`${P}-pager`}>
          <span className={`${P}-muted`}>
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
  );

  const inputsInspector = (inputs: Part<unknown>) => {
    const accepted = inputs.state === 'populated' ? inputs.data : undefined;
    const trace = accepted && typeof accepted === 'object' && 'trace_id' in accepted && typeof accepted.trace_id === 'string' ? accepted.trace_id : undefined;
    return (
      <>
        {refused(inputs, 'Accepted input')}
        {inputs.state === 'populated' && (
          <>
            {value('Accepted', accepted ?? null)}
            {trace !== undefined && (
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
    );
  };

  const inspector = () => {
    if (type === 'outputs') {
      const cursor = data.publications?.state === 'populated' ? data.publications.data.next_cursor : undefined;
      return (
        <Panel title="All retained outputs" note="Every publication, each with the invocation that produced it">
          {outputs.length ? (
            <div className={`${P}-scroll flush`} role="region" aria-label="Retained outputs" tabIndex={0}>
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
            <p className={`${P}-hint`}>No output is retained for this execution.</p>
          ) : data.publications?.state === 'empty' ? (
            <p className={`${P}-hint`}>{data.publications.reason}</p>
          ) : null}
          {cursor ? (
            <button type="button" className={`open ${P}-more`} disabled={off('execution.page')} onClick={() => onaction?.({ name: 'execution.page', input: { publications: cursor } })}>
              Next page of outputs
            </button>
          ) : null}
        </Panel>
      );
    }
    if (type && type !== 'report' && id) {
      const readers =
        type === 'input' && missing.includes(id)
          ? [...waits].filter(([, slots]) => slots.includes(id)).map(([task]) => (definition?.graph.requirements.some((each) => each.id === task) ? `${task} is judged` : `${task} starts`))
          : undefined;
      return (
        <Panel title={`${WORDS[type]} ${id}`} note={type === 'req' ? 'Recorded judgment' : type === 'step' ? 'Recorded invocations' : type === 'task' ? 'Reported wait' : 'Recorded input'}>
          {readers && (
            <p className={`${P}-note ${P}-box ${P}-waitnote`} data-waiting-input="">
              Not provided yet. The execution started without it{readers.length ? `; ${readers.join(' and ')} when it arrives` : ''}.
            </p>
          )}
          {type === 'step' && approvals.filter((each) => each.step_id === id).map((each) => approval(each))}
          {type !== 'input' && waits.has(id) && !attempts.length && (
            <p className={`${P}-note ${P}-box ${P}-waitnote`} data-waiting-input="">
              Waiting for input <b className={`${P}-mono`}>{waits.get(id)?.join(', ')}</b>. The execution started without it; this {type === 'req' ? 'requirement is judged' : type === 'step' ? 'step starts' : 'task runs'} when the evidence is provided. Nothing here is judged until then.
            </p>
          )}
          {type === 'step' ? stepInspector() : type === 'req' ? requirementInspector() : loaded?.members ? membersInspector(loaded.members) : loaded?.inputs ? inputsInspector(loaded.inputs) : null}
          {block !== undefined && (
            <details className={`${P}-details`}>
              <summary className={`${P}-summary`}>Declaration</summary>
              <Code text={fmtYaml(block)} language="yaml" />
            </details>
          )}
        </Panel>
      );
    }
    return (
      <Panel title="Inspector">
        <p className={`${P}-hint`}>Select an input, step or requirement in the graph, or open all retained outputs.</p>
      </Panel>
    );
  };

  const page = data.invocations?.state === 'populated' ? data.invocations.data : undefined;
  const back = selection.finding && type !== 'report' ? selection.finding : undefined;

  return (
    <div className={P}>
      <h1 className="sr-only">Execution {status.execution_id}</h1>
      <Panel
        title="Execution"
        note={status.execution_id}
        tools={
          <>
            <button type="button" className={`${P}-tool`} aria-pressed={selection.node === 'outputs'} onClick={() => select({ node: 'outputs' })}>
              All retained outputs
            </button>
            {status.result && (
              <button type="button" className={`${P}-tool`} aria-pressed={type === 'report'} onClick={() => select({ node: 'report' })}>
                Code review report
              </button>
            )}
            <button type="button" className={`${P}-tool`} aria-pressed={!!selection.details} onClick={() => select({ ...selection, details: !selection.details })}>
              {selection.details ? 'Hide completed details' : 'Load completed details'}
            </button>
            {!settled(status.status) ? (
              <ActionButton
                label="Cancel execution"
                state={act('execution.cancel')}
                disabled={!onaction}
                onclick={() => {
                  if (!off('execution.cancel')) onaction?.({ name: 'execution.cancel', input: { execution_id: status.execution_id } });
                }}
              />
            ) : (
              <ActionNote state={act('execution.cancel')} />
            )}
          </>
        }
      >
        <dl className={`${P}-dl summary`}>
          <div className={`${P}-fact`}>
            <dt className={`${P}-dt`}>Status</dt>
            <dd className={`${P}-dd`} data-execution-status={status.status}>
              <StatusMark value={status.status} badge />
              {missing.length > 0 && (
                <>
                  {' '}
                  <span className={`${P}-tag`} data-blocked="awaiting_input">
                    waiting for input <b>{missing.join(', ')}</b>
                  </span>
                </>
              )}
              {!settled(status.status) && approvals.some((each) => each.status === 'pending') && (
                <>
                  {' '}
                  <span className={`${P}-tag`} data-blocked="awaiting_approval">
                    waiting for approval
                  </span>
                </>
              )}
            </dd>
          </div>
          <div className={`${P}-fact`}>
            <dt className={`${P}-dt`}>Verdict</dt>
            <dd className={`${P}-dd`} data-verdict={status.result?.outcome.verdict ?? ''}>
              {status.result ? <StatusMark value={status.result.outcome.verdict} badge /> : <span className={`${P}-muted`}>{settled(status.status) ? 'no recorded verdict' : 'none while running'}</span>}
            </dd>
          </div>
          {definition && (
            <div className={`${P}-fact`}>
              <dt className={`${P}-dt`}>Judged</dt>
              <dd className={`${P}-dd`}>
                {judged} of {declared} requirements
              </dd>
            </div>
          )}
          <div className={`${P}-fact`}>
            <dt className={`${P}-dt`}>Verifier</dt>
            <dd className={`${P}-dd`}>
              {definition ? (
                <button type="button" className="open" disabled={off('card.open')} title={fmtCardRef(definition.ref)} onClick={() => onaction?.({ name: 'card.open', input: { card_ref: definition.ref } })}>
                  {definition.ref.name}@{definition.ref.version}
                </button>
              ) : (
                <span className={`${P}-muted`}>not available</span>
              )}
            </dd>
          </div>
          {pullRequest()}
          {githubDelivery()}
          {fact('Run', status.result?.run_id)}
          {fact('Session', status.group_id)}
          {fact('Owner Card', status.owner_card_uid)}
        </dl>
        {status.error && (
          <p className={`${P}-failure`} role="note" aria-label="Execution error">
            <span aria-hidden="true">✕</span> <strong>Execution error</strong> {status.error.code}: {status.error.message}
          </p>
        )}
        {definition?.spec.description ? <p className={`${P}-description`}>{definition.spec.description}</p> : null}
        <ActionNote state={act('card.open')} />
      </Panel>
      {decided?.state === 'success' ? (
        <p className={`${P}-banner ${P}-ok`} role="status" data-decision-notice="">
          {decided.message}
        </p>
      ) : decided?.state === 'error' || decided?.state === 'denied' ? (
        <p className={`${P}-banner ${P}-warn`} role="status" data-decision-notice="">
          {decided.problem.title} <span className={`${P}-mono ${P}-small ${P}-muted`}>{decided.problem.code}</span>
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
            <p className={`${P}-hint`}>{loaded.details.reason}</p>
          ) : !loaded ? (
            <p className={`${P}-hint`} role="status">
              Reading the completed details…
            </p>
          ) : null}
        </Panel>
      )}

      {definition && states ? (
        <VerifierGraph
          key={fmtCardRef(definition.ref)}
          graph={definition.graph}
          states={states}
          selected={selection.node?.includes(':') ? selection.node : ''}
          onselected={(key) => select({ node: key || 'none' })}
        />
      ) : (
        recordedWithoutDefinition()
      )}
      {data.invocations && refused(data.invocations, 'Recorded progress')}
      {page && page.history.pending + page.history.failed > 0 && (
        <p className={`${P}-hint`} data-part="history">
          {page.history.pending + page.history.failed} history events are not yet retained; recorded progress and outputs below are current.
        </p>
      )}
      {page?.next_cursor ? (
        <p className={`${P}-hint`}>
          Showing {page.items.length} recorded invocation attempts; states above cover this page only.{' '}
          <button type="button" className="open" disabled={off('execution.page')} onClick={() => onaction?.({ name: 'execution.page', input: { invocations: page.next_cursor } })}>
            Next page of recorded progress
          </button>
        </p>
      ) : null}
      {data.publications && data.publications.state !== 'empty' && refused(data.publications, 'Retained outputs')}
      {data.details && refused(data.details, 'Completed details')}

      {back !== undefined && (
        <p className={`${P}-hint`}>
          <button type="button" className="open" onClick={() => select({ node: 'report', finding: back })}>
            Back to finding {back}
          </button>
        </p>
      )}
      {inspector()}
      <ActionNote state={act('execution.select')} />
    </div>
  );
}
