<!--
  Settings → LLM Gateway: one page, four tabs in the URL (`?tab=`). Keys are not managed here: a deployment
  names its credential, and Secrets creates, replaces, revokes and renews it.
-->
<script>
  import GatewayOverview from './GatewayOverview.svelte';
  import GatewayDeployments from './GatewayDeployments.svelte';
  import GatewayControls from './GatewayControls.svelte';
  import GatewayPricing from './GatewayPricing.svelte';
  import { loc, href } from './state.svelte.js';

  const TABS = [['overview', 'Overview', GatewayOverview], ['deployments', 'Deployments', GatewayDeployments], ['controls', 'Controls', GatewayControls], ['pricing', 'Pricing', GatewayPricing]];
  const tab = $derived(TABS.find(([key]) => key === loc.params.tab) ?? TABS[0]);
  const Tab = $derived(tab[2]);
</script>

<header class="pagehead">
  <div><h1>LLM Gateway</h1><p>Model calls ui-live routes through Wyrd: traffic, cost, controls and prices.</p></div>
  <div class="actions"><a class="app-control" href={href('settings/secrets')}>Provider keys in Secrets</a></div>
</header>
<nav class="tabs" aria-label="LLM Gateway">
  {#each TABS as [key, label] (key)}
    <a href={href('settings/gateway', key === 'overview' ? {} : { tab: key })} aria-current={tab[0] === key ? 'page' : undefined}>{label}</a>
  {/each}
</nav>
<Tab />
