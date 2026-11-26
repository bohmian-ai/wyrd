<!--
  Observe → Dashboards: the Observe breadcrumb and signal tabs above the
  dashboard library and each dashboard. It resets to the tenant shell, so the
  signal boards' telemetry reads never run here.
-->
<script lang="ts">
  import '$lib/console.css';
  import { page } from '$app/state';
  import type { LayoutProps } from './$types';

  let { data, children }: LayoutProps = $props();
  const base = $derived(`/t/${encodeURIComponent(data.tenant.key)}/observe`);
  const library = $derived(page.url.pathname === `${base}/dashboards`);
</script>

<header class="top">
  <p class="crumbs"><span>{data.tenant.name}</span> / <span>Observe</span> / {#if library}<strong>Dashboards</strong>{:else}<a href="{base}/dashboards">Dashboards</a>{/if}</p>
  <nav class="tabs" aria-label="Signal">
    <span aria-disabled="true" title="Overview is not available yet">Overview</span>
    <a href="{base}?signal=logs">Logs</a>
    <a href="{base}?signal=metrics">Metrics</a>
    <a href={base}>Traces</a>
    <a href="{base}/dashboards" aria-current="page">Dashboards</a>
    <span aria-disabled="true" title="GenAI is not available yet">GenAI</span>
  </nav>
</header>

<div class="ui-admin"><div class="board">{@render children()}</div></div>

<style>
  .top {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px 48px;
    min-height: 58px;
    box-sizing: border-box;
    padding: 0 24px;
    border-bottom: 1px solid var(--border);
  }
  .crumbs {
    margin: 0;
    color: var(--muted);
    font: 13px var(--font-mono);
  }
  .crumbs strong {
    color: var(--text);
    font-weight: var(--weight-strong);
  }
  .crumbs a {
    color: var(--declare);
  }
  .tabs {
    display: flex;
    align-self: stretch;
    max-width: 100%;
    overflow-x: auto;
  }
  .tabs a,
  .tabs span {
    display: flex;
    align-items: center;
    padding: 0 14px;
    color: var(--muted);
    font: 13px var(--font-mono);
    text-decoration: none;
    white-space: nowrap;
  }
  .tabs a[aria-current='page'] {
    box-shadow: inset 0 -2px 0 var(--declare);
    color: var(--text);
  }
  [aria-disabled='true'] {
    cursor: not-allowed;
    opacity: 0.5;
  }
  .board {
    padding: 20px 24px 40px;
  }
</style>
