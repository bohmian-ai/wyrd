<!--
  The selected Run's stored files: one page of its current Artifact bindings'
  completed objects as a directory on the left, searched and paged by the
  tracking owner, with its native table outputs beneath; the selected file's
  bounded preview, or the selected table's first rows for this Run, on the
  right. Listing reads file facts only; bytes are read for the one selected
  file, and a direct link to a file off the current page reads just that file.
-->
<script lang="ts">
  import { EmptyState, FilePreview } from 'wyrd-ai-ui';
  import { OUTPUT_ROWS, type ExperimentRead, type QueryResult } from 'wyrd-ai-ui/loaders';
  import type { CardTypes } from 'wyrd-ai';
  import { FILE_PAGE, type TrackingPage } from '$lib/experiment-host.svelte';
  import { holdReads, runLabel, type Workspace } from './workspace.svelte';

  let { ws, run }: { ws: Workspace; run: CardTypes.RunSummary } = $props();

  type Node = { name: string; path: string; file?: CardTypes.RunFile; children: Node[] };

  const ui = $derived(ws.state);
  const filesRead = $derived<ExperimentRead>({
    read: 'files',
    run_id: run.run_id,
    query: { limit: FILE_PAGE, ...(ui.q ? { search: ui.q } : {}), ...(ui.fc ? { cursor: ui.fc } : {}) }
  });
  const recordRead = $derived<ExperimentRead>({ read: 'run', run_id: run.run_id });
  const listed = $derived(ws.data.get<TrackingPage<CardTypes.RunFile>>(filesRead));
  const items = $derived(listed.state === 'populated' ? listed.data.items : []);
  const record = $derived(ws.data.value<CardTypes.RunRecord>(recordRead));
  const tables = $derived(record?.table_outputs ?? []);
  /** A linked file the listed page does not hold is read alone: the first file at or under its path. */
  const lookupRead = $derived<ExperimentRead | undefined>(
    ui.path && listed.state !== 'loading' && !items.some((file) => file.path === ui.path)
      ? { read: 'files', run_id: run.run_id, query: { prefix: ui.path, limit: 1 } }
      : undefined
  );
  const looked = $derived(lookupRead ? ws.data.get<TrackingPage<CardTypes.RunFile>>(lookupRead) : undefined);
  const file = $derived(
    ui.path ? (items.find((each) => each.path === ui.path) ?? (looked?.state === 'populated' ? looked.data.items.find((each) => each.path === ui.path) : undefined)) : undefined
  );
  const selection = $derived<CardTypes.ArtifactSelection2>(
    ui.pc?.startsWith('t:')
      ? { text: { cursor: ui.pc.slice(2) } }
      : ui.pc?.startsWith('x:')
        ? { table: { cursor: ui.pc.slice(2) } }
        : ui.p > 1
          ? { image: { page: ui.p } }
          : 'auto'
  );
  const previewRead = $derived<ExperimentRead | undefined>(
    file?.artifact.uid ? { read: 'preview', card_uid: file.artifact.uid, relative_path: file.relative_path, selection } : undefined
  );
  const table = $derived(ui.table ? tables.find((each) => each.name === ui.table) : undefined);
  const outputRead = $derived<ExperimentRead | undefined>(table ? { read: 'output', table_name: table.table_name, run_id: run.run_id } : undefined);
  /** A retry forgets the failed preview; bumping this reholds the reads, so the forgotten one is read again. */
  let attempt = $state(0);
  holdReads(
    () => ws.data,
    () => {
      void attempt;
      return [filesRead, recordRead, lookupRead, previewRead, outputRead];
    }
  );

  const preview = $derived(previewRead ? ws.data.get<CardTypes.CardFilePreview>(previewRead) : undefined);
  const output = $derived(outputRead ? ws.data.get<QueryResult>(outputRead) : undefined);
  const download = (each: CardTypes.RunFile) =>
    each.artifact.uid ? `${ws.base}/cards/experiment/download?${new URLSearchParams({ card: each.artifact.uid, path: each.relative_path })}` : undefined;

  /** The listed page's files as directories, in the listing's path order. */
  const tree = $derived.by(() => {
    const root: Node = { name: '', path: '', children: [] };
    for (const each of items) {
      let at = root;
      const parts = each.path.split('/');
      parts.forEach((part, index) => {
        const path = parts.slice(0, index + 1).join('/');
        let next = at.children.find((child) => child.name === part && !child.file === index < parts.length - 1);
        if (!next) at.children.push((next = { name: part, path, children: [], ...(index === parts.length - 1 ? { file: each } : {}) }));
        at = next;
      });
    }
    return root.children;
  });
  const ext = (name: string) => (name.includes('.') ? name.slice(name.lastIndexOf('.') + 1) : '');

  let open = $state(false);
  let typed = $state<string>();
  let timer: ReturnType<typeof setTimeout> | undefined;
  function search(value: string) {
    typed = value;
    clearTimeout(timer);
    timer = setTimeout(() => void ws.go({ q: value.trim() }).then(() => (typed = undefined)), 250);
  }
</script>

{#snippet branch(nodes: Node[])}
  <ul>
    {#each nodes as node (node.path + (node.file ? '' : '/'))}
      <li>
        {#if node.file}
          <a class="file" href={ws.href({ path: node.path, table: undefined })} data-path={node.path} aria-current={ui.path === node.path ? 'true' : undefined}
            ><span class="ext" aria-hidden="true">{ext(node.name)}</span><span class="fname">{node.name}</span></a
          >
        {:else}
          <details open data-dir={node.path}>
            <summary><span class="fname">{node.name}/</span><span class="fn">{node.children.length}</span></summary>
            {@render branch(node.children)}
          </details>
        {/if}
      </li>
    {/each}
  </ul>
{/snippet}

<div class="work" class:files-open={open}>
  <button type="button" class="btn pane-toggle" data-testid="pane-toggle" aria-expanded={open} aria-controls="tree-pane" onclick={() => (open = !open)}>
    {open ? 'Hide files' : 'Browse files'}
  </button>

  <section class="panel tree-pane" id="tree-pane" aria-labelledby="tree-h">
    <header class="panel-bar">
      <h2 id="tree-h" class="ph">Files</h2>
      <span class="muted small" data-testid="file-count">{items.length} on this page{listed.state === 'populated' && listed.data.next_cursor ? ' · more are listed' : ''}</span>
    </header>
    <div class="pad-s">
      <input
        class="search"
        type="search"
        value={typed ?? ui.q}
        oninput={(event) => search(event.currentTarget.value)}
        placeholder="Search files"
        aria-label="Search files in this run"
        data-testid="tree-search"
      />
    </div>
    {#if listed.state !== 'populated'}
      <EmptyState state={listed.state === 'empty' ? 'empty' : listed.state} title={listed.state === 'loading' ? 'Loading files' : undefined} problem={'problem' in listed ? listed.problem : undefined} />
    {:else if !items.length}
      <p class="tree-empty" role="status" data-testid="tree-empty">
        {ui.q ? `No file path contains “${ui.q}”.` : `${runLabel(run)} has stored no file${run.recording === 'pending' ? ' yet' : ''}.`}
      </p>
    {:else}
      <nav class="tree" aria-label="Artifact directory tree" data-testid="tree">{@render branch(tree)}</nav>
    {/if}
    {#if ui.fc || (listed.state === 'populated' && listed.data.next_cursor)}
      <nav class="foot pager" aria-label="File pages">
        {#if ui.fc}<a class="btn btn-sm" href={ws.href({ fc: undefined })}>First files</a>{/if}
        {#if listed.state === 'populated' && listed.data.next_cursor}<a class="btn btn-sm" href={ws.href({ fc: listed.data.next_cursor })} data-testid="files-next">Next files</a>{/if}
      </nav>
    {/if}
    {#if tables.length}
      <h3 class="h pad-s">Native tables</h3>
      <ul class="tree" data-testid="tables">
        {#each tables as each (each.name)}
          <li><a class="file" href={ws.href({ table: each.name, path: undefined })} data-table={each.name} aria-current={ui.table === each.name ? 'true' : undefined}
              ><span class="ext" aria-hidden="true">tbl</span><span class="fname">{each.name}</span></a
            ></li>
        {/each}
      </ul>
    {/if}
    <p class="foot muted small">
      {run.recording === 'pending' ? 'The run is still recording: this inventory is incremental. ' : ''}Each top-level directory is one Artifact output path.
    </p>
  </section>

  <section class="panel pv" aria-label="File preview" data-testid="preview">
    {#if table && output}
      <header class="panel-bar"><h2 class="ph mono">{table.name}</h2><span class="muted small mono">{table.table_name}</span></header>
      {#if output.state !== 'populated'}
        <EmptyState state={output.state === 'empty' ? 'empty' : output.state} problem={'problem' in output ? output.problem : undefined} />
      {:else}
        <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
        <div class="scroll" tabindex="0" role="region" aria-label="{table.name} rows">
          <table class="outs" data-testid="output-rows">
            <thead><tr>{#each output.data.columns as column (column.name)}<th scope="col">{column.name}</th>{/each}</tr></thead>
            <tbody>
              {#each output.data.rows as row, index (index)}<tr>{#each row as cell, at (at)}<td>{cell === null ? '' : typeof cell === 'object' ? JSON.stringify(cell) : String(cell)}</td>{/each}</tr>{/each}
            </tbody>
          </table>
        </div>
        <p class="foot muted small" data-testid="output-bound">
          {output.data.rows.length} rows of this Run{output.data.rows.length >= OUTPUT_ROWS ? `; only the first ${OUTPUT_ROWS} are read` : ''}{table.expected_rows !== undefined ? ` · ${table.expected_rows} recorded` : ''}.
        </p>
      {/if}
    {:else if ui.table}
      <div class="state" role="status" data-state="not-found"><b>Not a table of this run</b><p><span class="mono small">{ui.table}</span> is not a native output of {runLabel(run)}.</p></div>
    {:else if !ui.path}
      <div class="state" role="status" data-state="none-selected"><b>No file selected</b><p>Choose a file from the directory. Nothing is read until a file is selected.</p></div>
    {:else if file && preview}
      <FilePreview
        file={file}
        {preview}
        download={download(file)}
        page={ui.p}
        continued={!!ui.pc}
        onpage={(p) => ws.go({ p, pc: undefined })}
        onnext={(cursor) => {
          const data = preview.state === 'populated' ? preview.data.content : undefined;
          void ws.go({ pc: `${data && 'table' in data ? 'x' : 't'}:${cursor}` });
        }}
        onfirst={() => ws.go({ pc: undefined })}
        onretry={() => {
          if (previewRead) ws.data.forget(previewRead);
          attempt += 1;
        }}
      />
    {:else if file || listed.state === 'loading' || looked?.state === 'loading'}
      <EmptyState state="loading" title="Loading the file" />
    {:else}
      <div class="state" role="status" data-state="not-found"><b>Not a file in this run</b><p><span class="mono small">{ui.path}</span> is not a file stored by {runLabel(run)}.</p></div>
    {/if}
  </section>
</div>
