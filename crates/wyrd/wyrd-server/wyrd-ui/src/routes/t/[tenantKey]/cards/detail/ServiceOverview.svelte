<!--
  The main column of one exact Service version's Overview. Every section binds
  the one `selection` the page read: the Service UID and the exact UIDs of its
  declared components.
-->
<script lang="ts">
  import { Panel } from 'wyrd-ai-ui';
  import { writeDetail } from '$lib/cards-host';
  import type { ServiceSelection } from '$lib/service-host';

  interface Props {
    base: string;
    selection: ServiceSelection;
  }

  let { base, selection }: Props = $props();
</script>

<Panel title="Components" note="declared on this version · open one">
  <div class="scroll" role="region" aria-label="Components" tabindex="0">
    <div class="graph">
      <div class="node self">
        <span class="kind">Service</span>
        <span>{selection.service.ref.name} v{selection.service.ref.version}</span>
      </div>
      <span class="edge" aria-hidden="true">→</span>
      <div class="leaves">
        {#each selection.components as component (`${component.alias}:${component.ref.kind}:${component.ref.name}`)}
          <a class="node" href="{base}/cards/detail{writeDetail(component.ref)}">
            <span class="kind">{component.ref.kind}</span>
            <span>{component.ref.name} v{component.ref.version}</span>
            {#if component.alias}<small>{component.alias}</small>{/if}
          </a>
        {:else}
          <p class="sub">This version declares no components.</p>
        {/each}
      </div>
    </div>
  </div>
</Panel>

<style>
  .scroll {
    overflow-x: auto;
  }
  .graph {
    display: grid;
    grid-template-columns: minmax(0, 200px) 40px minmax(220px, 1fr);
    align-items: center;
    min-width: 480px;
    padding: 8px 0;
  }
  .leaves {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .node {
    display: flex;
    flex-direction: column;
    gap: 4px;
    border: 1px solid var(--border);
    border-radius: var(--r);
    padding: 8px 10px;
    background: var(--surface);
    color: var(--text);
    font: 12px var(--font-mono);
    text-decoration: none;
  }
  a.node:hover {
    border-color: var(--declare);
  }
  .node.self {
    border-color: var(--declare);
  }
  .node small,
  .sub {
    margin: 0;
    color: var(--muted);
    font-size: 11px;
  }
  .kind {
    align-self: flex-start;
    border: 1px solid var(--border);
    border-radius: var(--r);
    padding: 0 6px;
    color: var(--muted);
    font-size: 10px;
  }
  .edge {
    color: var(--muted);
    text-align: center;
  }
</style>
