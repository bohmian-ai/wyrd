<script>
  import { ptype, pfmt } from './data.js';
  import { compared } from './store.svelte.js';

  let query = $state('');
  let onlyDiff = $state(false);

  const set = $derived(compared());
  const keys = $derived(Object.keys(set[0].params));
  const differs = (k) => new Set(set.map((r) => pfmt(r.params[k]))).size > 1;
  const shown = $derived(
    keys.filter((k) => {
      const q = query.trim().toLowerCase();
      const hit = !q || k.includes(q) || set.some((r) => pfmt(r.params[k]).toLowerCase().includes(q));
      return hit && (!onlyDiff || set.length < 2 || differs(k));
    }),
  );
</script>

<section class="panel" aria-labelledby="p-h">
  <header class="panel-bar">
    <h2 id="p-h" class="ph">Parameters</h2>
    <span class="muted small" data-testid="param-count">{shown.length} of {keys.length}</span>
    <span class="grow"></span>
    <label class="check small"><input type="checkbox" bind:checked={onlyDiff} disabled={set.length < 2} data-testid="only-diff"> Only differences</label>
    <input class="search" type="search" bind:value={query} placeholder="Filter keys or values" aria-label="Filter parameters" data-testid="param-search">
  </header>
  {#if shown.length}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
    <div class="scroll" tabindex="0" role="region" aria-label="Parameters table">
      <table class="outs" data-testid="params">
        <thead>
          <tr><th scope="col">Key</th><th scope="col">Type</th>{#each set as r (r.id)}<th scope="col">{r.name}</th>{/each}{#if set.length > 1}<th scope="col">Across runs</th>{/if}</tr>
        </thead>
        <tbody>
          {#each shown as k (k)}
            <tr data-differs={differs(k)}>
              <th scope="row">{k}</th>
              <td><span class="kt">{ptype(set[0].params[k])}</span></td>
              {#each set as r (r.id)}<td>{pfmt(r.params[k])}</td>{/each}
              {#if set.length > 1}<td><span class="tag">{#if differs(k)}<b>≠ differs</b>{:else}= same{/if}</span></td>{/if}
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {:else}
    <p class="note box pad-m" role="status">No parameter matches “{query}”{onlyDiff ? ' among the differences' : ''}.</p>
  {/if}
  <p class="foot muted small">A parameter is fixed by its first write in a run. A changed hyperparameter is another run, so differences only ever appear across runs.</p>
</section>
