<!--
  The selected and compared Runs' recorded parameters side by side, each with
  its recorded type. They are the Run summaries the workspace already holds,
  so this page reads nothing. A filter matches keys or values; only
  differences keeps the keys whose recorded values differ across Runs. A key
  a Run never recorded says so; no authored default stands in for it.
-->
<script lang="ts">
  import type { CardTypes } from 'wyrd-ai';
  import { parameterText, parameterType } from 'wyrd-ai-ui/loaders';
  import { runLabel, type Workspace } from './workspace.svelte';

  let { ws, run }: { ws: Workspace; run: CardTypes.RunSummary } = $props();

  const ui = $derived(ws.state);
  const set = $derived([run, ...ws.compared]);
  const keys = $derived([...new Set(set.flatMap((each) => Object.keys(each.parameters)))].sort());
  const differs = (key: string) => new Set(set.map((each) => `${parameterType(each.parameters[key])}:${parameterText(each.parameters[key])}`)).size > 1;
  const query = $derived(ui.pq.trim().toLowerCase());
  const shown = $derived(
    keys.filter(
      (key) =>
        (!query || key.toLowerCase().includes(query) || set.some((each) => parameterText(each.parameters[key]).toLowerCase().includes(query))) &&
        (!ui.pd || set.length < 2 || differs(key))
    )
  );
  /** The filter writes the URL once typing pauses, so history keeps one entry per filter. */
  let typed = $state<string>();
  let timer: ReturnType<typeof setTimeout> | undefined;
  function filter(value: string) {
    typed = value;
    clearTimeout(timer);
    timer = setTimeout(() => void ws.go({ pq: value }).then(() => (typed = undefined)), 250);
  }
</script>

<section class="panel" aria-labelledby="p-h">
  <header class="panel-bar">
    <h2 id="p-h" class="ph">Parameters</h2>
    <span class="muted small" data-testid="param-count">{shown.length} of {keys.length}</span>
    <span class="grow"></span>
    <label class="check small"
      ><input type="checkbox" checked={ui.pd} disabled={set.length < 2} data-testid="only-diff" onchange={(event) => ws.go({ pd: event.currentTarget.checked })} /> Only differences</label
    >
    <input
      class="search"
      type="search"
      value={typed ?? ui.pq}
      oninput={(event) => filter(event.currentTarget.value)}
      placeholder="Filter keys or values"
      aria-label="Filter parameters"
      data-testid="param-search"
    />
  </header>
  {#if !keys.length}
    <p class="note box pad-m" role="status">{set.map(runLabel).join(', ')} recorded no parameter.</p>
  {:else if shown.length}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
    <div class="scroll" tabindex="0" role="region" aria-label="Parameters table">
      <table class="outs" data-testid="params">
        <thead>
          <tr><th scope="col">Key</th>{#each set as each (each.run_id)}<th scope="col">Type</th><th scope="col">{runLabel(each)}</th>{/each}{#if set.length > 1}<th scope="col">Across runs</th>{/if}</tr>
        </thead>
        <tbody>
          {#each shown as key (key)}
            <tr data-key={key} data-differs={differs(key)}>
              <th scope="row">{key}</th>
              {#each set as each (each.run_id)}<td><span class="kt">{parameterType(each.parameters[key])}</span></td><td data-run={each.run_id}>{parameterText(each.parameters[key])}</td>{/each}
              {#if set.length > 1}<td><span class="tag">{#if differs(key)}<b>≠ differs</b>{:else}= same{/if}</span></td>{/if}
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {:else}
    <p class="note box pad-m" role="status">No parameter matches “{ui.pq}”{ui.pd ? ' among the differences' : ''}.</p>
  {/if}
  <p class="foot muted small">A parameter is fixed by its first write in a Run, so differences only ever appear across Runs.</p>
</section>
