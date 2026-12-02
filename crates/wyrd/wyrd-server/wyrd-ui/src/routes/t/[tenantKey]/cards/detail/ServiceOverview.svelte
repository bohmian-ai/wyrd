<!--
  The main column of one exact Service version's Overview, from the Card the
  page already read: its declared component graph and verification
  bindings, and one link to the executions Verify recorded under this
  Service's name over the Overview range. Nothing here reads results or
  telemetry, so nothing here is a health verdict.
-->
<script lang="ts">
  import { EmptyState, Panel } from 'wyrd-ai-ui';
  import type { AbsoluteRange } from 'wyrd-ai-ui/loaders';
  import type { CardTypes } from 'wyrd-ai';
  import { writeDetail } from '$lib/cards-host';
  import type { ServiceBinding, ServiceSelection } from '$lib/service-host';

  interface Props {
    base: string;
    spec: CardTypes.ServiceSpec;
    selection: ServiceSelection;
    bindings: readonly ServiceBinding[];
    /** The resolved Overview range the Verify link keeps. */
    range: AbsoluteRange;
  }

  let { base, spec, selection, bindings, range }: Props = $props();

  const service = $derived(selection.service);
  const components = $derived(selection.components);
  /** The graph's middle column: the Agents the entry point calls; every other component is a leaf. */
  const agents = $derived(components.filter((component) => component.ref.kind === 'Agent'));
  const leaves = $derived(components.filter((component) => component.ref.kind !== 'Agent'));
  /** Verify over every version recorded under this Service's name, within the range. */
  const verify = $derived(
    `${base}/verify?${new URLSearchParams({ from: range.from, to: range.to, where: JSON.stringify([{ column: 'service_name', value: service.ref.name }]) })}`
  );
</script>

<Panel title="Components" note="declared by this version · open one">
  <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling region must be reachable by keyboard -->
  <div class="scroll flush" role="region" aria-label="Component graph" tabindex="0">
    <div class="graph" class:direct={agents.length === 0}>
      <div class="node self">
        <span class="top"><span class="kind">Entry</span></span>
        <span>{spec.entry_point ?? `${service.ref.name} v${service.ref.version}`}</span>
        <small>{spec.entry_point ? 'entry_point' : 'no entry_point declared'}</small>
      </div>
      {#if agents.length}
        <span class="edge" aria-hidden="true">→</span>
        <div class="column">{#each agents as component (`${component.alias}:${component.ref.name}`)}{@render node(component)}{/each}</div>
      {/if}
      {#if leaves.length}
        <span class="edge" aria-hidden="true">→</span>
        <div class="column">{#each leaves as component (`${component.alias}:${component.ref.name}`)}{@render node(component)}{/each}</div>
      {/if}
    </div>
    {#if components.length === 0}<p class="sub">This version declares no components.</p>{/if}
  </div>
</Panel>

<Panel title="Verification" note="declared bindings">
  {#snippet tools()}<a href={verify}>View verification</a>{/snippet}
  {#if bindings.length}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling region must be reachable by keyboard -->
    <div class="scroll flush" role="region" aria-label="Verification bindings" tabindex="0">
      <table>
        <thead><tr><th>Verifier</th><th>Bound on</th><th>Runs on</th><th>On failure</th></tr></thead>
        <tbody>
          {#each bindings as binding, index (index)}
            <tr data-verifier={binding.verifier?.name ?? binding.authored} data-alias={binding.alias ?? ''}>
              <td>
                {#if binding.verifier}<a href="{base}/cards/detail{writeDetail(binding.verifier)}">{binding.verifier.name}</a>{:else}{binding.authored}{/if}
              </td>
              <td class="sub">{binding.alias === null ? 'Service' : `${binding.kind} component · ${binding.alias}`}</td>
              <td class="sub">{binding.runsOn}</td>
              <td class="sub">{binding.onFailure.length ? binding.onFailure.join(', ') : '—'}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {:else}
    <EmptyState state="empty" title="No verification declared" detail="Neither this Service nor its components declare verified_by." />
  {/if}
</Panel>

{#snippet node(component: ServiceSelection['components'][number])}
  <a class="node" href="{base}/cards/detail{writeDetail(component.ref)}" data-component={component.alias}>
    <span class="top"><span class="kind">{component.ref.kind}</span></span>
    <span>{component.ref.name} v{component.ref.version}</span>
    {#if component.alias}<small>{component.alias}</small>{/if}
  </a>
{/snippet}

<style>
  .scroll {
    overflow-x: auto;
  }
  table {
    min-width: 600px;
  }
  a {
    color: var(--declare);
  }
  .graph {
    display: grid;
    grid-template-columns: minmax(0, 180px) 40px minmax(0, 220px) 40px minmax(220px, 1fr);
    align-items: center;
    min-width: 600px;
    padding: 24px 16px;
  }
  .graph.direct {
    grid-template-columns: minmax(0, 180px) 40px minmax(220px, 1fr);
    min-width: 440px;
  }
  .top {
    display: flex;
    justify-content: space-between;
    gap: 6px;
  }
  .column {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .node {
    display: flex;
    flex-direction: column;
    gap: 3px;
    min-width: 0;
    border: 1px solid var(--border);
    border-radius: var(--r);
    padding: 9px 12px;
    background: var(--surface);
    color: var(--text);
    font: 12px var(--font-mono);
    text-decoration: none;
  }
  a.node:hover {
    border-color: var(--declare);
  }
  .node.self {
    border: 2px solid var(--declare);
    background: var(--declare-soft);
  }
  .node small {
    color: var(--muted);
    font-size: 10.5px;
  }
  .sub {
    margin: 0;
    color: var(--muted);
    font-size: 11px;
  }
  .kind {
    border: 1px solid var(--selected-border);
    border-radius: var(--r);
    padding: 0 6px;
    background: var(--declare-soft);
    color: var(--declare);
    font: 10px var(--font-mono);
    letter-spacing: 0.04em;
    text-transform: uppercase;
  }
  .edge {
    color: var(--muted);
    text-align: center;
  }
</style>
