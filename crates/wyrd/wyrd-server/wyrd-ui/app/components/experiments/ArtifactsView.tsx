/**
 * The selected Run's artifacts: its directory tree on the left (one bounded,
 * server-searched page of files, plus its native table references), and the
 * one selected entry on the right. Nothing is read for an entry until it is
 * selected. A file is previewed by the shared `FilePreview` from the Artifact
 * reader's bounded answer and downloads its original; a native table is
 * queried for this Run's rows and is not a file.
 */
import { useState } from 'react';
import type { CardTypes } from 'wyrd-ai';
import type { QueryResult, TrackingPage } from 'wyrd-ai-ui/contract';
import { tablesAfter } from 'wyrd-ai-ui/loaders';
import { columnIndex } from 'wyrd-ai-ui/plot';
import { filesQuery, fileTree, type DirNode, type FileNode } from '~/lib/experiment-host';
import { FileView } from './FileView';
import { runName } from './metrics';
import { Loading, MoveLink, ProblemState, utc } from './parts';
import type { ArtifactHref, RunContext, ViewProps } from './types';
import { outcome, useReads } from './useReads';

/** Files one tree page lists. */
const FILE_PAGE = 50;

export interface ArtifactsViewProps extends ViewProps {
  readonly context: RunContext;
  readonly artifactHref: ArtifactHref;
}

/** One recorded native table reference: its Run-relative path and resolved Bifrost table. */
export interface TableRef {
  readonly path: string;
  readonly uid: string;
  readonly name: string;
  readonly recordedAt: string;
}

function tableRefs(result: QueryResult): TableRef[] {
  const [path, uid, name, at] = ['path', 'table_uid', 'table_name', 'recorded_at'].map((column) => columnIndex(result, column));
  return result.rows.map((row) => ({ path: String(row[path]), uid: String(row[uid]), name: String(row[name]), recordedAt: String(row[at]) }));
}

export function ArtifactsView(props: ArtifactsViewProps) {
  const { context, state, experiment, executor, refresh } = props;
  const { run } = context;
  const [browsing, setBrowsing] = useState(false);
  /** Continuations of the table pages read before this one; the last names this page. */
  const [tableAfters, setTableAfters] = useState<string[]>([]);
  const tableAfter = tableAfters[tableAfters.length - 1];
  const answer = useReads(
    executor,
    [
      { read: 'files', run_id: run.run_id, query: { ...filesQuery(state), limit: FILE_PAGE } },
      { read: 'tables', experiment_uid: experiment.uid, run_id: run.run_id, ...(tableAfter ? { after: tableAfter } : {}) },
    ],
    refresh,
  );
  const files = answer.state === 'ready' ? outcome<TrackingPage<CardTypes.RunFile>>(answer.data[0]) : answer;
  const tables = answer.state === 'ready' ? outcome<QueryResult>(answer.data[1]) : answer;
  const listed = files.state === 'ready' ? files.data.items.find((file) => file.path === state.path) : undefined;
  const paged = tables.state === 'ready' && state.path ? tableRefs(tables.data).find((ref) => ref.path === state.path) : undefined;
  /** A direct link to an entry outside the loaded file and table pages reads that one path as a file and as a native table, in one batch. */
  const lookup = useReads(
    executor,
    state.path && files.state === 'ready' && tables.state !== 'loading' && !listed && !paged
      ? [
          { read: 'files', run_id: run.run_id, query: { prefix: state.path, limit: 1 } },
          { read: 'tables', experiment_uid: experiment.uid, run_id: run.run_id, path: state.path },
        ]
      : undefined,
    refresh,
  );
  const found = lookup.state === 'ready' ? outcome<TrackingPage<CardTypes.RunFile>>(lookup.data[0]) : undefined;
  const foundTable = lookup.state === 'ready' ? outcome<QueryResult>(lookup.data[1]) : undefined;
  const linked = found?.state === 'ready' ? found.data.items.find((file) => file.path === state.path) : undefined;
  const table = paged ?? (foundTable?.state === 'ready' ? tableRefs(foundTable.data).find((ref) => ref.path === state.path) : undefined);
  const selected = listed ?? linked;

  return (
    <div className={browsing ? 'work files-open' : 'work'}>
      <button type="button" className="btn pane-toggle" data-testid="pane-toggle" aria-expanded={browsing} aria-controls="tree-pane" onClick={() => setBrowsing(!browsing)}>
        {browsing ? 'Hide files' : 'Browse files'}
      </button>
      <section className="panel tree-pane" id="tree-pane" aria-labelledby="tree-h">
        <header className="panel-bar">
          <h2 id="tree-h" className="ph">
            Files
          </h2>
          <span className="muted small">{files.state === 'ready' ? `${files.data.items.length} on this page` : ''} · run-relative paths</span>
        </header>
        <form
          className="pad-s"
          role="search"
          onSubmit={(event) => {
            event.preventDefault();
            props.go({ q: String(new FormData(event.currentTarget).get('q') ?? '').trim() || undefined });
          }}
        >
          <input key={state.q ?? ''} className="search" type="search" name="q" defaultValue={state.q ?? ''} placeholder="Search file paths" aria-label="Search files in this run" data-testid="tree-search" />
        </form>
        {files.state === 'loading' ? (
          <Loading what="files" />
        ) : files.state === 'error' ? (
          <ProblemState problem={files.problem} />
        ) : (
          <>
            <nav className="tree" aria-label="Artifact directory tree" data-testid="tree">
              {files.data.items.length ? (
                <TreeLevel node={fileTree(files.data.items)} nav={props} selected={state.path} open={!!state.q} />
              ) : (
                <p className="tree-empty" role="status">
                  {state.q ? `No file path contains “${state.q}”.` : `${runName(run)} has stored no file${run.status === 'running' ? ' yet' : ''}.`}
                </p>
              )}
            </nav>
            <nav className="foot pager" aria-label="File pages">
              {state.fcursor && (
                <MoveLink nav={props} patch={{ fcursor: undefined }} className="btn btn-sm">
                  First page
                </MoveLink>
              )}
              {files.data.next_cursor && (
                <MoveLink nav={props} patch={{ fcursor: files.data.next_cursor }} className="btn btn-sm" data-testid="files-next">
                  Next page
                </MoveLink>
              )}
              <span className="muted small">{run.status === 'running' ? 'The run is still recording: this inventory is incremental.' : 'Paths and pages are read from the server.'}</span>
            </nav>
          </>
        )}
        <h3 className="h pad-s">Native tables</h3>
        {tables.state === 'loading' ? (
          <Loading what="tables" />
        ) : tables.state === 'error' ? (
          <ProblemState problem={tables.problem} />
        ) : tables.data.rows.length ? (
          <nav className="tree" aria-label="Native tables" data-testid="tables">
            <ul>
              {tableRefs(tables.data).map((ref) => (
                <li key={ref.path}>
                  <MoveLink nav={props} patch={{ path: ref.path }} className="file" data-path={ref.path} aria-current={state.path === ref.path ? 'true' : undefined}>
                    <span className="ext" aria-hidden="true">
                      tbl
                    </span>
                    <span className="fname">{ref.path}</span>
                  </MoveLink>
                </li>
              ))}
            </ul>
            <div className="pager">
              {tableAfters.length > 0 && (
                <button type="button" className="btn btn-sm" onClick={() => setTableAfters([])}>
                  First tables
                </button>
              )}
              {tablesAfter(tables.data) && (
                <button type="button" className="btn btn-sm" onClick={() => setTableAfters([...tableAfters, tablesAfter(tables.data)!])}>
                  More tables
                </button>
              )}
            </div>
          </nav>
        ) : (
          <p className="tree-empty pad-s">No native table recorded.</p>
        )}
      </section>

      <section className="panel pv" aria-label="Selected entry" data-testid="preview">
        {!state.path ? (
          <div className="state" role="status" data-state="none-selected">
            <b>No file selected</b>
            <p>Choose a file or table from the directory. Nothing is read until one is selected.</p>
          </div>
        ) : table ? (
          <TableOutput key={table.path} table={table} run={run} executor={executor} refresh={refresh} />
        ) : selected ? (
          <FileView key={selected.path} file={selected} run={run} {...props} />
        ) : lookup.state === 'loading' || files.state === 'loading' || tables.state === 'loading' ? (
          <Loading what={state.path} />
        ) : found?.state === 'error' ? (
          <ProblemState problem={found.problem} />
        ) : foundTable?.state === 'error' ? (
          <ProblemState problem={foundTable.problem} />
        ) : (
          <div className="state" role="status" data-state="not-found">
            <b>Not a file in this run</b>
            <p>
              <span className="mono small">{state.path}</span> is not a file or table recorded by {runName(run)}.
            </p>
          </div>
        )}
      </section>
    </div>
  );
}

/** One directory level; a directory's children render only while it is open. */
function TreeLevel({ node, nav, selected, open }: { node: DirNode; nav: ViewProps; selected?: string; open: boolean }) {
  return (
    <ul>
      {node.children.map((child) => (
        <li key={child.path}>{child.kind === 'dir' ? <Directory node={child} nav={nav} selected={selected} open={open} /> : <FileLink node={child} nav={nav} selected={selected} />}</li>
      ))}
    </ul>
  );
}

function Directory({ node, nav, selected, open }: { node: DirNode; nav: ViewProps; selected?: string; open: boolean }) {
  /** A searched listing opens every branch; otherwise a directory opens when it holds the selection. */
  const [expanded, setExpanded] = useState(open || !!selected?.startsWith(`${node.path}/`));
  return (
    <details open={expanded} data-dir={node.path} onToggle={(event) => setExpanded(event.currentTarget.open)}>
      <summary>
        <span className="fname">{node.name}/</span>
        <span className="fn">{node.children.length}</span>
      </summary>
      {expanded && (node.children.length ? <TreeLevel node={node} nav={nav} selected={selected} open={open} /> : <p className="tree-empty">Empty directory</p>)}
    </details>
  );
}

function FileLink({ node, nav, selected }: { node: FileNode; nav: ViewProps; selected?: string }) {
  const extension = /\.([a-z0-9]+)$/i.exec(node.name)?.[1] ?? '';
  return (
    <MoveLink nav={nav} patch={{ path: node.path, p: undefined }} className="file" data-path={node.path} aria-current={selected === node.path ? 'true' : undefined}>
      <span className="ext" aria-hidden="true">
        {extension || 'file'}
      </span>
      <span className="fname">{node.name}</span>
    </MoveLink>
  );
}

/** A native table's rows for this Run, as the bounded query answers them. */
function TableOutput({ table, run, executor, refresh }: { table: TableRef; run: CardTypes.RunSummary } & Pick<ViewProps, 'executor' | 'refresh'>) {
  const answer = useReads(executor, [{ read: 'output', table_name: table.name, run_id: run.run_id }], refresh);
  const output = answer.state === 'ready' ? outcome<QueryResult>(answer.data[0]) : answer;
  return (
    <>
      <header className="pv-head">
        <nav className="crumbs mono" aria-label="Table path">
          <span>{runName(run)}</span> / <span aria-current="page">{table.path}</span>
        </nav>
        <div className="pv-title">
          <h2 className="mono" data-testid="file-name">
            {table.path.split('/').pop()}
          </h2>
          <span className="kt">Native table</span>
        </div>
        <dl className="facts flat">
          <div>
            <dt>Table</dt>
            <dd className="mono small" data-testid="table-name">
              {table.name}
            </dd>
          </div>
          <div>
            <dt>Recorded</dt>
            <dd className="mono small">{utc(table.recordedAt)} UTC</dd>
          </div>
        </dl>
        <p className="muted small">A native table is queried for this run’s rows; it is not a downloadable file.</p>
      </header>
      <div className="pv-body" data-testid="table-output">
        {output.state === 'loading' ? (
          <Loading what={table.name} />
        ) : output.state === 'error' ? (
          <ProblemState problem={output.problem} />
        ) : output.data.rows.length ? (
          <>
            <div className="scroll outs-wrap" tabIndex={0} role="region" aria-label={`${table.name} rows`}>
              <table className="outs" data-testid="output-rows">
                <thead>
                  <tr>
                    {output.data.columns.map((column, index) => (
                      <th key={index} scope="col">
                        {column.name}
                      </th>
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {output.data.rows.map((row, index) => (
                    <tr key={index}>
                      {row.map((cell, column) => (
                        <td key={column}>{cell === null ? '∅' : typeof cell === 'object' ? JSON.stringify(cell) : String(cell)}</td>
                      ))}
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
            <p className="muted small" data-testid="row-bound">
              {output.data.rows.length} rows shown; the preview reads a bounded first page of this run’s rows.
            </p>
          </>
        ) : (
          <div className="state" role="status" data-state="empty" data-testid="output-empty">
            <b>No rows</b>
            <p>This table holds no rows for {runName(run)}.</p>
          </div>
        )}
      </div>
    </>
  );
}
