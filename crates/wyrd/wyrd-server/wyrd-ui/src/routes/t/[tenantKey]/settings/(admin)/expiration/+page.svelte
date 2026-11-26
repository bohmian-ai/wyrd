<!--
  Settings → Data expiration: each table this workspace may expire, with its
  policy and the horizon Forge enforces, set or cleared inline. Expiration
  removes whole partitions in the background; changing a policy deletes
  nothing at once.
-->
<script lang="ts">
  import { fmtInstant } from 'wyrd-ai-ui';
  import { guidance } from '$lib/Entry.svelte';
  import Pill from '$lib/Pill.svelte';
  import Refusal from '../Refusal.svelte';
  import type { Horizon, TableExpiration } from './+page.server';
  import type { PageProps } from './$types';

  let { data, form }: PageProps = $props();
  const span = (horizon: Horizon) => `${horizon.amount} ${horizon.amount === 1 ? horizon.unit.slice(0, -1) : horizon.unit}`;
  const rowId = (table: TableExpiration) => `${table.namespace}.${table.name}`;
  const bounds = (table: TableExpiration) =>
    [table.minimum && `at least ${span(table.minimum)}`, table.default && `default ${span(table.default)}`].filter(Boolean).join(' · ');
</script>

<svelte:head><title>Data expiration · {data.tenant.name} · Wyrd</title></svelte:head>
<header class="pagehead">
  <div>
    <h1>Data expiration</h1>
    <p>How long {data.tenant.name} keeps each table's data. Whole partitions older than the horizon leave in background maintenance; a table without a horizon keeps everything.</p>
  </div>
</header>

{#if form?.problem}
  <div class="app-problem" role="alert" data-state={form.problem.status === 403 ? 'unauthorized' : 'error'}>
    <strong>{form.problem.status === 403 ? '⊘' : '✕'} {form.problem.title}</strong>
    <p>{guidance(form.problem)} Nothing was changed.</p>
    <code>{form.problem.code}</code>
  </div>
{:else if form?.done}
  <div class="note ok" role="status"><span class="g" aria-hidden="true">✓</span><div class="grow">{form.done}</div></div>
{/if}

{#if data.problem}
  <Refusal problem={data.problem} action="Manage data expiration" />
{:else}
  <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling table must be reachable by keyboard -->
  <div class="tablewrap" role="region" aria-label="Data expiration" tabindex="0">
    <table>
      <thead><tr><th>Table</th><th>Policy</th><th>In force</th><th>Updated</th><th class="right">Set horizon</th></tr></thead>
      <tbody>
        {#each data.tables as table (rowId(table))}
          <tr>
            <td class="nowrap"><b class="mono">{rowId(table)}</b>{#if bounds(table)}<br /><span class="muted small">{bounds(table)}</span>{/if}</td>
            <td class="nowrap">{table.policy ? span(table.policy.horizon) : '—'}</td>
            <td>
              {#if table.effective}<Pill tone="info" label={span(table.effective)} />{:else}<Pill tone="off" label="Kept" />{/if}
            </td>
            <td><span class="muted">{table.policy ? fmtInstant(Date.parse(table.policy.updated_at)) : '—'}</span></td>
            <td class="right nowrap">
              {#if table.owner === 'deployment'}
                <span class="muted">Set by the deployment</span>
              {:else}
                <form class="inline" method="POST" action="?/set">
                  <input type="hidden" name="namespace" value={table.namespace} />
                  <input type="hidden" name="name" value={table.name} />
                  <input class="app-input amount" type="number" name="amount" min="1" required aria-label="Horizon for {rowId(table)}" value={table.policy?.horizon.amount ?? ''} />
                  <select class="app-input" name="unit" aria-label="Unit for {rowId(table)}" value={table.policy?.horizon.unit ?? 'days'}>
                    <option value="days">days</option>
                    <option value="months">months</option>
                  </select>
                  <button class="app-control" type="submit">Set</button>
                </form>
                {#if table.policy}
                  <form class="inline" method="POST" action="?/clear">
                    <input type="hidden" name="namespace" value={table.namespace} />
                    <input type="hidden" name="name" value={table.name} />
                    <button class="app-control" type="submit" aria-label="Clear the policy for {rowId(table)}">Clear</button>
                  </form>
                {/if}
              {/if}
            </td>
          </tr>
        {:else}
          <tr><td colspan="5" class="muted">No table in this workspace can expire yet. Datasets you register appear here.</td></tr>
        {/each}
      </tbody>
    </table>
  </div>
{/if}

<style>
  .nowrap {
    white-space: nowrap;
  }
  .small {
    font-size: 12px;
  }
  .inline {
    display: inline-flex;
    gap: 6px;
    align-items: center;
  }
  .amount {
    width: 72px;
  }
</style>
