<!--
  Verify: every accepted execution in the range as two charts, counted facets
  and one list, composed from the shared components with the props the server
  load returned. Every control navigates, so filters, range, grouping and page
  survive reload, Back and a shared link; Live re-runs the same load. A row
  opens its exact execution page as an ordinary navigation, so Back returns
  here at the same position. The WHERE box is a read-only projection of the
  applied filters.
-->
<script lang="ts" module>
  /** Each address's last settled sections, outliving a mount so Back keeps the page's height. */
  const remembered = new Map<string, unknown>();
</script>

<script lang="ts">
  import { onDestroy, untrack } from 'svelte';
  import { goto, invalidate } from '$app/navigation';
  import { page } from '$app/state';
  import { Chart, EmptyState, FacetRail, RecordTable, type ActionIntent, type ActionState } from 'wyrd-ai-ui';
  import { NO_VERDICT, columnLabel, validateIntent, type ChartProps, type ComponentName, type FacetRailProps, type Problem, wyrdProblem } from 'wyrd-ai-ui/loaders';
  import TimePicker, { type PickedRange, type Zone } from '$lib/TimePicker.svelte';
  import { Streamed } from '$lib/streamed.svelte';
  import Updating from '$lib/Updating.svelte';
  import { PRESETS, appliedRange, moved, population, writeState, zoomed, type ObserveState } from '$lib/observe-host';
  import { VERIFY_FACETS, VERIFY_GROUPS, VERIFY_OPEN, verifyStep, whereText } from '$lib/verify-host';
  import type { PageProps } from './$types';

  let { data }: PageProps = $props();
  /** How often Live re-runs the dashboard's load. */
  const LIVE_MS = 10_000;
  /** A verdict's colour; an execution with no recorded verdict is a dashed outline, never a fourth verdict. */
  const VERDICTS = { passed: 'var(--declare)', failed: 'var(--danger)', inconclusive: 'var(--muted)', [NO_VERDICT]: 'transparent' } as const;
  /** The Verifier chart's colours: its three named series in order, then the one that counts the rest. */
  const SERIES = ['var(--declare)', 'var(--observe)', 'var(--warn)', 'var(--muted)'] as const;

  const base = $derived(`/t/${encodeURIComponent(data.tenant.key)}`);
  const current = $derived(data.state);
  const verify = $derived(data.verify);
  /** Facets, charts and Verifier names: in the first HTML, then read from `verify/support` when their population changes and on each Live refresh. */
  type Support = NonNullable<Extract<typeof data.verify, { support: unknown }>['support']>;
  const streamed = new Streamed<Support>(remembered as Map<string, Support>);
  // The first HTML renders its own support: effects never run on the server. A remount with none shows its address's remembered support.
  untrack(() => 'problem' in data.verify || (data.verify.support && streamed.follow(data.verify.support, remembering())));
  onDestroy(() => streamed.stop());
  /** The population support counts; paging, sorting and grouping keep it. */
  const populationKey = $derived('problem' in verify ? undefined : writeState(population(current)).toString());
  /** Where support is remembered: its population, which list choices share, so Back to any of them keeps the page's height. */
  function remembering() {
    return `${base}/verify?${writeState(population(data.state))}`;
  }
  /** The population's search under the range the list was read in. */
  const supportSearch = () => writeState({ ...population(data.state), from: data.range!.from, to: data.range!.to });
  /** Facets the reader opened beyond Status and Verdict; each is read only while open. */
  let opened = $state.raw<readonly string[]>([]);
  /** Each opened facet's own read, until the population's next support read counts it too. */
  let extra = $state.raw<Readonly<Record<string, { facet?: FacetRailProps; labels?: Readonly<Record<string, string>>; problem?: Problem }>>>({});
  /** The facets the shown support counted; a facet closed since then is not, so reopening it reads it again. */
  let countedFacets = $state.raw<readonly string[]>(VERIFY_OPEN);
  const reading = new Map<string, AbortController>();
  const forget = () => (reading.forEach((each) => each.abort()), reading.clear(), (extra = {}));
  /** Read support for the current population, counting every open facet. */
  const readSupport = () => {
    if (!data.range || 'problem' in data.verify) return Promise.resolve();
    forget();
    countedFacets = [...VERIFY_OPEN, ...opened];
    const search = supportSearch();
    if (opened.length) search.set('facets', [...VERIFY_OPEN, ...opened].join(','));
    return streamed.read(`${base}/verify/support?${search}`, remembering());
  };
  $effect.pre(() => {
    void populationKey;
    untrack(() => {
      forget();
      countedFacets = VERIFY_OPEN;
      if ('problem' in verify) return streamed.follow(undefined, remembering());
      if (verify.support) return streamed.follow(verify.support, remembering());
      void readSupport();
    });
  });
  onDestroy(forget);
  /** Open `column` and count it, one read under the shown population; close it, and its counts are dropped. */
  function toggleFacet(column: string) {
    reading.get(column)?.abort();
    reading.delete(column);
    const { [column]: _, ...rest } = extra;
    extra = rest;
    countedFacets = countedFacets.filter((each) => each !== column);
    if (opened.includes(column)) return void (opened = opened.filter((each) => each !== column));
    opened = [...opened, column];
    if (!data.range || 'problem' in data.verify) return;
    const search = supportSearch();
    search.set('facets', column);
    search.set('charts', '0');
    const controller = new AbortController();
    reading.set(column, controller);
    fetch(`${base}/verify/support?${search}`, { signal: controller.signal })
      .then(async (response) => {
        const body = await response.json();
        if (!response.ok) throw body;
        if (reading.get(column) === controller) extra = { ...extra, [column]: { facet: body.facets[column], labels: body.labels } };
      })
      .catch((error: unknown) => {
        if (controller.signal.aborted || reading.get(column) !== controller) return;
        const problem = typeof error === 'object' && error !== null && 'code' in error ? (error as Problem) : wyrdProblem('upstream', 'The facet could not be read.');
        extra = { ...extra, [column]: { problem } };
      })
      .finally(() => reading.get(column) === controller && reading.delete(column));
  }
  const support = $derived(streamed.value);
  const labels = $derived(Object.assign({}, support?.labels, ...Object.values(extra).map((each) => each.labels)) as Record<string, string>);
  /** Each open facet's counts: its own read once settled, else the population's support. */
  const facetOf = (column: string): FacetRailProps | undefined => extra[column]?.facet ?? (countedFacets.includes(column) ? support?.facets[column] : undefined);
  /** The open facets whose counts are read, as one rail in rail order. */
  const rail = $derived.by((): FacetRailProps | undefined => {
    const read = VERIFY_FACETS.filter((column) => (VERIFY_OPEN as readonly string[]).includes(column) || opened.includes(column))
      .map(facetOf)
      .filter((facet): facet is FacetRailProps => facet?.result.state === 'populated' || facet?.result.state === 'empty');
    if (!read.length) return undefined;
    const facets = read.flatMap((facet) => ('data' in facet.result ? facet.result.data.facets : []));
    const input = { ...read[0].input, facets: facets.map((facet) => facet.column) };
    return { input, result: read.every((facet) => facet.result.state === 'empty') ? read[0].result : { state: 'populated', data: { facets } } };
  });
  const where = $derived(whereText(current));

  /** The URL of `next`, on its first page when it reads another list. */
  const href = (next: ObserveState) => {
    const search = writeState(moved(current, next));
    return `${base}/verify${search.size ? `?${search}` : ''}`;
  };
  const go = (next: ObserveState) => goto(href(next), { keepFocus: true, noScroll: true });

  /** Host-reported action states, by action name. */
  let actions = $state<Record<string, ActionState>>({});
  /** Each component's intents: validated against its catalog entry, then mapped to the next URL. */
  function onaction(component: ComponentName) {
    return (intent: ActionIntent) => {
      const valid = validateIntent(component, intent);
      if ('code' in valid) return void (actions[intent.name] = { state: 'error', problem: valid });
      const next = verifyStep(current, valid, href(current));
      if ('unavailable' in next) return void (actions[valid.name] = { state: 'unavailable', reason: next.unavailable });
      delete actions[valid.name];
      if ('open' in next) return void goto(`${base}/verify/executions/${encodeURIComponent(next.open)}`);
      if ('pull' in next) return void goto(`${base}${next.pull}`);
      if ('query' in next) return void goto(`${base}/query?${next.query}`);
      void go(next.state);
    };
  }

  // Live waits for each refresh, its list and then its support, before timing the next, so slow refreshes never pile up.
  // Live alone, not the state object each refresh replaces: a refresh must not restart the timer it is timing.
  const live = $derived(current.live);
  $effect(() => {
    if (!live) return;
    let timer: ReturnType<typeof setTimeout>;
    let stopped = false;
    const refresh = async () => {
      await invalidate('wyrd:verify');
      if (!stopped) await readSupport();
    };
    const tick = () => (timer = setTimeout(() => void refresh().finally(() => stopped || tick()), LIVE_MS));
    tick();
    return () => ((stopped = true), clearTimeout(timer));
  });

  /** Zoom the applied range around its centre by `factor`: ½ zooms in, 2 out. */
  function zoom(factor: number) {
    if (!data.range) return;
    const [from, to] = [Date.parse(data.range.from), Date.parse(data.range.to)];
    const [centre, half] = [(from + to) / 2, ((to - from) * factor) / 2];
    void go(zoomed(current, centre - half, centre + half));
  }
  function apply(range: PickedRange, tz: Zone) {
    void go({ ...current, tz, ...('last' in range ? { last: range.last, from: undefined, to: undefined } : range) });
  }
  /** The Group by choices as the approved design words them. */
  const GROUP_NAMES = { run_id: 'run', subject_name: 'Card', service_name: 'Service', group_id: 'session', pull_request: 'pull request' } as const;
  /** The exact Verifier definition a Verifier facet value names, when the host could name it. */
  function definition(column: string, value: unknown) {
    const [name, version] = (column === 'verifier_card_uid' && labels[String(value)]?.split('@')) || [];
    if (!name || !version) return undefined;
    return { href: `${base}/cards/detail?${new URLSearchParams({ kind: 'Verifier', name, version })}`, label: `Open Verifier ${name}@${version}` };
  }
  const zoomedIn = $derived(current.from !== undefined);
  /** Executions under the applied filters and range: the status facet counts every one, in fewer values than a facet reads. */
  const total = $derived.by(() => {
    const statuses = support?.facets.status?.result;
    if (!statuses || !('data' in statuses)) return undefined;
    return statuses.data.facets[0]?.values.rows.reduce((sum, row) => sum + Number(row[1]), 0);
  });
  /** The Verifier chart's key: each series in its colour; a fourth series only ever counts the rest. */
  const key = (order: readonly string[]) => Object.fromEntries(order.map((name, index) => [name, SERIES[index]]));
  /** How many executions a chart counts, beside its title. */
  function counted(chart: ChartProps) {
    if (chart.result.state !== 'populated') return undefined;
    const at = chart.result.data.columns.findIndex((column) => column.name === 'executions');
    return { value: chart.result.data.rows.reduce((sum, row) => sum + Number(row[at]), 0).toLocaleString('en-US') };
  }
</script>

<svelte:head><title>Verify · {data.tenant.name} · Wyrd</title></svelte:head>

<header class="top">
  <h1 class="sr-only">Verify</h1>
  <p class="crumbs"><span>{data.tenant.name}</span> / <strong>Verify</strong></p>
</header>

<div class="board">
  <div class="toolbar">
    <div class="where" title="Active filters from the facet rail">
      <span class="filter-lbl">Filters</span>
      {#if current.where.length}
        <span class="chips">
          {#each current.where as f, idx (`${f.column}:${f.value}:${idx}`)}
            <a class="chip" href={href({ ...current, where: current.where.filter((_, i) => i !== idx) })} title="Remove filter">{f.column} = {f.value} ×</a>
          {/each}
        </span>
      {/if}
      <output class={current.where.length ? 'sr-only' : ''} aria-label="WHERE: read-only projection of the active filters">{#if where}{where}{:else}<span class="hint">select facet values to filter</span>{/if}</output>
      {#if current.where.length}<a href={href({ ...current, where: [] })}>Clear</a>{/if}
    </div>
    <span class="group" role="group" aria-label="Zoom">
      <button type="button" class="icon" aria-label="Zoom out" disabled={!data.range} onclick={() => zoom(2)}>−</button>
      <button type="button" class="icon" aria-label="Zoom in" disabled={!data.range} onclick={() => zoom(0.5)}>+</button>
    </span>
    <TimePicker range={appliedRange(current)} zone={current.tz} presets={PRESETS} onapply={apply} />
    <button type="button" class="live" aria-pressed={current.live} onclick={() => go({ ...current, live: !current.live })}>
      <span class="dot" aria-hidden="true"></span>{current.live ? 'Live' : 'Paused'}
    </button>
  </div>

  {#if 'problem' in verify}
    <EmptyState state="error" problem={verify.problem} />
  {:else}
    <section class="overview" aria-label="Timelines" data-panel="charts">
      <header>
        <p class="h">Drag across either chart to zoom both</p>
        {#if zoomedIn && data.range}
          <span class="zoomed">{data.range.from.slice(0, 19)}Z → {data.range.to.slice(0, 19)}Z</span>
          <button type="button" class="reset" onclick={() => go({ ...current, from: undefined, to: undefined })}>Reset zoom</button>
        {/if}
      </header>
      {#if support}
        <Updating pending={streamed.pending}>
          <div class="pair">
            <div class="panel chart"><Chart {...support.charts.verdicts} compact bars bucket={support.charts.bucket} colors={VERDICTS} headline={counted(support.charts.verdicts)} {actions} onaction={onaction('Chart')} /></div>
            <div class="panel chart"><Chart {...support.charts.verifiers} compact bars bucket={support.charts.bucket} colors={key(support.charts.verifierSeries)} headline={counted(support.charts.verifiers)} {actions} onaction={onaction('Chart')} /></div>
          </div>
        </Updating>
      {:else}
        <div class="pair">
          <div class="panel chart"><EmptyState state={streamed.problem ? 'error' : 'loading'} problem={streamed.problem} title={streamed.problem ? undefined : 'Reading the timelines'} /></div>
        </div>
      {/if}
    </section>
    <div class="listbar">
      <span class="by" role="group" aria-label="Group by">
        <span>Group by</span>
        {#each [undefined, ...VERIFY_GROUPS] as column (column ?? '')}
          <button type="button" class="icon" aria-pressed={current.group === column} onclick={() => go({ ...current, group: column })}>{column ? GROUP_NAMES[column] : 'none'}</button>
        {/each}
      </span>
      {#if total !== undefined}<span class="total" aria-busy={streamed.pending ? 'true' : undefined}>{total.toLocaleString('en-US')} executions</span>{/if}
    </div>
    <div class="split">
      <div data-panel="facets">
        {#if rail}<Updating pending={streamed.pending}><FacetRail {...rail} {labels} link={definition} {actions} onaction={onaction('FacetRail')} /></Updating>{:else if !support}<EmptyState state={streamed.problem ? 'error' : 'loading'} problem={streamed.problem} title={streamed.problem ? undefined : 'Counting the facets'} />{/if}
        <ul class="facets" aria-label="More facets">
          {#each VERIFY_FACETS as column (column)}
            {@const fixed = (VERIFY_OPEN as readonly string[]).includes(column)}
            {@const open = fixed || opened.includes(column)}
            {@const facet = open ? facetOf(column) : undefined}
            {@const problem = extra[column]?.problem ?? (facet && 'problem' in facet.result ? facet.result.problem : undefined)}
            {#if !fixed || problem}
              <li>
                {#if !fixed}<button type="button" class="facet" aria-expanded={open} onclick={() => toggleFacet(column)}>{open ? '−' : '+'} {columnLabel(column)}</button>{:else}<span class="facet">{columnLabel(column)}</span>{/if}
                {#if problem}<span class="refused">{problem.title} ({problem.code})</span>{:else if open && !facet && support}<span class="counting">Counting…</span>{/if}
              </li>
            {/if}
          {/each}
        </ul>
      </div>
      <div data-panel="list"><RecordTable {...verify.list} {labels} {actions} onaction={onaction('RecordTable')} /></div>
    </div>
  {/if}
</div>

<style>
  /* The previous population's total while its successor is read. */
  .total[aria-busy='true'] {
    opacity: 0.5;
  }
  .top {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px 48px;
    min-height: 58px;
    box-sizing: border-box;
    padding: 0 24px;
    border-bottom: 1px solid var(--border);
  }
  .crumbs {
    margin: 0;
    color: var(--muted);
    font: 13px var(--font-sans);
  }
  .crumbs strong {
    color: var(--text);
    font-weight: var(--weight-strong);
  }
  .board {
    display: flex;
    flex-direction: column;
    gap: 16px;
    padding: 16px 24px 24px;
  }
  .toolbar {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
  }
  .where {
    display: flex;
    flex: 1 1 360px;
    align-items: center;
    gap: 8px;
    min-height: 34px;
    box-sizing: border-box;
    padding: 4px 10px;
    border: 1px dashed var(--border);
    border-radius: var(--r);
    background: var(--surface-2);
    color: var(--muted);
    font: 12px var(--font-sans);
  }
  .filter-lbl {
    font-size: 11px;
    font-weight: var(--weight-strong);
    text-transform: uppercase;
    letter-spacing: 0.06em;
  }
  .chips {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    flex: 1;
  }
  .chip {
    display: inline-flex;
    align-items: center;
    padding: 2px 8px;
    border: 1px solid var(--selected-border);
    border-radius: var(--r);
    background: var(--declare-soft);
    color: var(--text);
    font: 12px var(--font-mono);
    text-decoration: none;
  }
  .chip:hover {
    border-color: var(--declare);
  }
  .where:focus-within {
    box-shadow: 0 0 0 2px var(--declare-soft);
  }
  .group {
    display: inline-flex;
  }
  .group .icon + .icon {
    margin-left: -1px;
  }
  .icon,
  .live {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    min-width: 34px;
    height: 34px;
    box-sizing: border-box;
    padding: 0 10px;
    border: 1px solid var(--border);
    border-radius: var(--r);
    background: var(--surface);
    color: var(--text);
    font: 13px var(--font-sans);
    text-decoration: none;
    cursor: pointer;
  }
  .icon:disabled {
    color: var(--muted);
    cursor: not-allowed;
  }
  .dot {
    width: 8px;
    height: 8px;
    border: 1px solid var(--muted);
    border-radius: 50%;
  }
  .live[aria-pressed='true'] .dot {
    border-color: var(--ok);
    background: var(--ok);
  }
  .panel {
    border: 1px solid var(--border);
    border-radius: var(--r);
    background: var(--surface);
  }
  .overview {
    display: grid;
    gap: 8px;
  }
  .chart {
    min-width: 0;
    padding: 12px 14px;
  }
  .overview header {
    display: flex;
    flex-wrap: wrap;
    justify-content: space-between;
    gap: 8px;
  }
  .h {
    margin: 0;
    color: var(--muted);
    font: 11px var(--font-mono);
    letter-spacing: 0.06em;
    text-transform: uppercase;
  }
  .listbar {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 8px 12px;
    font: 13px var(--font-mono);
  }
  .by {
    display: inline-flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 6px;
    color: var(--muted);
    font: 12px var(--font-mono);
  }
  .by .icon {
    height: 28px;
    margin-left: -1px;
    font: 12px var(--font-mono);
  }
  .by .icon[aria-pressed='true'] {
    border-color: var(--selected-border);
    background: var(--selected);
  }
  .total {
    margin-left: auto;
    color: var(--muted);
    font: 12px var(--font-mono);
  }
  .where output {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    color: var(--text);
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .hint,
  .zoomed {
    color: var(--muted);
    font: 12px var(--font-mono);
  }
  .reset {
    padding: 0;
    border: 0;
    background: none;
    color: var(--declare);
    font: 12px var(--font-mono);
    cursor: pointer;
  }
  .where a {
    color: var(--muted);
  }
  .facets {
    display: flex;
    flex-direction: column;
    gap: 2px;
    margin: 14px 0 0;
    padding: 0;
    list-style: none;
  }
  .facet {
    padding: 4px 0;
    border: 0;
    background: none;
    color: var(--muted);
    font: 11px var(--font-mono);
    letter-spacing: 0.06em;
    text-align: left;
    text-transform: uppercase;
    cursor: pointer;
  }
  .facet:focus-visible {
    outline: 2px solid var(--declare);
  }
  .counting {
    display: block;
    color: var(--muted);
    font: 12px var(--font-sans);
  }
  .refused {
    display: block;
    color: var(--danger);
    font: 12px var(--font-sans);
  }
  .pair {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(280px, 1fr));
    gap: 16px;
  }
  .split {
    display: grid;
    grid-template-columns: minmax(180px, 220px) minmax(0, 1fr);
    gap: 16px;
    align-items: start;
  }
  /* Eight columns: tighter cells leave each value more room. */
  [data-panel='list'] :global(:is(th, td)) {
    padding-inline: 8px;
  }
  @media (max-width: 720px) {
    .top,
    .board {
      padding-inline: 16px;
    }
    .split {
      grid-template-columns: minmax(0, 1fr);
    }
  }
</style>
