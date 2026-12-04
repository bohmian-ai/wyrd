<!--
  Home: the newest failed verifications, the observed Services ranked by
  errors then traffic, the viewer's own charts, and the Card inventory with
  the newest registrations. Every figure is a server read as the viewer; a
  section that could not be read says so in place and leaves the others
  standing. Nothing here is a health verdict. The range lives in the URL.
-->
<script lang="ts">
  import { enhance } from '$app/forms';
  import { goto } from '$app/navigation';
  import { Chart, EmptyState, Panel, Sparkline, fmtAgo, fmtDuration, fmtNumber, parseInstant, type ActionIntent } from 'wyrd-ai-ui';
  import { writeDetail, writeInventory } from '$lib/cards-host';
  import { CARD_KINDS } from 'wyrd-ai-ui/loaders';
  import { HOME_FAILURES, HOME_STARTERS, keyed, queryHref } from '$lib/overview';
  import { RANGES, dashboardOf, panelProps, type Dashboard } from '$lib/dashboards-host';
  import { without } from '$lib/service-charts';
  import type { PageProps } from './$types';

  let { data, form }: PageProps = $props();
  const base = $derived(`/t/${encodeURIComponent(data.tenant.key)}`);
  const home = $derived(data.home);

  /** Token per kind for the inventory bar; any other kind uses the neutral border. The order is the server's. */
  const KIND_TOKENS: Record<string, string> = {
    Verifier: 'var(--declare)',
    Service: 'var(--observe)',
    Agent: 'var(--series-3)',
    Prompt: 'var(--series-4)',
    Model: 'var(--series-5)',
    Data: 'var(--selected-border)'
  };

  /** Whether the Cards inventory lists `kind`; a server-owned kind is counted but has no list. */
  const listable = (kind: string): kind is (typeof CARD_KINDS)[number] => (CARD_KINDS as readonly string[]).includes(kind);

  /** The viewer's local hour, read in the browser only; the server never guesses a time zone. */
  let hour = $state<number>();
  $effect(() => {
    hour = new Date().getHours();
  });
  const greeting = $derived(hour === undefined ? 'Hello' : hour < 12 ? 'Good morning' : hour < 18 ? 'Good afternoon' : 'Good evening');

  const range = $derived(home ? { from: home.range.from, to: home.range.to } : undefined);
  /** Verify over Home's range with `where`. */
  const verifyHref = (where: readonly { column: string; value: string }[]) => `${base}/verify?${new URLSearchParams({ ...range, where: JSON.stringify(where) })}`;
  /** Observe's spans of one recorded Service name over Home's range. */
  const observeHref = (name: string) => `${base}/observe?${new URLSearchParams({ signal: 'spans', ...range, where: JSON.stringify([{ column: 'service_name', value: name }]) })}`;

  /** The charts as shown: the selected dashboard, else the starters; undefined when the selection could not be read. */
  function resolveCharts(shown: Awaited<NonNullable<typeof home>['charts']>) {
    if ('problem' in shown.selected) return undefined;
    const asset = shown.selected.dashboard ?? undefined;
    const layout: Dashboard | undefined = asset ? dashboardOf(asset) : HOME_STARTERS;
    return { asset, layout: layout ?? { default_range: HOME_STARTERS.default_range, panels: [] }, execution: shown.execution };
  }

  /** Open a chart's exact SQL and binds in Query. */
  function onaction(intent: ActionIntent) {
    if (intent.name !== 'chart.open_in_query') return { state: 'unavailable' as const, reason: `Home charts do not offer ${intent.name}` };
    const input = intent.input as { sql: string; params: unknown[] };
    void goto(`${base}/query?${new URLSearchParams({ sql: input.sql, params: JSON.stringify(input.params), back: base })}`);
  }
</script>

<svelte:head><title>{data.tenant.name} · Wyrd</title></svelte:head>
<header class="bar"><span>Home</span></header>

<section class="hero">
  <div class="greeting">
    <h1>{`${greeting}, ${data.me?.name ?? data.session.subject.name}`}</h1>
    <p>{data.tenant.key}{#if home}{` · last ${home.last} · checked ${fmtAgo(parseInstant(home.checked))}`}{/if}</p>
  </div>
  {#if home}
    <label class="chip">
      <span class="sr">Range</span>
      <select aria-label="Range" value={home.last} onchange={(event) => goto(`?${new URLSearchParams({ last: event.currentTarget.value })}`, { keepFocus: true, noScroll: true })}>
        {#each RANGES as each (each)}<option value={each}>Last {each}</option>{/each}
      </select>
    </label>
  {/if}
</section>

{#if home}
  <div class="cols">
    <div class="main">
      <div class="attention">
        {#await home.failures}
          <Panel title="Recent failed verifications" note="executions recorded in range · latest verdict failed">
            {#snippet tools()}<a href={verifyHref([{ column: 'verdict', value: 'failed' }])}>View all ↗</a>{/snippet}
            <EmptyState state="loading" title="Loading failed verifications" />
          </Panel>
        {:then failed}
          {@const failures = failed.table.result.state === 'populated' ? keyed(failed.table.result.data.rows).slice(0, HOME_FAILURES) : []}
          {@const grouped = failures.reduce<Array<{ row: Record<string, unknown>; verifier: string; count: number }>>((acc, row) => {
            const verifier = failed.labels[String(row.verifier_card_uid)] ?? String(row.verifier_card_uid);
            const key = `${row.service_name ?? ''}::${verifier}::${row.subject_kind ?? ''}::${row.subject_name ?? ''}::${row.subject_version ?? ''}`;
            const hit = acc.find((each) => `${each.row.service_name ?? ''}::${each.verifier}::${each.row.subject_kind ?? ''}::${each.row.subject_name ?? ''}::${each.row.subject_version ?? ''}` === key);
            if (hit) hit.count += 1;
            else acc.push({ row, verifier, count: 1 });
            return acc;
          }, [])}
          <Panel title="Recent failed verifications{failures.length ? ` · ${failures.length}` : ''}" note="latest failures in range · grouped by service and verifier">
            {#snippet tools()}<a href={verifyHref([{ column: 'verdict', value: 'failed' }])}>View all ↗</a>{/snippet}
            {#if failed.table.result.state === 'populated' && grouped.length}
              <ul class="actions flush" aria-label="Failed executions">
                {#each grouped as { row, verifier, count } (String(row.execution_id))}
                  <li>
                    <a href="{base}/verify/executions/{encodeURIComponent(String(row.execution_id))}">
                      <span class="dot" aria-hidden="true">●</span>
                      <span>
                        <span class="what">{row.service_name ?? row.subject_name ?? 'Unattributed'} · {verifier} failed{#if count > 1} <span class="count-badge">{count}×</span>{/if}</span><br />
                        <span class="sub">{row.subject_kind ?? 'Subject'}/{row.subject_name ?? '—'}{row.subject_version ? `@${row.subject_version}` : ''} · {row.status}</span>
                      </span>
                      <span class="sub">{fmtAgo(parseInstant(String(row.recorded_at)))}</span>
                    </a>
                  </li>
                {/each}
              </ul>
            {:else if failed.table.result.state === 'populated' || failed.table.result.state === 'empty'}
              <EmptyState state="empty" title="No failed verification" detail="No execution recorded in this range has a failed verdict." />
            {:else if failed.table.result.state === 'denied' || failed.table.result.state === 'error'}
              <EmptyState state={failed.table.result.state} problem={failed.table.result.problem} />
            {/if}
          </Panel>
        {:catch}
          <Panel title="Recent failed verifications" note="executions recorded in range · latest verdict failed">
            {#snippet tools()}<a href={verifyHref([{ column: 'verdict', value: 'failed' }])}>View all ↗</a>{/snippet}
            <EmptyState state="error" title="Failed verifications are unavailable" />
          </Panel>
        {/await}
      </div>

      {#await home.services.summary}
        <Panel title="Services" note="operations by recorded service_name · server, consumer and root spans · every version">
          <EmptyState state="loading" title="Loading observed Services" />
        </Panel>
      {:then summary}
        <Panel title="Services" note="operations by recorded service_name · server, consumer and root spans · every version">
          {#snippet tools()}<a href={queryHref(base, summary.query, base)}>Open in Query ↗</a>{/snippet}
          {#if summary.state === 'populated'}
            {#await home.services.trends then trends}
              {#if trends && (trends.state === 'denied' || trends.state === 'error')}<EmptyState state={trends.state} title="Trends are unavailable" problem={trends.problem} />{/if}
            {:catch}
              <EmptyState state="error" title="Trends are unavailable" />
            {/await}
            <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling table must be reachable by keyboard -->
            <div class="scroll flush" role="region" aria-label="Services table" tabindex="0">
              <table>
                <thead><tr><th>Service</th><th>Operations</th><th>Errors</th><th>p95</th><th></th></tr></thead>
                <tbody>
                  {#each summary.data as row (row.service_name)}
                    <tr data-service={row.service_name}>
                      <td><a href={observeHref(row.service_name)}>{row.service_name}</a></td>
                      <td class="trend" title="{fmtNumber(row.operations)} operations">
                        {#await home.services.trends then trends}
                          {@const trend = trends?.state === 'populated' ? trends.data.get(row.service_name) : undefined}
                          {#if trend}<Sparkline points={trend} label="{row.service_name}: {fmtNumber(row.operations)} operations, per bucket" width={120} height={20} />{/if}
                        {:catch}{/await}
                        <span class="sub">{fmtNumber(row.operations)}</span>
                      </td>
                      <td class:danger={row.errors > 0}>{fmtNumber(row.errors)} · {row.error_percent.toFixed(1)}%</td>
                      <td>{row.p95_ms === null ? '—' : fmtDuration(Math.round(row.p95_ms))}</td>
                      <td><a href={verifyHref([{ column: 'service_name', value: row.service_name }])}>Verify ↗</a></td>
                    </tr>
                  {/each}
                </tbody>
              </table>
            </div>
          {:else if summary.state === 'empty'}
            <EmptyState state="empty" title="No observed Services" detail={summary.reason} />
          {:else if summary.state === 'denied' || summary.state === 'error'}
            <EmptyState state={summary.state} problem={summary.problem} />
          {/if}
        </Panel>
      {:catch}
        <Panel title="Services" note="operations by recorded service_name · server, consumer and root spans · every version">
          <EmptyState state="error" title="Observed Services are unavailable" />
        </Panel>
      {/await}

      {#await home.charts}
        <Panel title="Charts" note="starters · removing one saves your own Home">
          <EmptyState state="loading" title="Loading charts" />
        </Panel>
      {:then shown}
        {@const charts = resolveCharts(shown)}
        <Panel title={charts?.asset ? `Your charts · ${charts.asset.title}` : 'Charts'} note={charts?.asset ? `revision ${charts.asset.revision}` : 'starters · removing one saves your own Home'}>
          {#snippet tools()}
            {#if charts?.asset}<a href="{base}/observe/dashboards/{encodeURIComponent(charts.asset.summary.id)}">Edit or copy ↗</a>{/if}
            {#if 'problem' in shown.selected || charts?.asset}
              <form method="POST" action="?/reset" use:enhance><button type="submit" class="link">Reset to starters</button></form>
            {/if}
          {/snippet}
          {#if form?.problem}
            <div class="app-problem" role="alert" data-state={form.problem.status === 403 ? 'unauthorized' : 'error'}>
              <strong>{form.problem.title}</strong>
              {#if form.problem.detail}<p>{form.problem.detail}</p>{/if}
              <code>{form.problem.code}</code>
              {#if form.unselected}
                <form method="POST" action="?/select" use:enhance>
                  <p>Your charts were saved as dashboard <span class="mono">{form.unselected}</span>, but Home could not select it.</p>
                  <input type="hidden" name="dashboard_id" value={form.unselected} />
                  <button type="submit" class="app-control">Select it as Home</button>
                </form>
              {/if}
            </div>
          {:else if form?.done}
            <p class="done" role="status">{form.done}</p>
          {/if}
          {#if 'problem' in shown.selected}
            <EmptyState state={shown.selected.problem.status === 403 || shown.selected.problem.status === 404 ? 'denied' : 'error'} title="Your Home dashboard is unavailable" problem={shown.selected.problem} />
          {:else if charts && shown.execution && 'problem' in shown.execution}
            <EmptyState state={shown.execution.problem.status === 403 ? 'denied' : 'error'} problem={shown.execution.problem} />
          {:else if charts && charts.layout.panels.length === 0}
            <EmptyState state="empty" title="No charts" detail="Your Home layout is empty. Reset to show the starters again." />
          {:else if charts?.execution && !('problem' in charts.execution)}
            <section class="grid" aria-label="Home charts">
              {#each charts.execution.panels as run (run.id)}
                <div class="home-chart">
                  <Chart {...panelProps(run)} {onaction} />
                  <form method="POST" action="?/layout" use:enhance={() => async ({ update }) => update({ reset: false })}>
                    <input type="hidden" name="definition" value={JSON.stringify(without(charts.layout, run.id))} />
                    {#if charts.asset}
                      <input type="hidden" name="dashboard" value={charts.asset.summary.id} />
                      <input type="hidden" name="base_revision" value={charts.asset.revision} />
                      <input type="hidden" name="title" value={charts.asset.title} />
                    {/if}
                    <button type="submit" class="link">Remove {run.title}</button>
                  </form>
                </div>
              {/each}
            </section>
          {/if}
        </Panel>
      {:catch}
        <Panel title="Charts" note="starters · removing one saves your own Home">
          <EmptyState state="error" title="Charts are unavailable" />
        </Panel>
      {/await}
    </div>

    <aside>
      {#await home.inventory}
        <Panel title="Cards">
          {#snippet tools()}<a href="{base}/cards">Open Cards ↗</a>{/snippet}
          <EmptyState state="loading" title="Loading Cards" />
        </Panel>
        <Panel title="Recently registered">
          <EmptyState state="loading" title="Loading registrations" />
        </Panel>
      {:then inventory}
        {@const counts = inventory.state === 'populated' ? inventory.data.counts : []}
        {@const total = inventory.state === 'populated' ? counts.reduce((sum, each) => sum + each.count, 0) : undefined}
        <Panel title="Cards{total === undefined ? '' : ` · ${total} registered`}">
          {#snippet tools()}<a href="{base}/cards">Open Cards ↗</a>{/snippet}
          {#if inventory.state === 'populated'}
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
          {:else if inventory.state === 'denied' || inventory.state === 'error'}
            <EmptyState state={inventory.state} problem={inventory.problem} />
          {/if}
        </Panel>

        <Panel title="Recently registered">
          {#if inventory.state === 'populated'}
            {#if inventory.data.recent.length}
              <ul class="recent" aria-label="Recently registered">
                {#each inventory.data.recent as card (card.card_uid)}
                  <li>
                    <a href="{base}/cards/detail{writeDetail({ kind: card.kind, name: card.name, version: card.version, uid: card.card_uid })}">{card.name}</a>
                    <span class="sub">· {card.kind} · {fmtAgo(parseInstant(card.created_at))}</span>
                  </li>
                {/each}
              </ul>
            {:else}
              <EmptyState state="empty" title="Nothing registered" detail="No Card version is registered that you may read." />
            {/if}
          {:else if inventory.state === 'denied' || inventory.state === 'error'}
            <EmptyState state={inventory.state} problem={inventory.problem} />
          {/if}
        </Panel>
      {:catch}
        <Panel title="Cards">
          {#snippet tools()}<a href="{base}/cards">Open Cards ↗</a>{/snippet}
          <EmptyState state="error" title="Cards are unavailable" />
        </Panel>
        <Panel title="Recently registered">
          <EmptyState state="error" title="Registrations are unavailable" />
        </Panel>
      {/await}
    </aside>
  </div>
{/if}

<style>
  .count-badge {
    display: inline-block;
    margin-left: 6px;
    padding: 0 6px;
    border: 1px solid var(--danger);
    border-radius: var(--r);
    background: var(--danger-soft);
    color: var(--danger);
    font: 600 11px/18px var(--font-mono);
    vertical-align: middle;
  }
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
  .chip select {
    border: 0;
    background: transparent;
    color: inherit;
    font: 12px var(--font-mono);
  }
  .sr {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip: rect(0 0 0 0);
  }
  .grid {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(100%, 300px), 1fr));
    gap: 16px;
  }
  .home-chart {
    display: flex;
    flex-direction: column;
    gap: 6px;
    min-width: 0;
  }
  .home-chart form {
    align-self: flex-end;
  }
  .link {
    border: 0;
    background: transparent;
    color: var(--declare);
    font: 12px var(--font-mono);
    cursor: pointer;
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
    padding: 11px 16px;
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
    min-width: 560px;
  }
  td a,
  .recent a,
  :global(.tools) a {
    color: var(--declare);
  }
  .trend {
    width: 130px;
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
