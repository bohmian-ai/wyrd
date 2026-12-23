<script>
  import Overview from './Overview.svelte';
  import Metrics from './Metrics.svelte';
  import Parameters from './Parameters.svelte';
  import Artifacts from './Artifacts.svelte';
  import Plots from './Plots.svelte';
  import Hardware from './Hardware.svelte';
  import Lineage from './Lineage.svelte';
  import Status from './Status.svelte';
  import Ref from './Ref.svelte';
  import { EXP, DATA, MODEL } from './data.js';
  import { ui, runs, selected, fromHash, href, go, pickRun, advance } from './store.svelte.js';
  import logoDark from '../../../../../../crates/wyrd/wyrd-server/wyrd-ui/brand/logo.svg';
  import logoLight from '../../../../../../crates/wyrd/wyrd-server/wyrd-ui/brand/logo-light.svg';

  let mode = $state(new URLSearchParams(location.search).get('mode') === 'light' ? 'light' : 'dark');
  $effect(() => { document.documentElement.dataset.mode = mode; });
  function toggleMode() {
    mode = mode === 'dark' ? 'light' : 'dark';
    const u = new URL(location.href);
    if (mode === 'light') u.searchParams.set('mode', 'light'); else u.searchParams.delete('mode');
    history.replaceState(null, '', u);
  }

  fromHash();
  $effect(() => {
    addEventListener('hashchange', fromHash);
    const timer = setInterval(advance, 1500);
    return () => { removeEventListener('hashchange', fromHash); clearInterval(timer); };
  });

  const RUN_TABS = [['metrics', 'Metrics'], ['parameters', 'Parameters'], ['artifacts', 'Artifacts'], ['plots', 'Plots'], ['hardware', 'Hardware'], ['lineage', 'Lineage']];
  const run = $derived(selected());
  const live = $derived(runs.find((r) => r.status === 'running'));
  const counts = $derived(['running', 'finished', 'failed', 'killed'].map((s) => `${runs.filter((r) => r.status === s).length} ${s}`).join(' · '));
  const models = $derived(runs.filter((r) => r.model).map((r) => r.model).sort());
  const comparable = $derived(['overview', 'metrics', 'parameters'].includes(ui.view));
</script>

<div class="preview-strip" role="region" aria-label="Design preview controls">
  <span class="preview-label">Design preview · sample data · simulated server responses · not product controls</span>
  <span class="preview-gap"></span>
  <button class="preview-btn" data-testid="live-toggle" aria-pressed={ui.paused} onclick={() => (ui.paused = !ui.paused)}>
    {ui.paused ? 'Resume fixture stream' : 'Pause fixture stream'}
  </button>
</div>

<div class="app">
  <aside class="nav" aria-label="Primary">
    <div class="nav-brand">
      <a class="brand" href={href({ view: 'overview' })} aria-label="Wyrd">
        <img class="mark mark-dark" src={logoDark} alt="" width="24" height="24">
        <img class="mark mark-light" src={logoLight} alt="" width="24" height="24">
        <span class="wordmark">Wyrd</span>
      </a>
    </div>
    <nav class="nav-links">
      <span class="nav-item" aria-disabled="true" title="Not part of this preview"><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M3 11l9-7 9 7v9h-6v-6H9v6H3z"/></svg><span>Home</span></span>
      <a class="nav-item" href={href({ view: 'overview' })} data-nav="cards" aria-current="page"><svg viewBox="0 0 24 24" aria-hidden="true"><rect x="4" y="4" width="16" height="16"/><path d="M4 9h16"/></svg><span>Cards</span></a>
      <span class="nav-rule" aria-hidden="true"></span>
      <span class="nav-item" aria-disabled="true" title="Not part of this preview"><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M3 12h4l3-7 4 14 3-7h4"/></svg><span>Observe</span></span>
      <span class="nav-item" aria-disabled="true" title="Not part of this preview"><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M5 12l5 5L20 7"/></svg><span>Verify</span></span>
      <span class="nav-item" aria-disabled="true" title="Not part of this preview"><svg viewBox="0 0 24 24" aria-hidden="true"><ellipse cx="12" cy="6" rx="8" ry="3"/><path d="M4 6v12c0 1.7 3.6 3 8 3s8-1.3 8-3V6"/></svg><span>Query</span></span>
    </nav>
    <div class="nav-bottom">
      <span class="nav-item" aria-disabled="true" title="Not part of this preview"><svg viewBox="0 0 24 24" aria-hidden="true"><circle cx="12" cy="12" r="3"/><path d="M12 2v3M12 19v3M2 12h3M19 12h3M5 5l2 2M17 17l2 2M5 19l2-2M17 7l2-2"/></svg><span>Settings</span></span>
      <div class="nav-foot">
        <span class="nav-user"><span class="avatar" aria-hidden="true">a</span><span class="nav-user-text"><span>alice</span><span class="muted">ui-live · admin</span></span></span>
      </div>
    </div>
  </aside>

  <div class="main">
    <header class="topbar">
      <nav aria-label="Breadcrumb" class="crumbs mono" data-testid="crumbs">
        <span>ui-live</span> / <span>Cards</span> / <span>Experiment</span> /
        {#if ui.view === 'overview'}<span aria-current="page">{EXP.ref.name}</span>
        {:else}<a href={href({ view: 'overview' })}>{EXP.ref.name}</a> / <span>{run.name}</span> / <span aria-current="page">{ui.view}</span>{/if}
      </nav>
      <button class="btn btn-sm" data-testid="theme" aria-label="Switch to {mode === 'dark' ? 'light' : 'dark'} theme" onclick={toggleMode}>
        <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" aria-hidden="true"><circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M2 12h2M20 12h2M5 5l1.4 1.4M17.6 17.6L19 19M5 19l1.4-1.4M17.6 6.4L19 5"/></svg>
        {mode === 'dark' ? 'Light' : 'Dark'}
      </button>
    </header>

    <main class="view" data-route={ui.view}>
      <header class="xhead">
        <div class="xtitle">
          <div class="xname">
            <h1>{EXP.ref.name}</h1>
            <span class="kt">Experiment</span>
            <span class="mono small" data-testid="exp-version">{EXP.ref.name}@{EXP.ref.version}</span>
            <Status status="active" />
          </div>
          <p class="desc">{EXP.description}</p>
        </div>
      </header>

      <dl class="facts" data-testid="facts">
        <div><dt>Exact version</dt><dd><span class="mono">{EXP.ref.version}</span><span class="why">declared {EXP.declared} · owner {EXP.owner}</span></dd></div>
        <div><dt>Runs</dt><dd><span data-testid="run-count">{runs.length}</span><span class="why">{counts}</span></dd></div>
        <div><dt>Current run</dt><dd>
          {#if live}<a href={href({ view: 'metrics', ...pickRun(live.id) })} data-testid="current-run">{live.name}</a><span class="why mono">step {live.steps} of {live.total}</span>
          {:else}<span class="muted">None running</span>{/if}
        </dd></div>
        <div><dt>Tracked Data</dt><dd><Ref card={DATA.training} /><Ref card={DATA.evaluation} /></dd></div>
        <div><dt>Tracked Model</dt><dd><span class="ident"><span class="kt">Model</span><span class="mono small">{MODEL}</span></span><span class="why">{models.length} versions logged by runs: {models.join(', ')}</span></dd></div>
      </dl>

      <!-- Two labelled groups: the layout itself says which tabs describe the Experiment and which one run. -->
      <nav class="scopes" aria-label="Experiment views">
        <div class="scope-group">
          <span class="h">Experiment · all runs</span>
          <div class="tabs"><a class="tab" href={href({ view: 'overview' })} data-tab="overview" aria-current={ui.view === 'overview' ? 'page' : undefined}>Overview</a></div>
        </div>
        <div class="scope-group run">
          <label class="h" for="run-pick">Selected run
            <select id="run-pick" class="vsel" data-testid="run-pick" value={ui.run} onchange={(e) => go(pickRun(e.currentTarget.value))}>
              {#each runs as r (r.id)}<option value={r.id}>{r.name} · {r.status}</option>{/each}
            </select>
          </label>
          <div class="tabs">
            {#each RUN_TABS as [view, text] (view)}<a class="tab" href={href({ view })} data-tab={view} aria-current={ui.view === view ? 'page' : undefined}>{text}</a>{/each}
          </div>
        </div>
      </nav>

      <p class="scope-line" data-testid="scope">
        {#if ui.view === 'overview'}
          <b>Experiment scope.</b> Every run recorded under <span class="mono small">{EXP.ref.name}@{EXP.ref.version}</span>. Choosing a run sets the selected run that the run tabs describe.
        {:else}
          <b>Run scope.</b> {run.name} <span class="mono small muted">{run.id}</span> <Status status={run.status} />
          <span class="mono small">step {run.steps}{run.status === 'running' ? ` of ${run.total}` : ''}</span>
          <span class="tag">recording <b>{run.recording}</b></span>
          {#if ui.cmp.length && !comparable}<span class="muted small">Comparison ({ui.cmp.length}) applies to Overview, Metrics and Parameters.</span>{/if}
        {/if}
        {#if ui.cmp.length && comparable}
          <span class="muted small">compared with</span>
          {#each ui.cmp as id (id)}
            <span class="chip">{runs.find((r) => r.id === id).name}<a href={href({ cmp: ui.cmp.filter((c) => c !== id) })} aria-label="Remove {runs.find((r) => r.id === id).name} from comparison">✕</a></span>
          {/each}
        {/if}
      </p>

      {#if ui.view === 'overview'}<Overview />
      {:else if ui.view === 'metrics'}<Metrics />
      {:else if ui.view === 'parameters'}<Parameters />
      {:else if ui.view === 'artifacts'}{#key ui.run}<Artifacts />{/key}
      {:else if ui.view === 'plots'}<Plots />
      {:else if ui.view === 'hardware'}<Hardware />
      {:else}<Lineage />{/if}
    </main>
  </div>
</div>
