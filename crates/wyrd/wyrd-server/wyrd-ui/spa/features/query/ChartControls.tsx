/** The choices that decide how a result is drawn: its kind, its columns and its unit. */
import { ChevronDown } from 'lucide-react';
import type { PlotTable } from '@spa/components/Charts';
import { Checkbox, Dropdown, Input, SelectMenu, cn } from '@spa/components/ui/core';
import type { ChartDefinition, Visualization } from '@spa/generated/contracts';
import { visualizationOfType, type ChartSketch } from './definition';

const VISUALIZATION_TYPES = [
  { value: 'timeseries', label: 'Time series' },
  { value: 'bar', label: 'Bar' },
  { value: 'stat', label: 'Stat' },
  { value: 'table', label: 'Table' },
] as const satisfies readonly { readonly value: Visualization['type']; readonly label: string }[];

/** Every column that can be chosen, including a chosen one the result does not have. */
function columnOptions(columns: PlotTable['columns'], chosen: readonly (string | null | undefined)[]) {
  const names = new Set([...columns.map(({ name }) => name), ...chosen]);
  return [...names].filter((name) => typeof name === 'string' && name !== '').map((name) => ({ value: String(name), label: String(name) }));
}

/** Whether a plot still lacks the columns it needs before it can be drawn or saved. */
export const chartIncomplete = (visualization: Visualization) =>
  (visualization.type === 'timeseries' || visualization.type === 'bar') &&
  (visualization.x === '' || visualization.y.length === 0);

/** The controls alone; the caller lays them out. */
export function ChartControls({
  chart,
  columns = [],
  onChange,
  triggerClassName,
}: {
  readonly chart: ChartDefinition;
  /** Columns of the last result, once there is one. */
  readonly columns?: PlotTable['columns'];
  readonly onChange: (next: ChartSketch) => void;
  readonly triggerClassName?: string;
}) {
  const { visualization } = chart;
  const unit = chart.unit ?? null;
  const plotted = visualization.type === 'timeseries' || visualization.type === 'bar' ? visualization : null;
  const draw = (next: Visualization) => onChange({ visualization: next, unit });

  function toggleY(name: string) {
    if (!plotted) return;
    draw({ ...plotted, y: plotted.y.includes(name) ? plotted.y.filter((each) => each !== name) : [...plotted.y, name] });
  }

  return (
    <>
      <SelectMenu
        ariaLabel="Chart type"
        prefix="Type"
        value={visualization.type}
        options={VISUALIZATION_TYPES}
        onChange={(type) => draw(visualizationOfType(type, visualization, columns))}
        triggerClassName={triggerClassName}
      />
      {plotted && (
        <>
          <SelectMenu
            ariaLabel="X column"
            prefix="X"
            placeholder="Choose"
            value={plotted.x}
            options={columnOptions(columns, [plotted.x])}
            onChange={(x) => draw({ ...plotted, x })}
            triggerClassName={triggerClassName}
          />
          <Dropdown
            panelLabel="Y columns"
            triggerLabel={`Y columns ${plotted.y.join(', ') || 'none chosen'}`}
            triggerClassName={cn('gap-1.5', triggerClassName)}
            trigger={
              <>
                <span className="font-normal text-[var(--muted)]">Y</span>
                <span className="min-w-0 truncate">{plotted.y.join(', ') || 'Choose'}</span>
                <ChevronDown size={13} aria-hidden="true" className="shrink-0 text-[var(--muted)]" />
              </>
            }
            className="max-h-[260px]"
          >
            {() =>
              columnOptions(columns, plotted.y).map(({ value }) => (
                <Checkbox
                  key={value}
                  label={<span className="truncate">{value}</span>}
                  checked={plotted.y.includes(value)}
                  onChange={() => toggleY(value)}
                  className="flex h-8 w-full cursor-pointer rounded-md px-2.5 text-[13px] hover:bg-[var(--declare-soft)]"
                />
              ))
            }
          </Dropdown>
        </>
      )}
      {visualization.type === 'timeseries' && (
        <>
          <SelectMenu
            ariaLabel="Series column"
            prefix="Series"
            value={visualization.series ?? ''}
            options={[{ value: '', label: 'None' }, ...columnOptions(columns, [visualization.series])]}
            onChange={(series) => draw({ ...visualization, series: series || null })}
            triggerClassName={triggerClassName}
          />
          <SelectMenu
            ariaLabel="Mark"
            prefix="Mark"
            value={visualization.mark ?? 'line'}
            options={[
              { value: 'line', label: 'Line' },
              { value: 'bar', label: 'Stacked bar' },
            ]}
            onChange={(mark) => draw({ ...visualization, mark })}
            triggerClassName={triggerClassName}
          />
        </>
      )}
      {visualization.type === 'stat' && (
        <SelectMenu
          ariaLabel="Value column"
          prefix="Value"
          value={visualization.y ?? ''}
          options={[{ value: '', label: 'Only column' }, ...columnOptions(columns, [visualization.y])]}
          onChange={(y) => draw({ type: 'stat', y: y || null })}
          triggerClassName={triggerClassName}
        />
      )}
      {visualization.type !== 'table' && (
        <label className="inline-flex items-center gap-1.5 text-[13px] text-[var(--muted)]">
          Unit
          <Input
            value={unit ?? ''}
            placeholder="None"
            onChange={(event) => onChange({ visualization, unit: event.currentTarget.value || null })}
            className="w-[90px] text-[13px]"
          />
        </label>
      )}
    </>
  );
}
