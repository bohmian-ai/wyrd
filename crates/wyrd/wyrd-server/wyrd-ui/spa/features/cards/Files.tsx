/** The files stored with one Card version, and a bounded view of the open one. */
import { useState, type ReactNode } from 'react';
import { useQuery } from '@tanstack/react-query';
import { Download, File } from 'lucide-react';
import { SearchInput, Segmented } from '@spa/components/library';
import { CodeBlock } from '@spa/components/ui/CodeBlock';
import { Button, EmptyState, FOCUS, Notice, ProblemNotice, TableHead, TableRow, cn } from '@spa/components/ui/core';
import type { CardFilePreview } from '@spa/generated/contracts';
import { fmtBytes, fmtShortId } from '@spa/lib/format';
import { postCardFileDownload } from '@spa/lib/http';
import { shownProblem, type ShownProblem } from '@spa/lib/problems';
import { cardFilePreviewQueryOptions, cardFilesQueryOptions } from '@spa/lib/queries';
import { useTenantSession } from '@spa/routes/tenant/TenantLayout';
import { CopyIcon, NOTE } from './parts';

export function Files({
  uid,
  file,
  onSelect,
}: {
  readonly uid: string;
  /** The open file's path; the first file when absent. */
  readonly file?: string;
  readonly onSelect: (path: string) => void;
}) {
  const { tenant, principal_id } = useTenantSession();
  const [search, setSearch] = useState('');
  const query = useQuery(cardFilesQueryOptions(tenant, principal_id, uid));

  if (query.error) {
    return (
      <div className="p-6 max-[740px]:p-3.5">
        <ProblemNotice problem={shownProblem(query.error)} title="Files unavailable" />
      </div>
    );
  }
  if (!query.data) return <p className={cn(NOTE, 'p-6')}>Loading files…</p>;
  const files = query.data.artifacts;
  if (files.length === 0) return <EmptyState title="No files" description="This version stores no files." />;
  const open = file === undefined ? files[0] : files.find(({ relative_path }) => relative_path === file);
  const shown = files.filter(({ relative_path }) => relative_path.toLowerCase().includes(search.trim().toLowerCase()));

  return (
    <div className="grid min-h-full min-[900px]:grid-cols-[minmax(220px,300px)_minmax(0,1fr)]">
      <div className="min-w-0 border-[var(--border)] max-[899px]:border-b min-[900px]:border-r">
        {files.length > 8 && (
          <div className="p-3">
            <SearchInput label="Filter files" value={search} onChange={setSearch} />
          </div>
        )}
        <ul aria-label="Files" className="m-0 max-h-[70vh] list-none overflow-y-auto p-2 max-[899px]:max-h-[30vh]">
          {shown.map(({ relative_path, size_bytes }) => (
            <li key={relative_path}>
              <button
                type="button"
                title={relative_path}
                aria-current={open?.relative_path === relative_path ? 'true' : undefined}
                onClick={() => onSelect(relative_path)}
                className={cn(
                  'flex h-9 w-full cursor-pointer items-center gap-2.5 rounded-md border-0 bg-transparent px-2.5 text-left font-mono text-[12px] text-[var(--text)] hover:bg-[var(--surface-hover)]',
                  open?.relative_path === relative_path && 'bg-[var(--declare-soft)] text-[var(--declare)] hover:bg-[var(--declare-soft)]',
                  FOCUS,
                  'focus-visible:-outline-offset-2',
                )}
              >
                <File size={14} aria-hidden="true" className="shrink-0" />
                <span className="min-w-0 flex-1 truncate">{relative_path}</span>
                <span className="shrink-0 font-sans text-[var(--muted)]">{fmtBytes(size_bytes)}</span>
              </button>
            </li>
          ))}
        </ul>
        {shown.length === 0 && <p className={cn(NOTE, 'px-4 pb-4')}>No matching files.</p>}
      </div>
      <div className="min-w-0 p-5 max-[740px]:p-3.5">
        {open ? (
          <OpenFile key={open.relative_path} uid={uid} path={open.relative_path} contentType={open.content_type} />
        ) : (
          <Notice tone="info" title="File not in this version" detail={`This version stores no file ${file}.`} />
        )}
      </div>
    </div>
  );
}

/** One stored file's facts, its bounded preview and its download. */
export function OpenFile({
  uid,
  path,
  name = path,
  contentType,
  children,
}: {
  /** The Card version that stores the file at `path`. */
  readonly uid: string;
  readonly path: string;
  /** What the page calls the file; its stored path when absent. */
  readonly name?: string;
  readonly contentType?: string | null;
  /** More facts, below the header. */
  readonly children?: ReactNode;
}) {
  const { tenant, principal_id } = useTenantSession();
  const preview = useQuery(cardFilePreviewQueryOptions(tenant, principal_id, uid, path));
  const [saving, setSaving] = useState(false);
  const [problem, setProblem] = useState<ShownProblem | null>(null);

  async function download() {
    setSaving(true);
    setProblem(null);
    try {
      const { plan } = await postCardFileDownload(tenant, uid, path);
      window.open(plan.get_url, '_blank', 'noopener,noreferrer');
    } catch (cause) {
      setProblem(shownProblem(cause));
    } finally {
      setSaving(false);
    }
  }

  return (
    <section aria-label={`File ${name}`} className="grid min-w-0 gap-3">
      <header className="flex flex-wrap items-center gap-x-4 gap-y-2">
        <div className="min-w-0 flex-1">
          <h2 className="m-0 truncate font-mono text-[14px] font-semibold" title={name}>
            {name}
          </h2>
          <p className={cn(NOTE, 'mt-0.5 flex flex-wrap items-center gap-x-3')}>
            {contentType && <span>{contentType}</span>}
            {preview.data && (
              <>
                <span>{fmtBytes(preview.data.size_bytes)}</span>
                <span className="inline-flex items-center gap-1 font-mono text-[12px]" title={preview.data.sha256}>
                  sha256 {fmtShortId(preview.data.sha256)}
                  <CopyIcon text={preview.data.sha256} label="Copy sha256" />
                </span>
              </>
            )}
          </p>
        </div>
        <Button type="button" size="sm" disabled={saving} onClick={() => void download()}>
          <Download size={14} aria-hidden="true" />
          Download
        </Button>
      </header>
      {children}
      {problem && <ProblemNotice problem={problem} title="Download refused" />}
      {preview.error ? (
        <ProblemNotice problem={shownProblem(preview.error)} title="Preview refused" />
      ) : preview.data ? (
        <Preview preview={preview.data} path={name} />
      ) : (
        <p className={NOTE}>Loading preview…</p>
      )}
    </section>
  );
}

const HTML_VIEWS = [
  { value: 'source', label: 'Source' },
  { value: 'page', label: 'Page' },
] as const;

/** Refuses everything a stored page could fetch, before any of its own markup is read. */
const SEALED = `<meta http-equiv="Content-Security-Policy" content="default-src 'none'; img-src data:; style-src 'unsafe-inline'">`;

/** A stored HTML file as its source, or drawn in a frame that runs no script, reaches no network and shares no origin with this page. */
function HtmlFile({ source, path }: { readonly source: string; readonly path: string }) {
  const [view, setView] = useState<(typeof HTML_VIEWS)[number]['value']>('source');
  return (
    <>
      <Segmented label="Show HTML as" options={HTML_VIEWS} value={view} onChange={setView} className="justify-self-start" />
      {view === 'source' ? (
        <CodeBlock code={source} language="text" maxHeight="max-h-[65vh]" />
      ) : (
        <iframe
          title={`Page ${path}`}
          sandbox=""
          referrerPolicy="no-referrer"
          srcDoc={`<!doctype html>${SEALED}${source}`}
          className="h-[65vh] w-full rounded-md border border-[var(--border)] bg-white"
        />
      )}
    </>
  );
}

/** Text and cells render as text, so nothing a file carries becomes markup in this page. */
function Preview({ preview: { content, media, next_cursor, limitations }, path }: { readonly preview: CardFilePreview; readonly path: string }) {
  const notes = [...limitations, ...(next_cursor ? ['Showing the start of the file. Download it for the rest.'] : [])];
  const source = content && 'text' in content ? content.text.units.map(({ text }) => text).join('\n') : null;
  return (
    <>
      {!content && <Notice tone="info" title="No preview" detail={notes.join(' ') || 'This format has no preview.'} />}
      {content && notes.length > 0 && <p className={NOTE}>{notes.join(' ')}</p>}
      {source !== null && /\.html?$/i.test(path) && <HtmlFile source={source} path={path} />}
      {source !== null && !/\.html?$/i.test(path) && (
        <CodeBlock
          code={source}
          language={path.endsWith('.json') ? 'json' : /\.ya?ml$/.test(path) ? 'yaml' : 'text'}
          maxHeight="max-h-[65vh]"
        />
      )}
      {content && 'table' in content && (
        <div className="max-h-[65vh] overflow-auto rounded-md border border-[var(--border)]">
          <table aria-label={`Rows of ${path}`} className="w-full border-collapse text-left font-mono text-[12px]">
            <TableHead>
              <tr>
                {content.table.columns.map((column, index) => (
                  <th key={index} scope="col" className="px-3 py-2 whitespace-nowrap">
                    {column}
                  </th>
                ))}
              </tr>
            </TableHead>
            <tbody>
              {content.table.rows.map(({ row, cells }) => (
                <TableRow key={row} className="border-[var(--border-soft)]">
                  {cells.map((cell, column) => (
                    <td key={column} className="px-3 py-1.5 whitespace-nowrap">
                      {cell}
                    </td>
                  ))}
                </TableRow>
              ))}
            </tbody>
          </table>
        </div>
      )}
      {content && 'image' in content && media && (
        <img
          src={`data:${media.mime_type};base64,${media.data}`}
          width={content.image.width}
          height={content.image.height}
          alt={path}
          className="h-auto max-w-full rounded-md border border-[var(--border)]"
        />
      )}
    </>
  );
}
