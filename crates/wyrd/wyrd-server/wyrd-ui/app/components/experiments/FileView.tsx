/**
 * One selected stored file: its path, facts, original download, and the
 * Artifact reader's bounded preview drawn by the shared `FilePreview`. Pages
 * of a PDF, TIFF or GIF are URL state; text and table windows continue from
 * the reader's own cursor. An animated GIF opens as a still frame and plays
 * only when asked; browser-playable audio or video loads only when played and
 * never autoplays. An HTML original is never opened in this origin.
 */
import { useEffect, useState } from 'react';
import type { CardTypes } from 'wyrd-ai';
import type { Loaded } from 'wyrd-ai-ui/contract';
import { fmtBytes } from 'wyrd-ai-ui/format';
import { previewOf } from '~/lib/artifacts';
import { FilePreview, formatOfPath, type CardFilePreview } from '~/components/FilePreview';
import { runName } from './metrics';
import { ProblemState, Ref, utc } from './parts';
import type { ArtifactHref, ViewProps } from './types';
import { outcome, useReads } from './useReads';

export interface FileViewProps extends ViewProps {
  readonly file: CardTypes.RunFile;
  readonly run: CardTypes.RunSummary;
  readonly artifactHref: ArtifactHref;
}

/** A reader window after the first: its cursor and the content kind it continues. */
interface Window {
  readonly cursor: string;
  readonly kind: 'table' | 'text';
}

function selectionOf(page: number | undefined, window: Window | undefined): CardTypes.ArtifactSelection2 {
  if (window) return window.kind === 'table' ? { table: { cursor: window.cursor } } : { text: { cursor: window.cursor } };
  return page && page > 1 ? { image: { page } } : 'auto';
}

/** The media element a recorded content type plays in, when this browser reports it can. */
function playable(contentType: string | undefined): 'audio' | 'video' | undefined {
  const kind = contentType?.startsWith('video/') ? 'video' : contentType?.startsWith('audio/') ? 'audio' : undefined;
  if (!kind || typeof document === 'undefined') return undefined;
  return document.createElement(kind).canPlayType(contentType!) ? kind : undefined;
}

export function FileView({ file, run, state, executor, refresh, artifactHref, go }: FileViewProps) {
  const uid = file.artifact.uid;
  const [textWindow, setTextWindow] = useState<Window>();
  const [playing, setPlaying] = useState(false);
  const [retry, setRetry] = useState(0);
  const answer = useReads(executor, uid ? [{ read: 'preview', card_uid: uid, relative_path: file.relative_path, selection: selectionOf(state.p, textWindow) }] : undefined, refresh + retry);
  const read = answer.state === 'ready' ? outcome<CardFilePreview>(answer.data[0]) : answer;
  const preview: Loaded<CardFilePreview> =
    read.state === 'loading' ? read : read.state === 'ready' ? { state: 'populated', data: read.data } : { state: read.problem.status === 403 ? 'denied' : 'error', problem: read.problem };
  const name = file.path.split('/').pop() || file.path;
  const html = formatOfPath(file.path) === 'html' || file.content_type === 'text/html';
  const download = uid ? artifactHref(uid, file.relative_path) : undefined;
  const media = playable(file.content_type);
  const gif = read.state === 'ready' && read.data.format === 'gif' && previewOf(file.relative_path, file.size_bytes).kind === 'image';

  return (
    <>
      <header className="pv-head">
        <nav className="crumbs mono" aria-label="File path">
          <span>{runName(run)}</span>
          {file.path.split('/').map((part, index, parts) => (
            <span key={index} aria-current={index === parts.length - 1 ? 'page' : undefined}>
              {' / '}
              {part}
            </span>
          ))}
        </nav>
        <div className="pv-title">
          <h2 className="mono" data-testid="file-name">
            {name}
          </h2>
          <span className="grow" />
          {html || !download ? (
            <button type="button" className="btn btn-sm" disabled data-testid="open" title={html ? 'An HTML original is never opened in this origin; download it instead.' : 'This file has no Artifact identity to open.'}>
              Open original
            </button>
          ) : (
            <a className="btn btn-sm" href={download} target="_blank" rel="noopener noreferrer" data-testid="open">
              Open original
            </a>
          )}
          {download && (
            <a className="btn btn-sm" href={download} download={name} data-testid="download">
              Download
            </a>
          )}
        </div>
        <dl className="facts flat">
          <div>
            <dt>Format</dt>
            <dd>
              {(read.state === 'ready' && read.data.format) || formatOfPath(file.path)}
              <span className="why mono">{file.content_type ?? 'no recorded content type'}</span>
            </dd>
          </div>
          <div>
            <dt>Size</dt>
            <dd className="mono small" data-testid="file-size">
              {fmtBytes(file.size_bytes)}
            </dd>
          </div>
          <div>
            <dt>SHA-256</dt>
            <dd className="mono small" title={file.sha256}>
              {file.sha256.slice(0, 16)}…
            </dd>
          </div>
          <div>
            <dt>Source</dt>
            <dd>
              <Ref card={file.artifact} />
              <span className="why mono">{file.relative_path}</span>
            </dd>
          </div>
          <div>
            <dt>Recorded</dt>
            <dd className="mono small">{utc(file.recorded_at)} UTC</dd>
          </div>
        </dl>
      </header>
      <div className="pv-body">
        {!uid && <ProblemState problem={{ code: 'WYRD_UI_404_NO_ARTIFACT', title: 'This file names no Artifact identity', remediation: 'Its preview and original cannot be resolved.' }} />}
        {media && download && <Media kind={media} src={download} name={name} />}
        {gif && uid && <Animation src={artifactHref(uid, file.relative_path, true)} name={name} playing={playing} onPlaying={setPlaying} />}
        {uid && !(gif && playing) && (
          <FilePreview
            bare
            file={{ path: file.path, size_bytes: file.size_bytes, content_type: file.content_type, sha256: file.sha256, recorded_at: file.recorded_at, artifact: file.artifact }}
            download={download}
            preview={preview}
            page={state.p ?? 1}
            continued={!!textWindow}
            onPage={(page) => go({ p: page })}
            onNext={(cursor) => setTextWindow({ cursor, kind: read.state === 'ready' && read.data.content && 'table' in read.data.content ? 'table' : 'text' })}
            onFirst={() => setTextWindow(undefined)}
            onRetry={() => setRetry(retry + 1)}
          />
        )}
      </div>
    </>
  );
}

/** Native playback of a browser-supported recording: nothing is fetched until it is played, and it never autoplays. */
function Media({ kind, src, name }: { kind: 'audio' | 'video'; src: string; name: string }) {
  return (
    <figure className="pv-img" data-testid="media">
      {kind === 'video' ? <video src={src} controls preload="none" aria-label={name} /> : <audio src={src} controls preload="none" aria-label={name} />}
    </figure>
  );
}

/**
 * Play or pause an animated GIF. The reader's still frame shows until Play;
 * playing reads the bounded original once into an object URL, drawn in the
 * still's place and released when paused or left.
 */
function Animation({ src, name, playing, onPlaying }: { src: string; name: string; playing: boolean; onPlaying: (playing: boolean) => void }) {
  const [url, setUrl] = useState<string>();
  const [failed, setFailed] = useState(false);
  useEffect(() => {
    if (!playing) return;
    const controller = new AbortController();
    let made: string | undefined;
    fetch(src, { signal: controller.signal })
      .then(async (response) => {
        if (!response.ok) throw new Error(String(response.status));
        made = URL.createObjectURL(new Blob([await response.arrayBuffer()], { type: 'image/gif' }));
        setUrl(made);
      })
      .catch(() => {
        if (!controller.signal.aborted) setFailed(true);
      });
    return () => {
      controller.abort();
      if (made) URL.revokeObjectURL(made);
      setUrl(undefined);
    };
  }, [playing, src]);
  return (
    <>
      <div className="toolbar">
        <button type="button" className="btn btn-sm" data-testid="gif-toggle" aria-pressed={playing} onClick={() => onPlaying(!playing)}>
          {playing ? 'Pause animation' : 'Play animation'}
        </button>
        <span className="muted small" role="status">
          {failed ? 'The animation could not be read; the frame below is the reader’s still.' : playing ? 'Playing' : 'Paused on a still frame'}
        </span>
      </div>
      {playing && url && (
        <figure className="pv-img">
          <img src={url} alt={`${name}, playing`} data-testid="gif-playing" />
        </figure>
      )}
    </>
  );
}
