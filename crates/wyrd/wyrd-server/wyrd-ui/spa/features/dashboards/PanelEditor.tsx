/** Changing one panel: beside the grid, or over it with a large preview. Nothing here saves. */
import type { ReactNode } from 'react';
import { Link } from '@tanstack/react-router';
import { useMutation, useQueryClient, type QueryClient } from '@tanstack/react-query';
import { ArrowUpRight, Bookmark, ChartLine, Maximize2, Play, X } from 'lucide-react';
import { extractPlotTable } from '@spa/components/Charts';
import { SqlEditor } from '@spa/components/SqlEditor';
import { Button, CONTROL, Field, ProblemNotice, SelectMenu, TextInput, cn } from '@spa/components/ui/core';
import type {
  AssetRevisionRef,
  ChartDefinition,
  DashboardPanel,
  ParameterBinding,
  QueryDefinition,
} from '@spa/generated/contracts';
import { IconButton } from '@spa/features/observe/shared';
import { ChartControls } from '@spa/features/query/ChartControls';
import { queryLocation } from '@spa/features/query/shared';
import { COLUMNS, type Layout } from '@spa/lib/layout';
import { SpaHttpError, localFailureDisplay, shownProblem } from '@spa/lib/problems';
import { analyticsAssetQueryOptions } from '@spa/lib/queries';
import type { TimeZoneMode } from '@spa/lib/time';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { PanelBody, panelTitle, type PanelRun } from './PanelGrid';
import { sized } from './panels';

export interface PanelEditorProps {
  readonly panel: DashboardPanel;
  /** Where the grid shows it now. */
  readonly bounds: Layout;
  readonly run: PanelRun;
  readonly timeZone: TimeZoneMode;
  readonly onChange: (change: Partial<Omit<DashboardPanel, 'id'>>) => void;
  /** Run this panel alone, unsaved. */
  readonly onPreview: () => void;
  readonly onRemove: () => void;
  readonly onDone: () => void;
}

/** The query an inline chart carries, or null when only a saved revision has it. */
export function editableQuery(panel: DashboardPanel): QueryDefinition | null {
  return 'inline' in panel.chart && 'inline' in panel.chart.inline.query ? panel.chart.inline.query.inline : null;
}

const upTo = (count: number) => Array.from({ length: count }, (_, index) => ({ value: String(index + 1), label: String(index + 1) }));
const WIDTHS = upTo(COLUMNS);
const HEIGHTS = upTo(48);
const TRIGGER = 'w-full justify-between px-2.5 text-[13px]';

function Settings({ panel, bounds, run, onChange }: Pick<PanelEditorProps, 'panel' | 'bounds' | 'run' | 'onChange'>) {
  const chart = 'inline' in panel.chart ? panel.chart.inline : null;
  const table = run.state === 'answered' && run.outcome.state === 'populated' ? extractPlotTable(run.outcome.result) : null;
  return (
    <>
      <div className="grid content-start gap-3">
        <TextInput
          label="Panel title"
          maxLength={200}
          value={panel.title ?? ''}
          placeholder={panel.id}
          onChange={(event) => onChange({ title: event.currentTarget.value || null })}
          className="text-[13px]"
        />
        <div className="grid grid-cols-2 gap-2.5">
          <Field id="panel-width" label="Width">
            <SelectMenu
              id="panel-width"
              ariaLabel="Panel width"
              value={String(bounds.w)}
              options={WIDTHS}
              onChange={(w) => onChange({ layout: sized(bounds, Number(w), bounds.h) })}
              triggerClassName={TRIGGER}
            />
          </Field>
          <Field id="panel-height" label="Height">
            <SelectMenu
              id="panel-height"
              ariaLabel="Panel height"
              value={String(bounds.h)}
              options={HEIGHTS}
              onChange={(h) => onChange({ layout: sized(bounds, bounds.w, Number(h)) })}
              triggerClassName={TRIGGER}
            />
          </Field>
        </div>
      </div>
      {chart && (
        <div role="group" aria-label="Visualization" className="grid content-start gap-2 [&_input]:w-full">
          <p className="m-0 text-[13px] font-medium text-[var(--text)]">Visualization</p>
          <ChartControls
            chart={chart}
            columns={table?.columns}
            onChange={(sketch) => onChange({ chart: { inline: { ...chart, ...sketch } } })}
            triggerClassName={TRIGGER}
          />
        </div>
      )}
    </>
  );
}

const bindingName = (parameter: ParameterBinding) =>
  parameter.binding === 'variable' ? parameter.name : parameter.binding.replace('_', ' ');

function Sql({
  panel,
  query,
  onChange,
  onPreview,
  onExpand,
  className,
}: Pick<PanelEditorProps, 'panel' | 'onChange' | 'onPreview'> & {
  readonly query: QueryDefinition;
  readonly onExpand?: () => void;
  /** How tall the text is. */
  readonly className: string;
}) {
  const chart = 'inline' in panel.chart ? panel.chart.inline : null;
  return (
    <section aria-label="SQL" className="flex min-w-0 flex-col gap-2">
      <div className="flex items-center gap-1.5">
        <h3 className="m-0 mr-auto text-[13px] font-medium text-[var(--text)]">SQL</h3>
        {onExpand && (
          <IconButton label="Expand editor" onClick={onExpand}>
            <Maximize2 size={13} aria-hidden="true" />
          </IconButton>
        )}
        <Button type="button" size="xs" onClick={onPreview}>
          <Play size={12} aria-hidden="true" />
          Preview
        </Button>
      </div>
      <div className={cn('relative overflow-hidden rounded-md border border-[var(--border)]', className)}>
        <SqlEditor
          mode="sql"
          ariaLabel="Panel SQL"
          className="absolute inset-0 rounded-none border-0"
          value={query.sql}
          onChange={(sql) => {
            // The editor also reports values it was given, which are not edits.
            if (!chart || sql === query.sql) return;
            onChange({ chart: { inline: { ...chart, query: { inline: { ...query, sql } } } } });
          }}
          onSubmit={onPreview}
        />
      </div>
      {query.parameters && query.parameters.length > 0 && (
        <p className="m-0 font-mono text-[12px] text-[var(--muted)]">
          {query.parameters.map((parameter, index) => `$${index + 1} ${bindingName(parameter)}`).join(' · ')}
        </p>
      )}
    </section>
  );
}

/** `panel` with every saved revision it draws copied in, so nothing outside the dashboard decides it. */
async function inlineChart(client: QueryClient, tenant: string, viewer: string, panel: DashboardPanel): Promise<ChartDefinition> {
  const read = async ({ id, revision }: AssetRevisionRef) =>
    (await client.fetchQuery(analyticsAssetQueryOptions(tenant, viewer, id, revision))).definition;
  const malformed = () => new SpaHttpError(200, localFailureDisplay('malformed'), 'malformed');

  let chart: ChartDefinition;
  if ('inline' in panel.chart) chart = panel.chart.inline;
  else {
    const definition = await read(panel.chart.saved);
    if (definition.kind !== 'chart') throw malformed();
    chart = definition.spec;
  }
  if ('inline' in chart.query) return chart;
  const definition = await read(chart.query.saved);
  if (definition.kind !== 'query') throw malformed();
  return { ...chart, query: { inline: definition.spec } };
}

/** The saved revision a panel draws, which only its own page or a copy can change. */
function Pinned({ panel, onChange }: Pick<PanelEditorProps, 'panel' | 'onChange'>) {
  const { tenant, principal_id } = useTenantSession();
  const client = useQueryClient();
  const detach = useMutation({
    mutationFn: () => inlineChart(client, tenant, principal_id, panel),
    retry: false,
  });
  let pinned: AssetRevisionRef | null = null;
  if ('saved' in panel.chart) pinned = panel.chart.saved;
  else if ('saved' in panel.chart.inline.query) pinned = panel.chart.inline.query.saved;
  if (!pinned) return null;
  return (
    <div className="grid content-start gap-2.5 text-[13px]">
      <p className="m-0 text-[var(--muted)]">
        {'saved' in panel.chart ? 'Draws one saved chart revision.' : 'Reads one saved query revision.'} Detach it to edit a
        copy here.
      </p>
      {detach.isError && <ProblemNotice problem={shownProblem(detach.error)} />}
      <div className="flex flex-wrap gap-2">
        <Button
          type="button"
          size="xs"
          disabled={detach.isPending}
          onClick={() => detach.mutate(undefined, { onSuccess: (chart) => onChange({ chart: { inline: chart } }) })}
        >
          {detach.isPending ? 'Detaching…' : 'Detach to inline'}
        </Button>
        <Link
          {...queryLocation(tenant, { asset: pinned.id, revision: pinned.revision })}
          className={cn(CONTROL, 'h-7 gap-1.5 px-2 text-[13px]')}
        >
          Open in Workbench
          <ArrowUpRight size={13} aria-hidden="true" />
        </Link>
      </div>
    </div>
  );
}

/** Where a panel's chart comes from, over its settings and what ends the edit. */
function Dock({
  heading,
  panel,
  bounds,
  onRemove,
  onDone,
  className,
  bodyClassName,
  children,
}: Pick<PanelEditorProps, 'panel' | 'bounds' | 'onRemove' | 'onDone'> & {
  readonly heading: string;
  readonly className: string;
  readonly bodyClassName?: string;
  readonly children: ReactNode;
}) {
  const saved = 'saved' in panel.chart ? panel.chart.saved : null;
  const Icon = saved ? Bookmark : ChartLine;
  return (
    <aside aria-label={heading} className={cn('flex min-h-0 min-w-0 shrink-0 flex-col border-[var(--border)] bg-[var(--bg)]', className)}>
      <div className="flex min-h-[42px] shrink-0 items-center gap-2 border-b border-[var(--border)] pr-2 pl-4">
        <h2 className="m-0 text-[14px] font-semibold text-[var(--text)]">{heading}</h2>
        <span className="inline-flex min-w-0 items-center gap-1.5 text-[12px] text-[var(--muted)]">
          <Icon size={13} aria-hidden="true" className="shrink-0" />
          <span className="truncate">{saved ? `Pinned revision · r${saved.revision}` : 'Inline chart'}</span>
        </span>
        <span className="ml-auto shrink-0 font-mono text-[12px] text-[var(--muted)]">
          {bounds.w} × {bounds.h}
        </span>
        <IconButton label={`Close ${heading.toLowerCase()}`} onClick={onDone}>
          <X size={15} aria-hidden="true" />
        </IconButton>
      </div>
      <div className={cn('grid min-h-0 flex-1 grid-cols-[minmax(0,1fr)] content-start gap-4 overflow-y-auto p-4', bodyClassName)}>
        {children}
      </div>
      <div className="flex shrink-0 items-center justify-between gap-2 border-t border-[var(--border)] px-4 py-2">
        <Button type="button" size="xs" variant="danger" onClick={onRemove}>
          Remove panel
        </Button>
        <Button type="button" size="xs" onClick={onDone}>
          Done
        </Button>
      </div>
    </aside>
  );
}

/** Beside the grid when both fit at full width, otherwise below it. */
export function PanelInspector(props: PanelEditorProps & { readonly onExpand: () => void }) {
  const query = editableQuery(props.panel);
  return (
    <Dock
      {...props}
      heading="Panel settings"
      className="h-[290px] border-t @min-[1086px]:h-auto @min-[1086px]:w-[334px] @min-[1086px]:border-t-0 @min-[1086px]:border-l"
      bodyClassName="grid-cols-3 @min-[1086px]:grid-cols-[minmax(0,1fr)]"
    >
      <Settings {...props} />
      {query ? <Sql {...props} query={query} className="h-[180px]" /> : <Pinned {...props} />}
    </Dock>
  );
}

/** The whole work area for one inline chart: its drawing and SQL, with its settings beside them. */
export function ChartEditor(props: PanelEditorProps & { readonly query: QueryDefinition }) {
  const { panel, run, timeZone, query } = props;
  const title = panelTitle(panel);
  return (
    <div className="flex min-h-0 flex-1 flex-col overflow-y-auto @min-[900px]:flex-row @min-[900px]:overflow-hidden">
      <div className="grid min-w-0 flex-1 shrink-0 grid-cols-[minmax(0,1fr)] content-start gap-3.5 bg-[var(--nav-surface)] p-4 @min-[900px]:shrink @min-[900px]:overflow-y-auto">
        <section aria-label={`${title} preview`} className="min-w-0 rounded-[7px] border border-[var(--border)] bg-[var(--bg)] p-4">
          <h2 className="m-0 mb-3 truncate text-[14px] font-semibold text-[var(--text)]">{title}</h2>
          <div className="min-h-[260px] min-w-0 overflow-x-auto">
            <PanelBody title={title} run={run} timeZone={timeZone} height={240} />
          </div>
        </section>
        <div className="min-w-0 rounded-[7px] border border-[var(--border)] bg-[var(--bg)] p-4">
          <Sql {...props} query={query} className="h-[300px]" />
        </div>
      </div>
      <Dock
        {...props}
        heading="Chart editor"
        className="border-t @min-[900px]:w-[310px] @min-[900px]:border-t-0 @min-[900px]:border-l"
      >
        <Settings {...props} />
      </Dock>
    </div>
  );
}
