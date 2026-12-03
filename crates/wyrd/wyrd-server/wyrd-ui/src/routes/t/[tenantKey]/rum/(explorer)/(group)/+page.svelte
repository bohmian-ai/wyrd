<!--
  Browser: what people's browsers recorded for one RUM application over one
  resolved ingestion-time window. Sessions page fifty at a time and open
  their timeline; error groups of an exact type and message open their
  occurrences, and an occurrence opens its error with its stack mapping;
  Performance shows each view's latest vitals, slow pages and requests. The
  application, window, view, list pages, group and open drawer live in the
  URL, so every page, tab and drill-down reads the same window; every number
  is the server's.
-->
<script lang="ts">
  import type { Snippet } from 'svelte';
  import { goto } from '$app/navigation';
  import { Drawer, EmptyState, LineChart, fmtDuration, fmtInstant, fmtNumber, fmtShortId, parseInstant } from 'wyrd-ai-ui';
  import { bucketWidth } from 'wyrd-ai-ui/loaders';
  import type { CardTypes } from 'wyrd-ai';
  import { RUM_RANGES, RUM_TABS, rumHref, rumWindow, type RumPerformanceShown, type RumRangeKey, type RumState, type RumTab } from '$lib/rum-host';
  import type { WyrdProblem } from '$lib/server/problem';
  import type { PageProps } from './$types';

  let { data }: PageProps = $props();
  const base = $derived(`/t/${encodeURIComponent(data.tenant.key)}`);
  const view = $derived(data.view);
  const app = $derived(view.app ?? data.application?.name);
  /** The URL of `next` within this application and window, on this tab unless `next` names another. */
  const at = (next: Partial<RumState>) => rumHref(base, { app, range: view.range, from: view.from, to: view.to, tab: view.tab, ...next });
  /** The list position and group a drawer opens over, and returns to when it closes. */
  const under = $derived<Partial<RumState>>({ page: view.page, cursor: view.cursor, ...data.group });
  const closed = $derived(at(under));
  /** Go to `next` over a window resolved now: a new application, range or refresh starts the list over and closes everything open. */
  const fresh = (next: Partial<RumState>) => {
    const range = next.range ?? view.range;
    return goto(rumHref(base, { app, tab: view.tab, page: view.page, ...next, range, ...rumWindow(range, Date.now()) }));
  };

  const TAB_LABELS: Record<RumTab, string> = { sessions: 'Sessions', errors: 'Errors', performance: 'Performance' };
  const MAPPING: Record<CardTypes.RumMappingStatus, { word: string; tone: string; why: string }> = {
    resolved: { word: 'Resolved', tone: 'ok', why: 'An uploaded source map matched this release and file.' },
    pending: { word: 'Pending', tone: 'info', why: 'Resolution is waiting to run.' },
    unmatched: { word: 'Unmatched', tone: 'warn', why: 'No uploaded source map matches this release and file yet; a late upload resolves it.' },
    unavailable: { word: 'Unavailable', tone: 'warn', why: 'The matching source map was deleted or expired.' },
    not_applicable: { word: 'No stack', tone: 'off', why: 'This error carried no stack to map.' }
  };
  const VITALS: readonly CardTypes.RumVitalName[] = ['LCP', 'INP', 'CLS'];
  const TRENDS = { LCP: 'lcp_trend', INP: 'inp_trend', CLS: 'cls_trend' } as const;

  /** Browser-measured milliseconds, whole. */
  const duration = (ms: number) => fmtDuration(Math.round(ms));
  /** A sampling rate as a percentage. */
  const rate = (value: number) => `${fmtNumber(value * 100)}%`;
  /** A vital's value in its unit; no measurement is Unknown, never zero. */
  const vital = (value: number | null | undefined, unit: CardTypes.RumVitalUnit) => (value == null ? 'Unknown' : unit === 'ms' ? duration(value) : fmtNumber(value));
  /** A browser instant. */
  const instant = (at: string) => fmtInstant(parseInstant(at));
  /** The vital `name`'s unit. */
  const unitOf = (name: CardTypes.RumVitalName): CardTypes.RumVitalUnit => (name === 'CLS' ? 'unitless' : 'ms');

  /**
   * One slot per trend bucket of the window, anchored at its start as the
   * server bins them, so a bucket nothing was measured in is a gap at its
   * own time rather than a zero or a wider neighbour.
   */
  function slots(points: readonly CardTypes.RumVitalPoint[]) {
    const window = { from: view.from ?? '', to: view.to ?? '' };
    const width = bucketWidth(window);
    const start = Date.parse(window.from);
    const count = Math.max(1, Math.ceil((Date.parse(window.to) - start) / width));
    const x = Array.from({ length: count }, (_, index) => start + index * width);
    const values: (number | null)[] = x.map(() => null);
    for (const point of points) {
      const index = Math.round((parseInstant(point.at) - start) / width);
      if (index >= 0 && index < count) values[index] = point.p75 ?? null;
    }
    return { x, values };
  }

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
  const traceHref = (trace: string) => `${base}/observe?${new URLSearchParams({ trace, from: view.from ?? '', to: view.to ?? '' })}`;
  /** Whether `problem` is an authorization refusal rather than a failure. */
  const denied = (problem: { status: number }) => problem.status === 403;
</script>

<svelte:head><title>Browser · Observe · {data.tenant.name} · Wyrd</title></svelte:head>
<header class="obs-top">
  <p class="obs-crumbs"><span>{data.tenant.name}</span> / <a href="{base}/observe/overview">Observe</a> / <strong>Browser</strong></p>
  <nav class="obs-tabs" aria-label="Signal">
    <a href="{base}/observe/overview">Overview</a>
    <a href="{base}/observe?signal=logs">Logs</a>
    <a href="{base}/observe?signal=metrics">Metrics</a>
    <a href="{base}/observe">Traces</a>
    <a href="{base}/rum" aria-current="page">Browser</a>
    <a href="{base}/observe/dashboards">Dashboards</a>
  </nav>
</header>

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
    <EmptyState state="empty" title="No application named {view.app}" detail="It was deleted or never registered. Pick one of this tenant's applications below." />
    <ul class="apps">{#each data.applications.value.applications as each (each.name)}<li><a href={at({ app: each.name, tab: 'sessions' })}>{each.name}</a></li>{/each}</ul>
  {:else}
    <nav class="tabs" aria-label="Browser views">
      {#each RUM_TABS as tab (tab)}<a href={at({ tab })} aria-current={view.tab === tab ? 'page' : undefined}>{TAB_LABELS[tab]}</a>{/each}
    </nav>
    <div class="toolbar">
      <label class="sr-only" for="rum-app">Application</label>
      <select id="rum-app" class="app-input" value={data.application.name} onchange={(event) => fresh({ app: event.currentTarget.value, page: undefined })}>
        {#each listed as each (each.name)}<option value={each.name}>{each.name}</option>{/each}
        {#if !listed.some((each) => each.name === data.application?.name)}<option value={data.application.name}>{data.application.name}</option>{/if}
      </select>
      {#if next}<button type="button" class="more" onclick={more} disabled={loadingMore}>More applications</button>{/if}
      <div class="seg" role="group" aria-label="Range">
        {#each Object.keys(RUM_RANGES) as key (key)}<button type="button" aria-pressed={view.range === key} onclick={() => fresh({ range: key as RumRangeKey })}>{key}</button>{/each}
      </div>
      <button type="button" class="more" onclick={() => fresh({})}>Refresh</button>
      <span class="setup" data-testid="rum-window">Received {view.from ? instant(view.from) : ''} – {view.to ? instant(view.to) : ''}</span>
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

{#snippet pager(label: string, current: string | undefined, following: string | null | undefined, href: (cursor: string | undefined) => string)}
  {#if current || following}
    <nav class="pager" aria-label="{label} pages">
      {#if current}<a href={href(undefined)}>First page</a>{/if}
      {#if following}<a href={href(following)}>Next 50</a>{/if}
    </nav>
  {/if}
{/snippet}

{#snippet sessions(list: CardTypes.RumSessionList)}
  {#if view.page}
    <p class="filter" data-testid="rum-page-filter">Sessions that viewed <b>{view.page}</b>, with every event they recorded · <a href={at({})}>Clear filter</a></p>
  {/if}
  {#if !list.sessions.length}
    <EmptyState state="empty" title="No sessions in this window" detail="Sessions appear once the application's relay delivers browser batches." />
  {:else}
    <p class="sub">Activity received in this window, latest first. First and last seen are the session's observed events here, not its whole lifetime.</p>
    <div class="tablewrap" role="region" aria-label="Sessions" tabindex="-1">
      <table>
        <thead><tr><th>Session</th><th>First seen</th><th>Last seen</th><th class="right">Observed</th><th class="right">Views</th><th class="right">Events</th><th class="right">Errors</th><th>Release</th><th>Environment</th><th class="right">Sampled at</th></tr></thead>
        <tbody>
          {#each list.sessions as row (row.session_id)}
            <tr>
              <td><a href={at({ page: view.page, cursor: view.cursor, session: row.session_id })} title={row.session_id}>{fmtShortId(row.session_id)}</a></td>
              <td>{instant(row.first_seen)}</td>
              <td>{instant(row.last_seen)}</td>
              <td class="right">{duration(parseInstant(row.last_seen) - parseInstant(row.first_seen))}</td>
              <td class="right">{fmtNumber(row.views)}</td>
              <td class="right">{fmtNumber(row.events)}</td>
              <td class="right" class:bad={row.errors > 0}>{fmtNumber(row.errors)}</td>
              <td>{row.release}</td>
              <td>{row.environment}</td>
              <td class="right">{rate(row.sample_rate)}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}
  {@render pager('Sessions', view.cursor, list.next_cursor, (cursor) => at({ page: view.page, cursor }))}
{/snippet}

{#snippet errors(list: CardTypes.RumErrorGroupList)}
  {#if !list.groups.length}
    <EmptyState state="empty" title="No errors in this window" />
  {:else}
    <p class="sub">Errors of the exact same type and message, most occurrences first. Affected sessions are an estimate.</p>
    <div class="tablewrap" role="region" aria-label="Errors" tabindex="-1">
      <table>
        <thead><tr><th>Error</th><th class="right">Occurrences</th><th class="right">Sessions (est.)</th><th>Last received</th></tr></thead>
        <tbody>
          {#each list.groups as group (`${group.type}\u0000${group.message}`)}
            {@const open = data.group?.error_type === group.type && data.group?.message === group.message}
            <tr aria-current={open ? 'true' : undefined}>
              <td class="what"><a href={at({ cursor: view.cursor, error_type: group.type, message: group.message })}><b>{group.type}</b></a> <span>{group.message}</span></td>
              <td class="right">{fmtNumber(group.occurrences)}</td>
              <td class="right" title="Estimated distinct sessions">~{fmtNumber(group.sessions_estimate)}</td>
              <td>{instant(group.last_seen)}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {/if}
  {@render pager('Errors', view.cursor, list.next_cursor, (cursor) => at({ cursor }))}
  {#if data.group}
    {@const group = data.group}
    <section class="card" aria-label="Occurrences">
      <header><h2>Occurrences</h2><span class="sub what"><b>{group.error_type}</b> {group.message}</span><a class="close" href={at({ cursor: view.cursor })}>Close</a></header>
      {#if data.occurrences?.problem}
        <EmptyState state={denied(data.occurrences.problem) ? 'denied' : 'error'} problem={data.occurrences.problem} />
      {:else if data.occurrences?.value}
        {@const page = data.occurrences.value}
        {#if !page.occurrences.length}
          <EmptyState state="empty" title="No occurrences in this window" />
        {:else}
          <div class="tablewrap flat" role="region" aria-label="Occurrence list" tabindex="-1">
            <table>
              <thead><tr><th>Received</th><th>Browser time</th><th>Session</th><th>Release</th><th>Environment</th></tr></thead>
              <tbody>
                {#each page.occurrences as each (each.event_id)}
                  <tr>
                    <td><a href={at({ ...under, error: each.event_id })}>{instant(each.ingested_at)}</a></td>
                    <td>{instant(each.client_time)}</td>
                    <td><a href={at({ ...under, session: each.session_id })} title={each.session_id}>{fmtShortId(each.session_id)}</a></td>
                    <td>{each.release}</td>
                    <td>{each.environment}</td>
                  </tr>
                {/each}
              </tbody>
            </table>
          </div>
        {/if}
        {@render pager('Occurrences', group.occurrence_cursor, page.next_cursor, (occurrence_cursor) => at({ cursor: view.cursor, ...group, occurrence_cursor }))}
      {/if}
    </section>
  {/if}
{/snippet}

{#snippet panel(title: string, sub: string, problem: WyrdProblem | undefined, body: Snippet)}
  <section class="card" aria-label={title}>
    <header><h2>{title}</h2><span class="sub">{sub}</span></header>
    {#if problem}
      <div class="pad"><EmptyState state={denied(problem) ? 'denied' : 'error'} {problem} /></div>
    {:else}
      {@render body()}
    {/if}
  </section>
{/snippet}

{#snippet performance(summary: RumPerformanceShown)}
  {@const failed = (section: CardTypes.RumPerformanceSection) => summary.problems.find((each) => each.section === section)?.problem}
  {@const sampling = summary.sampling}
  {#if sampling?.min_sample_rate != null && sampling.max_sample_rate != null}
    <p class="sampled" data-testid="rum-sampled">
      Sampled at {sampling.min_sample_rate === sampling.max_sample_rate ? rate(sampling.min_sample_rate) : `${rate(sampling.min_sample_rate)}–${rate(sampling.max_sample_rate)}`} of sessions; counts are recorded samples, not total traffic.
    </p>
  {:else if failed('sampling')}
    <p class="sampled" data-testid="rum-sampled">Sampling unknown: {failed('sampling')?.code}</p>
  {/if}
  {#snippet tiles()}
    <div class="tiles">
      {#each VITALS as name (name)}
        {@const tile = summary.vitals?.find((each) => each.name === name)}
        <div class="tile" data-testid="rum-vital-{name}">
          <span class="k">{name} p75</span>
          <span class="v">{vital(tile?.p75, unitOf(name))}</span>
          <span class="k">{fmtNumber(tile?.measured_views ?? 0)} measured views</span>
        </div>
      {/each}
    </div>
  {/snippet}
  {@render panel('Web Vitals', "p75 of each view's latest sample in this window", failed('vitals'), tiles)}
  <div class="grid3">
    {#each VITALS as name (name)}
      {@const trend = summary[TRENDS[name]]}
      {#snippet chart()}
        {#if !trend?.length}
          <div class="pad"><EmptyState state="empty" title="No {name} measured in this window" /></div>
        {:else}
          {@const plotted = slots(trend)}
          <div class="pad"><LineChart label="{name} p75" x={plotted.x} series={[{ label: 'p75', values: plotted.values }]} xFormat={fmtInstant} yFormat={(value) => vital(value, unitOf(name))} unit={unitOf(name) === 'ms' ? 'ms' : 'score'} height={140} /></div>
        {/if}
      {/snippet}
      {@render panel(`${name} trend`, 'p75 per bucket received', failed(TRENDS[name]), chart)}
    {/each}
  </div>
  {#snippet pages()}
    {#if !summary.pages?.length}
      <div class="pad"><EmptyState state="empty" title="No views in this window" /></div>
    {:else}
      <div class="tablewrap flat" role="region" aria-label="Slow page list" tabindex="-1">
        <table>
          <thead><tr><th>Page</th><th class="right">Views</th><th class="right">LCP p75</th><th class="right">INP p75</th><th class="right">CLS p75</th></tr></thead>
          <tbody>
            {#each summary.pages as row (row.page)}
              <tr>
                <td><a href={at({ tab: 'sessions', page: row.page })}>{row.page}</a></td>
                <td class="right">{fmtNumber(row.views)}</td>
                <td class="right">{vital(row.lcp_p75_ms, 'ms')} <span class="sub">· {fmtNumber(row.lcp_views)}</span></td>
                <td class="right">{vital(row.inp_p75_ms, 'ms')} <span class="sub">· {fmtNumber(row.inp_views)}</span></td>
                <td class="right">{vital(row.cls_p75, 'unitless')} <span class="sub">· {fmtNumber(row.cls_views)}</span></td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
  {/snippet}
  {@render panel('Slowest pages', 'top ten by LCP p75 · views that started in this window, with measured views', failed('pages'), pages)}
  {#snippet resources()}
    {#if !summary.resources?.length}
      <div class="pad"><EmptyState state="empty" title="No requests in this window" /></div>
    {:else}
      <div class="tablewrap flat" role="region" aria-label="Slow request list" tabindex="-1">
        <table>
          <thead><tr><th>Request</th><th class="right">Count</th><th class="right">Failures</th><th class="right">Failure rate</th><th class="right">p75</th></tr></thead>
          <tbody>
            {#each summary.resources as row (`${row.method} ${row.url}`)}
              <tr>
                <td><span class="method">{row.method}</span> {row.url}</td>
                <td class="right">{fmtNumber(row.requests)}</td>
                <td class="right" class:bad={row.failures > 0}>{fmtNumber(row.failures)}</td>
                <td class="right">{fmtNumber(row.failure_percent)}%</td>
                <td class="right">{row.p75_ms == null ? 'Unknown' : duration(row.p75_ms)}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
  {/snippet}
  {@render panel('Slowest requests', 'top ten by p75 duration · failed means no response or status 500 or more', failed('resources'), resources)}
{/snippet}

<Drawer open={!!data.timeline} title="Session {fmtShortId(data.drawer.session ?? '')}" width="720px" onclose={() => goto(closed, { keepFocus: true, noScroll: true })}>
  {#if data.timeline?.problem}
    <EmptyState state={denied(data.timeline.problem) ? 'denied' : 'error'} problem={data.timeline.problem} />
  {:else if data.timeline?.value}
    {@const timeline = data.timeline.value}
    <p class="sub mono">{timeline.session_id}</p>
    <p class="sub">Events received in this window, in the order the browser recorded them.</p>
    <ol class="timeline" aria-label="Session timeline">
      {#each timeline.events as stored (stored.event.event_id)}
        {@const event = stored.event}
        <li data-kind={event.kind}>
          <span class="at">{instant(event.client_time).slice(11, 16)}</span>
          <span class="kind">{event.kind.replace('_', ' ')}</span>
          <span class="detail">
            {#if event.kind === 'view'}
              <b>{event.view.name}</b> {event.view.loading_type === 'initial' ? 'page load' : 'route change'}
            {:else if event.kind === 'resource'}
              <span class="method">{event.resource.method}</span> {event.resource.url}
              · {event.resource.status_code ?? event.resource.outcome} · {duration(event.resource.duration_ms)}
              {#if event.resource.trace_id}· <a href={traceHref(event.resource.trace_id)}>Trace {fmtShortId(event.resource.trace_id)}</a>{/if}
            {:else if event.kind === 'error'}
              <a href={at({ ...under, error: event.event_id })}><b>{event.error.type}</b></a> {event.error.message}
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
    {@render pager('Timeline', data.drawer.event_cursor, timeline.next_cursor, (event_cursor) => at({ ...under, session: timeline.session_id, event_cursor }))}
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
        <p class="sub">{instant(detail.event.event.client_time)} · release {detail.event.release} · {detail.event.environment} · <a href={at({ ...under, session: detail.event.event.session_id })}>session {fmtShortId(detail.event.event.session_id)}</a></p>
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
  .seg button {
    padding: 6px 12px;
    border: 0;
    border-left: 1px solid var(--border);
    background: none;
    color: var(--muted);
    font-size: 13px;
    cursor: pointer;
  }
  .seg button:first-child {
    border-left: 0;
  }
  .seg button[aria-pressed='true'] {
    background: var(--declare-soft);
    box-shadow: inset 0 -2px 0 var(--selected-border);
    color: var(--text);
    font-weight: var(--weight-strong);
  }
  .pager {
    display: flex;
    gap: 16px;
    font-size: 13px;
  }
  .filter {
    margin: 0;
    font-size: 13px;
  }
  .card > header .close {
    margin-left: auto;
    font-size: 13px;
  }
  .pad {
    padding: 14px 20px;
  }
  .tiles {
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: 12px;
    padding: 14px 20px;
  }
  .tile {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .tile .v {
    font-size: 22px;
    font-weight: var(--weight-strong);
  }
  .tile .k {
    color: var(--muted);
    font-size: 12px;
  }
  .grid3 {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(260px, 1fr));
    gap: 16px;
  }
  tr[aria-current='true'] td {
    background: var(--declare-soft);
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
  .obs-top {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px 48px;
    min-height: 58px;
    box-sizing: border-box;
    padding: 0 24px;
    border-bottom: 1px solid var(--border);
  }
  .obs-crumbs {
    margin: 0;
    color: var(--muted);
    font: 13px var(--font-sans);
  }
  .obs-crumbs strong {
    color: var(--text);
    font-weight: var(--weight-strong);
  }
  .obs-crumbs a {
    color: var(--declare);
    text-decoration: none;
  }
  .obs-crumbs a:hover {
    text-decoration: underline;
  }
  .obs-tabs {
    display: flex;
    align-self: stretch;
    max-width: 100%;
    overflow-x: auto;
  }
  .obs-tabs a {
    display: flex;
    align-items: center;
    padding: 0 14px;
    border-bottom: 2px solid transparent;
    color: var(--muted);
    font: 500 13px var(--font-sans);
    text-decoration: none;
    white-space: nowrap;
  }
  .obs-tabs a:hover {
    color: var(--text);
  }
  .obs-tabs a[aria-current='page'] {
    border-bottom-color: var(--declare);
    color: var(--text);
    font-weight: var(--weight-strong);
  }
  @media (max-width: 767px) {
    .work {
      padding: 16px;
    }
  }
</style>
