/**
 * The one file preview: React port of `FilePreview.svelte`.
 *
 * It draws one stored file's bounded preview as the Artifact reader answered
 * it (`CardFilePreview`): an image, one page or frame of a PDF, TIFF or GIF,
 * one window of table rows, or one window of text. Nothing here reads bytes;
 * the host asks the reader for the next window or page and passes the answer
 * back. A format the reader cannot show, or a file over its limit, shows the
 * reader's own limitation beside the original's download.
 *
 * A host that already holds a file's text, or a URL that serves its image or
 * PDF, passes that instead of a reader answer; it is drawn by the same views.
 *
 * Nothing a file carries becomes markup in this page. HTML renders only
 * inside a sandboxed frame with no tokens: a unique origin with no script,
 * form, popup, navigation or network, under a policy parsed before any file
 * byte. Markdown renders as React elements through `react-markdown`: no raw
 * HTML, no image fetch, and no `javascript:` or `data:` link.
 */
import { isValidElement, memo, useMemo, useRef, useState, type ReactNode } from 'react';
import ReactMarkdown, { type Components } from 'react-markdown';
import remarkGfm from 'remark-gfm';
import type { CardRef, Loaded } from 'wyrd-ai-ui/contract';
import { fmtBytes, fmtCardRef } from 'wyrd-ai-ui/format';
import { languageOfPath, type GutterLine } from 'wyrd-ai-ui/highlight';
import { JsonNode } from './RecordDetail';
import { Code, EmptyState } from './verify/parts';
import './FilePreview.css';

/**
 * What a browser preview of one Artifact file read, or why it read nothing.
 * The wire shape of `CardTypes.CardFilePreview`, declared structurally because
 * this tree's SDK does not carry that type yet; a value of the SDK type is
 * assignable to it, and the SDK type replaces it once both are in one tree.
 */
export interface CardFilePreview {
  readonly content?: { readonly image: { readonly width: number; readonly height: number } } | { readonly table: { readonly columns: readonly string[]; readonly rows: readonly { readonly row: number; readonly cells: readonly string[] }[] } } | { readonly text: { readonly units: readonly TextUnit[] } } | null;
  readonly format?: string | null;
  readonly limitations: readonly string[];
  readonly media?: { readonly data: string; readonly mime_type: string } | null;
  readonly next_cursor?: string | null;
}
interface TextUnit {
  /** Where the unit is in the source: `{ lines: { start } }` or `{ json_pointer }` are read; any other locator is ignored. */
  readonly locator: object;
  readonly text: string;
}

/** What is known of the file itself. Only `path` is required; a fact that is absent is not drawn. */
export interface PreviewFile {
  readonly path: string;
  readonly size_bytes?: number;
  readonly content_type?: string;
  readonly sha256?: string;
  readonly recorded_at?: string;
  readonly artifact?: CardRef;
}

/** A reader answer, with the paging the host performs for it. */
interface ReaderSource {
  preview: Loaded<CardFilePreview>;
  /** The image page or frame shown, from 1. */
  page?: number;
  /** Whether the shown text or table window follows an earlier one. */
  continued?: boolean;
  onPage?: (page: number) => void;
  onNext?: (cursor: string) => void;
  onFirst?: () => void;
  onRetry?: () => void;
}
/** Text the host already holds; `truncated` says it stops at a bound. */
interface TextSource {
  text: string;
  truncated?: boolean;
}
/** A URL that serves the file as an image or a PDF. */
interface UrlSource {
  src: string;
  media: 'image' | 'pdf';
}

export type FilePreviewProps = {
  file: PreviewFile;
  /** The original's attachment download; absent, none is offered. */
  download?: string;
  /** Draw only the preview body, for a host that shows the file's name and facts itself. */
  bare?: boolean;
  /** Which view a format with two (HTML, Markdown, JSON) opens in. */
  initial?: 'rendered' | 'source';
} & (ReaderSource | TextSource | UrlSource);

/** Parsed before any file byte: nothing loads from the network, no script runs, links cannot navigate. */
const HTML_GUARD =
  "<!doctype html><base target=\"_blank\"><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; base-uri 'none'; form-action 'none'\">";

const FORMATS: Record<string, string> = { md: 'markdown', markdown: 'markdown', json: 'json', html: 'html', htm: 'html', csv: 'csv' };
/** The preview format a path's extension names; `text` for any other. */
export const formatOfPath = (path: string) => FORMATS[(/\.([a-z0-9]+)$/i.exec(path)?.[1] ?? '').toLowerCase()] ?? 'text';

/** Held text as the reader would have answered it: one unit from line 1. */
const textPreview = (path: string, text: string, truncated = false): CardFilePreview => ({
  format: formatOfPath(path),
  content: { text: { units: text ? [{ locator: { lines: { start: 1 } }, text: text.replace(/\n$/, '') }] : [] } },
  limitations: truncated ? ['The preview stops at its bound; download the file for the rest.'] : [],
});

const pointerOf = (unit: TextUnit) => ('json_pointer' in unit.locator ? String(unit.locator.json_pointer) : undefined);

/** Text units as one block and its line numbers; a JSON leaf is drawn as `"pointer": value`. */
function linesOf(units: readonly TextUnit[]): { text: string; gutter: GutterLine[] } {
  const text: string[] = [];
  const gutter: GutterLine[] = [];
  for (const unit of units) {
    const pointer = pointerOf(unit);
    const lines = 'lines' in unit.locator ? (unit.locator.lines as { start?: unknown }) : undefined;
    const from = typeof lines?.start === 'number' ? lines.start : gutter.length + 1;
    (pointer === undefined ? unit.text : `${JSON.stringify(pointer)}: ${unit.text}`).split('\n').forEach((line, index) => {
      text.push(line);
      gutter.push({ no: from + index });
    });
  }
  return { text: text.join('\n'), gutter };
}

const leaf = (text: string): unknown => {
  try {
    return JSON.parse(text);
  } catch {
    return text;
  }
};

/**
 * The value a JSON preview holds, for the tree: whole text parsed, or recorded
 * leaves placed by their RFC 6901 pointers. Undefined when neither reads.
 */
function jsonOf(units: readonly TextUnit[], text: string): { value: unknown } | undefined {
  if (!units.some((unit) => pointerOf(unit) !== undefined)) {
    try {
      return { value: JSON.parse(text) };
    } catch {
      return undefined;
    }
  }
  // Null-prototype objects: a pointer segment named `__proto__` is a plain key, never the prototype.
  // ponytail: an array is drawn as an object keyed by index; rebuild arrays if the tree must match the source shape.
  const root: Record<string, unknown> = Object.create(null);
  for (const unit of units) {
    const keys = (pointerOf(unit) ?? '').split('/').slice(1).map((key) => key.replaceAll('~1', '/').replaceAll('~0', '~'));
    const last = keys.pop();
    if (last === undefined) return { value: leaf(unit.text) };
    let at = root;
    for (const key of keys) {
      const next = at[key];
      at = (next !== null && typeof next === 'object' ? next : (at[key] = Object.create(null))) as Record<string, unknown>;
    }
    at[last] = leaf(unit.text);
  }
  return { value: root };
}

/**
 * How Markdown elements are drawn. A fenced block goes through the shared
 * highlighted `Code`; a table sits in its own horizontal scroller; a link opens
 * in a new tab with no opener; an image is its alt text, so a file never makes
 * the page fetch anything.
 */
const MARKDOWN: Components = {
  pre({ children }) {
    const code = isValidElement<{ className?: string; children?: ReactNode }>(children) ? children.props : undefined;
    const lang = /language-([\w+-]+)/.exec(code?.className ?? '')?.[1] ?? '';
    return <Code text={String(code?.children ?? '').replace(/\n$/, '')} language={languageOfPath(`code.${lang.toLowerCase()}`)} />;
  },
  table: ({ node: _node, ...props }) => (
    <div className="fp-md-table">
      <table {...props} />
    </div>
  ),
  a: ({ node: _node, ...props }) => <a {...props} target="_blank" rel="noopener noreferrer" />,
  img: ({ alt }) => <>{alt}</>,
};

const REMARK_GFM = [remarkGfm];

/**
 * GitHub-flavoured Markdown rendered as React elements by `react-markdown`:
 * raw HTML stays text, and its default URL transform drops `javascript:` and
 * `data:` links. Memoized on `source`, so a parent's re-render (a splitter
 * drag) never parses the same text again.
 */
export const Markdown = memo(function Markdown({ source }: { source: string }) {
  return (
    <div className="fp-markdown">
      <ReactMarkdown remarkPlugins={REMARK_GFM} components={MARKDOWN}>
        {source}
      </ReactMarkdown>
    </div>
  );
});

/** Two views of one text, the one pressed shown. */
function Views({ label, rendered, source, value, onChange }: { label: string; rendered: string; source: string; value: boolean; onChange: (rendered: boolean) => void }) {
  return (
    <div className="fp-bar" role="group" aria-label={label}>
      <button type="button" className="fp-btn" aria-pressed={value} data-view="rendered" onClick={() => onChange(true)}>
        {rendered}
      </button>
      <button type="button" className="fp-btn" aria-pressed={!value} data-view="source" onClick={() => onChange(false)}>
        {source}
      </button>
    </div>
  );
}

/**
 * Content with an Expand control: `children` drawn in place under `bar`, and
 * again in a modal filling the viewport while expanded. Escape, a click on the
 * backdrop, or Close ends it. The content is drawn twice while expanded, so a
 * caller keeps any view state above this and passes its controls as `bar`.
 * `barClass` is the host's own toolbar class when it has one.
 */
export function Expandable({ title, bar, barClass = 'fp-bar', children }: { title: string; bar?: ReactNode; barClass?: string; children: ReactNode }) {
  const dialog = useRef<HTMLDialogElement>(null);
  const [open, setOpen] = useState(false);
  return (
    <>
      <div className={barClass}>
        {bar}
        <button
          type="button"
          className="fp-btn fp-end"
          data-testid="expand"
          onClick={() => {
            setOpen(true);
            dialog.current?.showModal();
          }}
        >
          Expand
        </button>
      </div>
      {children}
      {/* The panel covers the dialog's box, so a click that lands on the dialog itself is on the backdrop. */}
      <dialog ref={dialog} className="fp-expand" aria-label={title} onClose={() => setOpen(false)} onClick={(event) => event.target === event.currentTarget && event.currentTarget.close()}>
        {open && (
          <div className="fp-expand-panel">
            <header className={barClass}>
              <b className="fp-expand-title">{title}</b>
              {bar}
              <button type="button" className="fp-btn fp-end" data-testid="expand-close" onClick={() => dialog.current?.close()}>
                Close
              </button>
            </header>
            <div className="fp-expand-body">{children}</div>
          </div>
        )}
      </dialog>
    </>
  );
}

/** An image at its fitted or actual size; a click opens it alone, and a click or Escape closes that. */
function Picture({ src, alt, width, height }: { src: string; alt: string; width?: number; height?: number }) {
  const [actual, setActual] = useState(false);
  const lightbox = useRef<HTMLDialogElement>(null);
  return (
    <>
      <div className="fp-bar">
        <button type="button" className="fp-btn" aria-pressed={actual} onClick={() => setActual(!actual)}>
          Actual size
        </button>
      </div>
      <figure className={actual ? 'fp-image actual' : 'fp-image'}>
        <button type="button" aria-label={`Enlarge ${alt}`} onClick={() => lightbox.current?.showModal()}>
          <img src={src} alt={alt} width={width} height={height} loading="lazy" data-testid="image" />
        </button>
      </figure>
      <dialog ref={lightbox} className="fp-lightbox" aria-label={alt} onClick={() => lightbox.current?.close()}>
        <img src={src} alt={alt} />
      </dialog>
    </>
  );
}

/** One window of text, by the views its format has. */
function TextBody({ path, name, format, units, initial, more }: { path: string; name: string; format: string; units: readonly TextUnit[]; initial: boolean; more: boolean }) {
  const [rendered, setRendered] = useState(initial);
  const { text, gutter } = useMemo(() => linesOf(units), [units]);
  const json = useMemo(() => (format === 'json' || units.some((unit) => pointerOf(unit) !== undefined) ? jsonOf(units, text) : undefined), [format, units, text]);
  // The view state lives here, above `Expandable`, so the inline and expanded copies always show the same view.
  if (format === 'html')
    return (
      <Expandable title={name} bar={<Views label="HTML view" rendered="Rendered" source="Source" value={rendered} onChange={setRendered} />}>
        {more && <p className="fp-bound">Only the first window of this HTML is shown; it continues past the preview bound.</p>}
        {rendered ? <iframe className="fp-frame" data-testid="html-frame" title={`${name}, rendered in isolation`} sandbox="" referrerPolicy="no-referrer" srcDoc={HTML_GUARD + text} /> : <Code text={text} language="text" gutter={gutter} label={`Source of ${name}`} />}
      </Expandable>
    );
  if (format === 'markdown')
    return (
      <Expandable title={name} bar={<Views label="Markdown view" rendered="Rendered" source="Source" value={rendered} onChange={setRendered} />}>
        {rendered ? <Markdown source={text} /> : <Code text={text} language="markdown" gutter={gutter} label={`Source of ${name}`} />}
      </Expandable>
    );
  if (json && json.value !== null && typeof json.value === 'object')
    return (
      <Expandable title={name} bar={<Views label="JSON view" rendered="Tree" source="Source" value={rendered} onChange={setRendered} />}>
        {rendered ? (
          <div className="fp-tree" data-testid="json-tree">
            <JsonNode value={json.value} />
          </div>
        ) : (
          <Code text={text} language="json" gutter={gutter} label={`${name} recorded values`} />
        )}
      </Expandable>
    );
  return (
    <Expandable title={name}>
      <Code text={text} language={format === 'json' ? 'json' : languageOfPath(path)} gutter={gutter} label={`Text of ${name}`} />
    </Expandable>
  );
}

export function FilePreview(props: FilePreviewProps) {
  const { file, download, bare = false, initial = 'rendered' } = props;
  const parts = file.path.split('/');
  const name = parts.at(-1) || file.path;
  const held = 'text' in props ? props.text : undefined;
  const truncated = 'text' in props && props.truncated;
  const adapted = useMemo(() => (held === undefined ? undefined : textPreview(file.path, held, truncated)), [file.path, held, truncated]);
  const reader = 'preview' in props ? props : undefined;
  const preview: Loaded<CardFilePreview> | undefined = reader?.preview ?? (adapted && { state: 'populated', data: adapted });
  const read = preview?.state === 'populated' || preview?.state === 'empty' ? preview.data : undefined;
  const content = read?.content ?? undefined;
  const page = reader?.page ?? 1;
  const paged = read?.format === 'pdf' || read?.format === 'tiff' || read?.format === 'gif';
  const unit = read?.format === 'gif' ? 'Frame' : 'Page';
  const original = download && (
    <a className="fp-btn" href={download} download={name} data-testid="download">
      Download original
    </a>
  );
  const facts: [string, ReactNode][] = [
    ['Format', read?.format ?? file.content_type ?? 'unknown'],
    ['Size', file.size_bytes === undefined ? undefined : fmtBytes(file.size_bytes)],
    ['SHA-256', file.sha256 && <span title={file.sha256}>{file.sha256.slice(0, 16)}…</span>],
    ['Source', file.artifact && fmtCardRef(file.artifact)],
    ['Recorded', file.recorded_at],
  ];
  return (
    <div className="wyrd-verify fp" data-file-preview={file.path}>
      {!bare && (
        <header className="fp-head">
          <nav className="fp-crumbs" aria-label="File path">
            {parts.map((part, index) => (
              <span key={index} aria-current={index === parts.length - 1 ? 'page' : undefined}>
                {index > 0 && ' / '}
                {part}
              </span>
            ))}
          </nav>
          <div className="fp-title">
            <h2 data-testid="file-name">{name}</h2>
            {original}
          </div>
          <dl className="fp-facts">
            {facts.map(([label, value]) => value && (
              <div key={label}>
                <dt>{label}</dt>
                <dd>{value}</dd>
              </div>
            ))}
          </dl>
        </header>
      )}
      <div className="fp-body" data-testid="preview-body" data-state={preview?.state ?? 'populated'}>
        {'src' in props ? (
          props.media === 'image' ? (
            <Picture src={props.src} alt={name} />
          ) : (
            <iframe className="fp-frame pdf" src={props.src} title={name} />
          )
        ) : preview && preview.state !== 'populated' && preview.state !== 'empty' ? (
          <>
            <EmptyState state={preview.state} title={preview.state === 'loading' ? `Reading ${name}` : undefined} problem={'problem' in preview ? preview.problem : undefined} />
            {preview.state === 'error' && reader?.onRetry && (
              <button type="button" className="fp-btn" data-testid="retry" onClick={reader.onRetry}>
                Retry
              </button>
            )}
          </>
        ) : read ? (
          <>
            {read.limitations.map((limitation, index) => (
              <p key={index} className="fp-bound" data-testid="limitation">
                {limitation}
              </p>
            ))}
            {paged && reader?.onPage && (
              <nav className="fp-bar" aria-label="Pages" data-testid="pager">
                <button type="button" className="fp-btn" disabled={page <= 1} onClick={() => reader.onPage?.(page - 1)}>
                  Previous
                </button>
                <span>
                  {unit} {page}
                </span>
                <button type="button" className="fp-btn" disabled={!content} onClick={() => reader.onPage?.(page + 1)}>
                  Next
                </button>
              </nav>
            )}
            {!content ? (
              <div className="fp-state" role="status" data-state="unsupported">
                <b>No inline preview</b>
                <p>The reader shows no content for this file. Download the original to inspect it.</p>
                {bare && original}
              </div>
            ) : 'image' in content ? (
              read.media && <Picture src={`data:${read.media.mime_type};base64,${read.media.data}`} alt={paged ? `${name}, ${unit.toLowerCase()} ${page}` : name} width={content.image.width} height={content.image.height} />
            ) : 'table' in content ? (
              <Expandable title={name}>
              <div className="fp-scroll" role="region" aria-label={`${name} rows`} tabIndex={0}>
                <table data-testid="table">
                  <thead>
                    <tr>
                      <th scope="col" className="num">
                        #
                      </th>
                      {content.table.columns.map((column, index) => (
                        <th key={index} scope="col">
                          {column}
                        </th>
                      ))}
                    </tr>
                  </thead>
                  <tbody>
                    {content.table.rows.map((row) => (
                      <tr key={row.row}>
                        <td className="num">{row.row}</td>
                        {row.cells.map((cell, index) => (
                          <td key={index}>{cell}</td>
                        ))}
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
              </Expandable>
            ) : !content.text.units.length ? (
              <div className="fp-state" role="status" data-state="empty">
                <b>Empty file</b>
                <p>There is no text to preview.</p>
              </div>
            ) : (
              <TextBody path={file.path} name={name} format={read.format ?? formatOfPath(file.path)} units={content.text.units} initial={initial === 'rendered'} more={!!read.next_cursor} />
            )}
            {(read.next_cursor || reader?.continued) && (
              <nav className="fp-bar" aria-label="Windows">
                <button type="button" className="fp-btn" disabled={!reader?.continued} data-testid="window-first" onClick={() => reader?.onFirst?.()}>
                  First
                </button>
                <button type="button" className="fp-btn" disabled={!read.next_cursor} data-testid="window-next" onClick={() => read.next_cursor && reader?.onNext?.(read.next_cursor)}>
                  Next
                </button>
              </nav>
            )}
          </>
        ) : null}
      </div>
    </div>
  );
}
