<!--
  One page of one Card family's registered versions, highest SemVer
  precedence first, as the server ordered them. Each row opens that exact
  version; the shown one is marked. Further pages continue from the server's
  cursor, so Back returns to the page before.
-->
<script lang="ts">
  import { EmptyState, Panel, fmtInstant, parseInstant, type CardRef, type Loaded, type VersionPage } from 'wyrd-ai-ui';
  import { writeDetail } from '$lib/cards-host';

  interface Props {
    base: string;
    current: CardRef;
    /** The page shown; absent is the first. */
    cursor?: string;
    versions: Loaded<VersionPage>;
  }

  let { base, current, cursor, versions }: Props = $props();
  const page = (versions?: string) => `${base}/cards/detail${writeDetail(current, { tab: 'versions', versions })}`;
</script>

<Panel title="Versions" note="registered versions, highest first">
  {#if versions.state === 'populated'}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling region must be reachable by keyboard -->
    <div class="scroll" role="region" aria-label="Versions" tabindex="0">
      <table>
        <thead><tr><th>Version</th><th>Status</th><th>Registered</th></tr></thead>
        <tbody>
          {#each versions.data.items as item (item.card_uid)}
            <tr aria-current={item.version === current.version ? 'page' : undefined}>
              <td><a href="{base}/cards/detail{writeDetail({ kind: item.kind, name: item.name, version: item.version })}">{item.version}</a></td>
              <td>{item.status}</td>
              <td>{fmtInstant(parseInstant(item.created_at))}</td>
            </tr>
          {/each}
        </tbody>
      </table>
      <div class="pages">
        {#if cursor}<a href={page()}>Highest versions</a>{/if}
        {#if versions.data.next}<a href={page(versions.data.next)}>More versions</a>{/if}
      </div>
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
  .pages {
    display: flex;
    gap: 16px;
    margin-top: 8px;
    font-size: 12px;
  }
</style>
