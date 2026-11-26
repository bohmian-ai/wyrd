<!--
  The main column of one exact Service version's Overview. Every section binds
  the one `selection` the page read: the Service UID and the exact UIDs of its
  declared components. Verification counts are the results the server
  recorded for that population; telemetry is the records whose
  `workload_card_uid` is this Service. A section that could not be read says
  so in place; nothing here is a health verdict.
-->
<script lang="ts">
  import { EmptyState, Panel, StatusPill, fmtAgo, fmtDuration, fmtNumber, parseInstant } from 'wyrd-ai-ui';
  import type { CardTypes } from 'wyrd-ai';
  import { writeDetail } from '$lib/cards-host';
  import { failedHref, occurrenceKey, queryHref, type GatewayUse, type Verdicts } from '$lib/overview';
  import { SERVICE_WINDOW, type ServiceSections, type ServiceSelection } from '$lib/service-host';
  import Vitals from '$lib/Vitals.svelte';

  interface Props {
    base: string;
    /** Where Query returns to: this page. */
    back: string;
    spec: CardTypes.ServiceSpec;
    selection: ServiceSelection;
    sections: ServiceSections;
  }

  let { base, back, spec, selection, sections }: Props = $props();

  const service = $derived(selection.service);
  const components = $derived(selection.components);
  /** The graph's middle column: the Agents the entry point calls; every other component is a leaf. */
  const agents = $derived(components.filter((component) => component.ref.kind === 'Agent'));
  const leaves = $derived(components.filter((component) => component.ref.kind !== 'Agent'));
  /** The component each recorded subject UID names, for the By component rows. */
  const byUid = $derived(new Map(components.flatMap((component) => (component.uid ? [[component.uid, component] as const] : []))));
  const failing = $derived(sections.attention.state === 'populated' ? sections.attention.data.length : 0);
  const { spans, logs, gateway } = $derived(sections.telemetry);
  const spanRows = $derived(spans.state === 'populated' ? spans.data.bySubject : undefined);
  const callRows = $derived(gateway.state === 'populated' ? gateway.data.bySubject : undefined);
  /** Every subject key either source recorded, for the By component rows. */
  const recordedBy = $derived(new Set([...(spanRows?.keys() ?? []), ...(callRows?.keys() ?? [])]));
  /** Whether every telemetry source was refused or failed: then the sections say so instead of drawing values. */
  const unread = $derived([spans, logs, gateway].every((read) => read.state === 'denied' || read.state === 'error'));

  /** Verify over the Service window, filtered to `where`. */
  const verify = (where: readonly { column: string; value: string }[]) =>
    `${base}/verify?${new URLSearchParams({ where: JSON.stringify(where), last: SERVICE_WINDOW })}`;

  /** Recorded verdicts as the share that passed: the server's counts, never a judgment. */
  const pill = (verdicts: Verdicts) => ({
    tone: verdicts.failed ? ('danger' as const) : ('ok' as const),
    label: `${Math.floor((verdicts.passed / verdicts.results) * 100)}%`,
    title: `${verdicts.passed} passed · ${verdicts.failed} failed · ${verdicts.inconclusive} inconclusive of ${verdicts.results} results`
  });

  const percent = (part: number | null, whole: number | null) => (part === null || !whole ? '—' : `${((part / whole) * 100).toFixed(1)}%`);
  const duration = (nano: number | null) => (nano === null ? '—' : fmtDuration(Math.round(nano / 1e6)));
  const amount = (value: string) => value.replace(/(\.\d*?)0+$/, '$1').replace(/\.$/, '');
  const tokens = (use: GatewayUse | undefined) => (use?.tokens == null ? '—' : `${fmtNumber(Number(use.tokens))} tok`);
  const cost = (use: GatewayUse | undefined) => (use?.cost ?? []).map((each) => `${amount(each.amount)} ${each.currency}`).join(' · ');
  /** A refused or failed source's stable code, said where its value would be. */
  const problem = (read: { state: string; problem?: { code: string } }) => (read.state === 'denied' || read.state === 'error' ? read.problem?.code : undefined);

  const signals = $derived.by(() => {
    const whole = spans.state === 'populated' ? spans.data.service : undefined;
    const use = gateway.state === 'populated' ? gateway.data.service : undefined;
    return [
      { label: 'Requests', value: whole ? fmtNumber(whole.requests) : '—', sub: problem(spans) ?? 'root spans · traces.spans' },
      { label: 'Errors', value: whole ? percent(whole.errors, whole.spans) : '—', sub: problem(spans) ?? `${whole ? fmtNumber(whole.errors) : '—'} · status_code ERROR`, tone: whole?.errors ? ('danger' as const) : undefined },
      { label: 'p95', value: duration(whole?.rootP95 ?? null), sub: problem(spans) ?? 'root span duration_nano' },
      { label: 'Error logs', value: logs.state === 'populated' && logs.data !== null ? fmtNumber(logs.data) : '—', sub: problem(logs) ?? 'severity ≥ ERROR · logs.records' },
      { label: 'Model usage', value: tokens(use), sub: problem(gateway) ?? `${cost(use) || '—'} · gateway.calls` }
    ];
  });
</script>

<Panel title="Needs attention{failing ? ` · ${failing}` : ''}" note="from failed verification · last {SERVICE_WINDOW}">
  {#if sections.attention.state === 'populated'}
    <ul class="actions" aria-label="Needs attention">
      {#each sections.attention.data as item (`${item.verifier_card_uid}:${item.subject_card_uid}:${item.verifier_version}`)}
        <li>
          <a href={failedHref(base, item, SERVICE_WINDOW)}>
            <StatusPill tone="danger" label="" />
            <span>
              {item.verifier?.name ?? item.verifier_card_uid} · <b>{item.subject_kind ?? 'subject'}/{item.subject_name ?? '—'}{item.subject_version ? `@${item.subject_version}` : ''}</b>
              failing in {item.failed} of {item.results} results since {fmtAgo(parseInstant(item.latest))} →
            </span>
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
  {#snippet tools()}<a href={queryHref(base, spans.query, back)}>Open in Query ↗</a>{/snippet}
  {#if unread && (spans.state === 'denied' || spans.state === 'error')}
    <EmptyState state={spans.state} problem={spans.problem} />
  {:else}
    <Vitals label="Signals" items={signals} />
  {/if}
</Panel>

<Panel title="Components" note="each node shows its own verification · open one">
  {#if sections.subjects.state === 'denied' || sections.subjects.state === 'error'}
    <EmptyState state={sections.subjects.state} title="Verification is unavailable" problem={sections.subjects.problem} />
  {/if}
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

<Panel title="By component" note="same records, grouped by subject_card_uid">
  {#snippet tools()}<a href={queryHref(base, spans.query, back)}>Open in Query ↗</a>{/snippet}
  {#if (spans.state === 'denied' || spans.state === 'error') && (gateway.state === 'denied' || gateway.state === 'error')}
    <EmptyState state={spans.state} problem={spans.problem} />
  {:else}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling region must be reachable by keyboard -->
    <div class="scroll flush" role="region" aria-label="Records by component" tabindex="0">
      <table>
        <thead><tr><th>card_uid</th><th>Spans</th><th>Errors</th><th>p95</th><th>Gateway calls</th><th>Tokens · cost</th></tr></thead>
        <tbody>
          {#each components as component (`${component.alias}:${component.ref.name}`)}
            <tr data-component={component.alias}>
              <td><span class="kind">{component.ref.kind}</span> <a href="{base}/cards/detail{writeDetail(component.ref)}">{component.ref.name}</a></td>
              {#if component.uid && (recordedBy.has(component.uid) || !spanRows || !callRows)}{@render activity(component.uid)}{:else}<td colspan="5" class="sub">no records carry this card_uid · records name a component only when they set wyrd.card_uid</td>{/if}
            </tr>
          {/each}
          {#if recordedBy.has(service.uid)}
            <tr><td class="sub">this Service</td>{@render activity(service.uid)}</tr>
          {/if}
          {#each [...recordedBy].filter((uid) => uid !== null && uid !== service.uid && !byUid.has(uid)) as uid (uid)}
            <tr><td class="sub">other subject {uid}</td>{@render activity(uid)}</tr>
          {/each}
          {#if recordedBy.has(null)}
            <tr><td class="sub">no component</td>{@render activity(null)}</tr>
          {/if}
        </tbody>
      </table>
    </div>
  {/if}
</Panel>

<Panel title="Verification" note="pass rate · verification.results · last {SERVICE_WINDOW}">
  {#snippet tools()}<a href={queryHref(base, sections.verification, back)}>Open in Query ↗</a>{/snippet}
  {#if sections.bindings.length}
    {#if sections.occurrences.state === 'denied' || sections.occurrences.state === 'error'}
      <EmptyState state={sections.occurrences.state} title="Results are unavailable" problem={sections.occurrences.problem} />
    {/if}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling region must be reachable by keyboard -->
    <div class="scroll flush" role="region" aria-label="Verification bindings" tabindex="0">
      <table>
        <thead><tr><th>Verifier</th><th>Bound on</th><th>Runs on</th><th>On failure</th><th>Latest</th></tr></thead>
        <tbody>
          {#each sections.bindings as binding, index (index)}
            {@const occurrence = binding.verifier?.uid && binding.subject ? { verifier: binding.verifier.uid, subject: binding.subject } : undefined}
            {@const recorded = occurrence && sections.occurrences.state === 'populated' ? sections.occurrences.data.get(occurrenceKey(occurrence)) : undefined}
            <tr data-verifier={binding.verifier?.name ?? binding.authored} data-alias={binding.alias ?? ''}>
              <td>
                {#if binding.verifier}<a href="{base}/cards/detail{writeDetail(binding.verifier)}">{binding.verifier.name}</a>{:else}{binding.authored}{/if}
              </td>
              <td class="sub">{binding.alias === null ? 'Service' : `${binding.kind} component · ${binding.alias}`}</td>
              <td class="sub">{binding.runsOn}</td>
              <td class="sub">{binding.onFailure.length ? binding.onFailure.join(', ') : '—'}</td>
              <td>
                {#if recorded && occurrence}
                  {@const shown = pill(recorded)}
                  <a
                    href={verify([
                      { column: 'verifier_card_uid', value: occurrence.verifier },
                      { column: 'subject_card_uid', value: occurrence.subject },
                      { column: 'workload_card_uid', value: service.uid }
                    ])}
                    title={shown.title}><StatusPill tone={shown.tone} label={shown.label} /></a
                  >
                {:else}
                  <StatusPill label={sections.occurrences.state === 'populated' ? 'no results' : 'unavailable'} />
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

{#snippet node(component: ServiceSelection['components'][number])}
  <a class="node" href="{base}/cards/detail{writeDetail(component.ref)}" data-component={component.alias}>
    <span class="top"><span class="kind">{component.ref.kind}</span>{@render badge(component.uid)}</span>
    <span>{component.ref.name} v{component.ref.version}</span>
    {#if component.alias}<small>{component.alias}</small>{/if}
  </a>
{/snippet}

{#snippet badge(uid: string | null)}
  {@const recorded = uid && sections.subjects.state === 'populated' ? sections.subjects.data.get(uid) : undefined}
  {#if recorded}
    {@const shown = pill(recorded)}
    <span title={shown.title}><StatusPill tone={shown.tone} label={shown.label} /></span>
  {:else if sections.subjects.state === 'populated'}
    <StatusPill label="no results" />
  {/if}
{/snippet}

{#snippet activity(uid: string | null)}
  {@const span = spanRows?.get(uid)}
  {@const use = callRows?.get(uid)}
  {#if problem(spans)}
    <td colspan="3" class="sub">{problem(spans)}</td>
  {:else}
    <td>{span ? fmtNumber(span.spans) : '—'}</td>
    <td>{span ? percent(span.errors, span.spans) : '—'}</td>
    <td>{duration(span?.p95 ?? null)}</td>
  {/if}
  {#if problem(gateway)}
    <td colspan="2" class="sub">{problem(gateway)}</td>
  {:else}
    <td>{use ? fmtNumber(use.calls) : '—'}</td>
    <td>{tokens(use)}{#if use?.cost.length} · {cost(use)}{/if}</td>
  {/if}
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
