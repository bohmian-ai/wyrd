<script>
  // One shell around the canvas boards and the administration pages, routed by hash so Back and reload keep the
  // page. Tenant pages (`#/home` … `#/settings/*`) sit in the tenant shell signed in as alice in ui-live; the platform
  // console (`#/platform/*`) has its own destinations and operator identity and never shows a workspace.
  import logo from '../../../../../../crates/wyrd/wyrd-server/wyrd-ui/brand/logo.svg';
  import './admin/admin.css';
  import { ENV, env, loc, setEnv } from './admin/state.svelte.js';
  import { ICONS } from './admin/Icon.svelte';
  import Shell from './admin/Shell.svelte';
  import Home from './pages/Home.svelte';
  import Data from './pages/Data.svelte';
  import Model from './pages/Model.svelte';
  import Query from './pages/Query.svelte';
  import Service from './pages/Service.svelte';
  import ServiceCharts from './pages/ServiceCharts.svelte';
  import SettingsLayout from './admin/SettingsLayout.svelte';
  import Usage from './admin/Usage.svelte';
  import Billing from './admin/Billing.svelte';
  import Gateway from './admin/Gateway.svelte';
  import Secrets from './admin/Secrets.svelte';
  import Performance from './admin/Performance.svelte';
  import Reference from './admin/Reference.svelte';
  import Overview from './observe/Overview.svelte';
  import { reference } from './observe/observe-data.js';

  const ROUTES = {
    home: Home, data: Data, model: Model, query: Query,
    service: Service, 'service/charts': ServiceCharts,
  };
  const SETTINGS = { usage: Usage, billing: Billing, gateway: Gateway, secrets: Secrets };
  /** PR 244 pages this preview links to without reproducing them. */
  const SETTINGS_REFERENCE = { people: 'People', 'service-accounts': 'Service accounts', roles: 'Roles', 'sign-in': 'Sign-in', integrations: 'Integrations' };
  /** PR 244's platform console destinations, plus Performance. */
  const PLATFORM = [
    ['overview', 'Overview', ICONS.overview], ['workspaces', 'Workspaces', ICONS.workspaces], ['providers', 'Sign-in providers', ICONS.providers],
    ['mail', 'Mail', ICONS.mail], ['admins', 'Admins', ICONS.admins], ['secrets', 'Stored secrets', ICONS.secrets], ['performance', 'Performance', ICONS.performance],
  ].map(([key, label, icon]) => ({ label, icon, href: `#/platform/${key}` }));
  /** The tenant destinations of the canvas shell, in the shared Shell's groups. */
  const TENANT = [
    [{ label: 'Home', href: '#/home', icon: ICONS.home }, { label: 'Cards', href: '#/service', icon: ICONS.cards }, { label: 'Repositories', href: '#/elsewhere/Repos', icon: ICONS.repos }],
    [{ label: 'Observe', href: '#/observe', icon: ICONS.observe }, { label: 'Verify', href: '#/elsewhere/Verify', icon: ICONS.verify }, { label: 'Query', href: '#/query', icon: ICONS.query }],
    [{ label: 'Changes', href: '#/elsewhere/Changes', icon: ICONS.changes }],
  ];
  const PREVIEW = [['home', 'Home'], ['service', 'Service'], ['service/charts', 'Service charts'], ['data', 'Data'],
    ['model', 'Model'], ['query', 'Query']];
  const ADMIN_PREVIEW = [['observe', 'Observe'], ['settings/usage', 'Usage'], ['settings/billing', 'Billing', () => setEnv('deploy', 'saas')], ['settings/gateway', 'Gateway'],
    ['settings/secrets', 'Secrets'], ['platform/performance', 'Performance']];
  const ENV_LABELS = {
    deploy: ['Deployment', { 'self-hosted': 'Self-hosted', saas: 'SaaS' }],
    billing: ['Reader', { authorized: 'Billing owner', 'admin-only': 'Workspace admin only' }],
    plan: ['Plan policy', { overage: 'Overage', 'hard-cap': 'Hard cap' }],
    catalog: ['Price catalog', { current: 'Current', stale: 'Stale' }],
    telemetry: ['Telemetry', { live: 'Live', stale: 'Stale', unconfigured: 'Unconfigured', denied: 'Denied' }],
    observe: ['Observe data', { populated: 'Populated', empty: 'Empty', partial: 'Partial or stale', error: 'Error', denied: 'Unauthorized' }],
  };

  const route = $derived(loc.route);
  const view = $derived(loc.params.view ?? 'table');
  const q = $derived(loc.params.q);
  const settingsKey = $derived(route === 'settings' ? 'people' : route.startsWith('settings/') ? route.slice('settings/'.length) : null);
  const platformKey = $derived(route === 'platform' ? 'overview' : route.startsWith('platform/') ? route.slice('platform/'.length) : null);
  /** Tenant Observe: the Overview, and the signal and Service Card pages it links to as references. */
  const observeRoute = $derived(route === 'observe' || route.startsWith('observe/') || route === 'cards/service');
  const Page = $derived(ROUTES[route]);
  const section = $derived(route.startsWith('query') ? 'query' : route === 'home' ? 'home' : 'cards');
  const previewEnv = $derived(settingsKey ? ['deploy', ...(env.deploy === 'saas' ? ['billing', 'plan'] : []), ...(settingsKey === 'gateway' ? ['catalog'] : [])] : platformKey ? ['telemetry'] : route === 'observe' ? ['observe'] : []);
  $effect(() => { document.documentElement.dataset.mode = env.mode; });
  $effect(() => { route; window.scrollTo(0, 0); });
</script>

<div class="preview" aria-label="Design preview controls">
  <span>Design preview · sample data · not product controls</span>
  <nav aria-label="Preview pages">
    {#each PREVIEW as [r, label] (r)}<a href="#/{r}" aria-current={route === r ? 'page' : undefined}>{label}</a>{/each}
    <span class="sep" aria-hidden="true">|</span>
    {#each ADMIN_PREVIEW as [r, label, before] (r)}<a href="#/{r}" onclick={before} aria-current={route === r ? 'page' : undefined}>{label}</a>{/each}
  </nav>
  <span class="envs">
    {#each previewEnv as key (key)}
      <label>{ENV_LABELS[key][0]}
        <select value={env[key]} onchange={(e) => setEnv(key, e.currentTarget.value)} data-env={key}>
          {#each ENV[key] as v (v)}<option value={v}>{ENV_LABELS[key][1][v]}</option>{/each}
        </select>
      </label>
    {/each}
    <button type="button" onclick={() => setEnv('mode', env.mode === 'dark' ? 'light' : 'dark')}>{env.mode === 'dark' ? 'Light' : 'Dark'}</button>
  </span>
</div>

{#if platformKey !== null}
  <!-- PR 244's platform console: the shared Shell with the console's destinations and the operator's name block. -->
  <Shell home="#/platform/overview" plane="platform" groups={[PLATFORM]} me={{ name: 'Morgan Lee', detail: 'Platform admin', href: '#/platform/overview' }} scope="platform">
    <div class="ui-admin" data-scope="platform">
      <div class="work">
        {#if platformKey === 'performance'}
          <Performance />
        {:else if platformKey === 'traces'}
          <Reference title="Trace {loc.params.id ?? ''}" where="Platform trace view" note="Not part of this preview. The platform trace view shows this trace's platform spans only; workspace records and payloads are not included." back={['#/platform/performance', 'Back to Performance']} />
        {:else}
          <Reference title={PLATFORM.find((d) => d.href === `#/platform/${platformKey}`)?.label ?? 'Platform console'} where="Platform console" back={['#/platform/performance', 'Open Performance']} />
        {/if}
      </div>
    </div>
  </Shell>
{:else if observeRoute}
  <!-- Tenant Observe sits in the same shared Shell as Settings, with Observe current in the rail. -->
  <Shell home="#/home" groups={TENANT} settings="#/settings" find me={{ name: 'alice', detail: 'ui-live', href: '#/account' }} scope="tenant">
    <div class="ui-admin" data-scope="observe">
      <div class="work">
        {#if route === 'observe'}
          <Overview />
        {:else}
          {@const r = reference(route, loc.params)}
          <Reference title={r.title} where={r.where} note={r.note} back={r.back} />
        {/if}
      </div>
    </div>
  </Shell>
{:else if settingsKey !== null || route === 'account'}
  <!-- PR 244's tenant shell around Settings; Your account opens from the name block, not the section list. -->
  <Shell home="#/home" groups={TENANT} settings="#/settings" find me={{ name: 'alice', detail: 'ui-live', href: '#/account' }} scope="tenant">
    {#if route === 'account'}
      <div class="ui-admin"><div class="work"><Reference title="Your account" where="alice · ui-live" back={['#/settings/usage', 'Open Settings']} /></div></div>
    {:else}
      <SettingsLayout current={settingsKey}>
        {#if SETTINGS[settingsKey]}
          {@const Settings = SETTINGS[settingsKey]}
          <Settings />
        {:else}
          <Reference title={SETTINGS_REFERENCE[settingsKey] ?? 'Settings'} where="Settings" back={['#/settings/gateway', 'Open LLM Gateway']} />
        {/if}
      </SettingsLayout>
    {/if}
  </Shell>
{:else}
  <!-- The canvas pages keep the canvas shell. -->
  <div class="shell">
    <aside aria-label="Primary">
      <a class="brand" href="#/home"><img src={logo} alt="" width="22" height="22" /><span>Wyrd</span></a>
      <button class="find" type="button" disabled>⌕ Find or ask… <kbd>⌘K</kbd></button>
      <a class="nav" href="#/home" aria-current={section === 'home' ? 'page' : undefined}><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M3 11l9-7 9 7v9h-6v-6H9v6H3z" /></svg>Home</a>
      <a class="nav" href="#/service" aria-current={section === 'cards' ? 'page' : undefined}><svg viewBox="0 0 24 24" aria-hidden="true"><rect x="4" y="4" width="16" height="16" /><path d="M4 9h16" /></svg>Cards</a>
      <a class="nav" href="#/elsewhere/Repos"><svg viewBox="0 0 24 24" aria-hidden="true"><circle cx="6" cy="6" r="2" /><circle cx="6" cy="18" r="2" /><path d="M6 8v8M18 8v8M8 6h6a4 4 0 0 1 4 4" /></svg>Repositories</a>
      <hr />
      <a class="nav" href="#/observe"><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M3 12h4l3-7 4 14 3-7h4" /></svg>Observe</a>
      <a class="nav" href="#/elsewhere/Verify"><svg viewBox="0 0 24 24" aria-hidden="true"><path d="M5 12l5 5L20 7" /></svg>Verify</a>
      <a class="nav" href="#/query" aria-current={section === 'query' ? 'page' : undefined}><svg viewBox="0 0 24 24" aria-hidden="true"><ellipse cx="12" cy="6" rx="8" ry="3" /><path d="M4 6v12c0 1.7 3.6 3 8 3s8-1.3 8-3V6" /></svg>Query</a>
      <hr />
      <a class="nav" href="#/elsewhere/Changes"><svg viewBox="0 0 24 24" aria-hidden="true"><circle cx="6" cy="6" r="2" /><circle cx="6" cy="18" r="2" /><circle cx="18" cy="12" r="2" /><path d="M6 8v8M8 6h3a5 5 0 0 1 5 5" /></svg>Changes<span class="count">2</span></a>
      <div class="foot">
        <a class="nav" href="#/settings"><svg viewBox="0 0 24 24" aria-hidden="true"><circle cx="12" cy="12" r="3" /><path d="M12 2v3M12 19v3M2 12h3M19 12h3M4.9 4.9L7 7M17 17l2.1 2.1M4.9 19.1L7 17M17 7l2.1-2.1" /></svg>Settings</a>
        <div class="who" data-testid="identity"><span class="avatar">a</span><span><span>alice</span><span class="tenant">ui-live ▾</span></span></div>
      </div>
    </aside>
    <main class="view">
      {#if Page}
        {#key `${route}|${q}`}<Page {view} example={q} />{/key}
      {:else}
        <div class="elsewhere">
          <h1>Not part of this preview</h1>
          <p>{route.replace('elsewhere/', '')} has its own approved design (the canvas or the verification-workflow-ui mock). This preview covers Home, Service, Data, Model and Query, and the Settings and platform pages listed above.</p>
          <a class="btn" href="#/home">Back to Home</a>
        </div>
      {/if}
    </main>
  </div>
{/if}

<style>
  .preview { display: flex; flex-wrap: wrap; align-items: center; justify-content: space-between; gap: 6px 16px; padding: 6px 16px; background: var(--surface-2); border-bottom: 1px dashed var(--border); color: var(--muted); font: 11px var(--font-mono); }
  .preview nav, .envs { display: flex; flex-wrap: wrap; gap: 4px 12px; align-items: center; }
  .preview a { color: var(--text); }
  .preview a[aria-current] { color: var(--declare); }
  .sep { color: var(--border); }
  .envs label { display: inline-flex; gap: 6px; align-items: center; }
  .preview button, .preview select { border: 1px solid var(--border); border-radius: var(--r); background: var(--surface); color: var(--text); font: inherit; padding: 2px 8px; cursor: pointer; }
  .shell { display: flex; min-height: 100vh; }
  aside { flex: 0 0 212px; box-sizing: border-box; display: flex; flex-direction: column; gap: 2px; padding: 14px 10px; background: var(--nav-surface); border-right: 1px solid var(--border); }
  .brand { display: flex; align-items: center; gap: 8px; padding: 0 6px 12px; color: var(--text); font: 600 15px var(--font-sans); }
  .find { display: flex; align-items: center; gap: 8px; height: 32px; margin-bottom: 10px; padding: 0 10px; background: var(--surface); border: 1px solid var(--border); border-radius: var(--r); color: var(--muted); font: 12px var(--font-mono); }
  .find kbd { margin-left: auto; font: inherit; }
  .nav { display: flex; align-items: center; gap: 10px; height: 34px; padding: 0 10px; border-radius: var(--r); color: var(--muted); font: 13px var(--font-sans); }
  .nav:hover { color: var(--text); background: var(--surface-hover); }
  .nav[aria-current] { color: var(--text); background: var(--declare-soft); box-shadow: inset 2px 0 0 var(--declare); }
  .nav svg { width: 16px; height: 16px; flex: none; fill: none; stroke: currentColor; stroke-width: 1.8; }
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

  /* Narrow screens: the sidebar becomes one scrolling row above the page, identity included. */
  @media (max-width: 900px) {
    .shell { flex-direction: column; min-height: 0; }
    aside { flex: none; flex-direction: row; align-items: center; overflow-x: auto; padding: 8px 10px; gap: 4px; border-right: 0; border-bottom: 1px solid var(--border); }
    .brand { padding: 0 8px 0 4px; flex: none; }
    .find, hr { display: none; }
    .nav { flex: none; white-space: nowrap; }
    .count { margin-left: 4px; }
    .foot { margin-top: 0; position: static; flex-direction: row; align-items: center; flex: none; }
    .who { margin: 0 0 0 6px; padding: 0 0 0 10px; border-top: 0; border-left: 1px solid var(--border-soft); white-space: nowrap; }
  }
</style>
