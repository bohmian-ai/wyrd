/**
 * The selected Run's lineage: the exact registered Cards it recorded, its
 * source provenance, and Verifier judgments of the exact Model versions it
 * recorded. A judgment is shown only against the Model version it judged;
 * evidence about any other version never appears as validating this Run.
 */
import { useState } from 'react';
import type { CardTypes } from 'wyrd-ai';
import type { QueryResult } from 'wyrd-ai-ui/contract';
import { cardLabel, JUDGMENT_PAGE } from 'wyrd-ai-ui/loaders';
import { columnIndex } from 'wyrd-ai-ui/plot';
import { runName } from './metrics';
import { Loading, ProblemState, Ref, Status, utc } from './parts';
import type { RunContext, ViewProps } from './types';
import { outcome, useReads } from './useReads';

/** The most Model versions one judgments read names. */
const MAX_MODELS = 20;

export interface LineageViewProps extends ViewProps {
  readonly context: RunContext<CardTypes.RunRecord>;
}

/** A verdict as the status grammar names it. */
const verdictStatus = (verdict: unknown) => (verdict === 'passed' ? 'pass' : verdict === 'failed' ? 'fail' : verdict === 'inconclusive' ? 'inconclusive' : 'none');

export function LineageView({ context, experiment, executor, refresh }: LineageViewProps) {
  const { run } = context;
  const models = run.cards.map(({ card }) => card).filter((card): card is CardTypes.CardRef & { uid: string } => card.kind === 'Model' && !!card.uid);
  /** Continuations of the judgment pages read before this one; the last names this page. */
  const [afters, setAfters] = useState<[string, string][]>([]);
  const after = afters[afters.length - 1];
  const reads = models.length ? [{ read: 'judgments' as const, models: models.slice(0, MAX_MODELS).map((model) => model.uid), since: run.started_at, ...(after ? { after } : {}) }] : undefined;
  const answer = useReads(executor, reads, refresh);
  const judgments = answer.state === 'ready' ? outcome<QueryResult>(answer.data[0]) : answer;
  const source = run.source;

  return (
    <>
      <section className="panel" aria-labelledby="ln-h">
        <header className="panel-bar">
          <h2 id="ln-h" className="ph">
            Recorded associations
          </h2>
          <span className="muted small">exact references this run declared; nothing is inferred</span>
        </header>
        <ol className="thread" data-testid="lineage">
          <li>
            <h3 className="h">Run</h3>
            <ul>
              <li>
                <span>
                  <b>{runName(run)}</b> <Status status={run.status} />
                </span>
                <span className="sub">
                  {run.run_id} · started {utc(run.started_at)} UTC
                </span>
              </li>
              <li>
                <Ref card={run.experiment_ref} />
                <span className="sub">the Experiment version this run resolved at start</span>
              </li>
              {run.parent_run_id && (
                <li>
                  <span className="mono small">{run.parent_run_id}</span>
                  <span className="sub">parent run</span>
                </li>
              )}
            </ul>
          </li>
          <li className="edge" aria-hidden="true">
            recorded with →
          </li>
          <li>
            <h3 className="h">Registered Cards</h3>
            <ul data-testid="run-cards">
              {run.cards.length ? (
                run.cards.map(({ card }) => (
                  <li key={`${card.kind}/${cardLabel(card)}`} data-card={`${card.kind}/${cardLabel(card)}`}>
                    <Ref card={card} />
                    {card.uid && <span className="sub">{card.uid}</span>}
                  </li>
                ))
              ) : (
                <li>
                  <span className="muted">No Card recorded</span>
                  <span className="sub">{run.status === 'running' ? 'the run is still recording' : `the run ended ${run.status}`}</span>
                </li>
              )}
            </ul>
          </li>
        </ol>
      </section>

      <section className="panel" aria-labelledby="ev-h">
        <header className="panel-bar">
          <h2 id="ev-h" className="ph">
            Verification evidence by exact Model version
          </h2>
        </header>
        {!models.length ? (
          <p className="banner warn flush" data-testid="evidence-note">
            This run recorded no Model, so no judgment exists for it. Judgments of other versions are evidence for those versions only; they do not validate this run’s code or parameters.
          </p>
        ) : judgments.state === 'loading' ? (
          <Loading what="judgments" />
        ) : judgments.state === 'error' ? (
          <ProblemState problem={judgments.problem} />
        ) : (
          <Judgments result={judgments.data} models={models} />
        )}
        {judgments.state === 'ready' && models.length > 0 && (
          <nav className="foot pager" aria-label="Judgment pages">
            {afters.length > 0 && (
              <button type="button" className="btn btn-sm" onClick={() => setAfters([])}>
                Newest judgments
              </button>
            )}
            {judgments.data.rows.length >= JUDGMENT_PAGE && (
              <button
                type="button"
                className="btn btn-sm"
                data-testid="judgments-next"
                onClick={() => {
                  const last = judgments.data.rows[judgments.data.rows.length - 1];
                  setAfters([...afters, [String(last[columnIndex(judgments.data, 'recorded_at')]), String(last[columnIndex(judgments.data, 'execution_id')])]]);
                }}
              >
                Older judgments
              </button>
            )}
            <span className="muted small">Evidence is attached to the version it judged. A newer commit, parameter set or Model version starts with no judgment until a Verifier runs against it.</span>
          </nav>
        )}
      </section>

      <section className="panel" aria-labelledby="src-h">
        <header className="panel-bar">
          <h2 id="src-h" className="ph">
            Source provenance
          </h2>
        </header>
        <dl className="dkv pad" data-testid="provenance">
          <dt>Repository</dt>
          <dd>{source?.repository ? <Ref card={source.repository} /> : 'not recorded'}</dd>
          <dt>Commit</dt>
          <dd>{source?.commit ?? 'not recorded'}</dd>
          <dt>Dirty</dt>
          <dd>{source?.dirty === undefined ? 'not recorded' : source.dirty ? 'true: results may not be reproducible from the commit alone' : 'false'}</dd>
          <dt>URI</dt>
          <dd>{source?.uri ?? 'not recorded'}</dd>
          <dt>Experiment</dt>
          <dd>
            <Ref card={experiment} />
          </dd>
          <dt>Not captured</dt>
          <dd className="prose">Secrets, unrestricted environment variables and source archives are never recorded implicitly.</dd>
        </dl>
      </section>
    </>
  );
}

function Judgments({ result, models }: { result: QueryResult; models: readonly (CardTypes.CardRef & { uid: string })[] }) {
  const col = (name: string) => columnIndex(result, name);
  const byUid = new Map(models.map((model) => [model.uid, model]));
  /** Only judgments of a Model version this Run recorded, matched by its exact UID. */
  const rows = result.rows.filter((row) => byUid.has(String(row[col('subject_card_uid')])));
  const judged = new Set(rows.map((row) => String(row[col('subject_card_uid')])));
  const unjudged = models.filter((model) => !judged.has(model.uid));
  return (
    <>
      <p className={`banner ${rows.length ? '' : 'warn'} flush`} data-testid="evidence-note">
        {rows.length ? 'Each judgment below was recorded against the exact Model version this run recorded.' : `No Verifier has judged ${models.map(cardLabel).join(', ')} since this run started.`}
        {rows.length > 0 && unjudged.length > 0 && ` No judgment yet for ${unjudged.map(cardLabel).join(', ')}.`}
      </p>
      {rows.length > 0 && (
        <div className="outs-wrap flush">
          <table className="outs" data-testid="judgments">
            <thead>
              <tr>
                <th scope="col">Model version</th>
                <th scope="col">Verifier</th>
                <th scope="col">Judgment</th>
                <th scope="col">Execution</th>
                <th scope="col">Judged (UTC)</th>
              </tr>
            </thead>
            <tbody>
              {rows.map((row) => {
                const model = byUid.get(String(row[col('subject_card_uid')]))!;
                return (
                  <tr key={String(row[col('execution_id')])} data-model={model.uid}>
                    <td>{cardLabel(model)}</td>
                    <td className="mono small">{String(row[col('verifier_card_uid')] ?? '—')}</td>
                    <td>
                      <Status status={verdictStatus(row[col('verdict')])} />
                    </td>
                    <td className="mono small">{String(row[col('execution_id')])}</td>
                    <td>{utc(String(row[col('recorded_at')]))}</td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}
    </>
  );
}
