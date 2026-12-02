<!--
  Settings → Usage: what this workspace sends Wyrd to store in a calendar month, counted once when it is
  accepted, with retained storage reported apart. The server sums every day and source; this page lays the
  answer out. Days not counted yet, before accounting started, or past history retention show no value,
  never zero. Stored bytes are the server's measure; the accepted data they hold and the compression are
  not measured, never inferred. Plans, allowances and charges are not part of this page.
-->
<script lang="ts">
  import { niceTop, StackedBars, type StackedSeries } from 'wyrd-ai-ui';
  import { page } from '$app/state';
  import { guidance } from '$lib/Entry.svelte';
  import type { UsageSource } from './+page.server';
  import type { PageProps } from './$types';

  let { data }: PageProps = $props();
  const DAY = 86_400_000;
  const LABELS: Record<UsageSource, [string, string]> = {
    traces: ['Traces', 'Spans accepted by trace ingest'],
    logs: ['Logs', 'Log records accepted by ingest'],
    metrics: ['Metrics', 'Metric points accepted by ingest'],
    verification: ['Verification evidence', 'Evidence that verification runs retain'],
    gateway: ['Gateway capture', 'Prompts and responses LLM Gateway captures'],
    custom_data: ['Custom data', 'Rows appended to your own Bifrost tables'],
    other_managed: ['Other managed data', 'Other rows Wyrd stores for this workspace']
  };
  const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
  const int = new Intl.NumberFormat('en-US', { maximumFractionDigits: 0 });
  const two = new Intl.NumberFormat('en-US', { minimumFractionDigits: 2, maximumFractionDigits: 2 });
  const one = new Intl.NumberFormat('en-US', { maximumFractionDigits: 1 });
  const pad = (n: number) => String(n).padStart(2, '0');
  /** Decimal gigabytes: 1 GB = 1,000,000,000 bytes. */
  const gb = (n: number) => `${two.format(n / 1e9)} GB`;
  const bytes = (n: number) => `${int.format(n)} bytes`;
  const pct = (n: number) => `${one.format(n * 100)}%`;
  const day = (ms: number) => `${new Date(ms).getUTCDate()} ${MONTHS[new Date(ms).getUTCMonth()]}`;
  const instant = (ms: number) => {
    const d = new Date(ms);
    return `${d.getUTCDate()} ${MONTHS[d.getUTCMonth()]} ${d.getUTCFullYear()}, ${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())} UTC`;
  };
  const ago = (ms: number) => {
    const minutes = Math.max(0, Math.floor((data.now - ms) / 60_000));
    if (minutes < 60) return `${minutes} min ago`;
    return minutes < 1440 ? `${Math.floor(minutes / 60)} h ago` : `${Math.floor(minutes / 1440)} d ago`;
  };
  const monthName = (start: number) => new Date(start).toLocaleString('en-US', { month: 'long', year: 'numeric', timeZone: 'UTC' });

  const here = (params: Record<string, string | null>) => {
    const next = new URL(page.url);
    for (const [key, value] of Object.entries(params)) {
      if (value === null) next.searchParams.delete(key);
      else next.searchParams.set(key, value);
    }
    return `${next.pathname}${next.search}`;
  };
  const p = $derived(data.period);
  const report = $derived(data.report);
  const view = $derived(page.url.searchParams.get('view') === 'table' ? 'table' : 'chart');
  /** Sources the chart legend hides; kept here so Table then Chart keeps the selection. */
  let hidden = $state<ReadonlySet<string>>(new Set());
  const open = $derived(data.now < p.end);
  const days = $derived(Array.from({ length: Math.round((p.end - p.start) / DAY) }, (_, d) => p.start + d * DAY));
  const partial = $derived(open ? Math.floor((data.now - p.start) / DAY) : -1);
  /** The first instant with a value: accounting start or history retention, whichever is later. */
  const counted = $derived(report ? Math.max(Date.parse(report.accounting_start), Date.parse(report.retained_from)) : Infinity);
  const values = $derived.by(() => {
    const byDay = new Map(report?.buckets.map((bucket) => [`${Date.parse(bucket.start)}|${bucket.source}`, bucket.bytes]));
    return (source: UsageSource) => days.map((start) => (start >= data.now || start + DAY <= counted ? null : (byDay.get(`${start}|${source}`) ?? 0)));
  });
  const totals = $derived(report?.totals ?? []);
  /** Every server source, in the server's order: the chart, tables and CSV never regroup them. */
  const series = $derived<StackedSeries[]>(totals.map(({ source }) => ({ key: source, label: LABELS[source][0], values: values(source) })));
  const dayTotal = (d: number) => series.reduce((sum, s) => sum + (s.values[d] ?? 0), 0);
  const scale = $derived.by(() => {
    const top = niceTop(Math.max(0, ...days.map((_, d) => dayTotal(d))));
    return top >= 1e9 ? ([1e9, 'GB'] as const) : top >= 1e6 ? ([1e6, 'MB'] as const) : top >= 1e3 ? ([1e3, 'kB'] as const) : ([1, 'bytes'] as const);
  });
  const axis = (v: number) => one.format(v / scale[0]);
  const csv = $derived.by(() => {
    const lines = ['date_utc,source,accepted_bytes', ...(report?.buckets ?? []).map((b) => `${b.start.slice(0, 10)},${b.source},${b.bytes}`)];
    return `data:text/csv;charset=utf-8,${encodeURIComponent(`${lines.join('\n')}\n`)}`;
  });
  const fresh = $derived(report?.freshness);
  const through = $derived(fresh ? (fresh.oldest_pending_at ?? fresh.last_projected_at) : null);
</script>

<svelte:head><title>Usage · {data.tenant.name} · Wyrd</title></svelte:head>
<header class="pagehead">
  <div>
    <h1>Usage</h1>
    <p>What {data.tenant.name} sends Wyrd to store, counted once when Wyrd accepts it.</p>
  </div>
  {#if report}<div class="actions"><a class="app-control" href={csv} download="{data.tenant.key}-usage-{p.key}.csv" data-testid="usage-csv">Export CSV</a></div>{/if}
</header>

<div class="toolbar">
  <nav class="seg" aria-label="Billing period">
    {#each data.periods as q, i (q.key)}
      <a href={here({ period: i === 0 ? null : q.key })} aria-current={q.key === p.key ? 'true' : undefined}>{monthName(q.start)}</a>
    {/each}
  </nav>
  <span class="freshness" data-testid="usage-freshness">
    <span>{day(p.start)} – {day(p.end - 1)} {new Date(p.start).getUTCFullYear()}, UTC</span>
    {#if report && fresh}
      {#if open}
        {#if through && fresh.last_projected_at}<span>Counted through {instant(Date.parse(through))} · updated {ago(Date.parse(fresh.last_projected_at))}</span>
        {:else}<span>Not counted yet</span>{/if}
      {:else}<span>Closed period</span>{/if}
      {#if fresh.pending_summaries > 0}<span data-testid="usage-pending">{int.format(fresh.pending_summaries)} {fresh.pending_summaries === 1 ? 'summary' : 'summaries'} still being counted</span>{/if}
      {#if counted > p.start}<span>Counted from {instant(counted)}</span>{/if}
    {/if}
  </span>
</div>

{#if data.problem}
  <div class="app-problem" role="alert" data-state={data.problem.status === 403 ? 'unauthorized' : 'unavailable'} data-testid="usage-problem">
    {#if data.problem.status === 403}
      <strong>⊘ You can't read usage in this workspace</strong>
      <p>Reading usage needs the usage:read permission. Ask a workspace administrator to grant it.</p>
    {:else}
      <strong>✕ Usage is unavailable</strong>
      <p>{guidance(data.problem)} Usage is not shown as zero while it cannot be read.</p>
    {/if}
    <code>{data.problem.code}</code>
  </div>
{:else if report}
  <section class="card" aria-labelledby="ingress-title">
    <header>
      <h2 id="ingress-title">Accepted ingress</h2>
      <span class="total"><b data-testid="usage-total">{gb(report.total_bytes)}</b> <span class="muted mono">{bytes(report.total_bytes)}</span></span>
      {#if report.provisional}<span class="pill info" data-testid="usage-provisional"><span class="g" aria-hidden="true">◐</span>May still grow</span>{/if}
      <span class="right">
        <nav class="seg" aria-label="Show as">
          <a href={here({ view: null })} aria-current={view === 'chart' ? 'true' : undefined}>Chart</a>
          <a href={here({ view: 'table' })} aria-current={view === 'table' ? 'true' : undefined}>Table</a>
        </nav>
      </span>
    </header>
    {#if view === 'chart'}
      <div class="cardbody">
        <StackedBars label="Accepted ingress per day, {monthName(p.start)}" slots={days} {series} xFormat={day} yFormat={axis} unit={scale[1]} {partial} bind:hidden />
      </div>
    {:else}
      <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling table must be reachable by keyboard -->
      <div class="tablewrap flat" role="region" aria-label="Accepted ingress per day" tabindex="0">
        <table>
          <thead><tr><th>Day (UTC)</th>{#each series as s (s.key)}<th class="right">{s.label}</th>{/each}<th class="right">Total</th></tr></thead>
          <tbody>
            {#each days as start, d (start)}
              {#if series.some((s) => s.values[d] !== null)}
                <tr>
                  <td class="nowrap">{day(start)}{d === partial ? ' (so far)' : ''}</td>
                  {#each series as s (s.key)}<td class="num" title={bytes(s.values[d] ?? 0)}>{gb(s.values[d] ?? 0)}</td>{/each}
                  <td class="num" title={bytes(dayTotal(d))}><b>{gb(dayTotal(d))}</b></td>
                </tr>
              {/if}
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
  </section>

  <section class="card" aria-labelledby="sources-title">
    <header><h2 id="sources-title">By source</h2></header>
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling table must be reachable by keyboard -->
    <div class="tablewrap flat" role="region" aria-label="Accepted ingress by source" tabindex="0">
      <table>
        <thead><tr><th>Source</th><th>What counts</th><th class="right">Accepted</th><th class="right">Bytes</th><th class="right">Share</th></tr></thead>
        <tbody>
          {#each totals as t (t.source)}
            <tr>
              <td class="nowrap"><b>{LABELS[t.source][0]}</b></td>
              <td class="muted small">{LABELS[t.source][1]}</td>
              <td class="num">{gb(t.bytes)}</td>
              <td class="num mono muted">{bytes(t.bytes)}</td>
              <td class="num">{report.total_bytes ? pct(t.bytes / report.total_bytes) : '—'}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
    <div class="cardfoot">Storing, publishing, compacting, replaying, replicating and reading accepted data never count again. A retried submission counts once.</div>
  </section>

  <section class="card" aria-labelledby="retained-title" data-testid="retained">
    <header>
      <h2 id="retained-title">Retained storage</h2><span class="muted small">All periods, now. Reported apart from ingress.</span>
      {#if report.storage.provisional}<span class="pill info" data-testid="retained-provisional"><span class="g" aria-hidden="true">◐</span>May still change</span>{/if}
    </header>
    <div class="cardbody retained">
      <div><span class="k">Stored, compressed</span><b data-testid="retained-stored">{gb(report.storage.stored_bytes)}</b><span class="mono muted">{bytes(report.storage.stored_bytes)}</span></div>
      <div><span class="k">Accepted data it holds</span><b class="muted">Not measured</b><span class="muted small">Accepted ingress above is exact</span></div>
      <div><span class="k">Compression</span><b class="muted">Not measured</b><span class="muted small">accepted ÷ stored</span></div>
    </div>
  </section>
{/if}

<style>
  /* As the mock's admin cards: a header wraps on narrow screens and a source name never breaks. */
  .card > header { flex-wrap: wrap; gap: 8px 12px; }
  .nowrap { white-space: nowrap; }
  .total { display: inline-flex; gap: 8px; align-items: baseline; flex-wrap: wrap; }
  .total b { font-size: 16px; }
  .flat { border: 0; border-radius: 0; }
  .retained { display: grid; grid-template-columns: repeat(auto-fit, minmax(min(200px, 100%), 1fr)); gap: 14px; }
  .retained > div { display: grid; gap: 2px; }
  .retained .k { font-size: 12px; color: var(--muted); }
  .retained b { font-size: 18px; }
</style>
