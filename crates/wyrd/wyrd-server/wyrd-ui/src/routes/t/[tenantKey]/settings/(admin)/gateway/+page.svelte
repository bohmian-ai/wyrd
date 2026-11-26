<!--
  Settings → LLM Gateway: one page, four tabs in the URL (`?tab=`). Keys are not managed here: a deployment
  names its credential, and Secrets creates, replaces, revokes and renews it.
-->
<script lang="ts">
  import { page } from '$app/state';
  import Overview from './Overview.svelte';
  import Deployments from './Deployments.svelte';
  import Controls from './Controls.svelte';
  import Pricing from './Pricing.svelte';
  import type { PageProps } from './$types';

  let { data, form }: PageProps = $props();
  const tenant = $derived(`/t/${encodeURIComponent(data.tenant.key)}`);
  const TABS = [
    ['overview', 'Overview'],
    ['deployments', 'Deployments'],
    ['controls', 'Controls'],
    ['pricing', 'Pricing']
  ] as const;
  /** This page's URL with `change` applied; a null value removes that parameter. */
  function here(change: Record<string, string | null>) {
    const query = new URLSearchParams(page.url.searchParams);
    for (const [key, value] of Object.entries(change)) {
      if (value === null) query.delete(key);
      else query.set(key, value);
    }
    const search = query.toString();
    return search ? `?${search}` : page.url.pathname;
  }
  /** Another Settings section or Gateway tab, with `params`; a path starting with `/` is from the tenant root. */
  function to(path: string, params: Record<string, string> = {}) {
    const search = new URLSearchParams(params).toString();
    return `${tenant}${path.startsWith('/') ? path : `/settings/${path}`}${search ? `?${search}` : ''}`;
  }
</script>

<svelte:head><title>LLM Gateway · {data.tenant.name} · Wyrd</title></svelte:head>
<header class="pagehead">
  <div><h1>LLM Gateway</h1><p>Model calls {data.tenant.name} routes through Wyrd: traffic, cost, controls and prices.</p></div>
  <div class="actions"><a class="app-control" href={to('secrets')}>Provider keys in Secrets</a></div>
</header>
<nav class="tabs" aria-label="LLM Gateway">
  {#each TABS as [key, label] (key)}
    <a href={to('gateway', key === 'overview' ? {} : { tab: key })} aria-current={data.tab === key ? 'page' : undefined}>{label}</a>
  {/each}
</nav>
{#if data.tab === 'overview'}
  <Overview {data} {here} {to} />
{:else if data.tab === 'deployments'}
  <Deployments {data} {here} {to} />
{:else if data.tab === 'controls'}
  <Controls {data} {form} {to} />
{:else}
  <Pricing {data} {form} {here} {to} />
{/if}
