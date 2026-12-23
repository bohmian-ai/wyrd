<script>
  import Ref from './Ref.svelte';
  import Status from './Status.svelte';
  import { EXP, DATA, MODEL, REPO, JUDGMENTS, ref, treeOf, artifactRef } from './data.js';
  import { runs, selected, href, pickRun } from './store.svelte.js';

  const run = $derived(selected());
  const collections = $derived(treeOf(run).filter((n) => n.name !== 'preview-states'));
  const versions = $derived(runs.filter((r) => r.model));
</script>

<section class="panel" aria-labelledby="ln-h">
  <header class="panel-bar"><h2 id="ln-h" class="ph">Recorded associations</h2><span class="muted small">exact references this run declared; nothing is inferred</span></header>
  <ol class="thread" data-testid="lineage">
    <li>
      <h3 class="h">Inputs</h3>
      <ul>
        <li><Ref card={DATA.training} /><span class="sub">role input · context training</span></li>
        <li><Ref card={DATA.evaluation} /><span class="sub">role input · context evaluation</span></li>
      </ul>
    </li>
    <li class="edge" aria-hidden="true">consumed by →</li>
    <li>
      <h3 class="h">Run</h3>
      <ul>
        <li><b>{run.name}</b> <Status status={run.status} /><span class="sub">{run.id} · started {run.started} UTC</span></li>
        <li><Ref card={EXP.ref} /><span class="sub">the Experiment version this run resolved at start</span></li>
        <li><Ref card={REPO} /><span class="sub">commit {run.commit} · {run.dirty ? 'working tree had uncommitted changes' : 'clean working tree'}</span></li>
      </ul>
    </li>
    <li class="edge" aria-hidden="true">produced →</li>
    <li>
      <h3 class="h">Outputs</h3>
      <ul>
        <li>
          {#if run.model}<Ref card={ref('Model', MODEL, run.model)} /><span class="sub">role output · context candidate</span>
          {:else}<span class="muted">No Model logged</span><span class="sub">{run.status === 'running' ? 'the run is still recording' : `the run ended ${run.status}`}</span>{/if}
        </li>
        {#each collections as dir (dir.name)}
          <li><a href={href({ view: 'artifacts', path: '' })}><Ref card={artifactRef(run, dir.name)} /></a><span class="sub">role output · logical path {dir.name}/</span></li>
        {:else}
          <li><span class="muted">No Artifacts logged</span></li>
        {/each}
      </ul>
    </li>
  </ol>
</section>

<section class="panel" aria-labelledby="ev-h">
  <header class="panel-bar"><h2 id="ev-h" class="ph">Verification evidence by exact Model version</h2></header>
  <p class="banner {run.model && JUDGMENTS[run.model] ? 'info' : 'warn'} flush" data-testid="evidence-note">
    {#if run.model && JUDGMENTS[run.model]}
      The judgment highlighted below was recorded against <span class="mono small">{MODEL}@{run.model}</span>, the exact Model this run produced.
    {:else if run.model}
      No Verifier has judged <span class="mono small">{MODEL}@{run.model}</span>.
    {:else}
      This run has not produced a Model, so no judgment exists for it. Judgments on other versions below are evidence for those versions only; they do not validate this run’s code or parameters.
    {/if}
  </p>
  <div class="outs-wrap flush">
    <table class="outs" data-testid="judgments">
      <thead><tr><th scope="col">Model version</th><th scope="col">Produced by run</th><th scope="col">Source commit</th><th scope="col">Verifier</th><th scope="col">Judgment</th><th scope="col">Judged (UTC)</th></tr></thead>
      <tbody>
        {#each versions as r (r.id)}
          {@const j = JUDGMENTS[r.model]}
          <tr aria-selected={r.id === run.id}>
            <td>{MODEL}@{r.model}</td>
            <td><a href={href(pickRun(r.id))}>{r.name}</a></td>
            <td>{r.commit}{r.dirty ? ' (dirty)' : ''}</td>
            <td>{j.verifier.name}@{j.verifier.version}</td>
            <td><Status status={j.verdict} /></td>
            <td>{j.at}</td>
          </tr>
        {/each}
      </tbody>
    </table>
  </div>
  <p class="foot muted small">Evidence is attached to the version it judged. A newer commit, parameter set or Model version starts with no judgment until a Verifier runs against it.</p>
</section>

<section class="panel" aria-labelledby="src-h">
  <header class="panel-bar"><h2 id="src-h" class="ph">Source provenance</h2></header>
  <dl class="dkv pad">
    <dt>Repository</dt><dd><Ref card={REPO} /></dd>
    <dt>Commit</dt><dd>{run.commit}</dd>
    <dt>Dirty</dt><dd>{run.dirty ? 'true: results may not be reproducible from the commit alone' : 'false'}</dd>
    <dt>URI</dt><dd>job://retention/train/{run.id}</dd>
    <dt>Not captured</dt><dd class="prose">Secrets, unrestricted environment variables and source archives are never recorded implicitly.</dd>
  </dl>
</section>
