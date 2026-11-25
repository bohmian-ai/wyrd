<!--
  The main column of one exact Service version's Overview. Every section binds
  the one `selection` the page read: the Service UID and the exact UIDs of its
  declared components. Verification counts are the results the server
  recorded for that population; telemetry is the records whose
  `workload_card_uid` is this Service. A section that could not be read says
  so in place; nothing here is a health verdict.
-->
<script lang="ts">
  import { EmptyState, Panel, StatStrip, StatusPill, fmtAgo, fmtDuration, fmtNumber, parseInstant } from 'wyrd-ai-ui';
  import { writeDetail } from '$lib/cards-host';
  import { failedHref, type ComponentActivity, type Verdicts } from '$lib/overview';
  import { SERVICE_WINDOW, type ServiceSections, type ServiceSelection } from '$lib/service-host';

  interface Props {
    base: string;
    selection: ServiceSelection;
    sections: ServiceSections;
  }

  let { base, selection, sections }: Props = $props();

  const service = $derived(selection.service);
  const components = $derived(selection.components);
  /** The component each recorded subject UID names, for the By component rows. */
  const byUid = $derived(new Map(components.flatMap((component) => (component.uid ? [[component.uid, component] as const] : []))));
  const failing = $derived(sections.attention.state === 'populated' ? sections.attention.data.length : 0);

  /** Verify over the Service window, filtered to `where`. */
  const verify = (where: readonly { column: string; value: string }[]) =>
    `${base}/verify?${new URLSearchParams({ where: JSON.stringify(where), last: SERVICE_WINDOW })}`;

  /** A recorded verdict count as a pill: the counts the server recorded, never a judgment. */
  const pill = (verdicts: Verdicts) => ({
    tone: verdicts.failed ? ('danger' as const) : verdicts.passed ? ('ok' as const) : ('neutral' as const),
    label: `${verdicts.failed} failed · ${verdicts.passed} passed${verdicts.inconclusive ? ` · ${verdicts.inconclusive} inconclusive` : ''}`
  });

  const percent = (part: number | null, whole: number | null) => (part === null || !whole ? '—' : `${((part / whole) * 100).toFixed(1)}%`);
  const p95 = (nano: number | null) => (nano === null ? '—' : fmtDuration(Math.round(nano / 1e6)));
</script>

<Panel title="Needs attention{failing ? ` · ${failing}` : ''}" note="failed verdicts judging this Service or a component · last {SERVICE_WINDOW}">
  {#if sections.attention.state === 'populated'}
    <ul class="actions" aria-label="Needs attention">
      {#each sections.attention.data as item (`${item.verifier_card_uid}:${item.subject_card_uid}:${item.verifier_version}`)}
        <li>
          <a href={failedHref(base, item, SERVICE_WINDOW)}>
            <StatusPill tone="danger" label="{item.failed} of {item.results}" />
            <span>
              {item.verifier?.name ?? item.verifier_card_uid} failed on {item.subject_kind ?? 'subject'}/{item.subject_name ?? '—'}{item.subject_version ? `@${item.subject_version}` : ''}
            </span>
            <span class="sub">{fmtAgo(parseInstant(item.latest))} →</span>
          </a>
        </li>
      {/each}
    </ul>
  {:else if sections.attention.state === 'empty'}
    <EmptyState state="empty" title="Nothing failed" detail={sections.attention.reason} />
  {:else if sections.attention.state === 'denied' || sections.attention.state === 'error'}
    <EmptyState state={sections.attention.state} problem={sections.attention.problem} />
  {/if}
</Panel>

<Panel title="Signals · last {SERVICE_WINDOW}" note="workload_card_uid = this Service">
  <StatStrip {...sections.signals} />
</Panel>

<Panel title="Components" note="declared on this version · each shows the results judging it · open one">
  {#if sections.subjects.state === 'denied' || sections.subjects.state === 'error'}
    <EmptyState state={sections.subjects.state} title="Verification is unavailable" problem={sections.subjects.problem} />
  {/if}
  <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling region must be reachable by keyboard -->
  <div class="scroll" role="region" aria-label="Components" tabindex="0">
    <div class="graph">
      <div class="node self">
        <span class="kind">Service</span>
        <span>{service.ref.name} v{service.ref.version}</span>
        {@render badge(service.uid)}
      </div>
      <span class="edge" aria-hidden="true">→</span>
      <div class="leaves">
        {#each components as component (`${component.alias}:${component.ref.kind}:${component.ref.name}`)}
          <a class="node" href="{base}/cards/detail{writeDetail(component.ref)}" data-component={component.alias}>
            <span class="kind">{component.ref.kind}</span>
            <span>{component.ref.name} v{component.ref.version}</span>
            {#if component.alias}<small>{component.alias}</small>{/if}
            {@render badge(component.uid)}
          </a>
        {:else}
          <p class="sub">This version declares no components.</p>
        {/each}
      </div>
    </div>
  </div>
</Panel>

<Panel title="By component" note="records under this Service grouped by subject_card_uid · last {SERVICE_WINDOW}">
  {#if sections.byComponent.state === 'populated'}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling region must be reachable by keyboard -->
    <div class="scroll" role="region" aria-label="By component" tabindex="0">
      <table>
        <thead><tr><th>Component</th><th>Spans</th><th>Errors</th><th>p95</th><th>Gateway calls</th><th>Tokens · cost</th></tr></thead>
        <tbody>
          {#each components as component (`${component.alias}:${component.ref.name}`)}
            {@const row = component.uid ? sections.byComponent.data.get(component.uid) : undefined}
            <tr data-component={component.alias}>
              <td><span class="kind">{component.ref.kind}</span> <a href="{base}/cards/detail{writeDetail(component.ref)}">{component.ref.name}</a></td>
              {#if row}{@render activity(row)}{:else}<td colspan="5" class="sub">no record under this Service names this component as its subject_card_uid</td>{/if}
            </tr>
          {/each}
          {#each [...sections.byComponent.data].filter(([uid]) => uid === null || (uid !== service.uid && !byUid.has(uid))) as [uid, row] (uid)}
            <tr>
              <td class="sub">{uid === null ? 'no component' : `other subject ${uid}`}</td>
              {@render activity(row)}
            </tr>
          {/each}
          {#if sections.byComponent.data.has(service.uid)}
            <tr><td class="sub">the Service itself</td>{@render activity(sections.byComponent.data.get(service.uid)!)}</tr>
          {/if}
        </tbody>
      </table>
    </div>
  {:else if sections.byComponent.state === 'denied' || sections.byComponent.state === 'error'}
    <EmptyState state={sections.byComponent.state} problem={sections.byComponent.problem} />
  {/if}
</Panel>

<Panel title="Verification" note="declared bindings · results judging this Service or a component · last {SERVICE_WINDOW}">
  {#if sections.bindings.length}
    {#if sections.verifiers.state === 'denied' || sections.verifiers.state === 'error'}
      <EmptyState state={sections.verifiers.state} title="Results are unavailable" problem={sections.verifiers.problem} />
    {/if}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling region must be reachable by keyboard -->
    <div class="scroll" role="region" aria-label="Verification" tabindex="0">
      <table>
        <thead><tr><th>Verifier</th><th>Bound on</th><th>Runs on</th><th>On failure</th><th>Latest</th></tr></thead>
        <tbody>
          {#each sections.bindings as binding, index (index)}
            {@const recorded = binding.verifier?.uid && sections.verifiers.state === 'populated' ? sections.verifiers.data.get(binding.verifier.uid) : undefined}
            <tr data-verifier={binding.verifier?.name ?? binding.authored}>
              <td>
                {#if binding.verifier}<a href="{base}/cards/detail{writeDetail(binding.verifier)}">{binding.verifier.name}</a> <span class="sub">v{binding.verifier.version}</span>{:else}{binding.authored}{/if}
              </td>
              <td class="sub">{binding.alias === null ? 'Service' : `${binding.alias} (${binding.kind})`}</td>
              <td class="sub">{binding.runsOn}</td>
              <td class="sub">{binding.onFailure.length ? binding.onFailure.join(', ') : '—'}</td>
              <td>
                {#if recorded && binding.verifier?.uid}
                  {@const shown = pill(recorded)}
                  <a href={verify([{ column: 'verifier_card_uid', value: binding.verifier.uid }])}><StatusPill tone={shown.tone} label={shown.label} /></a>
                {:else}
                  <span class="sub">{sections.verifiers.state === 'populated' ? 'no result recorded' : 'unavailable'}</span>
                {/if}
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {:else}
    <EmptyState state="empty" title="No verification declared" detail="Neither this Service nor its components declare verified_by." />
  {/if}
</Panel>

<Panel title="Change Requests" note="pull request verification runs on Repository Cards">
  <EmptyState
    state="empty"
    title="No Change Request names this Service"
    detail="Pull request verification records its Repository Card as the subject; no server record associates a Change Request with a Service."
  />
  <a class="more" href="{base}/repositories">Open Repositories →</a>
</Panel>

{#snippet badge(uid: string | null)}
  {@const recorded = uid && sections.subjects.state === 'populated' ? sections.subjects.data.get(uid) : undefined}
  {#if recorded}
    {@const shown = pill(recorded)}
    <StatusPill tone={shown.tone} label={shown.label} />
  {:else if sections.subjects.state === 'populated'}
    <small>no result recorded</small>
  {/if}
{/snippet}

{#snippet activity(row: ComponentActivity)}
  <td>{row.spans === null ? '—' : fmtNumber(row.spans)}</td>
  <td>{percent(row.errors, row.spans)}</td>
  <td>{p95(row.p95)}</td>
  <td>{row.calls === null ? '—' : fmtNumber(row.calls)}</td>
  <td>{row.tokens === null ? '—' : fmtNumber(Number(row.tokens))}{#each row.cost as cost (cost.currency)} · {cost.amount} {cost.currency}{/each}</td>
{/snippet}

<style>
  .scroll {
    overflow-x: auto;
  }
  table {
    width: 100%;
    min-width: 600px;
    border-collapse: collapse;
    font: 12px var(--font-mono);
  }
  th,
  td {
    padding: 6px 8px;
    border-bottom: 1px solid var(--border);
    text-align: left;
    vertical-align: top;
  }
  th {
    color: var(--muted);
    font-weight: 500;
  }
  a {
    color: var(--declare);
  }
  .actions {
    display: flex;
    flex-direction: column;
    gap: 8px;
    margin: 0;
    padding: 0;
    list-style: none;
  }
  .actions a {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px;
    color: var(--text);
    font-size: 13px;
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
    align-items: flex-start;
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
  .more {
    display: inline-block;
    margin-top: 8px;
    font-size: 12px;
  }
</style>
