/**
 * The selected Run's stored plot images: one bounded page of its files whose
 * recorded content type is an image, each drawn lazily by the browser from
 * the artifact route's bounded preview, with its provenance. A plot opens its
 * file in Artifacts.
 */
import { useState } from 'react';
import type { CardTypes } from 'wyrd-ai';
import type { TrackingPage } from 'wyrd-ai-ui/contract';
import { fmtBytes } from 'wyrd-ai-ui/format';
import { previewOf } from '~/lib/artifacts';
import { runName } from './metrics';
import { Loading, MoveLink, ProblemState, Ref, utc } from './parts';
import type { ArtifactHref, RunContext, ViewProps } from './types';
import { outcome, useReads } from './useReads';

/** Plots one page lists. */
const PLOT_PAGE = 24;

export interface PlotsViewProps extends ViewProps {
  readonly context: RunContext;
  readonly artifactHref: ArtifactHref;
}

export function PlotsView(props: PlotsViewProps) {
  const { context, executor, refresh, artifactHref } = props;
  const { run } = context;
  /** Continuations of the pages read before this one; the last names this page. */
  const [cursors, setCursors] = useState<string[]>([]);
  const cursor = cursors[cursors.length - 1];
  const answer = useReads(executor, [{ read: 'files', run_id: run.run_id, query: { content_type: 'image/', limit: PLOT_PAGE, ...(cursor ? { cursor } : {}) } }], refresh);
  const page = answer.state === 'ready' ? outcome<TrackingPage<CardTypes.RunFile>>(answer.data[0]) : answer;
  return (
    <section className="panel" aria-labelledby="pl-h">
      <header className="panel-bar">
        <h2 id="pl-h" className="ph">
          Plots
        </h2>
        <span className="muted small">stored images logged by {runName(run)}</span>
      </header>
      {page.state === 'loading' ? (
        <Loading what="plots" />
      ) : page.state === 'error' ? (
        <ProblemState problem={page.problem} />
      ) : page.data.items.length ? (
        <>
          <div className="plot-grid" data-testid="plots">
            {page.data.items.map((file) => {
              const preview = previewOf(file.relative_path, file.size_bytes);
              const name = file.path.split('/').pop() || file.path;
              return (
                <figure key={file.path} className="plot" data-plot={file.path}>
                  <MoveLink nav={props} patch={{ tab: 'artifacts', path: file.path, p: undefined }} aria-label={`Open ${name} in Artifacts`}>
                    {preview.kind === 'image' && file.artifact.uid ? (
                      <img src={artifactHref(file.artifact.uid, file.relative_path, true)} alt={name} loading="lazy" />
                    ) : (
                      <span className="state" data-state="unsupported">
                        {preview.kind === 'blocked' ? preview.why : 'No inline picture'} Open it in Artifacts for the reader’s preview.
                      </span>
                    )}
                  </MoveLink>
                  <figcaption>
                    <b>{name}</b>
                    <span className="mono small">{file.path}</span>
                    <span className="sub">
                      {file.content_type ?? 'unknown type'} · {fmtBytes(file.size_bytes)} · recorded {utc(file.recorded_at)} UTC
                    </span>
                    <Ref card={file.artifact} />
                  </figcaption>
                </figure>
              );
            })}
          </div>
          <nav className="foot pager" aria-label="Plot pages">
            {cursors.length > 0 && (
              <button type="button" className="btn btn-sm" onClick={() => setCursors([])}>
                First page
              </button>
            )}
            {page.data.next_cursor && (
              <button type="button" className="btn btn-sm" data-testid="plots-next" onClick={() => setCursors([...cursors, page.data.next_cursor!])}>
                Next page
              </button>
            )}
            <span className="muted small">These are stored image Artifacts uploaded by the producer and shown as recorded. The curves on Metrics and Hardware are drawn from recorded points; the two are never mixed.</span>
          </nav>
        </>
      ) : (
        <p className="note box pad-m" role="status" data-testid="plots-empty">
          {runName(run)} logged no image{run.status === 'running' ? ' yet' : ''}.
        </p>
      )}
    </section>
  );
}
