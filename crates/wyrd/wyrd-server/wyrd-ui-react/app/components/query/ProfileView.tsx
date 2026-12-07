import { useEffect, useMemo, useRef, useState } from 'react';
import type { QueryExecutionProfile } from 'wyrd-ai-ui/loaders';
import { FAMILIES, NODE, computeRanking, insights, layout, metricText, nanos, nodeName, statistics } from '$lib/query-profile';
import { Button, KeyValueList, Section, cn } from '~/components/ui/primitives';
import { CODE, EYEBROW, FOCUS, HINT, NOTE, SubHead, TABLE, TD, TH, kv } from './parts';

const ZOOM = { min: 0.2, max: 2.5, step: 1.25 } as const;
const PAN = 48;
const PHASES: Record<string, string> = {
  cut_read: 'Read the source cut',
  cut_materialize: 'Materialize the cut',
  scribe_listing: 'List live Scribes',
  provider_setup: 'Set up table providers',
  physical_planning: 'Plan',
  scan_sizing: 'Size scans',
  admission: 'Admission',
  audit_bind: 'Bind the read audit',
};

const SUB = 'text-[11px] text-[var(--muted)]';
const NUM = 'text-right whitespace-nowrap';
const PINNED = 'sticky top-0 border-b-0 bg-[var(--surface)] shadow-[inset_0_-1px_0_var(--border)]';
const CARDS = 'grid grid-cols-[repeat(auto-fit,minmax(min(100%,340px),1fr))] items-start gap-4';
const SVG_META = 'fill-[var(--muted)] font-mono text-[10.5px]';

const rowsText = (rows: number | null | undefined) => (rows == null ? 'rows unknown' : metricText(rows, 'rows'));
const percent = (share: number) => `${share < 0.01 && share > 0 ? '<1' : Math.round(share * 100)}%`;
const clampZoom = (k: number) => Math.min(ZOOM.max, Math.max(ZOOM.min, k));

/** The graph's offset in screen pixels and its scale. */
type View = { x: number; y: number; k: number };
const zoomed = (view: View, by: number, at: { x: number; y: number }): View => {
  const k = clampZoom(view.k * by);
  return { k, x: at.x - ((at.x - view.x) * k) / view.k, y: at.y - ((at.y - view.y) * k) / view.k };
};

/**
 * Profile: one execution's operator graph, row flow and stages, the selected
 * operator's measured detail, operators ranked by the compute they reported,
 * scan, pruning, spill and memory statistics, and observations the evidence
 * supports. Elapsed wall time stays apart from summed operator compute, which
 * overlaps across partitions and stages. A value no operator reported reads
 * as unknown. Expressions arrive redacted; nothing here holds a row.
 */
export function ProfileView({ profile, recordedAt }: { profile: QueryExecutionProfile; recordedAt?: string }) {
  const graph = useMemo(() => layout(profile), [profile]);
  const compute = useMemo(() => computeRanking(profile), [profile]);
  const stats = useMemo(() => statistics(profile), [profile]);
  const notes = useMemo(() => insights(profile), [profile]);
  const shareOf = useMemo(() => new Map(compute.ranked.map((each) => [each.node.id, each.share])), [compute]);
  const [selected, setSelected] = useState<number>();
  const node = profile.nodes.find((each) => each.id === (selected ?? profile.nodes[0]?.id));

  const [view, setView] = useState<View>({ x: 16, y: 16, k: 1 });
  const box = useRef<HTMLDivElement>(null);
  const centre = () => (box.current ? { x: box.current.clientWidth / 2, y: box.current.clientHeight / 2 } : { x: 0, y: 0 });
  const fit = () => {
    if (!box.current) return;
    const { width, height } = box.current.getBoundingClientRect();
    const k = clampZoom(Math.min((width - 32) / graph.width, (height - 32) / graph.height, 1));
    setView({ k, x: (width - graph.width * k) / 2, y: Math.max(16, (height - graph.height * k) / 2) });
  };
  useEffect(fit, [graph]);
  // React listens to wheel passively, and zooming must keep the page from scrolling.
  useEffect(() => {
    const element = box.current;
    if (!element) return;
    const wheel = (event: WheelEvent) => {
      event.preventDefault();
      const rect = element.getBoundingClientRect();
      setView((current) => zoomed(current, event.deltaY < 0 ? ZOOM.step : 1 / ZOOM.step, { x: event.clientX - rect.left, y: event.clientY - rect.top }));
    };
    element.addEventListener('wheel', wheel, { passive: false });
    return () => element.removeEventListener('wheel', wheel);
  }, []);

  const pan = (event: React.PointerEvent) => {
    if ((event.target as Element).closest('[data-node]')) return;
    const start = { px: event.clientX, py: event.clientY, x: view.x, y: view.y };
    const move = (next: PointerEvent) => setView((current) => ({ ...current, x: start.x + next.clientX - start.px, y: start.y + next.clientY - start.py }));
    window.addEventListener('pointermove', move);
    window.addEventListener('pointerup', () => window.removeEventListener('pointermove', move), { once: true });
  };
  const keys = (event: React.KeyboardEvent) => {
    if (event.target !== event.currentTarget) return;
    const moves: Record<string, [number, number]> = { ArrowLeft: [PAN, 0], ArrowRight: [-PAN, 0], ArrowUp: [0, PAN], ArrowDown: [0, -PAN] };
    const by = moves[event.key];
    if (by) {
      event.preventDefault();
      setView((current) => ({ ...current, x: current.x + by[0], y: current.y + by[1] }));
    } else if (event.key === '+' || event.key === '=') setView((current) => zoomed(current, ZOOM.step, centre()));
    else if (event.key === '-') setView((current) => zoomed(current, 1 / ZOOM.step, centre()));
    else if (event.key === '0') fit();
  };

  return (
    <div className="flex flex-col gap-4">
      <Section
        aria-label="Profile summary"
        title="Profile"
        actions={
          <span className={HINT}>
            {profile.request_id}
            {recordedAt ? ` · recorded ${recordedAt.slice(0, 19).replace('T', ' ')} UTC` : ''}
          </span>
        }
      >
        <KeyValueList
          items={[
            kv('outcome', profile.outcome),
            kv('query_class', profile.query_class),
            kv(
              'wall time',
              <>
                {nanos(profile.wall_time_ns)} <span className={SUB}>elapsed, start to terminal</span>
              </>
            ),
            kv(
              'summed compute',
              <>
                {compute.summed === undefined ? 'unknown' : nanos(compute.summed)}{' '}
                <span className={SUB}>operators' elapsed_compute added up; parallel work overlaps, so it can exceed wall time</span>
              </>
            ),
            kv(
              'coverage',
              <>
                {profile.coverage.metrics}
                {profile.coverage.gaps.length ? ` · ${profile.coverage.gaps.join(', ')}` : ''}
                {profile.coverage.truncated_nodes ? ` · ${profile.coverage.truncated_nodes} operators truncated` : ''}
              </>
            ),
            kv(
              'stages',
              profile.stages.length
                ? profile.stages.map((stage) => `stage ${stage.id} · ${stage.tasks == null ? 'tasks unknown' : `${stage.tasks} tasks`}`).join(' · ')
                : 'none · ran in one process'
            ),
          ]}
        />
      </Section>

      <div className="grid grid-cols-[minmax(0,1fr)_340px] items-start gap-4 max-[1100px]:grid-cols-1">
        <Section
          aria-label="Operator graph"
          title="Operators"
          padded={false}
          actions={
            <>
              <Button type="button" size="xs" className="w-7 px-0" onClick={() => setView((current) => zoomed(current, 1 / ZOOM.step, centre()))} aria-label="Zoom out">
                −
              </Button>
              <Button type="button" size="xs" className="w-7 px-0" onClick={() => setView((current) => zoomed(current, ZOOM.step, centre()))} aria-label="Zoom in">
                +
              </Button>
              <Button type="button" size="xs" onClick={fit}>
                Fit
              </Button>
            </>
          }
        >
          {/* The graph pans with arrow keys and zooms with + and -, so it takes focus. */}
          <div
            className={cn('h-[460px] cursor-grab touch-none overflow-hidden bg-[var(--bg)] max-[600px]:h-[360px]', FOCUS)}
            ref={box}
            role="application"
            aria-label="Operator graph: arrow keys pan, + and − zoom, 0 fits"
            tabIndex={0}
            onPointerDown={pan}
            onKeyDown={keys}
          >
            <svg width="100%" height="100%">
              <g transform={`translate(${view.x},${view.y}) scale(${view.k})`}>
                {graph.edges.map((edge) => (
                  <g key={`${edge.from}-${edge.to}`}>
                    <path className={cn('fill-none stroke-[var(--muted)] stroke-[1.25]', edge.exchange && '[stroke-dasharray:5_4]')} d={edge.path} />
                    <text className={SVG_META} x={edge.label.x + 6} y={edge.label.y + 4}>
                      {rowsText(edge.rows)}
                    </text>
                  </g>
                ))}
                {graph.nodes.map((placed) => {
                  const share = shareOf.get(placed.node.id);
                  const on = node?.id === placed.node.id;
                  const stage = placed.node.stage != null ? placed.node.stage : undefined;
                  return (
                    <g
                      key={placed.node.id}
                      data-node={placed.node.id}
                      className="group cursor-pointer outline-none"
                      role="button"
                      tabIndex={0}
                      aria-pressed={on}
                      aria-label={`${nodeName(placed.node)}${stage !== undefined ? `, stage ${stage}` : ''}`}
                      transform={`translate(${placed.x},${placed.y})`}
                      onClick={() => setSelected(placed.node.id)}
                      onKeyDown={(event) => {
                        if (event.key !== 'Enter' && event.key !== ' ') return;
                        event.preventDefault();
                        setSelected(placed.node.id);
                      }}
                    >
                      <rect
                        className={cn(
                          'group-focus-visible:stroke-[var(--declare)] group-focus-visible:stroke-2',
                          on ? 'fill-[var(--declare-soft)] stroke-[var(--declare)] stroke-2' : 'fill-[var(--surface)] stroke-[var(--border)]'
                        )}
                        width={NODE.width}
                        height={NODE.height}
                        rx="2"
                      />
                      {share !== undefined && <rect className="fill-[var(--declare)]" y={NODE.height - 3} width={NODE.width * share} height="3" />}
                      <text className="fill-[var(--text)] font-mono text-[12px] font-semibold" x="10" y="21">
                        {placed.node.operator.length > 26 ? `${placed.node.operator.slice(0, 25)}…` : placed.node.operator}
                      </text>
                      <text className={SVG_META} x="10" y="41">
                        #{placed.node.id}
                        {stage !== undefined ? ` · stage ${stage}` : ''} · {share === undefined ? 'compute unknown' : `${percent(share)} compute`}
                      </text>
                    </g>
                  );
                })}
              </g>
            </svg>
          </div>
          <p className={cn(HINT, 'flex flex-wrap items-center gap-x-2 gap-y-1.5 border-t border-[var(--border)] px-4 py-2')}>
            <span className="inline-block w-[18px] border-t-[1.5px] border-[var(--muted)]" />
            row flow, rows each input produced <span className="ml-2 inline-block w-[18px] border-t-[1.5px] border-dashed border-[var(--muted)]" />
            exchange between stages · bar: share of summed compute
          </p>
        </Section>

        {node && (
          <Section aria-label="Selected operator" title="Selected" padded={false} actions={<span className={HINT}>{nodeName(node)}</span>}>
            <KeyValueList
              className="px-4 py-3.5"
              items={[
                kv('operator', <span title={node.operator}>{node.operator}</span>),
                kv('id', node.id),
                kv('parent', node.parent == null ? 'none · root' : `#${node.parent}`),
                kv('stage', node.stage == null ? 'none' : node.stage),
                kv(
                  'rows in',
                  profile.edges
                    .filter((edge) => edge.to === node.id)
                    .map((edge) => `#${edge.from} ${rowsText(edge.rows)}`)
                    .join(' · ') || 'none · a source'
                ),
                kv('compute', shareOf.has(node.id) ? `${percent(shareOf.get(node.id) ?? 0)} of summed` : 'unknown'),
              ]}
            />
            <SubHead title="Expressions" detail="literals and binds shown as ?" />
            {node.expressions.length ? <pre className={CODE}>{node.expressions.join('\n')}</pre> : <p className={NOTE}>None rendered for this operator.</p>}
            <SubHead title="Metrics" detail={node.metrics.length} />
            {node.metrics.length ? (
              <div className="max-h-[280px] overflow-auto" role="region" aria-label={`Metrics of ${nodeName(node)}`} tabIndex={-1}>
                <table className={TABLE}>
                  <thead>
                    <tr>
                      {/* Collapsed borders do not travel with a pinned cell, so the pinned header draws its rule as a shadow. */}
                      <th scope="col" className={cn(TH, PINNED)}>
                        metric
                      </th>
                      <th scope="col" className={cn(TH, NUM, PINNED)}>
                        value
                      </th>
                      <th scope="col" className={cn(TH, PINNED)}>
                        basis
                      </th>
                    </tr>
                  </thead>
                  <tbody>
                    {node.metrics.map((metric) => (
                      <tr key={metric.name + metric.basis}>
                        <td className={TD}>{metric.name}</td>
                        <td className={cn(TD, NUM)}>{metricText(metric.value, metric.unit)}</td>
                        <td className={TD}>{metric.basis}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            ) : (
              <p className={NOTE}>Unknown: this operator reported no metrics.</p>
            )}
          </Section>
        )}
      </div>

      <div className={CARDS}>
        <Section aria-label="Expensive operators" title="Most compute" padded={false} actions={<span className={HINT}>share of summed reported compute</span>}>
          {compute.ranked.length ? (
            <>
              <ol className="m-0 list-none p-1.5">
                {compute.ranked.slice(0, 8).map((each) => (
                  <li key={each.node.id}>
                    <button
                      type="button"
                      className={cn(
                        'grid w-full cursor-pointer grid-cols-[minmax(0,1fr)_auto] gap-x-3 gap-y-1 rounded-[2px] border-0 bg-transparent px-2.5 py-2 text-left text-[12px] text-[var(--text)] hover:bg-[var(--surface-hover)]',
                        FOCUS,
                        node?.id === each.node.id && 'bg-[var(--surface-hover)]'
                      )}
                      onClick={() => setSelected(each.node.id)}
                    >
                      <span className="truncate font-mono">{nodeName(each.node)}</span>
                      <span className="font-mono tabular-nums">
                        {nanos(each.compute)} · {percent(each.share)}
                      </span>
                      <span className="col-span-full h-[3px] bg-[var(--border-soft)]" aria-hidden="true">
                        <i className="block h-full bg-[var(--declare)]" style={{ width: `${each.share * 100}%` }} />
                      </span>
                    </button>
                  </li>
                ))}
              </ol>
              {compute.unreported > 0 && <p className={NOTE}>{compute.unreported} operators reported no compute; their share is unknown.</p>}
            </>
          ) : (
            <p className={NOTE}>Unknown: no operator reported elapsed_compute.</p>
          )}
        </Section>

        <Section aria-label="Statistics" title="Scan, pruning, spill and memory" padded={false}>
          {FAMILIES.map((family) => (
            <div className="flex flex-col gap-1.5 border-b border-[var(--border-soft)] px-4 py-3 last:border-b-0" key={family.id}>
              <span className={EYEBROW}>{family.label}</span>
              {stats[family.id].length ? (
                <table className="w-full border-collapse font-mono text-[12px] tabular-nums">
                  <tbody>
                    {stats[family.id].map((stat) => (
                      <tr key={stat.name}>
                        <td className="py-1 [overflow-wrap:anywhere]">{stat.name}</td>
                        <td className={cn(NUM, 'py-1 pl-3')}>{metricText(stat.value, stat.unit)}</td>
                        <td className={cn(SUB, 'py-1 pl-3')}>
                          {stat.aggregate} · {stat.reporting} {stat.reporting === 1 ? 'operator' : 'operators'}
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              ) : (
                <p className={cn(SUB, 'm-0')}>Unknown: no operator reported a {family.label.toLowerCase()} metric.</p>
              )}
            </div>
          ))}
        </Section>

        <Section aria-label="Insights" title="Insights" padded={false} actions={<span className={HINT}>from measured values only</span>}>
          {notes.length ? (
            <ul className="m-0 list-none px-4 pt-1.5 pb-3">
              {notes.map((note, index) => (
                <li className="flex flex-col gap-0.5 border-b border-[var(--border-soft)] py-2 text-[13px] last:border-b-0" key={index}>
                  {note.node !== undefined ? (
                    <button type="button" className={cn('cursor-pointer border-0 bg-transparent p-0 text-left text-[var(--declare)] hover:underline', FOCUS)} onClick={() => setSelected(note.node)}>
                      {note.text}
                    </button>
                  ) : (
                    note.text
                  )}
                  <span className={HINT}>{note.evidence}</span>
                </li>
              ))}
            </ul>
          ) : (
            <p className={NOTE}>The measured values support no observation beyond the figures above.</p>
          )}
        </Section>

        <Section aria-label="Oracle steps" title="Before execution" padded={false} actions={<span className={HINT}>Oracle's measured steps</span>}>
          {profile.phases.length ? (
            <table className={TABLE}>
              <tbody>
                {profile.phases.map((phase, index) => (
                  <tr key={index}>
                    <td className={TD}>
                      {PHASES[phase.phase] ?? phase.phase} <span className={SUB}>{phase.phase}</span>
                    </td>
                    <td className={cn(TD, NUM)}>{nanos(phase.elapsed_ns)}</td>
                  </tr>
                ))}
              </tbody>
            </table>
          ) : (
            <p className={NOTE}>Unknown: no step was measured.</p>
          )}
        </Section>
      </div>
    </div>
  );
}
