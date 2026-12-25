/**
 * What one Run currently has at each output path: native tables and stored
 * files, listed together and opened one at a time. Listing an output reads
 * none of its content.
 */
import { useState, type ReactNode } from 'react';
import { useInfiniteQuery, useQuery } from '@tanstack/react-query';
import { ChevronDown, File, Folder, Table2 } from 'lucide-react';
import { CardLink } from '@spa/components/CardLink';
import { cellText } from '@spa/components/Charts';
import { ReadState } from '@spa/components/FacetRail';
import { NextPageButton, PagedRead, SearchInput } from '@spa/components/library';
import { Button, EmptyState, FOCUS, Notice, ProblemNotice, TableHead, TableRow, cn } from '@spa/components/ui/core';
import type { RunFile, RunTable } from '@spa/generated/contracts';
import { OpenFile } from '@spa/features/cards/Files';
import { NOTE } from '@spa/features/cards/parts';
import { fmtBytes } from '@spa/lib/format';
import { shownProblem } from '@spa/lib/problems';
import { runFilesQueryOptions, runTablePreviewQueryOptions, runTablesQueryOptions } from '@spa/lib/queries';
import { fmtTimestamp, readTimeZoneMode } from '@spa/lib/time';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';
import type { RunViewProps } from './RunPage';

export function Artifacts({ run, search, apply }: RunViewProps) {
  const { tenant, principal_id } = useTenantSession();
  const { path, find, page } = search;
  const files = useQuery(
    runFilesQueryOptions(tenant, principal_id, run.run_id, { ...(find && { search: find }), ...(page && { cursor: page }) }),
  );
  const tables = useInfiniteQuery(runTablesQueryOptions(tenant, principal_id, run.run_id, null));
  const [draft, setDraft] = useState(find ?? '');

  const listedTable = tables.data?.pages.flatMap(({ items }) => items).find((each) => each.path === path);
  const listedFile = files.data?.items.find((each) => each.path === path);
  // A path neither listing shows may be on another page, or hold nothing any more.
  const unlisted = path !== undefined && !files.isPending && !tables.isPending && !listedTable && !listedFile;
  const exactFile = useQuery({ ...runFilesQueryOptions(tenant, principal_id, run.run_id, { path: path ?? '' }), enabled: unlisted });
  const exactTable = useInfiniteQuery({ ...runTablesQueryOptions(tenant, principal_id, run.run_id, path ?? ''), enabled: unlisted });
  const file = listedFile ?? (unlisted ? exactFile.data?.items.at(0) : undefined);
  const table = listedTable ?? (unlisted ? exactTable.data?.pages[0]?.items.at(0) : undefined);
  const refused = unlisted ? (exactFile.error ?? exactTable.error) : null;

  const open = (next: string) => apply({ path: next });
  let viewer: ReactNode;
  if (path === undefined) {
    viewer = <EmptyState title="No output open" description="Choose a table or a file to see what this Run recorded there." />;
  } else if (table && (!file || replaces(table, file))) {
    viewer = <OpenTable key={`${path} ${table.table_uid}`} runId={run.run_id} table={table} onReload={() => void Promise.all([tables.refetch(), files.refetch()])} />;
  } else if (file) {
    viewer = <OpenRunFile key={`${path} ${file.sha256}`} file={file} />;
  } else if (refused) {
    viewer = <ProblemNotice problem={shownProblem(refused)} title={`${path} unavailable`} />;
  } else if (!unlisted || exactFile.isPending || exactTable.isPending) {
    viewer = <p role="status" className={NOTE}>Finding {path}…</p>;
  } else {
    viewer = <Notice tone="info" title="No output at this path" detail={`This Run currently has nothing at ${path}.`} />;
  }

  return (
    <div className="grid flex-1 min-[900px]:grid-cols-[minmax(260px,340px)_minmax(0,1fr)]">
      <div className="min-w-0 border-[var(--border)] max-[899px]:border-b min-[900px]:border-r">
        <section aria-label="Tables" className="border-b border-[var(--border)] py-2">
          <h2 className="m-0 px-4 py-1.5 text-[13px] font-semibold">Tables</h2>
          <PagedRead query={tables} loading="Loading tables…">
            {(pages) => {
              const items = pages.flatMap((each) => each.items);
              if (items.length === 0) return <p className={cn(NOTE, 'px-4 pb-2')}>This Run has no table.</p>;
              return (
                <div className="max-h-[26vh] overflow-y-auto px-2">
                  <ul aria-label="Run tables" className="m-0 list-none p-0">
                    {items.map((each) => (
                      <OutputRow key={each.path} label={each.path} title={each.table_name} active={each.path === path} icon={<Table2 size={14} aria-hidden="true" className="shrink-0" />} onOpen={() => open(each.path)} />
                    ))}
                  </ul>
                  <NextPageButton query={tables} variant="ghost">
                    More tables
                  </NextPageButton>
                </div>
              );
            }}
          </PagedRead>
        </section>
        <section aria-label="Files" className="py-2">
          <h2 className="m-0 px-4 py-1.5 text-[13px] font-semibold">Files</h2>
          <form
            role="search"
            className="flex items-center gap-2 px-3 pb-2"
            onSubmit={(event) => {
              event.preventDefault();
              apply({ find: draft.trim() || undefined, page: undefined });
            }}
          >
            <SearchInput label="Search file paths" value={draft} onChange={setDraft} />
            <Button type="submit" size="sm">
              Search
            </Button>
          </form>
          <ReadState query={files} loading="Loading files…">
            {({ items, next_cursor }) => (
              <>
                {items.length === 0 ? (
                  <p className={cn(NOTE, 'px-4 pb-2')}>{find ? 'No file path contains this text.' : 'This Run has no file.'}</p>
                ) : (
                  <div className="max-h-[52vh] overflow-y-auto px-2 max-[899px]:max-h-[30vh]">
                    {folders(items).map(([folder, inside]) => (
                      <FileFolder key={folder} folder={folder} files={inside} open={path} onOpen={open} />
                    ))}
                  </div>
                )}
                <div className="flex flex-wrap items-center gap-2 px-4 pt-2">
                  <span className={NOTE}>{items.length} on this page</span>
                  {page && (
                    <Button type="button" size="xs" onClick={() => apply({ page: undefined })}>
                      First page
                    </Button>
                  )}
                  {next_cursor && (
                    <Button type="button" size="xs" onClick={() => apply({ page: next_cursor })}>
                      Next page
                    </Button>
                  )}
                </div>
              </>
            )}
          </ReadState>
        </section>
      </div>
      <div className="min-w-0 p-5 max-[740px]:p-3.5">{viewer}</div>
    </div>
  );
}

/** Whether `output` was recorded for its path after `other`. The two listings are read apart, so both may name one path. */
const replaces = (output: RunTable | RunFile, other: RunTable | RunFile) =>
  output.run_sequence === other.run_sequence ? output.record_ordinal > other.record_ordinal : output.run_sequence > other.run_sequence;

const folderOf = (path: string) => path.slice(0, Math.max(0, path.lastIndexOf('/')));

/** A page of files by the folder holding them, in path order. */
function folders(files: readonly RunFile[]): (readonly [folder: string, files: readonly RunFile[]])[] {
  const grouped = new Map<string, RunFile[]>();
  for (const file of files) grouped.set(folderOf(file.path), [...(grouped.get(folderOf(file.path)) ?? []), file]);
  return [...grouped];
}

function FileFolder({
  folder,
  files,
  open,
  onOpen,
}: {
  readonly folder: string;
  readonly files: readonly RunFile[];
  readonly open?: string;
  readonly onOpen: (path: string) => void;
}) {
  const rows = (
    <ul aria-label={folder ? `Files in ${folder}` : 'Files at the top'} className={cn('m-0 list-none p-0', folder && 'pl-3')}>
      {files.map((file) => (
        <OutputRow
          key={file.path}
          label={file.path.slice(folder ? folder.length + 1 : 0)}
          title={file.path}
          active={file.path === open}
          icon={<File size={14} aria-hidden="true" className="shrink-0" />}
          trailing={fmtBytes(file.size_bytes)}
          onOpen={() => onOpen(file.path)}
        />
      ))}
    </ul>
  );
  if (!folder) return rows;
  return (
    <details open className="group">
      <summary
        className={cn(
          'flex h-8 cursor-pointer list-none items-center gap-2 rounded-md px-2.5 font-mono text-[12px] text-[var(--muted)] hover:bg-[var(--surface-hover)]',
          FOCUS,
          'focus-visible:-outline-offset-2',
        )}
      >
        <ChevronDown size={13} aria-hidden="true" className="shrink-0 -rotate-90 group-open:rotate-0" />
        <Folder size={14} aria-hidden="true" className="shrink-0" />
        <span title={folder} className="min-w-0 flex-1 truncate">
          {folder}
        </span>
        <span title="Files of this folder on this page">{files.length}</span>
      </summary>
      {rows}
    </details>
  );
}

function OutputRow({
  label,
  title,
  active,
  icon,
  trailing,
  onOpen,
}: {
  readonly label: string;
  readonly title: string;
  readonly active: boolean;
  readonly icon: ReactNode;
  readonly trailing?: ReactNode;
  readonly onOpen: () => void;
}) {
  return (
    <li>
      <button
        type="button"
        title={title}
        aria-current={active ? 'true' : undefined}
        onClick={onOpen}
        className={cn(
          'flex h-9 w-full cursor-pointer items-center gap-2.5 rounded-md border-0 bg-transparent px-2.5 text-left font-mono text-[12px] text-[var(--text)] hover:bg-[var(--surface-hover)]',
          active && 'bg-[var(--declare-soft)] text-[var(--declare)] hover:bg-[var(--declare-soft)]',
          FOCUS,
          'focus-visible:-outline-offset-2',
        )}
      >
        {icon}
        <span className="min-w-0 flex-1 truncate">{label}</span>
        {trailing && <span className="shrink-0 font-sans text-[var(--muted)]">{trailing}</span>}
      </button>
    </li>
  );
}

function OpenRunFile({ file }: { readonly file: RunFile }) {
  const uid = file.artifact.uid;
  if (!uid) return <Notice tone="warn" title="File unavailable" detail="The Artifact Card holding this file names no UID." />;
  return (
    <OpenFile uid={uid} path={file.relative_path} name={file.path} contentType={file.content_type}>
      <p className={cn(NOTE, 'flex flex-wrap items-center gap-x-3')}>
        <span>Recorded {fmtTimestamp(file.recorded_at, readTimeZoneMode())}</span>
        <CardLink card={file.artifact} />
      </p>
    </OpenFile>
  );
}

/** The first rows the Run wrote. The server refuses them when the path has come to hold another output. */
function OpenTable({ runId, table, onReload }: { readonly runId: string; readonly table: RunTable; readonly onReload: () => void }) {
  const { tenant, principal_id } = useTenantSession();
  const preview = useQuery(runTablePreviewQueryOptions(tenant, principal_id, runId, table));
  return (
    <section aria-label={`Table ${table.path}`} className="grid min-w-0 gap-3">
      <header>
        <h2 className="m-0 truncate font-mono text-[14px] font-semibold" title={table.path}>
          {table.path}
        </h2>
        <p className={cn(NOTE, 'mt-0.5 flex flex-wrap gap-x-3 [overflow-wrap:anywhere]')}>
          <span className="font-mono text-[12px]">{table.table_name}</span>
          <span>Recorded {fmtTimestamp(table.recorded_at, readTimeZoneMode())}</span>
        </p>
      </header>
      {preview.error ? (
        <>
          <ProblemNotice problem={shownProblem(preview.error)} title="Table preview refused" />
          <div>
            <Button type="button" size="xs" onClick={onReload}>
              Reload outputs
            </Button>
          </div>
        </>
      ) : !preview.data ? (
        <p role="status" className={NOTE}>Loading rows…</p>
      ) : (
        <>
          <p className={NOTE}>
            {preview.data.rows.length === 0
              ? 'This Run wrote no rows.'
              : preview.data.truncated
                ? `First ${preview.data.rows.length} rows · Preview truncated`
                : `${preview.data.rows.length} rows`}{' '}
            · {preview.data.columns.length} columns
          </p>
          <div className="max-h-[65vh] overflow-auto rounded-md border border-[var(--border)]">
            <table aria-label={`Rows of ${table.path}`} className="w-full border-collapse text-left font-mono text-[12px]">
              <TableHead>
                <tr>
                  <th scope="col" className="px-3 py-2">
                    #
                  </th>
                  {preview.data.columns.map(({ name, data_type }) => (
                    <th key={name} scope="col" className="px-3 py-2 whitespace-nowrap">
                      {name} <span className="font-normal text-[var(--muted)]">{data_type}</span>
                    </th>
                  ))}
                </tr>
              </TableHead>
              <tbody>
                {preview.data.rows.map((cells, index) => (
                  <TableRow key={index} className="border-[var(--border-soft)]">
                    <td className="px-3 py-1.5 text-[var(--muted)]">{index + 1}</td>
                    {cells.map((cell, column) => (
                      <td key={column} className={cn('max-w-[420px] truncate px-3 py-1.5', cell === null && 'text-[var(--muted)]')} title={cellText(cell)}>
                        {cellText(cell)}
                      </td>
                    ))}
                  </TableRow>
                ))}
              </tbody>
            </table>
          </div>
        </>
      )}
    </section>
  );
}
