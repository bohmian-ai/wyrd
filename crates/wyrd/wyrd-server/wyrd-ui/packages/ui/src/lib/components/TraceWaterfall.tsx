/**
 * Every retained span of one trace as a tree against the trace's timeline.
 * Levels below the second start collapsed, except the path to the selected
 * span; a collapsed span shows how many children it holds. "Expand all" opens
 * every level and "Errors only" keeps error spans and their ancestors. An axis
 * marks round offsets from the trace start up to its end. Names come from
 * data and never colour a span: each recorded service takes the series
 * palette's colour by first appearance, named in the Services key, and an
 * error span takes the failure colour beside its ✕ by recorded status alone.
 */
import { useState } from 'react';
import type { ActionProps } from '../contract.js';
import { spanTree, type TraceWaterfallProps } from '../loaders.js';
import { fmtDuration } from '../format.js';
import { SERIES_COLORS } from '../plot.js';
import ActionNote from './ActionNote.js';
import EmptyState from './EmptyState.js';
import './TraceWaterfall.css';

type Props = TraceWaterfallProps & ActionProps;

/** An axis offset: milliseconds below a second, else seconds without trailing zeros. */
const axisText = (ms: number) => (ms > 0 && ms < 1000 ? `${Math.round(ms)}ms` : `${Number((ms / 1000).toFixed(2))}s`);

export default function TraceWaterfall({ input, result, actions = {}, onaction }: Props) {
  /** Spans whose children show; `undefined` until the reader toggles one, meaning the first level only. */
  const [opened, setOpened] = useState<ReadonlySet<string> | undefined>();
  const [errorsOnly, setErrorsOnly] = useState(false);

  const spans = result.state === 'populated' ? spanTree(result.data) : [];
  const total = Math.max(0, ...spans.map((span) => span.startMs + span.durationMs));
  /** Each recorded service, in order of first appearance; an unrecorded service is its own entry. */
  const services = [...new Set(spans.map((span) => span.service ?? null))];
  const serviceColor = (service: string | null | undefined) => SERIES_COLORS[services.indexOf(service ?? null) % SERIES_COLORS.length];
  const parents = new Map(spans.map((span) => [span.spanId, span.depth === 0 ? null : span.parentId]));
  /** The selected span's ancestors: open by default so a deep selection is never hidden. */
  const path = new Set<string>();
  for (let id = parents.get(input.spanId ?? ''); id && !path.has(id); id = parents.get(id)) path.add(id);
  const open = (span: (typeof spans)[number]) => (opened ? opened.has(span.spanId) : span.depth === 0 || path.has(span.spanId));
  const allOpen = spans.every((span) => span.children === 0 || open(span));

  /** Error spans and every ancestor of one. */
  const erring = new Set<string>();
  for (const span of spans.filter((each) => each.error))
    for (let id: string | null | undefined = span.spanId; id && !erring.has(id); id = parents.get(id)) erring.add(id);

  /** Spans on screen: preorder, skipping what lies under a closed span; "Errors only" opens every error path. */
  const visible: typeof spans = [];
  let closedAt = Infinity;
  for (const span of spans) {
    if (!errorsOnly && span.depth > closedAt) continue;
    closedAt = open(span) ? Infinity : span.depth;
    if (!errorsOnly || erring.has(span.spanId)) visible.push(span);
  }

  function toggle(spanId: string) {
    const next = new Set(opened ?? spans.filter(open).map((span) => span.spanId));
    if (!next.delete(spanId)) next.add(spanId);
    setOpened(next);
  }

  /** Round offsets from the start, about four of them, then the trace's end. */
  const ticks: number[] = [];
  if (total > 0) {
    const rough = total / 4;
    const power = 10 ** Math.floor(Math.log10(rough));
    const step = ([1, 2, 5, 10].find((each) => each * power >= rough) ?? 10) * power;
    for (let at = 0; at < total * 0.9; at += step) ticks.push(at);
    ticks.push(total);
  }

  const selectState = actions['trace.select'];
  const blocked = !onaction || selectState?.state === 'pending' || selectState?.state === 'unavailable';

  if (result.state === 'populated') {
    return (
      <div className="wyrd-trace-waterfall">
        <div className="wyrd-trace-waterfall-tools">
          <span className="wyrd-trace-waterfall-caption">Waterfall · collapsed below 2 levels · selected path stays open</span>
          <button
            type="button"
            className="wyrd-trace-waterfall-tool"
            aria-pressed={allOpen}
            onClick={() => setOpened(allOpen ? new Set() : new Set(spans.map((span) => span.spanId)))}
          >
            {allOpen ? 'Collapse all' : 'Expand all'}
          </button>
          <button type="button" className="wyrd-trace-waterfall-tool" aria-pressed={errorsOnly} disabled={erring.size === 0} onClick={() => setErrorsOnly(!errorsOnly)}>
            Errors only
          </button>
          <ActionNote state={selectState} />
        </div>
        <ul className="wyrd-trace-waterfall-key" aria-label="Services">
          {services.map((service) => (
            <li key={JSON.stringify(service)} className="wyrd-trace-waterfall-item">
              <i className="wyrd-trace-waterfall-swatch" style={{ background: serviceColor(service) }}></i>
              {service ?? '∅'}
            </li>
          ))}
          {spans.some((span) => span.error) && (
            <li className="wyrd-trace-waterfall-item">
              <i className="wyrd-trace-waterfall-swatch" style={{ background: 'var(--danger)' }}></i>✕ error
            </li>
          )}
        </ul>
        <div className="wyrd-trace-waterfall-row wyrd-trace-waterfall-axis" aria-hidden="true">
          <span></span>
          <span className="wyrd-trace-waterfall-service"></span>
          <span className="wyrd-trace-waterfall-ticks">
            {ticks.map((at, index) => (
              <span
                key={index}
                className={`wyrd-trace-waterfall-tick${index === 0 ? ' wyrd-trace-waterfall-first' : ''}${index === ticks.length - 1 ? ' wyrd-trace-waterfall-last' : ''}`}
                style={{ left: `${(at / total) * 100}%` }}
              >
                {axisText(at)}
              </span>
            ))}
          </span>
          <span></span>
        </div>
        <ol className="wyrd-trace-waterfall-tree" role="tree" aria-label={`Spans of trace ${input.traceId}`}>
          {visible.map((span) => (
            <li
              key={span.spanId}
              role="treeitem"
              className={`wyrd-trace-waterfall-row wyrd-trace-waterfall-item${span.error ? ' wyrd-trace-waterfall-error' : ''}`}
              aria-level={span.depth + 1}
              aria-expanded={span.children > 0 ? open(span) : undefined}
              aria-selected={span.spanId === input.spanId}
            >
              <span className="wyrd-trace-waterfall-name">
                {Array.from({ length: span.depth }, (_, level) => (
                  <span key={level} className="wyrd-trace-waterfall-guide" aria-hidden="true"></span>
                ))}
                {span.children > 0 ? (
                  <button type="button" className="wyrd-trace-waterfall-twisty" aria-label={`${open(span) ? 'Collapse' : 'Expand'} ${span.name}`} onClick={() => toggle(span.spanId)}>
                    {open(span) ? '▾' : '▸'}
                  </button>
                ) : (
                  <span className="wyrd-trace-waterfall-twisty" aria-hidden="true"></span>
                )}
                <button
                  type="button"
                  className="wyrd-trace-waterfall-select"
                  title={span.name}
                  disabled={blocked}
                  onClick={() => onaction?.({ name: 'trace.select', input: { trace_id: input.traceId, span_id: span.spanId } })}
                >
                  {span.error && (
                    <>
                      <span aria-label="error">✕</span>{' '}
                    </>
                  )}
                  {span.name}
                </button>
                {span.children > 0 && !open(span) && !errorsOnly && (
                  <span className="wyrd-trace-waterfall-collapsed" title={`${span.children} child spans collapsed`}>
                    +{span.children}
                  </span>
                )}
              </span>
              <span className="wyrd-trace-waterfall-service">{span.service ?? '∅'}</span>
              <span className="wyrd-trace-waterfall-track" aria-hidden="true">
                <span
                  className="wyrd-trace-waterfall-bar"
                  style={{
                    background: span.error ? 'var(--danger)' : serviceColor(span.service),
                    left: `${total > 0 ? (span.startMs / total) * 100 : 0}%`,
                    width: `${total > 0 ? Math.max(0.5, (span.durationMs / total) * 100) : 100}%`
                  }}
                ></span>
              </span>
              <span className="wyrd-trace-waterfall-duration">{fmtDuration(Math.round(span.durationMs))}</span>
            </li>
          ))}
        </ol>
      </div>
    );
  }
  if (result.state === 'empty') return <EmptyState state="empty" title={result.reason} />;
  if (result.state === 'loading') return <EmptyState state="loading" title={`Loading trace ${input.traceId}`} />;
  return <EmptyState state={result.state} problem={result.problem} />;
}
