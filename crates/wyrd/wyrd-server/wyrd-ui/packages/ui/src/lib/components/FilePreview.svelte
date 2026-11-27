<!--
  One stored file's bounded preview, as the Artifact reader answered it: an
  image, one page or frame of a PDF, TIFF or GIF, one window of table rows,
  or one window of text. Nothing here reads bytes; the host asks the reader
  for the next window or page and passes the answer back. A format the
  reader cannot show, or a file over its limit, shows the reader's own
  limitation beside the original's download. HTML renders only inside a
  sandboxed frame with no tokens: a unique origin with no script, form,
  popup, navigation or network, under a policy parsed before any file byte,
  never in this page's DOM. Its Source view shows the same text as text.
  JSON shows its recorded leaves, one per line, with syntax colouring.
-->
<script lang="ts">
  import type { CardRef, CardTypes } from 'wyrd-ai';
  import type { Loaded } from '../contract.js';
  import { fmtBytes, fmtCardRef } from '../format.js';
  import Code from './Code.svelte';
  import EmptyState from './EmptyState.svelte';

  interface Props {
    file: {
      readonly path: string;
      readonly size_bytes: number;
      readonly content_type?: string;
      readonly sha256: string;
      readonly recorded_at: string;
      readonly artifact: CardRef;
    };
    preview: Loaded<CardTypes.CardFilePreview>;
    /** The original's attachment download; absent, none is offered. */
    download?: string;
    /** The image page or frame shown, from 1. */
    page?: number;
    /** Whether the shown text or table window follows an earlier one. */
    continued?: boolean;
    onpage?: (page: number) => void;
    onnext?: (cursor: string) => void;
    onfirst?: () => void;
    onretry?: () => void;
  }

  let { file, preview, download, page = 1, continued = false, onpage, onnext, onfirst, onretry }: Props = $props();

  /** Parsed before any file byte: nothing loads from the network, no script runs, links cannot navigate. */
  const HTML_GUARD =
    "<!doctype html><base target=\"_blank\"><meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; base-uri 'none'; form-action 'none'\">";

  let rendered = $state(true);
  let actual = $state(false);
  const name = $derived(file.path.split('/').pop() ?? file.path);
  const read = $derived(preview.state === 'populated' ? preview.data : undefined);
  const content = $derived(read?.content ?? undefined);
  const paged = $derived(read?.format === 'pdf' || read?.format === 'tiff' || read?.format === 'gif');
  const text = $derived(content && 'text' in content ? content.text.units : undefined);
  const lines = $derived(
    text?.map((unit) => ('json_pointer' in unit.locator ? `${JSON.stringify(unit.locator.json_pointer)}: ${unit.text}` : unit.text)).join('\n')
  );
  const json = $derived(text?.some((unit) => 'json_pointer' in unit.locator) ?? false);
</script>

<header class="head">
  <nav class="crumbs" aria-label="File path">
    {#each file.path.split('/') as part, index (index)}{#if index} / {/if}<span aria-current={index === file.path.split('/').length - 1 ? 'page' : undefined}>{part}</span>{/each}
  </nav>
  <div class="title">
    <h2 data-testid="file-name">{name}</h2>
    <span class="grow"></span>
    {#if download}<a class="btn" href={download} download={name} data-testid="download">Download original</a>{/if}
  </div>
  <dl class="facts">
    <div><dt>Format</dt><dd>{read?.format ?? file.content_type ?? 'unknown'}</dd></div>
    <div><dt>Size</dt><dd data-testid="file-size">{fmtBytes(file.size_bytes)}</dd></div>
    <div><dt>SHA-256</dt><dd class="digest" title={file.sha256}>{file.sha256.slice(0, 16)}…</dd></div>
    <div><dt>Source</dt><dd>{fmtCardRef(file.artifact)}</dd></div>
    <div><dt>Recorded</dt><dd>{file.recorded_at}</dd></div>
  </dl>
</header>

<div class="body" data-testid="preview-body" data-state={preview.state}>
  {#if preview.state !== 'populated' && preview.state !== 'empty'}
    <EmptyState state={preview.state} title={preview.state === 'loading' ? `Reading ${name}` : undefined} problem={'problem' in preview ? preview.problem : undefined} />
    {#if preview.state === 'error' && onretry}<button class="btn" data-testid="retry" onclick={onretry}>Retry</button>{/if}
  {:else if read}
    {#each read.limitations as limitation, index (index)}<p class="bound" data-testid="limitation">{limitation}</p>{/each}
    {#if paged && onpage}
      <nav class="pager" aria-label="Pages" data-testid="pager">
        <button class="btn" disabled={page <= 1} onclick={() => onpage(page - 1)} data-testid="page-prev">Previous</button>
        <span data-testid="page-pos">{read.format === 'gif' ? 'Frame' : 'Page'} {page}</span>
        <button class="btn" disabled={!content} onclick={() => onpage(page + 1)} data-testid="page-next">Next</button>
      </nav>
    {/if}
    {#if !content}
      <div class="state" role="status" data-state="unsupported">
        <b>No inline preview</b>
        <p>The reader shows no content for this file. Download the original to inspect it.</p>
      </div>
    {:else if 'image' in content && read.media}
      <div class="toolbar"><button class="btn" aria-pressed={actual} onclick={() => (actual = !actual)}>Actual size</button></div>
      <figure class="image" class:actual>
        <img src="data:{read.media.mime_type};base64,{read.media.data}" alt="{name}{paged ? `, ${read.format === 'gif' ? 'frame' : 'page'} ${page}` : ''}" width={content.image.width} height={content.image.height} data-testid="image" />
      </figure>
    {:else if 'table' in content}
      <div class="scroll" role="region" aria-label="{name} rows">
        <table data-testid="table">
          <thead><tr><th scope="col" class="num">#</th>{#each content.table.columns as column, index (index)}<th scope="col">{column}</th>{/each}</tr></thead>
          <tbody>
            {#each content.table.rows as row (row.row)}<tr><td class="num">{row.row}</td>{#each row.cells as cell, index (index)}<td>{cell}</td>{/each}</tr>{/each}
          </tbody>
        </table>
      </div>
    {:else if text && !text.length}
      <div class="state" role="status" data-state="empty"><b>Empty file</b><p>There is no text to preview.</p></div>
    {:else if lines !== undefined}
      {#if read.format === 'html'}
        <div class="toolbar" role="group" aria-label="HTML view">
          <button class="btn" aria-pressed={rendered} data-testid="html-rendered" onclick={() => (rendered = true)}>Rendered</button>
          <button class="btn" aria-pressed={!rendered} data-testid="html-source" onclick={() => (rendered = false)}>Source</button>
        </div>
        {#if read.next_cursor}<p class="bound">Only the first window of this HTML is shown; it continues past the preview bound.</p>{/if}
      {/if}
      {#if read.format === 'html' && rendered}
        <iframe class="frame" data-testid="html-frame" title="{name}, rendered in isolation" sandbox="" referrerpolicy="no-referrer" srcdoc={HTML_GUARD + lines}></iframe>
      {:else if json}
        <div data-testid="text"><Code text={lines} language="json" label="{name} recorded values" /></div>
      {:else}
        <pre class="code" data-testid="text">{lines}</pre>
      {/if}
    {/if}
    {#if read.next_cursor || continued}
      <nav class="pager" aria-label="Windows">
        <button class="btn" disabled={!continued} onclick={() => onfirst?.()} data-testid="window-first">First</button>
        <button class="btn" disabled={!read.next_cursor} onclick={() => read.next_cursor && onnext?.(read.next_cursor)} data-testid="window-next">Next</button>
      </nav>
    {/if}
  {/if}
</div>

<style>
  .head {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 12px 16px;
    border-bottom: 1px solid var(--border);
  }
  .crumbs {
    color: var(--muted);
    font: 11px var(--font-mono);
    overflow-wrap: anywhere;
  }
  .crumbs [aria-current] {
    color: var(--text);
  }
  .title {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  h2 {
    margin: 0;
    font: 600 14px var(--font-mono);
    overflow-wrap: anywhere;
  }
  .grow {
    flex: 1;
  }
  .facts {
    display: flex;
    flex-wrap: wrap;
    gap: 6px 20px;
    margin: 0;
  }
  .facts div {
    display: flex;
    flex-direction: column;
  }
  dt {
    color: var(--muted);
    font: 11px var(--font-sans);
  }
  dd {
    margin: 0;
    font: 12px var(--font-mono);
  }
  .body {
    display: flex;
    flex-direction: column;
    gap: 10px;
    min-width: 0;
    padding: 12px 16px;
  }
  .bound {
    margin: 0;
    border-left: 2px solid var(--warn, var(--border));
    padding: 4px 8px;
    color: var(--muted);
    font: 12px var(--font-sans);
  }
  .toolbar,
  .pager {
    display: flex;
    align-items: center;
    gap: 8px;
    font: 12px var(--font-mono);
  }
  .btn {
    height: 28px;
    padding: 0 10px;
    border: 1px solid var(--border);
    border-radius: var(--r);
    background: var(--surface);
    color: var(--text);
    font: 12px var(--font-sans);
    text-decoration: none;
    display: inline-flex;
    align-items: center;
    cursor: pointer;
  }
  .btn:disabled {
    opacity: 0.5;
    cursor: default;
  }
  .btn[aria-pressed='true'] {
    border-color: var(--declare);
  }
  .image {
    margin: 0;
    overflow: auto;
  }
  .image img {
    display: block;
    max-width: 100%;
    height: auto;
  }
  .image.actual img {
    max-width: none;
  }
  .scroll {
    overflow: auto;
    max-height: 520px;
  }
  table {
    border-collapse: collapse;
    font: 12px var(--font-mono);
  }
  th,
  td {
    padding: 4px 8px;
    border-bottom: 1px solid var(--border);
    text-align: left;
    white-space: nowrap;
  }
  .num {
    color: var(--muted);
    text-align: right;
  }
  .code {
    margin: 0;
    max-height: 520px;
    overflow: auto;
    font: 12px/1.5 var(--font-mono);
    white-space: pre;
  }
  .frame {
    width: 100%;
    height: 480px;
    border: 1px solid var(--border);
    background: #fff;
  }
  .state {
    display: flex;
    flex-direction: column;
    gap: 4px;
    font: 13px var(--font-sans);
  }
  .state p {
    margin: 0;
    color: var(--muted);
  }
  .digest {
    max-width: 18ch;
  }
</style>
