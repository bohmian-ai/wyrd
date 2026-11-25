<script>
  // One shell around the canvas boards, routed by hash so Back and reload keep the page.
  import logo from '../../../../../../crates/wyrd/wyrd-server/wyrd-ui/brand/logo.svg';
  import Home from './pages/Home.svelte';
  import Data from './pages/Data.svelte';
  import Model from './pages/Model.svelte';
  import Query from './pages/Query.svelte';
  import Service from './pages/Service.svelte';
  import ServiceCharts from './pages/ServiceCharts.svelte';

  const ROUTES = {
    home: Home, data: Data, model: Model, query: Query,
    service: Service, 'service/charts': ServiceCharts,
  };
  const PREVIEW = [['home', 'Home'], ['service', 'Service'], ['service/charts', 'Service charts'], ['data', 'Data'],
    ['model', 'Model'], ['query', 'Query']];
  const read = () => location.hash.replace(/^#\/?/, '').split('?')[0] || 'home';
  const readView = () => new URLSearchParams(location.hash.split('?')[1] ?? '').get('view') ?? 'table';
  let route = $state(read());
  let view = $state(readView());
  const readQ = () => new URLSearchParams(location.hash.split('?')[1] ?? '').get('q') ?? undefined;
  let q = $state(readQ());
  let mode = $state(new URLSearchParams(location.search).get('mode') === 'light' ? 'light' : 'dark');
  $effect(() => { document.documentElement.dataset.mode = mode; });
  const Page = $derived(ROUTES[route]);
  const section = $derived(route.startsWith('query') ? 'query' : route === 'home' ? 'home' : 'cards');
  $effect(() => { window.scrollTo(0, 0); route; });
</script>

<svelte:window onhashchange={() => { route = read(); view = readView(); q = readQ(); }} />

<div class="preview" aria-label="Design preview controls">
  <span>Design preview · ported from the approved canvas · sample data · not product controls</span>
  <nav>
    {#each PREVIEW as [r, label] (r)}<a href="#/{r}" aria-current={route === r ? 'page' : undefined}>{label}</a>{/each}
    <button type="button" onclick={() => (mode = mode === 'dark' ? 'light' : 'dark')}>{mode === 'dark' ? 'Light' : 'Dark'}</button>
  </nav>
</div>
<div class="shell">
  <aside aria-label="Primary">
    <a class="brand" href="#/home"><img src={logo} alt="" width="22" height="22" /><span>Wyrd</span></a>
    <button class="find" type="button" disabled>⌕ Find or ask… <kbd>⌘K</kbd></button>
    <a class="nav" href="#/home" aria-current={section === 'home' ? 'page' : undefined}><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M3 11l9-7 9 7v9h-6v-6H9v6H3z" /></svg>Home</a>
    <a class="nav" href="#/service" aria-current={section === 'cards' ? 'page' : undefined}><svg viewBox="0 0 24 24" aria-hidden="true"><rect x="4" y="4" width="16" height="16" /><path d="M4 9h16" /></svg>Cards</a>
    <a class="nav" href="#/elsewhere/Repos"><svg viewBox="0 0 24 24" aria-hidden="true"><circle cx="6" cy="6" r="2" /><circle cx="6" cy="18" r="2" /><path d="M6 8v8M18 8v8M8 6h6a4 4 0 0 1 4 4" /></svg>Repositories</a>
    <hr />
    <a class="nav" href="#/elsewhere/Main"><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M3 12h4l3-7 4 14 3-7h4" /></svg>Observe</a>
    <a class="nav" href="#/elsewhere/Verify"><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M5 12l5 5L20 7" /></svg>Verify</a>
    <a class="nav" href="#/query" aria-current={section === 'query' ? 'page' : undefined}><svg viewBox="0 0 24 24" aria-hidden="true"><ellipse cx="12" cy="6" rx="8" ry="3" /><path d="M4 6v12c0 1.7 3.6 3 8 3s8-1.3 8-3V6" /></svg>Query</a>
    <hr />
    <a class="nav" href="#/elsewhere/Changes"><svg viewBox="0 0 24 24" aria-hidden="true"><circle cx="6" cy="6" r="2" /><circle cx="6" cy="18" r="2" /><circle cx="18" cy="12" r="2" /><path d="M6 8v8M8 6h3a5 5 0 0 1 5 5" /></svg>Changes<span class="count">2</span></a>
    <div class="foot">
      <a class="nav" href="#/elsewhere/Settings"><svg viewBox="0 0 24 24" aria-hidden="true"><circle cx="12" cy="12" r="3" /><path d="M12 2v3M12 19v3M2 12h3M19 12h3M4.9 4.9L7 7M17 17l2.1 2.1M4.9 19.1L7 17M17 7l2.1-2.1" /></svg>Settings</a>
      <div class="who"><span class="avatar">a</span><span><span>alice</span><span class="tenant">ui-live ▾</span></span></div>
    </div>
  </aside>
  <main class="view">
    {#if Page}
      {#key `${route}|${q}`}<Page {view} example={q} />{/key}
    {:else}
      <div class="elsewhere">
        <h1>Not part of this preview</h1>
        <p>{route.replace('elsewhere/', '')} has its own approved design (the canvas or the verification-workflow-ui mock). This preview covers Home, Service, Data, Model and Query.</p>
        <a class="btn" href="#/home">Back to Home</a>
      </div>
    {/if}
  </main>
</div>

<style>
  .preview { display: flex; align-items: center; justify-content: space-between; gap: 16px; padding: 6px 16px; background: var(--surface-2); border-bottom: 1px dashed var(--border); color: var(--muted); font: 11px var(--font-mono); }
  .preview nav { display: flex; gap: 12px; align-items: center; }
  .preview a { color: var(--text); }
  .preview a[aria-current] { color: var(--declare); }
  .preview button { border: 1px solid var(--border); border-radius: var(--r); background: var(--surface); color: var(--text); font: inherit; padding: 2px 8px; cursor: pointer; }
  .shell { display: flex; min-height: 100vh; }
  aside { flex: 0 0 212px; box-sizing: border-box; display: flex; flex-direction: column; gap: 2px; padding: 14px 10px; background: var(--nav-surface); border-right: 1px solid var(--border); }
  .brand { display: flex; align-items: center; gap: 8px; padding: 0 6px 12px; color: var(--text); font: 600 15px var(--font-sans); }
  .find { display: flex; align-items: center; gap: 8px; height: 32px; margin-bottom: 10px; padding: 0 10px; background: var(--surface); border: 1px solid var(--border); border-radius: var(--r); color: var(--muted); font: 12px var(--font-mono); }
  .find kbd { margin-left: auto; font: inherit; }
  .nav { display: flex; align-items: center; gap: 10px; height: 34px; padding: 0 10px; border-radius: var(--r); color: var(--muted); font: 13px var(--font-sans); }
  .nav:hover { color: var(--text); background: var(--surface-hover); }
  .nav[aria-current] { color: var(--text); background: var(--declare-soft); box-shadow: inset 2px 0 0 var(--declare); }
  .nav svg { width: 16px; height: 16px; fill: none; stroke: currentColor; stroke-width: 1.8; }
  .count { margin-left: auto; padding: 0 6px; border: 1px solid var(--selected-border); color: var(--declare); font: 11px var(--font-mono); }
  hr { width: calc(100% - 8px); height: 1px; margin: 8px 4px; border: 0; background: var(--border-soft); }
  .foot { margin-top: auto; position: sticky; bottom: 0; background: var(--nav-surface); display: flex; flex-direction: column; gap: 2px; }
  .who { display: flex; align-items: center; gap: 8px; margin-top: 8px; padding: 10px 10px 0; border-top: 1px solid var(--border-soft); font: 12px var(--font-mono); }
  .who > span:last-child { display: flex; flex-direction: column; }
  .avatar { width: 22px; height: 22px; border-radius: 50%; display: inline-flex; align-items: center; justify-content: center; background: var(--declare-soft); color: var(--declare); }
  .tenant { color: var(--muted); font-size: 11px; }
  .view { flex: 1; min-width: 0; }
  .elsewhere { padding: 48px 32px; max-width: 640px; }
  .elsewhere h1 { margin: 0 0 8px; font: 600 22px var(--font-sans); }
  .elsewhere p { color: var(--muted); font: 14px/1.5 var(--font-sans); }
</style>
