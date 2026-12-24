/**
 * The Workbench's part of the Bifrost sidebar: one table's columns to read and
 * insert, and what was opened recently. Only the table shown is described.
 */
import { useState } from 'react';
import { Link } from '@tanstack/react-router';
import { ArrowUpRight, ChevronDown, Maximize2, Plus, Table2 } from 'lucide-react';
import { ReadState } from '@spa/components/FacetRail';
import { HEADING } from '@spa/components/library';
import { Button, Dropdown, FOCUS, cn } from '@spa/components/ui/core';
import type { BifrostTableDescription } from '@spa/generated/contracts';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { fullName, shortName, typeLabel, type QueryRouteSearch, type TableName } from './definition';
import { useQuerySession } from './session';
import {
  ColumnGroups,
  ColumnSearch,
  NoColumns,
  RecentlyOpened,
  TableBrowserList,
  TypeGlyph,
  WrappedName,
  nullability,
  queryLocation,
  useShownFields,
  useTableDescription,
} from './shared';

export function WorkbenchSidebar({
  suggested,
  tablesSearch,
  onInsert,
}: {
  /** The table the open statement reads, shown until the reader picks one. */
  readonly suggested: TableName | null;
  /** The search that shows Tables over the open definition. */
  readonly tablesSearch: QueryRouteSearch;
  /** Null when the SQL cannot be edited here. */
  readonly onInsert: ((column: string) => void) | null;
}) {
  const { tenant } = useTenantSession();
  const [session, { table: selected }] = useQuerySession();
  const table = selected ?? suggested;
  const description = useTableDescription(table);
  // Tables shows the same table, so a suggestion the reader follows there becomes the selection.
  const keepTable = () => session.update({ table });

  return (
    <div className="grid min-w-0 grid-cols-[minmax(0,1fr)] gap-2 pt-1">
      <h2 className="sr-only">Schema</h2>
      <div className="flex min-w-0 items-center gap-1">
        <div className="min-w-0 flex-1 [&>div]:min-w-0">
          <Dropdown
            panelLabel="Choose a table"
            triggerLabel={table ? `Table ${fullName(table)}` : 'Choose a table'}
            triggerVariant="ghost"
            triggerClassName="w-full min-w-0 justify-start gap-2 px-1.5 text-[13px] text-[var(--text)]"
            className="w-[280px]"
            trigger={
              <>
                <Table2 size={15} aria-hidden="true" className="shrink-0" />
                <span title={table ? fullName(table) : undefined} className="min-w-0 truncate">
                  {table ? shortName(fullName(table)) : 'Choose a table'}
                </span>
                <ChevronDown size={13} aria-hidden="true" className="ml-auto shrink-0 text-[var(--muted)]" />
              </>
            }
          >
            {(close) => <TableMenu onPick={close} />}
          </Dropdown>
        </div>
        <Link
          {...queryLocation(tenant, tablesSearch)}
          onClick={keepTable}
          aria-label="Open in Tables"
          title="Open in Tables"
          className={cn(
            'inline-flex h-7 w-7 shrink-0 items-center justify-center rounded-md text-[var(--muted)] hover:bg-[var(--surface-hover)] hover:text-[var(--declare)]',
            FOCUS,
          )}
        >
          <Maximize2 size={14} aria-hidden="true" />
        </Link>
      </div>

      {table && (
        <>
          <ColumnSearch />
          <ColumnGroups />
          <div className="max-h-[max(220px,42dvh)] overflow-y-auto">
            <ReadState query={description} loading="Loading columns…">
              {(data) => <ColumnList key={fullName(table)} description={data} onInsert={onInsert} />}
            </ReadState>
          </div>
          <Link
            {...queryLocation(tenant, tablesSearch)}
            onClick={keepTable}
            className={cn(
              'flex h-10 items-center justify-center gap-1.5 border-y border-[var(--border)] text-[13px] font-medium text-[var(--declare)] no-underline hover:underline',
              FOCUS,
              'focus-visible:-outline-offset-2',
            )}
          >
            View table
            <ArrowUpRight size={14} aria-hidden="true" />
          </Link>
        </>
      )}
      {!table && <p className={cn(HEADING, 'font-normal')}>Choose a table to see its columns.</p>}
      <div className="mt-2">
        <RecentlyOpened />
      </div>
    </div>
  );
}

function TableMenu({ onPick }: { readonly onPick: () => void }) {
  const [prefix, setPrefix] = useState('');
  return (
    <TableBrowserList prefix={prefix} onPrefix={setPrefix} onPick={onPick} listClassName="mt-1 max-h-[320px] overflow-y-auto" />
  );
}

/** The filtered columns; choosing one shows its type and a way to insert it. */
function ColumnList({
  description,
  onInsert,
}: {
  readonly description: BifrostTableDescription;
  readonly onInsert: ((column: string) => void) | null;
}) {
  const [open, setOpen] = useState<string | null>(null);
  const { shown } = useShownFields(description);
  if (shown.length === 0) return <NoColumns />;
  return (
    <ul className="m-0 list-none p-0">
      {shown.map((field) => {
        const active = open === field.name;
        return (
          <li key={field.name} className={cn('rounded-md', active && 'bg-[var(--declare-soft)] pb-1.5')}>
            <button
              type="button"
              aria-expanded={active}
              onClick={() => setOpen(active ? null : field.name)}
              className={cn(
                'flex min-h-[30px] w-full cursor-pointer items-start gap-1.5 rounded-md border-0 bg-transparent px-1.5 py-[6px] text-left font-mono text-[12px] leading-[18px] text-[var(--text)] hover:bg-[var(--declare-soft)] hover:text-[var(--declare)] [&>:first-child]:mt-[3px]',
                active && 'text-[var(--declare)]',
                FOCUS,
                'focus-visible:-outline-offset-2',
              )}
            >
              <TypeGlyph field={field} />
              <span className="min-w-0 [overflow-wrap:anywhere]">
                <WrappedName name={field.name} />
              </span>
            </button>
            {active && (
              <div className="pr-1.5 pl-7">
                <p className="m-0 text-[12px] text-[var(--muted)] [overflow-wrap:anywhere]">
                  {typeLabel(field.data_type)} · {nullability(field)}
                </p>
                <Button
                  type="button"
                  size="xs"
                  variant="ghost"
                  disabled={onInsert === null}
                  title={onInsert ? undefined : 'Detach the pinned query to edit its SQL'}
                  onClick={() => onInsert?.(field.name)}
                  className="-ml-2 h-6 text-[12px] text-[var(--declare)]"
                >
                  <Plus size={13} aria-hidden="true" />
                  Insert
                </Button>
              </div>
            )}
          </li>
        );
      })}
    </ul>
  );
}
