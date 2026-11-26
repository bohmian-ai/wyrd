<!--
  A row of recorded totals, each a large value over the record it was read
  from. A value nothing recorded is "—", never 0; `tone` colours a value only
  when the recorded figure itself is an error count or rate.
-->
<script lang="ts">
  interface Vital {
    readonly label?: string;
    readonly value: string;
    readonly sub: string;
    readonly tone?: 'danger';
  }

  let { items, label }: { items: readonly Vital[]; label: string } = $props();
</script>

<dl class="vitals flush" aria-label={label}>
  {#each items as item, index (index)}
    <div class="vital">
      {#if item.label}<dt>{item.label}</dt>{/if}
      <dd class="vv" class:danger={item.tone === 'danger'}>{item.value}</dd>
      <dd class="vs">{item.sub}</dd>
    </div>
  {/each}
</dl>

<style>
  .vitals {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(100%, 128px), 1fr));
    margin: 0;
  }
  .vital {
    display: flex;
    flex-direction: column;
    gap: 4px;
    min-width: 0;
    padding: 14px 16px;
    border-right: 1px solid var(--border);
  }
  .vital:last-child {
    border-right: 0;
  }
  dt {
    color: var(--muted);
    font: 400 11px var(--font-mono);
    letter-spacing: 0.06em;
    text-transform: uppercase;
  }
  dd {
    margin: 0;
    overflow-wrap: anywhere;
  }
  .vv {
    color: var(--text);
    font: var(--weight-strong) 22px var(--font-sans);
  }
  .vv.danger {
    color: var(--danger);
  }
  .vs {
    color: var(--muted);
    font: 11px var(--font-mono);
  }
</style>
