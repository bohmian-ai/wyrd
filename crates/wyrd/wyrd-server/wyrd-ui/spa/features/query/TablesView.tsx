/**
 * Bifrost tables (`/query?tab=tables`): the authorized tables, and the columns
 * of the one selected. The selection and column filter are the Workbench's own.
 */
import { useEffect, useState } from 'react';
import { Link } from '@tanstack/react-router';
import { Plus, SquareTerminal, Table2 } from 'lucide-react';
import { ReadState } from '@spa/components/FacetRail';
import { HEADING } from '@spa/components/library';
import { Badge, Button, CONTROL, CopyButton, EmptyState, FOCUS, LINK, TableHead, TableRow, cn } from '@spa/components/ui/core';
import type { BifrostTableDescription, FieldSpec2 } from '@spa/generated/contracts';
import { SidebarExtra, TopBarActions, useSidebarVisible, useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { fullName, targetKey, typeLabel, type TableName } from './definition';
import { useQuerySession } from './session';
import {
  ColumnGroups,
  ColumnSearch,
  CurrentDraftLink,
  NoColumns,
  ResumeDraft,
  TableBrowserList,
  TypeGlyph,
  WrappedName,
  nullability,
  queryLocation,
  useDraftSearch,
  useShownFields,
  useTableDescription,
} from './shared';

const PINNED_REASON = 'This chart draws a pinned query. Detach it in SQL Workbench before inserting columns.';

export function TablesView() {
  const [, { table }] = useQuerySession();
  const sidebar = useSidebarVisible();
  const description = useTableDescription(table);
  const [prefix, setPrefix] = useState('');
  const list = <TableBrowserList prefix={prefix} onPrefix={setPrefix} />;
  return (
    <div className="flex h-full min-h-0 flex-col">
      <h1 className="sr-only">Bifrost tables</h1>
      <TopBarActions>
        <ResumeDraft />
      </TopBarActions>
      <SidebarExtra>
        <h2 className={cn(HEADING, 'mt-1')}>Tables</h2>
        {list}
        <div className="mt-4">
          <CurrentDraftLink />
        </div>
      </SidebarExtra>
      {!sidebar && (
        <section
          aria-label="Tables"
          className="max-h-[220px] shrink-0 overflow-y-auto border-b border-[var(--border)] bg-[var(--nav-surface)] px-3 py-2.5"
        >
          {list}
        </section>
      )}
      {table ? (
        <ReadState query={description} loading="Loading columns…">
          {(data) => <TableDetail key={fullName(table)} table={table} description={data} />}
        </ReadState>
      ) : (
        <EmptyState
          icon={<Table2 size={20} />}
          title="Choose a table"
          description="Its columns are read when you select it."
          className="flex-1 justify-center"
        />
      )}
    </div>
  );
}

function TableDetail({ table, description }: { readonly table: TableName; readonly description: BifrostTableDescription }) {
  const { tenant } = useTenantSession();
  const [session, { current }] = useQuerySession();
  const pinned = current.pinnedReference === true;
  const resume = useDraftSearch();
  const { all, shown } = useShownFields(description);
  const [inserted, setInserted] = useState<string | null>(null);

  useEffect(() => {
    if (inserted === null) return;
    const timer = window.setTimeout(() => setInserted(null), 6000);
    return () => window.clearTimeout(timer);
  }, [inserted]);

  function insert(field: FieldSpec2) {
    const key = targetKey(current.target);
    session.updateDraft(key, { inserts: [...session.draft(key).inserts, field.name] });
    setInserted(field.name);
  }

  const { entry, user_fields, envelope_fields } = description;
  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <header className="flex shrink-0 flex-wrap items-center gap-x-3 gap-y-1 px-5 pt-4 pb-3 max-[740px]:px-3">
        <Table2 size={18} aria-hidden="true" className="shrink-0 text-[var(--declare)]" />
        <h2 className="m-0 min-w-0 text-[17px] font-semibold tracking-[-0.025em] text-[var(--text)] [overflow-wrap:anywhere]">
          <WrappedName name={fullName(table)} />
        </h2>
        <Badge tone={entry.status === 'Active' ? 'ok' : 'warn'}>{entry.status}</Badge>
        <span className="text-[13px] text-[var(--muted)]">
          {user_fields.length} declared · {envelope_fields.length} managed
        </span>
        <div className="ml-auto flex shrink-0 items-center gap-2">
          <CopyButton text={fullName(table)} label="Copy name" className={cn(CONTROL, 'h-8 px-2.5 text-[13px]')} />
          <Link
            {...queryLocation(tenant, { sql: `SELECT *\nFROM ${fullName(table)}\nLIMIT 100` })}
            className={cn(CONTROL, 'text-[13px]')}
          >
            <SquareTerminal size={15} aria-hidden="true" />
            Query table
          </Link>
        </div>
      </header>
      <div className="flex shrink-0 flex-wrap items-center gap-2 border-b border-[var(--border)] px-5 pb-3 max-[740px]:px-3">
        <ColumnSearch className="min-w-[180px] flex-1" />
        <ColumnGroups />
        <span role="status" className="text-[13px] text-[var(--muted)] tabular-nums">
          {shown.length} of {all.length}
        </span>
      </div>
      {(pinned || inserted !== null) && (
        <p
          role="status"
          className="m-0 flex shrink-0 flex-wrap items-center gap-x-2 border-b border-[var(--border)] bg-[var(--declare-soft)] px-5 py-2 text-[13px] text-[var(--text)] max-[740px]:px-3"
        >
          <span className="min-w-0 [overflow-wrap:anywhere]">
            {pinned ? (
              PINNED_REASON
            ) : (
              <>
                Added <code className="font-mono text-[12px]">{inserted}</code> to {current.title}.
              </>
            )}
          </span>
          <Link {...queryLocation(tenant, resume)} className={cn(LINK, 'text-[13px]')}>
            Open draft
          </Link>
        </p>
      )}
      <div tabIndex={0} role="region" aria-label="Columns" className={cn('min-h-0 flex-1 overflow-auto', FOCUS, 'focus-visible:-outline-offset-2')}>
        {shown.length === 0 ? (
          <NoColumns />
        ) : (
          <table className="w-full border-collapse text-left text-[13px]">
            <TableHead className="border-b-0 shadow-[inset_0_-1px_0_var(--border)]">
              <tr>
                <th scope="col" className="px-3 pl-5 max-[740px]:pl-3">
                  Column
                </th>
                <th scope="col" className="px-3">
                  Type
                </th>
                <th scope="col" className="px-3 max-[740px]:hidden">
                  Nullable
                </th>
                <th scope="col" className="px-3 pr-5 text-right max-[740px]:pr-2">
                  Action
                </th>
              </tr>
            </TableHead>
            <tbody>
              {shown.map((field) => (
                <TableRow key={field.name} className="border-[var(--border-soft)]">
                  <td className="px-3 pl-5 font-mono text-[12.5px] text-[var(--text)] max-[740px]:pl-3">
                    <span className="flex items-center gap-2 py-1">
                      <TypeGlyph field={field} />
                      <span className="min-w-0 [overflow-wrap:anywhere]">
                        <WrappedName name={field.name} />
                      </span>
                    </span>
                  </td>
                  <td className="px-3 font-mono text-[12px] text-[var(--muted)] [overflow-wrap:anywhere]">
                    {typeLabel(field.data_type)}
                    <span className="hidden font-sans max-[740px]:block">{nullability(field)}</span>
                  </td>
                  <td className="px-3 text-[var(--muted)] max-[740px]:hidden">{nullability(field)}</td>
                  <td className="px-3 pr-5 text-right max-[740px]:pr-2">
                    <Button
                      type="button"
                      size="xs"
                      variant="ghost"
                      aria-label={`Insert ${field.name} into draft`}
                      disabled={pinned}
                      title={pinned ? PINNED_REASON : undefined}
                      onClick={() => insert(field)}
                      className="text-[var(--declare)]"
                    >
                      <Plus size={13} aria-hidden="true" />
                      <span className="max-[740px]:sr-only">Insert into draft</span>
                    </Button>
                  </td>
                </TableRow>
              ))}
            </tbody>
          </table>
        )}
      </div>
    </div>
  );
}
