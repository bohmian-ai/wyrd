<script>
  import Ref from './Ref.svelte';
  import { treeOf, filesIn, artifactRef } from './data.js';
  import { selected, href } from './store.svelte.js';

  const run = $derived(selected());
  const plots = $derived(filesIn(treeOf(run)).filter((f) => f.plot));
</script>

<section class="panel" aria-labelledby="pl-h">
  <header class="panel-bar">
    <h2 id="pl-h" class="ph">Plots</h2>
    <span class="muted small">{plots.length} stored images logged by {run.name}</span>
  </header>
  {#if plots.length}
    <div class="plot-grid" data-testid="plots">
      {#each plots as f (f.path)}
        <figure class="plot">
          <a href={href({ view: 'artifacts', path: f.path, p: 1 })} aria-label="Open {f.name} in Artifacts">
            <img src={f.src} alt={f.plot} loading="lazy">
          </a>
          <figcaption>
            <b>{f.plot}</b>
            <span class="mono small">{f.path}</span>
            <span class="sub">{f.fmt} · logged at step {Math.min(f.step, run.steps)}</span>
            <Ref card={artifactRef(run, f.path)} />
          </figcaption>
        </figure>
      {/each}
    </div>
    <p class="foot muted small">These are stored image Artifacts uploaded by the producer and shown as recorded. The curves on Metrics and Hardware are drawn by the UI from recorded points; the two are never mixed.</p>
  {:else}
    <p class="note box pad-m" role="status" data-testid="plots-empty">This run logged no plots. It ended {run.status} before any image was recorded.</p>
  {/if}
</section>
