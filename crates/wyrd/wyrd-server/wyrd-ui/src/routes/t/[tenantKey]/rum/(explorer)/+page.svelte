<!--
  Browser: what people's browsers recorded for one RUM application over a
  trailing range. Sessions open their ordered timeline, error groups open
  their latest occurrence with its stack mapping, and Performance shows the
  server's vital and resource percentiles. The application, range, view and
  open drawer live in the URL; every number is the server's.
-->
<script lang="ts">
  import { goto } from '$app/navigation';
  import { Drawer, EmptyState, fmtDuration, fmtInstant, fmtNumber, fmtShortId, parseInstant } from 'wyrd-ai-ui';
  import type { CardTypes } from 'wyrd-ai';
  import Crumbs from '$lib/Crumbs.svelte';
  import { RUM_RANGES, RUM_TABS, rumHref, type RumState, type RumTab } from '$lib/rum-host';
  import type { PageProps } from './$types';

  let { data }: PageProps = $props();
  const base = $derived(`/t/${encodeURIComponent(data.tenant.key)}`);
  const current = $derived<RumState>({ ...data.state, app: data.state.app ?? data.application?.name });
  const href = (next: Partial<RumState>) => rumHref(base, { ...current, session: undefined, error: undefined, ...next });
  const closed = $derived(href({}));

  const TAB_LABELS: Record<RumTab, string> = { sessions: 'Sessions', errors: 'Errors', performance: 'Performance' };
  const MAPPING: Record<CardTypes.RumMappingStatus, { word: string; tone: string; why: string }> = {
    resolved: { word: 'Resolved', tone: 'ok', why: 'An uploaded source map matched this release and file.' },
    pending: { word: 'Pending', tone: 'info', why: 'Resolution is waiting to run.' },
    unmatched: { word: 'Unmatched', tone: 'warn', why: 'No uploaded source map matches this release and file yet; a late upload resolves it.' },
    unavailable: { word: 'Unavailable', tone: 'warn', why: 'The matching source map was deleted or expired.' },
    not_applicable: { word: 'No stack', tone: 'off', why: 'This error carried no stack to map.' }
  };

  /** Browser-measured milliseconds, whole. */
  const duration = (ms: number) => fmtDuration(Math.round(ms));
  /** A sampling rate as a percentage. */
  const rate = (value: number) => `${fmtNumber(value * 100)}%`;
  /** A vital's value in its unit. */
  const vital = (value: number | null | undefined, unit: CardTypes.RumVitalUnit) => (value == null ? 'Unknown' : unit === 'ms' ? duration(value) : fmtNumber(value));
  /** Milliseconds from the session's first event to `at`. */
  const offset = (at: string, first: string) => `+${duration(Math.max(0, parseInstant(at) - parseInstant(first)))}`;
  // Selector pages the reader asked for after the first; the first page stays the server's.
  let extra = $state.raw<CardTypes.RumApplication[]>([]);
  let after = $state<string | null | undefined>(undefined);
  let loadingMore = $state(false);
  const listed = $derived(data.applications.value ? [...data.applications.value.applications, ...extra] : []);
  const next = $derived(after === undefined ? data.applications.value?.next_after : after);
  async function more() {
    if (!next) return;
    loadingMore = true;
    try {
      const response = await fetch(`${base}/rum/applications?${new URLSearchParams({ after: next })}`);
      if (!response.ok) return;
      const page: CardTypes.RumApplicationList = await response.json();
      extra = [...extra, ...page.applications];
      after = page.next_after ?? null;
    } finally {
      loadingMore = false;
    }
  }
  /** The Observe trace a correlated resource request continued. */
  const traceHref = (trace: string) => `${base}/observe?${new URLSearchParams({ trace, from: data.window.from, to: data.window.to })}`;
  /** Whether `problem` is an authorization refusal rather than a failure. */
  const denied = (problem: { status: number }) => problem.status === 403;
</script>

<svelte:head><title>Browser · Observe · {data.tenant.name} · Wyrd</title></svelte:head>
<Crumbs items={[{ label: data.tenant.key }, { label: 'Observe', href: `${base}/observe` }, { label: 'Browser' }]} />

<div class="work">
  <header class="pagehead">
    <h1>Browser</h1>
    <p>What people's browsers recorded in your applications: sessions, errors and performance, relayed through each application's own backend.</p>
  </header>

  {#if data.applications.problem}
    <EmptyState state={denied(data.applications.problem) ? 'denied' : 'error'} problem={data.applications.problem} />
  {:else if !data.applications.value.applications.length}
    <EmptyState state="empty" title="No browser applications yet" detail="Register an application for a Service, install wyrd-ai/browser behind a same-origin relay that runs as that Service, then come back here. The Browser RUM guide walks through each step." />
  {:else if !data.application}
    <EmptyState state="empty" title="No application named {data.state.app}" detail="It was deleted or never registered. Pick one of this tenant's applications below." />
    <ul class="apps">{#each data.applications.value.applications as app (app.name)}<li><a href={rumHref(base, { range: current.range, tab: 'sessions', app: app.name })}>{app.name}</a></li>{/each}</ul>
  {:else}
    <nav class="tabs" aria-label="Browser views">
      {#each RUM_TABS as tab (tab)}<a href={href({ tab })} aria-current={current.tab === tab ? 'page' : undefined}>{TAB_LABELS[tab]}</a>{/each}
    </nav>
    <div class="toolbar">
      <label class="sr-only" for="rum-app">Application</label>
      <select id="rum-app" class="app-input" value={data.application.name} onchange={(event) => goto(href({ app: event.currentTarget.value }))}>
        {#each listed as app (app.name)}<option value={app.name}>{app.name}</option>{/each}
        {#if !listed.some((app) => app.name === data.application?.name)}<option value={data.application.name}>{data.application.name}</option>{/if}
      </select>
      {#if next}<button type="button" class="more" onclick={more} disabled={loadingMore}>More applications</button>{/if}
      <nav class="seg" aria-label="Range">
        {#each Object.keys(RUM_RANGES) as key (key)}<a href={href({ range: key as RumState['range'] })} aria-current={current.range === key ? 'true' : undefined}>{key}</a>{/each}
      </nav>
      <span class="setup" data-testid="rum-setup">Service <b>{data.application.service}</b> · {data.application.environments.join(', ')}</span>
    </div>

    {@const shown = data.sessions ?? data.errors ?? data.performance}
    {#if shown?.problem}
      <EmptyState state={denied(shown.problem) ? 'denied' : 'error'} problem={shown.problem} />
    {:else if data.sessions?.value}
      {@render sessions(data.sessions.value)}
    {:else if data.errors?.value}
      {@render errors(data.errors.value)}
    {:else if data.performance?.value}
      {@render performance(data.performance.value)}
    {/if}
  {/if}
</div>

{#snippet sampled(rates: readonly number[], count = rates.length)}
  {#if rates.length}<span class="sampled" data-testid="rum-sampled">Sampled at {rates.map(rate).join(', ')}{count > rates.length ? ` and ${count - rates.length} more rates` : ''} of sessions; not total traffic</span>{/if}
{/snippet}

{#snippet sessions(list: CardTypes.RumSessionList)}
  {#if !list.sessions.length}
    <EmptyState state="empty" title="No sessions in the last {current.range}" detail="Sessions appear once the application's relay delivers browser batches." />
  {:else}
    {@render sampled([...new Set(list.sessions.map((each) => each.sample_rate))])}
    <div class="tablewrap" role="region" aria-label="Sessions" tabindex="-1">
      <table>
        <thead><tr><th>Session</th><th>Started</th><th class="right">Duration</th><th class="right">Views</th><th class="right">Events</th><th class="right">Errors</th><th>Release</th><th>Environment</th></tr></thead>
        <tbody>
          {#each list.sessions as row (row.session_id)}
            <tr>
              <td><a href={href({ session: row.session_id })} title={row.session_id}>{fmtShortId(row.session_id)}</a></td>
              <td>{fmtInstant(parseInstant(row.started_at))}</td>
              <td class="right">{duration(parseInstant(row.ended_at) - parseInstant(row.started_at))}</td>
              <td class="right">{fmtNumber(row.views)}</td>
              <td class="right">{fmtNumber(row.events)}</td>
              <td class="right" class:bad={row.errors > 0}>{fmtNumber(row.errors)}</td>
              <td>{row.release}</td>
              <td>{row.environment}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}
{/snippet}

{#snippet errors(list: CardTypes.RumErrorGroupList)}
  {#if !list.groups.length}
    <EmptyState state="empty" title="No errors in the last {current.range}" />
  {:else}
    <div class="tablewrap" role="region" aria-label="Errors" tabindex="-1">
      <table>
        <thead><tr><th>Error</th><th class="right">Count</th><th class="right">Sessions</th><th>Last seen</th></tr></thead>
        <tbody>
          {#each list.groups as group (group.latest_event_id)}
            <tr>
              <td class="what"><a href={href({ error: group.latest_event_id })}><b>{group.type}</b></a> <span>{group.message}</span></td>
              <td class="right">{fmtNumber(group.count)}</td>
              <td class="right">{fmtNumber(group.sessions)}</td>
              <td>{fmtInstant(parseInstant(group.last_seen))}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}
{/snippet}

{#snippet performance(summary: CardTypes.RumPerformance)}
  {@render sampled(summary.sample_rates, summary.sample_rate_count)}
  <section class="card">
    <header><h2>Web Vitals</h2><span class="sub">p75 of each view's final sample</span></header>
    <div class="tablewrap flat" role="region" aria-label="Web Vitals" tabindex="-1">
      <table>
        <thead><tr><th>Vital</th><th class="right">p75</th><th class="right">Views measured</th><th class="right">Views unknown</th></tr></thead>
        <tbody>
          {#each summary.vitals as row (row.name)}
            <tr>
              <td>{row.name}</td>
              <td class="right">{vital(row.p75, row.unit)}</td>
              <td class="right">{fmtNumber(row.views)} of {fmtNumber(row.total_views)}</td>
              <td class="right">{fmtNumber(row.total_views - row.supported_views)}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  </section>
  <section class="card">
    <header><h2>Slowest requests</h2><span class="sub">by p75 duration</span></header>
    {#if !summary.resources.length}
      <EmptyState state="empty" title="No requests in the last {current.range}" />
    {:else}
      <div class="tablewrap flat" role="region" aria-label="Slowest requests" tabindex="-1">
        <table>
          <thead><tr><th>Request</th><th class="right">Count</th><th class="right">Failures</th><th class="right">p75</th></tr></thead>
          <tbody>
            {#each summary.resources as row (`${row.method} ${row.url}`)}
              <tr>
                <td><span class="method">{row.method}</span> {row.url}</td>
                <td class="right">{fmtNumber(row.count)}</td>
                <td class="right" class:bad={row.failures > 0}>{fmtNumber(row.failures)}</td>
                <td class="right">{duration(row.p75_ms)}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
  </section>
{/snippet}

<Drawer open={!!data.timeline} title="Session {fmtShortId(current.session ?? '')}" width="720px" onclose={() => goto(closed, { keepFocus: true, noScroll: true })}>
  {#if data.timeline?.problem}
    <EmptyState state={denied(data.timeline.problem) ? 'denied' : 'error'} problem={data.timeline.problem} />
  {:else if data.timeline?.value}
    {@const events = data.timeline.value.events}
    <p class="sub mono">{data.timeline.value.session_id}</p>
    <ol class="timeline" aria-label="Session timeline">
      {#each events as stored (stored.event.event_id)}
        {@const event = stored.event}
        <li data-kind={event.kind}>
          <span class="at">{offset(event.client_time, events[0].event.client_time)}</span>
          <span class="kind">{event.kind.replace('_', ' ')}</span>
          <span class="detail">
            {#if event.kind === 'view'}
              <b>{event.view.name}</b> {event.view.loading_type === 'initial' ? 'page load' : 'route change'}
            {:else if event.kind === 'resource'}
              <span class="method">{event.resource.method}</span> {event.resource.url}
              · {event.resource.status_code ?? event.resource.outcome} · {duration(event.resource.duration_ms)}
              {#if event.resource.trace_id}· <a href={traceHref(event.resource.trace_id)}>Trace {fmtShortId(event.resource.trace_id)}</a>{/if}
            {:else if event.kind === 'error'}
              <a href={href({ session: undefined, error: event.event_id })}><b>{event.error.type}</b></a> {event.error.message}
            {:else if event.kind === 'action'}
              <b>{event.action.name}</b>{#if event.action.duration_ms != null} · {duration(event.action.duration_ms)}{/if}
            {:else if event.kind === 'long_task'}
              {duration(event.long_task.duration_ms)}
            {:else if event.kind === 'vital'}
              <b>{event.vital.name}</b> {vital(event.vital.value, event.vital.unit)}
            {/if}
          </span>
        </li>
      {/each}
    </ol>
  {/if}
</Drawer>

<Drawer open={!!data.error} title="Error" width="720px" onclose={() => goto(closed, { keepFocus: true, noScroll: true })}>
  {#if data.error?.problem}
    <EmptyState state={denied(data.error.problem) ? 'denied' : 'error'} problem={data.error.problem} />
  {:else if data.error?.value}
    {@const detail = data.error.value}
    {@const mapping = MAPPING[detail.mapping.status]}
    {#if detail.event.event.kind === 'error'}
      {@const error = detail.event.event.error}
      <div class="error">
        <p class="what"><b>{error.type}</b> <span>{error.message}</span></p>
        <p class="sub">{fmtInstant(parseInstant(detail.event.event.client_time))} · release {detail.event.release} · {detail.event.environment} · <a href={href({ error: undefined, session: detail.event.event.session_id })}>session {fmtShortId(detail.event.event.session_id)}</a></p>
        <p class="mapping"><span class="pill {mapping.tone}" data-testid="rum-mapping">{mapping.word}</span> {mapping.why}</p>
        {#if detail.mapping.frames?.length}
          <div class="tablewrap" role="region" aria-label="Original frames" tabindex="-1">
            <table>
              <thead><tr><th>Original</th><th>Minified</th></tr></thead>
              <tbody>
                {#each detail.mapping.frames as frame, index (index)}
                  <tr>
                    <td>{#if frame.original}{frame.original.function ?? '(anonymous)'} <span class="sub">{frame.original.file}:{frame.original.line}:{frame.original.column}</span>{:else}<span class="sub">Not mapped</span>{/if}</td>
                    <td><span class="sub">{frame.minified.file}:{frame.minified.line}:{frame.minified.column}</span></td>
                  </tr>
                {/each}
              </tbody>
            </table>
          </div>
        {:else if detail.mapping.status === 'resolved' && !detail.mapping.source_access}
          <p class="note" data-testid="rum-source-hidden">Original frames need source access. Ask a tenant administrator for a role with <code>rum_source:read</code>.</p>
        {/if}
        {#if error.stack}
          <h3>Stack as reported</h3>
          <pre class="code">{error.stack}</pre>
        {/if}
      </div>
    {/if}
  {/if}
</Drawer>

<style>
  .work {
    display: flex;
    flex-direction: column;
    gap: 16px;
    padding: 20px 24px 32px;
    min-width: 0;
  }
  .pagehead h1 {
    margin: 0;
    font-size: 26px;
    line-height: 1.2;
    font-weight: var(--weight-strong);
  }
  .pagehead p {
    margin: 4px 0 0;
    color: var(--muted);
    font-size: 14px;
  }
  .tabs {
    display: flex;
    max-width: 100%;
    overflow-x: auto;
    border-bottom: 1px solid var(--border);
  }
  .tabs a {
    padding: 10px 14px;
    color: var(--muted);
    font: 13px var(--font-mono);
    text-decoration: none;
    white-space: nowrap;
  }
  .tabs a[aria-current='page'] {
    box-shadow: inset 0 -2px 0 var(--declare);
    color: var(--text);
  }
  .toolbar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px 12px;
  }
  .seg {
    display: inline-flex;
    overflow: hidden;
    border: 1px solid var(--border);
    border-radius: var(--r);
  }
  .more {
    padding: 6px 12px;
    border: 1px solid var(--border);
    border-radius: 6px;
    background: none;
    color: var(--muted);
    font-size: 13px;
    cursor: pointer;
  }
  .seg a {
    padding: 6px 12px;
    border-left: 1px solid var(--border);
    color: var(--muted);
    font-size: 13px;
    text-decoration: none;
  }
  .seg a:first-child {
    border-left: 0;
  }
  .seg a[aria-current='true'] {
    background: var(--declare-soft);
    box-shadow: inset 0 -2px 0 var(--selected-border);
    color: var(--text);
    font-weight: var(--weight-strong);
  }
  .setup,
  .sampled,
  .sub {
    color: var(--muted);
    font-size: 12px;
  }
  .setup b {
    color: var(--text);
    font: 12px var(--font-mono);
  }
  .apps {
    margin: 0;
    padding-left: 20px;
  }
  .card {
    border: 1px solid var(--border);
    border-radius: var(--r);
    background: var(--surface);
  }
  .card > header {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 4px 12px;
    padding: 14px 20px;
    border-bottom: 1px solid var(--border-soft);
  }
  .card h2 {
    margin: 0;
    font-size: 16px;
    font-weight: var(--weight-strong);
  }
  .tablewrap {
    overflow-x: auto;
    border: 1px solid var(--border);
    border-radius: var(--r);
    background: var(--surface);
  }
  .tablewrap.flat {
    border: 0;
    border-radius: 0;
  }
  table {
    width: 100%;
    border-collapse: collapse;
    font: 12px var(--font-mono);
  }
  th {
    padding: 10px 16px;
    border-bottom: 1px solid var(--border);
    color: var(--muted);
    font-size: 11px;
    font-weight: 400;
    letter-spacing: 0.04em;
    text-align: left;
    text-transform: uppercase;
    white-space: nowrap;
  }
  td {
    padding: 10px 16px;
    border-bottom: 1px solid var(--border-soft);
    color: var(--text);
  }
  tr:last-child td {
    border-bottom: 0;
  }
  .right {
    text-align: right;
  }
  .bad {
    color: var(--danger);
  }
  .what b {
    font-family: var(--font-mono);
  }
  .what span {
    overflow-wrap: anywhere;
  }
  .method {
    color: var(--muted);
  }
  .mono {
    font-family: var(--font-mono);
  }
  .timeline {
    display: grid;
    margin: 0;
    padding: 0;
    list-style: none;
    font: 12px var(--font-mono);
  }
  .timeline li {
    display: grid;
    grid-template-columns: 72px 80px minmax(0, 1fr);
    gap: 8px;
    padding: 8px 0;
    border-top: 1px solid var(--border-soft);
  }
  .timeline li[data-kind='error'] .kind {
    color: var(--danger);
  }
  .at,
  .kind {
    color: var(--muted);
  }
  .detail {
    overflow-wrap: anywhere;
  }
  .error {
    display: grid;
    gap: 12px;
  }
  .error p {
    margin: 0;
  }
  .error h3 {
    margin: 4px 0 0;
    font-size: 13px;
    font-weight: var(--weight-strong);
  }
  .pill {
    display: inline-flex;
    padding: 1px 8px;
    border: 1px solid var(--border);
    border-left-width: 2px;
    border-radius: var(--r);
    background: var(--surface);
    font-size: 12px;
  }
  .pill.ok {
    border-left-color: var(--ok);
  }
  .pill.warn {
    border-left-color: var(--warn);
  }
  .pill.info {
    border-left-color: var(--declare);
  }
  .pill.off {
    color: var(--muted);
  }
  .note {
    padding: 12px 16px;
    border: 1px solid var(--border);
    border-left: 2px solid var(--warn);
    border-radius: var(--r);
    font-size: 13px;
  }
  .code {
    margin: 0;
    overflow-x: auto;
    padding: 12px 14px;
    border: 1px solid var(--border);
    background: var(--nav-surface);
    color: var(--text);
    font: 12px/1.7 var(--font-mono);
    white-space: pre;
  }
  @media (max-width: 767px) {
    .work {
      padding: 16px;
    }
  }
</style>
