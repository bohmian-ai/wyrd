<!--
  Home: the failed verification that needs someone first, then the Services
  and what their newest versions recorded, with the last hour of spans, the
  Card inventory and the newest registrations beside them. Every figure is a
  server read as the viewer; a section that could not be read says so in
  place and leaves the others standing. Nothing here is a health verdict.
-->
<script lang="ts">
  import { EmptyState, Panel, Sparkline, StatusPill, fmtAgo, fmtDuration, fmtNumber, parseInstant } from 'wyrd-ai-ui';
  import { writeDetail, writeInventory } from '$lib/cards-host';
  import { CARD_KINDS, bucketWidth } from 'wyrd-ai-ui/loaders';
  import { failedHref, queryHref, type Verdicts } from '$lib/overview';
  import Vitals from '$lib/Vitals.svelte';
  import type { PageProps } from './$types';

  let { data }: PageProps = $props();
  const base = $derived(`/t/${encodeURIComponent(data.tenant.key)}`);
  const home = $derived(data.home);

  /** Kind order and token per kind for the inventory bar; any other kind uses the neutral border. */
  const KIND_TOKENS: Record<string, string> = {
    Verifier: 'var(--declare)',
    Service: 'var(--observe)',
    Agent: 'var(--series-3)',
    Prompt: 'var(--series-4)',
    Model: 'var(--series-5)',
    Data: 'var(--selected-border)'
  };

  const total = $derived(home?.inventory.state === 'populated' ? home.inventory.data.counts.reduce((sum, each) => sum + each.count, 0) : undefined);
  const counts = $derived(home?.inventory.state === 'populated' ? [...home.inventory.data.counts].sort((a, b) => b.count - a.count) : []);
  const services = $derived(home?.services.state === 'populated' ? home.services.data : undefined);
  const failing = $derived(home?.attention.state === 'populated' ? home.attention.data.length : undefined);

  /** Whether the Cards inventory lists `kind`; a server-owned kind is counted but has no list. */
  const listable = (kind: string): kind is (typeof CARD_KINDS)[number] => (CARD_KINDS as readonly string[]).includes(kind);

  /** Percent of `part` in `whole`, one decimal; recorded counts only. */
  const percent = (part: number, whole: number) => `${((part / whole) * 100).toFixed(1)}%`;
  const back = $derived(base);

  /** The viewer's local hour, read in the browser only; the server never guesses a time zone. */
  let hour = $state<number>();
  $effect(() => {
    hour = new Date().getHours();
  });
  const greeting = $derived(hour === undefined ? 'Hello' : hour < 12 ? 'Good morning' : hour < 18 ? 'Good afternoon' : 'Good evening');

  /** A Service's recorded verdicts as the share that passed: the server's counts, never a judgment. */
  const passed = (verdicts: Verdicts) => ({
    tone: verdicts.failed ? ('danger' as const) : ('ok' as const),
    label: `${Math.floor((verdicts.passed / verdicts.results) * 100)}% passed`,
    title: `${verdicts.passed} passed · ${verdicts.failed} failed · ${verdicts.inconclusive} inconclusive of ${verdicts.results} results`
  });

  /** A per-minute rate with one decimal, or two significant digits when below one so a trickle never reads 0.0. */
  const perMinute = (rate: number) => (rate >= 1 ? rate.toFixed(1) : rate.toPrecision(2));

  /** The Observe summary as spans per minute, error rate and p95, from the whole-range totals. */
  const observed = $derived.by(() => {
    if (home?.observe.state !== 'populated' && home?.observe.state !== 'empty') return undefined;
    const { spans, errors, p95, buckets } = home.observe.data;
    const range = { from: home.observe.query.params[0] as string, to: home.observe.query.params[1] as string };
    const minutes = (Date.parse(range.to) - Date.parse(range.from)) / 60_000;
    const tallest = Math.max(1, ...buckets.map((bucket) => bucket.spans));
    // One slot per bucket of the range, so a quiet bucket is an empty slot rather than a wider neighbour.
    const width = bucketWidth(range);
    const first = Math.floor(Date.parse(range.from) / width);
    const slots: ({ height: number; error: boolean } | undefined)[] = Array.from({ length: Math.floor((Date.parse(range.to) - 1) / width) - first + 1 }, () => undefined);
    for (const bucket of buckets) {
      const index = Math.floor(Date.parse(bucket.at) / width) - first;
      if (index >= 0 && index < slots.length) slots[index] = { height: Math.max(2, Math.round((bucket.spans / tallest) * 40)), error: bucket.errors > 0 };
    }
    return {
      vitals: [
        { value: spans ? perMinute(spans / minutes) : '—', sub: 'spans / min' },
        { value: spans ? percent(errors, spans) : '—', sub: 'error rate', tone: errors ? ('danger' as const) : undefined },
        { value: p95 === null ? '—' : fmtDuration(Math.round(p95 / 1e6)), sub: 'p95' }
      ],
      bars: slots
    };
  });
</script>

<svelte:head><title>{data.tenant.name} · Wyrd</title></svelte:head>
<header class="bar"><span>Home</span></header>

<section class="hero">
  <div class="greeting">
    <h1>{`${greeting}, ${data.me?.name ?? data.session.subject.name}`}</h1>
    <p>
      {data.tenant.key}{#if services}{` · ${services.families} ${services.families === 1 ? 'Service' : 'Services'}`}{/if}{#if failing}{' · '}<span class="danger"
          >{failing} need attention</span
        >{/if}{#if home}{` · last checked ${fmtAgo(parseInstant(home.checked))}`}{/if}
    </p>
  </div>
  <a class="app-control primary" href="{base}/repositories">+ New Change Request</a>
</section>

{#if home}
  <div class="cols">
    <div class="main">
      <div class="attention">
        <Panel title="Requires your action{failing ? ` · ${failing}` : ''}" note="failed verdicts · verification.results · by workload_card_uid · last 6h">
          {#snippet tools()}<a href={queryHref(base, home.queries.attention, back)}>Open in Query ↗</a>{/snippet}
          {#if home.attention.state === 'populated'}
            <ul class="actions">
              {#each home.attention.data as item (`${item.verifier_card_uid}:${item.subject_card_uid}:${item.workload_card_uid}:${item.verifier_version}`)}
                <li>
                  <a href={failedHref(base, item, '6h')}>
                    <span class="dot" aria-hidden="true">●</span>
                    <span>
                      <span class="what">{item.service ?? item.subject_name ?? 'Unattributed'} · {item.verifier?.name ?? 'Verifier'} failing</span><br />
                      <span class="sub">
                        {item.subject_kind ?? 'Subject'}/{item.subject_name ?? '—'}{item.subject_version ? `@${item.subject_version}` : ''} · failed in {item.failed} of {item.results} results
                      </span>
                    </span>
                    <span class="sub">{fmtAgo(parseInstant(item.latest))}</span>
                  </a>
                </li>
              {/each}
            </ul>
          {:else if home.attention.state === 'empty'}
            <EmptyState state="empty" title="Nothing failing" detail={home.attention.reason} />
          {:else if home.attention.state === 'denied' || home.attention.state === 'error'}
            <EmptyState state={home.attention.state} problem={home.attention.problem} />
          {/if}
        </Panel>
      </div>

      <Panel title="Services" note="root spans by workload_card_uid · last 6h">
        {#snippet tools()}
          <a href={queryHref(base, home.queries.services, back)}>Open in Query ↗</a>
          {#if services}<a href="{base}/cards{writeInventory({ kind: 'Service' })}">All {services.families} ↗</a>{/if}
        {/snippet}
        {#if home.services.state === 'populated'}
          {#if home.signals}<EmptyState state={home.signals.state} title="Activity and verification are unavailable" problem={home.signals.problem} />{/if}
          <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling table must be reachable by keyboard -->
          <div class="scroll" role="region" aria-label="Services table" tabindex="0">
            <table>
              <thead><tr><th>Service</th><th>Requests · 6h</th><th>Errors</th><th>p95</th><th>Verification</th></tr></thead>
              <tbody>
                {#each home.services.data.rows as row (row.card.card_uid)}
                  <tr data-service={row.card.name}>
                    <td>
                      <a href="{base}/cards/detail{writeDetail({ kind: 'Service', name: row.card.name, version: row.card.version, uid: row.card.card_uid })}">{row.card.name}</a>
                      <span class="sub">v{row.card.version}</span>
                    </td>
                    {#if row.activity}
                      <td class="trend">
                        <span>{fmtNumber(row.activity.requests)}</span>
                        <Sparkline points={row.activity.trend} label="{row.card.name} requests per bucket" width={100} height={20} />
                      </td>
                      <td class:danger={row.activity.errors > 0}>{row.activity.requests ? percent(row.activity.errors, row.activity.requests) : '—'}</td>
                      <td>{row.activity.p95 === null ? '—' : fmtDuration(Math.round(row.activity.p95 / 1e6))}</td>
                    {:else}
                      <td colspan="3" class="sub">{home.signals ? 'unavailable' : 'no root span carries its workload_card_uid in this range'}</td>
                    {/if}
                    <td>
                      {#if row.verdicts}
                        {@const shown = passed(row.verdicts)}
                        <span title={shown.title}><StatusPill tone={shown.tone} label={shown.label} /></span>
                      {:else}
                        <StatusPill label={home.signals ? 'unavailable' : 'no results'} />
                      {/if}
                    </td>
                  </tr>
                {/each}
              </tbody>
            </table>
            {#if home.services.data.truncated}<p class="sub">Only the first 200 Service versions are listed; open Cards for every one.</p>{/if}
          </div>
        {:else if home.services.state === 'empty'}
          <EmptyState state="empty" title="No Services" detail={home.services.reason} />
        {:else if home.services.state === 'denied' || home.services.state === 'error'}
          <EmptyState state={home.services.state} problem={home.services.problem} />
        {/if}
      </Panel>
    </div>

    <aside>
      <Panel title="Observe · last 1h" note="traces.spans · all Services">
        {#if observed}
          <div class="observe">
            <Vitals label="Spans over the last hour" items={observed.vitals} />
            <div class="spark" aria-hidden="true">
              {#each observed.bars as bar, index (index)}<span style:height="{bar?.height ?? 0}px" class:error={bar?.error}></span>{/each}
            </div>
            <a class="more" href="{base}/observe">Open Traces →</a>
          </div>
        {:else if home.observe.state === 'denied' || home.observe.state === 'error'}
          <EmptyState state={home.observe.state} problem={home.observe.problem} />
        {/if}
      </Panel>

      <Panel title="Cards{total === undefined ? '' : ` · ${total} registered`}">
        {#snippet tools()}<a href="{base}/cards">Open Cards ↗</a>{/snippet}
        {#if home.inventory.state === 'populated'}
          {#if counts.length}
            <div class="bar-chart" aria-hidden="true">
              {#each counts as each (each.kind)}<span style:flex={each.count} style:background={KIND_TOKENS[each.kind] ?? 'var(--border)'}></span>{/each}
            </div>
            <ul class="kinds" aria-label="Registered versions by kind">
              {#each counts as each (each.kind)}
                <li>
                  {#if listable(each.kind)}
                    <a href="{base}/cards{writeInventory({ kind: each.kind, include_prerelease: true })}">
                      <span><span class="swatch" style:background={KIND_TOKENS[each.kind] ?? 'var(--border)'}></span>{each.kind}</span>
                      <span class="sub">{each.count}</span>
                    </a>
                  {:else}
                    <span class="row"><span><span class="swatch" style:background="var(--border)"></span>{each.kind}</span><span class="sub">{each.count}</span></span>
                  {/if}
                </li>
              {/each}
            </ul>
          {:else}
            <EmptyState state="empty" title="No Cards" detail="No Card version is registered that you may read." />
          {/if}
        {:else if home.inventory.state === 'denied' || home.inventory.state === 'error'}
          <EmptyState state={home.inventory.state} problem={home.inventory.problem} />
        {/if}
      </Panel>

      <Panel title="Recently registered">
        {#if home.inventory.state === 'populated'}
          {#if home.inventory.data.recent.length}
            <ul class="recent" aria-label="Recently registered">
              {#each home.inventory.data.recent as card (card.card_uid)}
                <li>
                  <a href="{base}/cards/detail{writeDetail({ kind: card.kind, name: card.name, version: card.version, uid: card.card_uid })}">{card.name}@{card.version}</a>
                  <span class="sub">· {card.kind} · {fmtAgo(parseInstant(card.created_at))}</span>
                </li>
              {/each}
            </ul>
          {:else}
            <EmptyState state="empty" title="Nothing registered" detail="No Card version is registered that you may read." />
          {/if}
        {:else if home.inventory.state === 'denied' || home.inventory.state === 'error'}
          <EmptyState state={home.inventory.state} problem={home.inventory.problem} />
        {/if}
      </Panel>
    </aside>
  </div>
{/if}

<style>
  .bar {
    display: flex;
    align-items: center;
    min-height: 34px;
    padding: 10px 24px;
    border-bottom: 1px solid var(--border);
    background: var(--nav-surface);
    color: var(--muted);
    font: 12px var(--font-mono);
  }
  .hero {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 16px;
    padding: 22px 24px;
    border-bottom: 1px solid var(--border);
  }
  .greeting {
    flex: 1 1 280px;
    min-width: 0;
  }
  h1 {
    margin: 0;
    font: var(--weight-strong) 28px var(--font-sans);
  }
  .hero p {
    margin: 4px 0 0;
    color: var(--muted);
    font: 14px var(--font-sans);
  }
  .danger {
    color: var(--danger);
  }
  .cols {
    display: grid;
    grid-template-columns: minmax(0, 1fr) 360px;
    gap: 20px;
    padding: 20px 24px 32px;
  }
  .main,
  aside {
    display: flex;
    flex-direction: column;
    gap: 20px;
    min-width: 0;
  }
  aside {
    gap: 16px;
  }
  .attention :global(.panel) {
    border-top: 2px solid var(--danger);
  }
  .actions,
  .kinds,
  .recent {
    margin: 0;
    padding: 0;
    list-style: none;
  }
  .actions a {
    display: grid;
    grid-template-columns: 24px minmax(0, 1fr) auto;
    gap: 10px;
    align-items: center;
    padding: 11px 0;
    border-bottom: 1px solid var(--border-soft);
    color: var(--text);
    text-decoration: none;
  }
  .actions a:hover .what {
    color: var(--declare);
  }
  .dot {
    color: var(--danger);
    font-size: 15px;
  }
  .what {
    font-size: 14px;
  }
  .sub {
    color: var(--muted);
    font: 12px var(--font-mono);
  }
  .scroll {
    overflow-x: auto;
  }
  table {
    width: 100%;
    min-width: 560px;
    border-collapse: collapse;
    font: 13px var(--font-sans);
  }
  th,
  td {
    padding: 8px;
    border-bottom: 1px solid var(--border-soft);
    text-align: left;
    vertical-align: middle;
  }
  th {
    color: var(--muted);
    font: 500 12px var(--font-sans);
  }
  td a,
  .more,
  .recent a,
  :global(.tools) a {
    color: var(--declare);
  }
  .trend {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .more {
    display: inline-block;
    margin-top: 10px;
    font: 12px var(--font-mono);
  }
  .observe {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }
  .observe :global(.vitals) {
    display: flex;
    flex-wrap: wrap;
    gap: 18px;
  }
  .observe :global(.vital) {
    padding: 0;
    border-right: 0;
  }
  .spark {
    display: flex;
    align-items: flex-end;
    gap: 2px;
    height: 40px;
  }
  .spark span {
    flex: 1;
    background: var(--series-3);
  }
  .spark span.error {
    background: var(--danger);
  }
  .bar-chart {
    display: flex;
    gap: 2px;
    height: 8px;
    margin-bottom: 12px;
  }
  .kinds a,
  .kinds .row {
    display: flex;
    justify-content: space-between;
    padding: 3px 0;
    color: var(--text);
    font: 12px var(--font-mono);
    text-decoration: none;
  }
  .swatch {
    display: inline-block;
    width: 8px;
    height: 8px;
    margin-right: 8px;
  }
  .recent {
    display: flex;
    flex-direction: column;
    gap: 8px;
    font: 12px var(--font-mono);
  }
  /* Below the shell's own breakpoint the summaries stack under the action work instead of crushing it. */
  @media (max-width: 900px) {
    .cols {
      grid-template-columns: minmax(0, 1fr);
      padding: 16px 16px 24px;
    }
    .bar,
    .hero {
      padding-inline: 16px;
    }
  }
</style>
