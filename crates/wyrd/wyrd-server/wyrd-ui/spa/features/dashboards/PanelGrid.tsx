/** A dashboard's panels on their 12-column grid, each with what it last returned. */
import { useState } from 'react';
import { GripVertical, Maximize2, Play, SlidersHorizontal } from 'lucide-react';
import { OutcomeView } from '@spa/components/Charts';
import { Button, Modal, ProblemNotice, cn } from '@spa/components/ui/core';
import type { ChartDefinition, DashboardPanel, ExecutionOutcome, ResolvedRange } from '@spa/generated/contracts';
import { IconButton } from '@spa/features/observe/shared';
import { COLUMNS, GAP, ROW, readingOrder, rowsHeight, type Layout } from '@spa/lib/layout';
import type { useLayoutEdit } from '@spa/lib/layout-edit';
import { localFailureDisplay, shownProblem } from '@spa/lib/problems';
import type { TimeZoneMode } from '@spa/lib/time';
import type { Panels } from './panels';

/** What a panel has to show. `unread` is an unsaved chart not previewed over this range. */
export type PanelRun =
  | { readonly state: 'loading' | 'none' | 'malformed' | 'unread' }
  | { readonly state: 'refused'; readonly error: Error }
  | {
      readonly state: 'answered';
      readonly outcome: ExecutionOutcome;
      readonly chart: ChartDefinition | null | undefined;
      readonly range: ResolvedRange;
    };

export type BrushHandler = (from: string, to: string) => void;

export const panelTitle = (panel: DashboardPanel) => panel.title ?? panel.id;

export function PanelBody({
  title,
  run,
  timeZone,
  height,
  onBrush,
  onPreview,
}: {
  readonly title: string;
  readonly run: PanelRun;
  readonly timeZone: TimeZoneMode;
  readonly height: number;
  readonly onBrush?: BrushHandler;
  /** Runs an unread chart; absent where another control already does. */
  readonly onPreview?: () => void;
}) {
  switch (run.state) {
    case 'answered':
      return (
        <OutcomeView
          title={title}
          outcome={run.outcome}
          chart={run.chart}
          range={run.range}
          timeZone={timeZone}
          onBrush={onBrush}
          height={height}
        />
      );
    case 'refused':
      return <ProblemNotice problem={shownProblem(run.error)} />;
    case 'malformed':
      return <ProblemNotice problem={localFailureDisplay('malformed')} />;
    case 'unread':
      return (
        <div className="grid justify-items-start gap-2 text-[12px] text-[var(--muted)]">
          <p className="m-0">Not run yet for this chart and range.</p>
          {onPreview && (
            <Button type="button" size="xs" onClick={onPreview}>
              <Play size={12} aria-hidden="true" />
              Preview
            </Button>
          )}
        </div>
      );
    default:
      return <p className="m-0 text-[12px] text-[var(--muted)]">{run.state === 'loading' ? 'Loading…' : 'No result'}</p>;
  }
}

/** Pixels a plot gets in a panel `h` rows tall, after its heading, padding, axis, legend and data link. */
const plotHeight = (h: number) => Math.max(80, h * ROW + (h - 1) * GAP - 126);

export function PanelGrid({
  panels,
  placed,
  narrow,
  editable,
  selectedId,
  layoutEdit,
  runOf,
  timeZone,
  onBrush,
  onSelect,
  onPreview,
}: {
  readonly panels: Panels;
  /** Where each panel lands, by its position in `panels`. */
  readonly placed: readonly Layout[];
  /** One column in reading order, without editing. */
  readonly narrow: boolean;
  readonly editable: boolean;
  readonly selectedId: string | null;
  readonly layoutEdit: ReturnType<typeof useLayoutEdit>;
  readonly runOf: (panel: DashboardPanel) => PanelRun;
  readonly timeZone: TimeZoneMode;
  readonly onBrush: BrushHandler;
  readonly onSelect: (id: string) => void;
  readonly onPreview: (panel: DashboardPanel) => void;
}) {
  const [enlargedId, setEnlargedId] = useState<string | null>(null);
  const enlarged = panels.find(({ id }) => id === enlargedId);
  const order = narrow ? readingOrder(placed) : panels.map((_, index) => index);

  return (
    <>
      <div
        style={
          narrow
            ? undefined
            : {
                display: 'grid',
                gridTemplateColumns: `repeat(${COLUMNS}, minmax(0, 1fr))`,
                gridAutoRows: `${ROW}px`,
                gap: `${GAP}px`,
              }
        }
        className={cn(narrow && 'grid grid-cols-[minmax(0,1fr)] gap-3')}
      >
        {order.map((index) => {
          const panel = panels[index];
          const title = panelTitle(panel);
          const moving = layoutEdit.draft?.id === panel.id ? layoutEdit.draft.layout : null;
          const bounds = moving ?? placed[index];
          return (
            <article
              key={panel.id}
              data-panel-id={panel.id}
              data-layout={`${bounds.x},${bounds.y},${bounds.w},${bounds.h}`}
              tabIndex={editable ? 0 : undefined}
              onKeyDown={
                editable
                  ? (event) => {
                      // A control inside the panel keeps its own Enter and arrow keys.
                      if (event.target === event.currentTarget) layoutEdit.key(panel.id, event);
                    }
                  : undefined
              }
              onClick={editable ? () => onSelect(panel.id) : undefined}
              style={
                narrow
                  ? undefined
                  : {
                      gridColumn: `${bounds.x + 1} / span ${bounds.w}`,
                      gridRow: `${bounds.y + 1} / span ${bounds.h}`,
                      height: rowsHeight(bounds.h),
                    }
              }
              className={cn(
                'relative flex min-w-0 flex-col overflow-hidden rounded-[7px] border border-[var(--border)] bg-[var(--bg)]',
                editable && 'focus-visible:outline-2 focus-visible:outline-[var(--declare)]',
                (moving || (editable && panel.id === selectedId)) &&
                  'border-[var(--declare)] shadow-[0_0_0_1px_var(--declare)]',
              )}
            >
              <header
                onPointerDown={editable ? (event) => layoutEdit.drag(panel.id, false, event) : undefined}
                className={cn('flex min-h-[34px] shrink-0 items-center gap-1.5 pr-1.5 pl-3', editable && 'cursor-grab touch-none pl-2')}
              >
                {editable && <GripVertical size={14} aria-hidden="true" className="shrink-0 text-[var(--muted)]" />}
                <h2 title={title} className="m-0 min-w-0 flex-1 truncate text-[13px] font-semibold text-[var(--text)]">
                  {title}
                </h2>
                {editable ? (
                  // A press here must not start moving the panel, which would swallow the click.
                  <span className="contents" onPointerDown={(event) => event.stopPropagation()}>
                    <IconButton label={`Configure ${title}`} onClick={() => onSelect(panel.id)}>
                      <SlidersHorizontal size={14} aria-hidden="true" />
                    </IconButton>
                  </span>
                ) : (
                  <IconButton label={`Expand ${title}`} onClick={() => setEnlargedId(panel.id)}>
                    <Maximize2 size={13} aria-hidden="true" />
                  </IconButton>
                )}
              </header>
              <div className="min-h-0 min-w-0 flex-1 overflow-auto px-3 pb-3">
                <PanelBody
                  title={title}
                  run={runOf(panel)}
                  timeZone={timeZone}
                  height={narrow ? 180 : plotHeight(bounds.h)}
                  onBrush={onBrush}
                  onPreview={() => onPreview(panel)}
                />
              </div>
              {editable && (
                <div
                  aria-label={`Resize ${title}`}
                  onPointerDown={(event) => layoutEdit.drag(panel.id, true, event)}
                  className="absolute right-0 bottom-0 h-4 w-4 cursor-nwse-resize touch-none bg-[linear-gradient(135deg,transparent_55%,var(--declare)_55%,var(--declare)_65%,transparent_65%,transparent_78%,var(--declare)_78%,var(--declare)_88%,transparent_88%)]"
                />
              )}
            </article>
          );
        })}
      </div>
      {enlarged && (
        <Modal open onOpenChange={() => setEnlargedId(null)} title={panelTitle(enlarged)} className="w-[1100px]">
          <PanelBody title={panelTitle(enlarged)} run={runOf(enlarged)} timeZone={timeZone} height={420} />
        </Modal>
      )}
    </>
  );
}
