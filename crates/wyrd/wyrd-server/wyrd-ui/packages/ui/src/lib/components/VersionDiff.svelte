<!--
  One page of a Prompt family's versions, highest SemVer precedence first,
  each one a choice to compare with; once the reader chose one exact
  counterpart, the authored differences from it to the shown version as a
  unified diff: each changed field is a section counting its added and
  removed lines, removed lines above added ones. A large change starts
  closed. Nothing is compared, and no other version is read, until the
  reader chooses. Choosing and paging are host navigations.
-->
<script lang="ts">
  import { navigation, type ActionIntent, type ActionProps, type IntentLink } from '../contract.js';
  import type { VersionDiffProps } from '../cards.js';
  import { diffLines, fmtInstant, fmtYaml, parseInstant } from '../format.js';
  import ActionNote from './ActionNote.svelte';
  import EmptyState from './EmptyState.svelte';
  import Panel from './Panel.svelte';

  /** `link` is the URL a routing host gives an intent: each navigation is then a real link. Without one, it is a button. */
  let { input, result, actions = {}, onaction, link }: VersionDiffProps & ActionProps & { link?: IntentLink } = $props();

  const state = $derived(actions['prompt.compare'] ?? actions['card.versions']);
  const disabled = $derived(state?.state === 'pending' || state?.state === 'unavailable');
  const data = $derived(result.state === 'populated' ? result.data : undefined);
  const comparison = $derived(data?.comparison?.state === 'populated' ? data.comparison.data : undefined);
  const show = (value: unknown) => (value === undefined ? undefined : typeof value === 'string' ? value : fmtYaml(value));
  /** Changed lines above which a field starts closed. */
  const OPEN_LINES = 12;
  const fields = $derived(
    (comparison?.changes ?? []).map((change) => {
      const lines = diffLines(show(change.from), show(change.to));
      const count = (kind: string) => lines.filter((line) => line.kind === kind).length;
      return { field: change.field, lines, added: count('added'), removed: count('removed') };
    })
  );
  const MARK = { same: ' ', gap: ' ', removed: '−', added: '+' } as const;
</script>

{#snippet nav(intent: ActionIntent, text: string, label?: string)}{@const to = navigation(intent, link, onaction, disabled)}<svelte:element
    this={to.tag}
    class="open"
    aria-label={label}
    {...to.attrs}>{text}</svelte:element
  >{/snippet}

{#if data}
  <Panel title="Versions" note="highest version first; choose one to compare with v{input.cardRef.version}">
    {#if data.versions.state === 'populated'}
      {@const page = data.versions.data}
      <table>
        <thead><tr><th>Version</th><th>Status</th><th>Registered</th><th><span class="muted">Compare</span></th></tr></thead>
        <tbody>
          {#each page.items as item (item.card_uid)}
            <tr aria-current={item.version === input.cardRef.version ? 'page' : undefined}>
              <td>v{item.version}</td>
              <td>{item.status}</td>
              <td>{fmtInstant(parseInstant(item.created_at))}</td>
              <td>
                {#if item.version === input.cardRef.version}<span class="muted">shown</span>
                {:else if item.version === comparison?.other.version}<span class="muted">compared</span>
                {:else}{@render nav({ name: 'prompt.compare', input: { other_version: item.version, other_uid: item.card_uid } }, 'compare', `compare with v${item.version}`)}{/if}
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
      {#if page.items.length < 2 && !input.cursor && !page.next}
        <EmptyState state="empty" title="Only version {input.cardRef.version} is registered." detail="Registering a new version lists it here to compare with." />
      {/if}
      <div class="pages">
        {#if input.cursor}{@render nav({ name: 'card.versions', input: {} }, 'Highest versions')}{/if}
        {#if page.next}{@render nav({ name: 'card.versions', input: { cursor: page.next } }, 'More versions')}{/if}
      </div>
    {:else}
      <EmptyState state={data.versions.state} problem={data.versions.problem} />
    {/if}
    <ActionNote {state} />
  </Panel>
  {#if data.comparison}
    <Panel title="Changes from v{input.otherVersion}" note="v{input.otherVersion} → v{input.cardRef.version}">
      {#if data.comparison.state !== 'populated'}
        <EmptyState state={data.comparison.state} problem={data.comparison.problem} />
      {:else if fields.length === 0}
        <EmptyState state="empty" title="Versions {input.otherVersion} and {input.cardRef.version} are authored identically." />
      {:else}
        {#each fields as each (each.field)}
          <details aria-label={each.field} open={each.added + each.removed <= OPEN_LINES}>
            <summary>
              <span class="field">{each.field}</span>
              {#if each.added}<span data-count="added">+{each.added}</span>{/if}
              {#if each.removed}<span data-count="removed">−{each.removed}</span>{/if}
            </summary>
            <pre>{#each each.lines as line, index (index)}<span data-line={line.kind}>{MARK[line.kind]} {line.text}
</span>{/each}</pre>
          </details>
        {/each}
      {/if}
    </Panel>
  {/if}
{:else if result.state === 'loading'}
  <EmptyState state="loading" title="Loading {input.cardRef.name} versions" />
{:else if result.state === 'denied' || result.state === 'error'}
  <EmptyState state={result.state} problem={result.problem} />
{/if}

<style>
  summary {
    display: flex;
    align-items: baseline;
    gap: 10px;
    padding: 2px 0 6px;
    font: 12px var(--font-mono);
    cursor: pointer;
  }
  /* A flex summary drops the native marker, so the open state is drawn here. */
  summary::before {
    content: '▸';
    color: var(--muted);
  }
  details[open] > summary::before {
    content: '▾';
  }
  summary:focus-visible {
    outline: 2px solid var(--declare);
    outline-offset: 2px;
  }
  .field {
    color: var(--text);
  }
  [data-count='added'],
  [data-line='added'] {
    color: var(--ok);
  }
  [data-count='removed'],
  [data-line='removed'] {
    color: var(--danger);
  }
  [data-line] {
    display: block;
    border-left: 2px solid transparent;
    padding-left: 6px;
  }
  [data-line='same'],
  [data-line='gap'] {
    color: var(--muted);
  }
  [data-line='gap'] {
    font-style: italic;
  }
  [data-line='removed'] {
    border-left-color: var(--danger);
    background: var(--danger-soft);
  }
  [data-line='added'] {
    border-left-color: var(--ok);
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
  .pages {
    display: flex;
    gap: 16px;
  }
</style>
