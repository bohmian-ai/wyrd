<!--
  The selected Run's stored images: one page of its files whose recorded
  content type is an image, from the same file inventory Artifacts lists.
  Each thumbnail is the reader's bounded first page, loaded by the browser
  only as it nears the viewport; opening one shows that exact file in
  Artifacts. Images are shown as the producer stored them, never redrawn.
-->
<script lang="ts">
  import { CardRefChip, EmptyState } from 'wyrd-ai-ui';
  import type { ExperimentRead } from 'wyrd-ai-ui/loaders';
  import type { CardTypes } from 'wyrd-ai';
  import { FILE_PAGE, type TrackingPage } from '$lib/experiment-host.svelte';
  import { holdReads, runLabel, utc, type Workspace } from './workspace.svelte';

  let { ws, run }: { ws: Workspace; run: CardTypes.RunSummary } = $props();

  const ui = $derived(ws.state);
  const plotsRead = $derived<ExperimentRead>({
    read: 'files',
    run_id: run.run_id,
    query: { content_type: 'image/', limit: FILE_PAGE, ...(ui.plc ? { cursor: ui.plc } : {}) }
  });
  holdReads(() => ws.data, () => [plotsRead]);
  const listed = $derived(ws.data.get<TrackingPage<CardTypes.RunFile>>(plotsRead));
  const thumbnail = (file: CardTypes.RunFile) =>
    `${ws.base}/cards/experiment/thumbnail?${new URLSearchParams({ card: file.artifact.uid ?? '', path: file.relative_path })}`;
</script>

<section class="panel" aria-labelledby="pl-h">
  <header class="panel-bar">
    <h2 id="pl-h" class="ph">Plots</h2>
    {#if listed.state === 'populated'}<span class="muted small" data-testid="plot-count"
        >{listed.data.items.length} stored images on this page{listed.data.next_cursor ? ' · more are stored' : ''} · {runLabel(run)}</span
      >{/if}
  </header>
  {#if listed.state !== 'populated'}
    <EmptyState state={listed.state === 'empty' ? 'empty' : listed.state} title={listed.state === 'loading' ? 'Loading plots' : undefined} problem={'problem' in listed ? listed.problem : undefined} />
  {:else if listed.data.items.length}
    <div class="plot-grid" data-testid="plots">
      {#each listed.data.items as file (file.path)}
        <figure class="plot" data-path={file.path}>
          <a href={ws.href({ view: 'artifacts', path: file.path, table: undefined })} aria-label="Open {file.path} in Artifacts">
            <img src={thumbnail(file)} alt="{file.path}, first page" loading="lazy" decoding="async" />
          </a>
          <figcaption>
            <span class="mono small">{file.path}</span>
            <span class="sub">{file.content_type} · stored {utc(file.recorded_at)} UTC</span>
            <CardRefChip cardRef={file.artifact} />
          </figcaption>
        </figure>
      {/each}
    </div>
  {:else}
    <p class="note box pad-m" role="status" data-testid="plots-empty">
      {runLabel(run)} has stored no image{run.recording === 'pending' ? ' yet' : ''}{ui.plc ? ' past this page' : ''}.
    </p>
  {/if}
  {#if ui.plc || (listed.state === 'populated' && listed.data.next_cursor)}
    <nav class="foot pager" aria-label="Plot pages">
      {#if ui.plc}<a class="btn btn-sm" href={ws.href({ plc: undefined })}>First plots</a>{/if}
      {#if listed.state === 'populated' && listed.data.next_cursor}<a class="btn btn-sm" href={ws.href({ plc: listed.data.next_cursor })} data-testid="plots-next">Next plots</a>{/if}
    </nav>
  {/if}
  <p class="foot muted small">
    Stored image Artifacts as the producer uploaded them. Metrics and Hardware curves are drawn from recorded points; the two are never mixed. A file shows here when its stored content type
    is an image.
  </p>
</section>
