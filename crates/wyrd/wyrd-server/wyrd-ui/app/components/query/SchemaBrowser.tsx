import { useState } from 'react';
import { ChevronDown, ChevronRight, Table2 } from 'lucide-react';
import type { Problem } from 'wyrd-ai-ui/loaders';
import type { DescribedColumns } from '$lib/query-host';
import { Input, cn } from '~/components/ui/primitives';
import { EYEBROW, FOCUS, HINT, SIDE_HEAD } from './parts';

type Column = readonly [name: string, type: string, full: string];

const NODE = cn('flex h-[26px] w-full cursor-pointer items-center gap-1.5 rounded-[2px] border-0 bg-transparent pr-3 pl-2 text-left font-mono text-[12px] text-[var(--text)] hover:bg-[var(--surface-hover)]', FOCUS);
const GROUP = 'ml-[13px] border-l border-[var(--border-soft)] pl-1.5';
const COUNT = 'ml-auto font-mono text-[11px] font-normal text-[var(--muted)]';
const NONE = 'mx-2 my-1.5 text-[12px] text-[var(--muted)]';

function Caret({ open }: { open: boolean }) {
  const Icon = open ? ChevronDown : ChevronRight;
  return <Icon className="h-3 w-3 shrink-0 text-[var(--muted)]" aria-hidden="true" />;
}

/**
 * The schema browser: the tables this viewer may query, by namespace, and a
 * table's columns once it is opened. A table's own fields list apart from the
 * Wyrd envelope the server adds. The filter matches the listed tables' names
 * and the columns of tables already described; submitting it asks the host
 * for the tables whose `namespace.table` starts with it, and More tables asks
 * for the next page. The table the SQL reads is marked. Opening a table not
 * yet described asks the host to describe it, once. Pressing a column hands
 * its name to the host to insert into the SQL.
 */
export function SchemaBrowser({
  namespaces,
  problem,
  described,
  queried,
  more,
  onDescribe,
  onSearch,
  onMore,
  onInsert,
}: {
  namespaces: readonly { readonly namespace: string; readonly tables: readonly string[] }[];
  problem?: Problem;
  /** Described tables by `namespace.table`: their columns, a refusal, or `loading`. */
  described: Readonly<Record<string, DescribedColumns | Problem | 'loading'>>;
  queried?: string;
  /** Whether the server holds tables after the last one listed. */
  more: boolean;
  onDescribe: (namespace: string, name: string) => void;
  /** Read the first page of tables whose `namespace.table` starts with the submitted text. */
  onSearch: (text: string) => void;
  onMore: () => void;
  /** Insert a column's name into the SQL. */
  onInsert: (column: string) => void;
}) {
  const [search, setSearch] = useState('');
  // The namespace and table the SQL reads start open.
  const [open, setOpen] = useState<ReadonlySet<string>>(() => new Set(queried ? [queried.slice(0, queried.lastIndexOf('.')), queried] : []));
  const toggle = (key: string) =>
    setOpen((current) => {
      const next = new Set(current);
      if (!next.delete(key)) next.add(key);
      return next;
    });

  const needle = search.trim().toLowerCase();
  const keep = (column: Column) => !needle || column[0].includes(needle);
  const visible = namespaces
    .map((ns) => ({
      ...ns,
      tables: ns.tables
        .map((name) => {
          const key = `${ns.namespace}.${name}`;
          const entry = described[key];
          const columns = entry && entry !== 'loading' && 'fields' in entry ? entry : undefined;
          return { name, key, fields: columns?.fields.filter(keep) ?? [], envelope: columns?.envelope.filter(keep) ?? [], count: columns ? columns.fields.length + columns.envelope.length : undefined };
        })
        .filter((table) => !needle || table.key.includes(needle) || table.fields.length + table.envelope.length > 0),
    }))
    .filter((ns) => ns.tables.length);

  return (
    <>
      <div className={SIDE_HEAD}>
        <span className={EYEBROW}>Schema</span>
        <span className={HINT}>bifrost</span>
      </div>
      <form
        className="shrink-0 border-b border-[var(--border-soft)] px-2.5 py-2"
        role="search"
        onSubmit={(event) => {
          event.preventDefault();
          onSearch(search.trim());
        }}
      >
        <Input
          className="h-[30px] font-mono text-[12px]"
          aria-label="Filter tables and columns; Enter searches every table by namespace.table"
          placeholder="Filter, or Enter to search tables"
          value={search}
          onChange={(event) => setSearch(event.target.value)}
        />
      </form>
      <div className="min-h-0 flex-1 overflow-auto p-1.5" role="tree" aria-label="bifrost tables">
        {problem ? (
          <p className={NONE} role="alert">
            {problem.title} <span className="font-mono">({problem.code})</span>
          </p>
        ) : (
          !visible.length && <p className={NONE}>{needle ? `No table or described column matches “${search.trim()}”.` : 'No tables are visible to you.'}</p>
        )}
        {visible.map((ns) => {
          const nsOpen = open.has(ns.namespace) || !!needle;
          return (
            <div key={ns.namespace}>
              <button type="button" className={cn(NODE, 'font-sans text-[13px] font-semibold')} role="treeitem" aria-selected={false} aria-expanded={nsOpen} onClick={() => toggle(ns.namespace)}>
                <Caret open={nsOpen} />
                {ns.namespace.replace(/^bifrost\./, '')}
                <span className={COUNT}>{ns.tables.length}</span>
              </button>
              {nsOpen && (
                <div className={GROUP} role="group">
                  {ns.tables.map((table) => {
                    const entry = described[table.key];
                    const tOpen = open.has(table.key) || (!!needle && table.fields.length + table.envelope.length > 0);
                    const on = queried === table.key;
                    return (
                      <div key={table.key}>
                        <button
                          type="button"
                          className={cn(NODE, on && 'bg-[var(--declare-soft)] text-[var(--declare)] hover:bg-[var(--declare-soft)]')}
                          role="treeitem"
                          aria-selected={on}
                          aria-expanded={tOpen}
                          onClick={() => {
                            if (!entry) onDescribe(ns.namespace, table.name);
                            toggle(table.key);
                          }}
                        >
                          <Caret open={tOpen} />
                          <Table2 className={cn('h-3.5 w-3.5 shrink-0', on ? 'text-[var(--declare)]' : 'text-[var(--muted)]')} aria-hidden="true" />
                          <span className="min-w-0 truncate">{table.name}</span>
                          {table.count !== undefined && <span className={COUNT}>{table.count}</span>}
                        </button>
                        {tOpen && (
                          <div className={GROUP} role="group">
                            {entry === 'loading' ? (
                              <p className={NONE} role="status">
                                Describing {table.name}…
                              </p>
                            ) : entry && 'code' in entry ? (
                              <p className={NONE} role="alert">
                                {entry.title} ({entry.code})
                              </p>
                            ) : (
                              (
                                [
                                  ['Fields', table.fields],
                                  ['Wyrd envelope', table.envelope],
                                ] as const
                              ).map(
                                ([label, columns]) =>
                                  columns.length > 0 && (
                                    <div key={label}>
                                      <div className="px-2 pt-2 pb-0.5 font-mono text-[10.5px] uppercase tracking-[0.06em] text-[var(--muted)]">
                                        {label} · {columns.length}
                                      </div>
                                      {columns.map(([name, type, full]) => (
                                        <button key={name} type="button" className={NODE} role="treeitem" aria-selected={false} title={`${name} · ${full} · insert into the SQL`} onClick={() => onInsert(name)}>
                                          <span className="min-w-0 truncate">{name}</span>
                                          <span className="ml-auto shrink-0 pl-2.5 font-mono text-[11px] whitespace-nowrap text-[var(--muted)]">{type}</span>
                                        </button>
                                      ))}
                                    </div>
                                  )
                              )
                            )}
                          </div>
                        )}
                      </div>
                    );
                  })}
                </div>
              )}
            </div>
          );
        })}
        {more && !problem && (
          <button className={cn(NODE, 'font-sans text-[var(--declare)]')} type="button" onClick={onMore}>
            More tables
          </button>
        )}
      </div>
    </>
  );
}
