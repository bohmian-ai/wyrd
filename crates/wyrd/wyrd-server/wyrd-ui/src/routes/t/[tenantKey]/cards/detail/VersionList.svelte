<!--
  Every registered version of one Card, newest first, as the server listed them
  for the header. Each row opens that exact version; the shown one is marked.
-->
<script lang="ts">
  import { EmptyState, Panel, fmtInstant, parseInstant, type CardRef, type CardVersions, type Loaded } from 'wyrd-ai-ui';
  import { writeDetail } from '$lib/cards-host';

  interface Props {
    base: string;
    current: CardRef;
    versions: Loaded<CardVersions>;
  }

  let { base, current, versions }: Props = $props();
</script>

<Panel title="Versions" note="registered versions, newest first">
  {#if versions.state === 'populated'}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling region must be reachable by keyboard -->
    <div class="scroll" role="region" aria-label="Versions" tabindex="0">
      <table>
        <thead><tr><th>Version</th><th>Status</th><th>Registered</th></tr></thead>
        <tbody>
          {#each versions.data.items as item (item.version)}
            <tr aria-current={item.version === current.version ? 'page' : undefined}>
              <td><a href="{base}/cards/detail{writeDetail({ kind: item.kind, name: item.name, version: item.version })}">{item.version}</a></td>
              <td>{item.status}</td>
              <td>{fmtInstant(parseInstant(item.created_at))}</td>
            </tr>
          {/each}
        </tbody>
      </table>
      {#if versions.data.truncated}<p class="sub">More versions are registered than this list shows.</p>{/if}
    </div>
  {:else if versions.state === 'empty'}
    <EmptyState state="empty" detail={versions.reason} />
  {:else if versions.state === 'denied' || versions.state === 'error'}
    <EmptyState state={versions.state} problem={versions.problem} />
  {/if}
</Panel>

<style>
  .scroll {
    overflow-x: auto;
  }
  table {
    width: 100%;
    border-collapse: collapse;
    font: 12px var(--font-mono);
  }
  th,
  td {
    padding: 6px 8px;
    border-bottom: 1px solid var(--border);
    text-align: left;
  }
  th {
    color: var(--muted);
    font-weight: 500;
  }
  tr[aria-current] td {
    background: var(--surface-hover);
  }
  a {
    color: var(--declare);
  }
  .sub {
    color: var(--muted);
    font-size: 12px;
  }
</style>
