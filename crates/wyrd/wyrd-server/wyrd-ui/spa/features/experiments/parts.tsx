/** Pieces every view of recorded Runs shares. */
import type { ReactNode } from 'react';
import { Link } from '@tanstack/react-router';
import { useIsFetching, useQueryClient } from '@tanstack/react-query';
import { RefreshCw } from 'lucide-react';
import { CurveChart, type Curve } from '@spa/components/Charts';
import { NOTE } from '@spa/features/cards/parts';
import { Button, FOCUS, Notice, ProblemNotice, StatusBadge, cn } from '@spa/components/ui/core';
import type { CardRef, RunSummary } from '@spa/generated/contracts';
import { curvePoints, fmtElapsed, fmtMetric, runLabel } from '@spa/lib/experiment';
import { fmtCode, fmtNumber } from '@spa/lib/format';
import type { CardSearch } from '@spa/lib/investigation';
import { SERIES_COLORS } from '@spa/lib/plot';
import { queryKeys } from '@spa/lib/queries';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';
import type { LoadedCurve } from './curves';

/** What every view of an Experiment's Runs is given. */
export interface RunsProps {
  /** The exact Experiment version the page shows, with its UID. */
  readonly experiment: CardRef & { readonly uid: string };
  readonly search: CardSearch;
  /** Changes the link. `replace` keeps Back on the page before, for a choice that is not a place. */
  readonly apply: (change: Partial<CardSearch>, replace?: boolean) => void;
}

/** What belongs to one Run's outputs and cannot follow a reader to another Run. */
const NO_OUTPUT = { path: undefined, find: undefined, page: undefined } as const;
/** The listing, with its filters and the selection kept. */
export const ALL_RUNS: Partial<CardSearch> = { ...NO_OUTPUT, run: undefined, view: undefined, metric: undefined, show: undefined };
/** One Run on its overview. */
export const openRun = (run: string): Partial<CardSearch> => ({ ...ALL_RUNS, run });
/** Another Run on the same view. */
export const switchRun = (run: string): Partial<CardSearch> => ({ ...NO_OUTPUT, run });

/** A link to this page with `change` applied. */
export function RunsLink({
  search,
  change,
  className,
  children,
  ...label
}: {
  readonly search: CardSearch;
  readonly change: Partial<CardSearch>;
  readonly className?: string;
  readonly children: ReactNode;
  readonly 'aria-label'?: string;
}) {
  return (
    <Link
      to="."
      search={{ ...search, ...change } as never}
      className={cn(
        'min-w-0 truncate rounded-sm text-[var(--declare)] no-underline hover:underline',
        FOCUS,
        'focus-visible:-outline-offset-2',
        className,
      )}
      {...label}
    >
      {children}
    </Link>
  );
}

const STATUS_TONES = { running: 'neutral', finished: 'ok', failed: 'danger', killed: 'warn' } as const;

export function RunStatusBadge({ status }: { readonly status: RunSummary['status'] }) {
  return (
    <StatusBadge tone={STATUS_TONES[status]} className="text-[13px]">
      {fmtCode(status)}
    </StatusBadge>
  );
}

/** Says a Run's values may still change; nothing once it ended. */
export function Provisional({ run }: { readonly run: Pick<RunSummary, 'status'> }) {
  if (run.status !== 'running') return null;
  return (
    <span title="This Run is still recording, so its values may change." className="text-[12px] text-[var(--warn-text)]">
      Provisional
    </span>
  );
}

/** Reads again everything on screen about recorded Runs. */
export function RefreshRuns() {
  const { tenant, principal_id } = useTenantSession();
  const client = useQueryClient();
  const queryKey = queryKeys.runs(tenant, principal_id);
  const reading = useIsFetching({ queryKey }) > 0;
  return (
    <Button type="button" size="xs" disabled={reading} onClick={() => void client.invalidateQueries({ queryKey })}>
      <RefreshCw size={13} aria-hidden="true" />
      Refresh
    </Button>
  );
}

/* ── Curves ────────────────────────────────────────────────────────────── */

export const AXES = [
  { value: 'step', label: 'Step' },
  { value: 'elapsed', label: 'Elapsed' },
] as const;

const MARKS = ['circle', 'rect', 'diamond'] as const;
const SHAPES = ['rounded-full', 'rounded-[1px]', 'rotate-45 rounded-[1px] scale-90'] as const;

/** The color and shape of the Run at `place` in a comparison, in charts and beside its name. */
export function RunMark({ place }: { readonly place: number }) {
  return (
    <span
      aria-hidden="true"
      className={cn('inline-block h-2.5 w-2.5 shrink-0', SHAPES[place])}
      style={{ backgroundColor: SERIES_COLORS[place] }}
    />
  );
}

/** One metric's loaded histories, one curve per Run. A Run's `place` keeps its color and shape in every chart. */
export function MetricChart({
  name,
  axis,
  lines,
  height,
}: {
  readonly name: string;
  readonly axis: 'step' | 'elapsed';
  readonly lines: readonly { readonly run: RunSummary; readonly place: number; readonly curve: LoadedCurve }[];
  readonly height: number;
}) {
  const refused = lines.filter(({ curve }) => curve.problem);
  const loaded = lines.filter(({ curve }) => curve.history);
  const drawn = loaded.map(
    ({ run, place, curve }): Curve => ({
      id: run.run_id,
      label: runLabel(run),
      color: SERIES_COLORS[place],
      symbol: MARKS[place],
      dash: place,
      points: curvePoints(curve.history?.points ?? [], axis, run.started_at),
    }),
  );
  return (
    <>
      {refused.map(({ run, curve }) =>
        curve.problem ? <ProblemNotice key={run.run_id} problem={curve.problem} title={`${name} of ${runLabel(run)} unavailable`} /> : null,
      )}
      {loaded.length > 0 ? (
        <CurveChart
          curves={drawn}
          height={height}
          ariaLabel={`${name} by ${axis === 'step' ? 'step' : 'elapsed time'}`}
          formatX={axis === 'step' ? (x) => (Number.isInteger(x) ? fmtNumber(x) : '') : fmtElapsed}
          formatY={fmtMetric}
        />
      ) : (
        refused.length < lines.length && (
          <p role="status" className={cn(NOTE, 'flex items-center justify-center')} style={{ height }}>
            Loading {name}…
          </p>
        )
      )}
    </>
  );
}

/** Reads the next points of partly loaded curves, and says when they could not be read. */
export function MorePoints({
  partial,
  more,
  loadMore,
}: {
  readonly partial: boolean;
  readonly more: { readonly loading: boolean; readonly problem?: Parameters<typeof ProblemNotice>[0]['problem'] };
  readonly loadMore: () => void;
}) {
  if (!partial) return null;
  return (
    <div className="flex flex-wrap items-center gap-3">
      <Button type="button" size="xs" disabled={more.loading} onClick={loadMore}>
        {more.loading ? 'Loading…' : 'Load more points'}
      </Button>
      <span className={NOTE}>Later points are not drawn yet.</span>
      {more.problem && <Notice tone="warn" title={more.problem.title} detail={more.problem.detail} className="w-full" />}
    </div>
  );
}
