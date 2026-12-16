/**
 * On-demand reads of one execution and the previews drawn from them.
 *
 * `useResource` reads one resource-route URL through a keyed fetcher, so a
 * click never navigates or reloads the page, and keeps what it read in a
 * cache of the 64 most recently used answers. The URL names the execution and the publication
 * (or node, or input slot and digest) exactly, so it is the cache identity: the same publication opened
 * from the step that produced it, from a step that consumes it, or from the
 * artifacts list is fetched once.
 *
 * Previews are click-to-load, drawn by the one `FilePreview`, and pass the one
 * policy in `~/lib/artifacts`:
 * text within 256 KiB, images and PDFs within 10 MiB, everything else a
 * metadata card with a download.
 */
import { useEffect, useMemo, useState, type ReactNode } from 'react';
import { useFetcher } from 'react-router';
import type { CardTypes } from 'wyrd-ai';
import type { PublicationText } from 'wyrd-ai-ui/contract';
import type { Part } from 'wyrd-ai-ui/execution';
import { fmtBytes, fmtShortId } from 'wyrd-ai-ui/format';
import { languageOfPath } from 'wyrd-ai-ui/highlight';
import { FilePreview } from '~/components/FilePreview';
import { contentTypeOf, formatPath, previewOf, publicationQuery, type PublicationRef } from '~/lib/artifacts';
import type { PublicationRead } from '~/routes/tenant-verify-execution-api';
import { PayloadView } from './PayloadView';
import { EmptyState } from './parts';

/** The most answers kept; a Map iterates in insertion order, so its first key is the least recently used. */
const CACHE_MAX = 64;
const cache = new Map<string, unknown>();

/** The kept answer for `href`, marked as the most recently used. */
function cached(href: string): unknown {
  if (!cache.has(href)) return undefined;
  const value = cache.get(href);
  cache.delete(href);
  cache.set(href, value);
  return value;
}

/** Keep `value` for `href`, dropping the least recently used answer past the bound. */
function remember(href: string, value: unknown) {
  cache.delete(href);
  cache.set(href, value);
  if (cache.size > CACHE_MAX) cache.delete(cache.keys().next().value as string);
}

/**
 * Read `href` once and reuse the answer. `keep` says whether an answer is
 * final and may be cached; a refusal is never kept, so it can be retried.
 * `auto` reads on mount instead of waiting for `load`. A page Refresh
 * rereads every mounted resource with the rest of the page.
 */
export function useResource<T>(href: string, { keep, auto = false }: { keep: (data: T) => boolean; auto?: boolean }) {
  const fetcher = useFetcher({ key: href });
  const fresh = fetcher.data as T | undefined;
  const data = fresh ?? (cached(href) as T | undefined);
  const idle = fetcher.state === 'idle';
  const load = () => {
    if (idle) void fetcher.load(href);
  };
  useEffect(() => {
    if (fresh !== undefined && keep(fresh)) remember(href, fresh);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [href, fresh]);
  useEffect(() => {
    if (auto && data === undefined) load();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [auto, href]);
  return { data, loading: !idle, load };
}

/** The download URL of one retained file; `inline` asks for an image or PDF as its own type. */
export const downloadHref = (base: string, ref: PublicationRef, inline = false) => `${base}/download?${publicationQuery(ref)}${inline ? '&inline=1' : ''}`;

const refOf = (summary: Pick<CardTypes.PublicationSummary, 'name' | 'producer'>): PublicationRef => ({ step: summary.producer.step_id, name: summary.name, producer: summary.producer });

/** Retained text, as its file type reads best: JSON as its recorded value, anything else through the one `FilePreview`. */
function TextPreview({ path, text }: { path: string; text: Part<PublicationText> }) {
  const body = text.state === 'populated' ? text.data : undefined;
  const parsed = useMemo(() => {
    if (!body?.text || body.truncated || languageOfPath(path) !== 'json') return undefined;
    try {
      return { value: JSON.parse(body.text) as unknown };
    } catch {
      return undefined;
    }
  }, [body, path]);
  if (text.state === 'empty') return <p className="hint">{text.reason}</p>;
  if (text.state !== 'populated') return <EmptyState state={text.state} title={`File text: ${text.problem.title}`} problem={text.problem} />;
  if (text.data.text === null) return <p className="hint">This file is not UTF-8 text. Download it to read it.</p>;
  if (parsed) return <PayloadView value={parsed.value} />;
  return <FilePreview bare file={{ path }} text={text.data.text} truncated={text.data.truncated} />;
}

/** The text of one file, read from `href` when first drawn; `pick` takes the text part out of what the route answers. */
function RemoteText<T>({ href, path, pick }: { href: string; path: string; pick: (read: T) => Part<PublicationText> | undefined }) {
  const { data, loading, load } = useResource<T>(href, { keep: (read) => pick(read)?.state === 'populated', auto: true });
  const text = data === undefined ? undefined : pick(data);
  if (data === undefined)
    return (
      <p className="hint" role="status">
        Reading {path}…
      </p>
    );
  if (!text)
    return (
      <p className="hint">
        No text was read for this file.{' '}
        <button type="button" className="open" disabled={loading} onClick={load}>
          Try again
        </button>
      </p>
    );
  return <TextPreview path={path} text={text} />;
}

/**
 * One retained file: its name, type and size, a download, and the preview its
 * type and size allow. `path` is what the preview policy reads; `children` is
 * the text preview, drawn only once opened; `open` shows the preview without
 * a further click.
 */
function FileCard({ name, path, type, size, sha256, download, inline, saveAs = true, open: opened, children }: { name: string; path: string; type: string; size: number; sha256: string; download: string; inline: string; saveAs?: string | true; open: boolean; children: ReactNode }) {
  const [open, setOpen] = useState(opened);
  const preview = previewOf(path, size);
  return (
    <div className="filecard" data-file={name} data-preview-kind={preview.kind}>
      <div className="filecard-head">
        <span className="mono name">{name}</span>
        <span className="muted">{type}</span>
        <span className="muted">{fmtBytes(size)}</span>
        <span className="muted" title={sha256}>
          sha256 {fmtShortId(sha256)}
        </span>
        <span className="push" />
        {preview.kind !== 'blocked' && (
          <button type="button" className="tool" aria-expanded={open} onClick={() => setOpen(!open)}>
            {open ? 'Hide preview' : 'Preview'}
          </button>
        )}
        {preview.kind === 'pdf' && (
          <a className="tool" href={inline} target="_blank" rel="noopener noreferrer">
            Open in new tab ↗
          </a>
        )}
        <a className="tool" href={download} download={saveAs}>
          Download
        </a>
      </div>
      {preview.kind === 'blocked' ? (
        <FilePreview bare file={{ path }} preview={{ state: 'populated', data: { content: null, limitations: [preview.why] } }} />
      ) : !open ? null : preview.kind === 'text' ? (
        children
      ) : (
        <FilePreview bare file={{ path: name }} src={inline} media={preview.kind} />
      )}
    </div>
  );
}

/** One file of a publication, with the text the publication read already carried, else read on its own. */
function PublicationFileCard({ base, file, entry, text, open }: { base: string; file: PublicationRef; entry: CardTypes.PublicationFile; text?: Part<PublicationText>; open: boolean }) {
  return (
    <FileCard name={entry.path} path={entry.path} type={contentTypeOf(entry.path)} size={entry.size_bytes} sha256={entry.sha256} download={downloadHref(base, file)} inline={downloadHref(base, file, true)} open={open}>
      {text ? <TextPreview path={entry.path} text={text} /> : <RemoteText<PublicationRead> href={`${base}/publication?${publicationQuery({ ...file, path: entry.path })}`} path={entry.path} pick={(read) => read.text} />}
    </FileCard>
  );
}

/** An execution input declared as an uploaded file. */
export interface InputFile {
  readonly kind: 'file';
  readonly sha256: string;
  readonly size_bytes: number;
  readonly format: string;
  readonly filename?: string;
}

/**
 * One execution input file, previewed under the same policy as a retained
 * file. Its declared format decides the preview; its digest is part of every
 * URL, so the cache never serves another upload's bytes for the same slot.
 */
export function InputFileCard({ base, slot, file }: { base: string; slot: string; file: InputFile }) {
  const path = formatPath(slot, file.format);
  const href = (operation: 'input-download' | 'input-text', inline = false) => `${base}/${operation}?${new URLSearchParams({ slot, sha256: file.sha256, ...(inline ? { inline: '1' } : {}) })}`;
  return (
    <FileCard name={file.filename ?? slot} path={path} type={file.format} size={file.size_bytes} sha256={file.sha256} download={href('input-download')} inline={href('input-download', true)} saveAs={file.filename ?? path} open={false}>
      <RemoteText<Part<PublicationText>> href={href('input-text')} path={path} pick={(read) => read} />
    </FileCard>
  );
}

/**
 * One publication, read on a click and never in bulk: a JSON publication as
 * its value, a file or directory as its files with their previews. `open`
 * reads at once, for a publication the link itself names; `loaded` is that
 * publication as the page already read it, drawn without reading it again.
 * Downloads stay their own links either way.
 */
export function PublicationPreview({ base, summary, open = false, loaded }: { base: string; summary: Pick<CardTypes.PublicationSummary, 'name' | 'kind' | 'producer'>; open?: boolean; loaded?: PublicationRead }) {
  const ref = refOf(summary);
  const resource = useResource<PublicationRead>(`${base}/publication?${publicationQuery(ref)}`, { keep: (read) => read.publication.state === 'populated' && read.text?.state !== 'error' && read.text?.state !== 'denied', auto: open && !loaded });
  const { loading, load } = resource;
  const data = resource.data ?? loaded;
  const part = data?.publication;
  const body = part?.state === 'populated' ? part.data : undefined;
  return (
    <div className="publication" data-publication={summary.name} data-loaded={body ? 'true' : undefined}>
      {!data ? (
        <button type="button" className="tool" disabled={loading} aria-busy={loading ? 'true' : undefined} onClick={load}>
          {loading ? 'Loading preview…' : `Load ${summary.kind === 'json' ? 'value' : summary.kind === 'directory' ? 'files' : 'preview'}`}
        </button>
      ) : !body ? (
        <>
          {part?.state === 'empty' ? <p className="hint">{part.reason}</p> : part && part.state !== 'populated' ? <EmptyState state={part.state} title={`Output: ${part.problem.title}`} problem={part.problem} /> : null}
          <button type="button" className="tool" disabled={loading} onClick={load}>
            Try again
          </button>
        </>
      ) : body.kind === 'json' ? (
        <PayloadView value={body.value} />
      ) : body.manifest.files.length ? (
        body.manifest.files.map((entry) => (
          <PublicationFileCard key={entry.path} base={base} file={body.kind === 'directory' ? { ...ref, path: entry.path } : ref} entry={entry} text={body.kind === 'file' ? data.text : undefined} open={body.manifest.files.length === 1} />
        ))
      ) : (
        <p className="hint">No file is retained under this name.</p>
      )}
    </div>
  );
}
