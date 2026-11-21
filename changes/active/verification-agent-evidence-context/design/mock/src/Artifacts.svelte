<script>
  import TreeNode from './TreeNode.svelte';
  import Preview from './Preview.svelte';
  import { treeOf, findNode, filesIn } from './data.js';
  import { ui, selected } from './store.svelte.js';

  let query = $state('');
  const q = $derived(query.trim().toLowerCase());
  const run = $derived(selected());
  const tree = $derived(treeOf(run));
  const files = $derived(filesIn(tree));
  const matches = $derived(files.filter((f) => f.path.toLowerCase().includes(q)).length);
  const node = $derived(ui.path ? findNode(tree, ui.path) : undefined);
</script>

<!-- Directory on the left, the selected file on the right. Nothing is fetched until a file is selected. -->
<div class="work" class:files-open={ui.files}>
  <button class="btn pane-toggle" data-testid="pane-toggle" aria-expanded={ui.files} aria-controls="tree-pane" onclick={() => (ui.files = !ui.files)}>
    {ui.files ? 'Hide files' : 'Browse files'}
  </button>

  <section class="panel tree-pane" id="tree-pane" aria-labelledby="tree-h">
    <header class="panel-bar"><h2 id="tree-h" class="ph">Files</h2><span class="muted small">{q ? `${matches} of ${files.length}` : files.length} files · run-relative paths</span></header>
    {#if tree.length}
      <div class="pad-s"><input class="search" type="search" bind:value={query} placeholder="Search files" aria-label="Search files in this run" data-testid="tree-search"></div>
      <nav class="tree" aria-label="Artifact directory tree" data-testid="tree">
        {#if q && !matches}<p class="tree-empty" role="status">No file path contains “{query.trim()}”.</p>
        {:else}<TreeNode nodes={tree} {q} />{/if}
      </nav>
      <p class="foot muted small">
        {run.recording === 'pending' ? 'The run is still recording: this inventory is incremental. ' : ''}Each top-level directory is one Artifact collection. Entries marked sim are metadata-only scenarios.
      </p>
    {:else}
      <p class="tree-empty pad-s">No directories.</p>
    {/if}
  </section>

  <section class="panel pv" aria-label="File preview" data-testid="preview">
    {#if !tree.length}
      <div class="state" role="status" data-state="no-artifacts"><b>No artifacts</b><p>{run.name} ended {run.status} before it logged any file. Nothing is hidden.</p></div>
    {:else if !ui.path}
      <div class="state" role="status" data-state="none-selected"><b>No file selected</b><p>Choose a file from the directory tree. Nothing is requested until a file is selected.</p></div>
    {:else if !node || node.children}
      <div class="state" role="status" data-state="not-found"><b>Not a file in this run</b><p><span class="mono small">{ui.path}</span> is not a file recorded by {run.name}.</p></div>
    {:else}
      {#key ui.path}<Preview {node} {run} path={ui.path} />{/key}
    {/if}
  </section>
</div>
