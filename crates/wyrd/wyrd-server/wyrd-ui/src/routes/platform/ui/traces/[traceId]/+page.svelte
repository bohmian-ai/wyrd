<!--
  Platform console → one trace: the server spans Wyrd retained for it, as the shared waterfall. Platform spans
  carry operation, subsystem, replica and outcome only, never workspace records or payloads, and a trace never
  opens in a workspace's Observe.
-->
<script lang="ts">
  import { TraceWaterfall } from 'wyrd-ai-ui';
  import ConsoleProblem from '$lib/ConsoleProblem.svelte';
  import { spanRows } from '$lib/performance';
  import type { PageProps } from './$types';
  let { data }: PageProps = $props();
</script>

<header class="pagehead"><div><h1>Trace {data.traceId}</h1><p>Platform trace view</p></div></header>
<div class="note" role="note">
  <span class="g" aria-hidden="true">●</span>
  <div class="grow">This view shows this trace's platform spans only; workspace records and payloads are not included.</div>
</div>
{#if !data.trace.ok}
  <ConsoleProblem issue={data.trace.problem} />
{:else}
  {@const trace = data.trace.data}
  {#if trace.coverage.missing_parents > 0}
    <div class="note warn" data-testid="trace-coverage">
      <span class="g" aria-hidden="true">!</span>
      <div class="grow">{trace.coverage.missing_parents} {trace.coverage.missing_parents === 1 ? 'span has a parent' : 'spans have parents'} this view does not hold: a client span, or one not retained. Those spans start their own branch.</div>
    </div>
  {/if}
  <TraceWaterfall input={{ traceId: trace.trace_id }} result={{ state: 'populated', data: spanRows(trace) }} />
  {#if trace.next_cursor || data.paged}
    <nav class="pager" aria-label="Trace pages">
      {#if data.paged}<a class="app-control" href="?">First spans</a>{/if}
      {#if trace.next_cursor}<a class="app-control" href="?cursor={encodeURIComponent(trace.next_cursor)}" data-testid="trace-next">Later spans</a>{/if}
    </nav>
  {/if}
{/if}
<p><a class="app-control" href="/platform/ui/performance">Back to Performance</a></p>

<style>
  .pager {
    display: flex;
    gap: 8px;
    margin: 12px 0;
  }
</style>
