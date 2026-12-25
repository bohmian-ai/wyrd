/** Every metric one Run recorded, and the full history of the open one as a chart or its exact points. */
import { useState } from 'react';
import { CELL, SearchInput, Segmented } from '@spa/components/library';
import { EmptyState, FOCUS, TableHead, TableRow, cn } from '@spa/components/ui/core';
import { NOTE } from '@spa/features/cards/parts';
import { fmtElapsed, fmtMetric, latestMetric, metricNames } from '@spa/lib/experiment';
import { fmtTimestamp, readTimeZoneMode } from '@spa/lib/time';
import { useCurves } from './curves';
import { AXES, MetricChart, MorePoints } from './parts';
import type { RunViewProps } from './RunPage';

const DISPLAYS = [
  { value: 'chart', label: 'Chart' },
  { value: 'table', label: 'Table' },
] as const;

export function Metrics({ run, search, apply }: RunViewProps) {
  const [find, setFind] = useState('');
  const names = metricNames([run]);
  const open = search.metric ?? names.at(0);
  const { curves, partial, loadMore, more } = useCurves(open === undefined ? [] : [{ runId: run.run_id, name: open }]);
  const timeZone = readTimeZoneMode();
  if (open === undefined) {
    return <EmptyState title="No metrics" description={`This Run recorded no metric${run.status === 'running' ? ' yet' : ''}.`} />;
  }
  const latest = latestMetric(run, open);
  const points = curves[0].history?.points ?? [];
  const axis = search.axis ?? 'step';
  const shown = names.filter((name) => name.toLowerCase().includes(find.trim().toLowerCase()));

  return (
    <div className="grid flex-1 min-[900px]:grid-cols-[minmax(260px,340px)_minmax(0,1fr)]">
      <div className="min-w-0 border-[var(--border)] max-[899px]:border-b min-[900px]:border-r">
        <div className="p-3">
          <SearchInput label="Search metrics" value={find} onChange={setFind} />
        </div>
        <ul aria-label="Metrics" className="m-0 max-h-[70vh] list-none overflow-y-auto p-2 pt-0 max-[899px]:max-h-[30vh]">
          {shown.map((name) => {
            const point = latestMetric(run, name);
            return (
              <li key={name}>
                <button
                  type="button"
                  title={name}
                  aria-current={name === open ? 'true' : undefined}
                  onClick={() => apply({ metric: name })}
                  className={cn(
                    'flex h-9 w-full cursor-pointer items-center gap-2.5 rounded-md border-0 bg-transparent px-2.5 text-left font-mono text-[12px] text-[var(--text)] hover:bg-[var(--surface-hover)]',
                    name === open && 'bg-[var(--declare-soft)] text-[var(--declare)] hover:bg-[var(--declare-soft)]',
                    FOCUS,
                    'focus-visible:-outline-offset-2',
                  )}
                >
                  <span className="min-w-0 flex-1 truncate">{name}</span>
                  {point && <span>{fmtMetric(point.value)}</span>}
                  {point && <span className="w-14 truncate text-right text-[var(--muted)]">{String(point.step)}</span>}
                </button>
              </li>
            );
          })}
        </ul>
        {shown.length === 0 && <p className={cn(NOTE, 'px-5 pb-4')}>No matching metrics.</p>}
      </div>
      <section aria-label={`Metric ${open}`} className="grid min-w-0 content-start gap-4 p-5 max-[740px]:p-3.5">
        <header className="flex flex-wrap items-center gap-x-4 gap-y-2">
          <div className="min-w-0 flex-1">
            <h2 className="m-0 truncate font-mono text-[14px] font-semibold" title={open}>
              {open}
            </h2>
            <p className={cn(NOTE, 'mt-0.5')}>
              {latest ? `Latest ${latest.value} at step ${latest.step}` : 'This Run did not record this metric.'}
              {curves[0].history && ` · ${points.length} points loaded`}
            </p>
          </div>
          <Segmented
            label="Horizontal axis"
            value={axis}
            options={AXES}
            onChange={(next) => apply({ axis: next === 'elapsed' ? next : undefined }, true)}
          />
          <Segmented
            label="Show as"
            value={search.show ?? 'chart'}
            options={DISPLAYS}
            onChange={(next) => apply({ show: next === 'table' ? next : undefined }, true)}
          />
        </header>
        {search.show === 'table' && curves[0].history ? (
          <div className="max-h-[60vh] overflow-auto rounded-md border border-[var(--border)]">
            <table aria-label={`Points of ${open}`} className="w-full border-collapse text-left whitespace-nowrap">
              <TableHead>
                <tr>
                  <th scope="col" className={cn(CELL, 'h-9')}>Step</th>
                  <th scope="col" className={CELL}>Value</th>
                  <th scope="col" className={CELL}>Elapsed</th>
                  <th scope="col" className={CELL}>Observed</th>
                </tr>
              </TableHead>
              <tbody>
                {points.map((point, index) => (
                  <TableRow key={index} className="h-8 border-[var(--border-soft)]">
                    <td className={cn(CELL, 'font-mono text-[12px]')}>{String(point.step)}</td>
                    <td className={cn(CELL, 'font-mono text-[12px]')}>{point.value}</td>
                    <td className={CELL}>{fmtElapsed(Date.parse(point.timestamp) - Date.parse(run.started_at))}</td>
                    <td className={cn(CELL, 'text-[var(--muted)]')}>{fmtTimestamp(point.timestamp, timeZone)}</td>
                  </TableRow>
                ))}
              </tbody>
            </table>
          </div>
        ) : (
          <MetricChart name={open} axis={axis} lines={[{ run, place: 0, curve: curves[0] }]} height={340} />
        )}
        <MorePoints partial={partial} more={more} loadMore={loadMore} />
      </section>
    </div>
  );
}
