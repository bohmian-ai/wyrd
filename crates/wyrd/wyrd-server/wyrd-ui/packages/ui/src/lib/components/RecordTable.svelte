<!--
  Signal rows as typed cells: one row per root span for traces, one per span,
  log record or metric point otherwise, or the rows of authored SQL. Trace
  rows carry span and error counts read for the visible traces only.

  Only a signal list reads canonical columns: its headings are words and its
  durations, statuses, instants and services are typed cells. Authored SQL keeps
  its returned headings, whatever its aliases are called, with each column's
  Arrow type beneath; rows are numbered in returned order, numbers are grouped
  and right-aligned and an empty value reads NULL. Its footer counts rows and
  columns and states the order.

  A live list holds what is on screen, rows and counts together, while the
  reader hovers, focuses or scrolls it, after it opens a record until the
  reader resumes, or while the host pauses it; it offers "↑ N new" instead of
  moving rows under the pointer. The footer states the returned extent and
  never a total it did not read.

  A trace, span or log list sorts on the server: a sortable heading asks the
  host to read it again in that column's order, and Newer and Older ask for
  the page before the first row or after the last. Authored SQL is refused
  rather than truncated, so its rows are complete and sort in the page.

  Columns hides read columns; a host that passes `oncolumns` instead offers
  every column the signal may show and reads the reader's choice again. CSV
  saves the rows and columns on screen. A host that passes `controls` places
  Wrap, Columns and CSV in that element, such as its list bar, instead of
  above the table; a host `tools` snippet renders before them.

  Span rows show their shortened trace and parent span ids before Duration,
  and trace rows their counts before Status; a log record's severity reads in
  its level's colour, decided by the recorded severity number.

  An executions list reads Status and Verdict as separate pills; an execution
  with no recorded verdict says so and never borrows one. Its ids are
  shortened with the exact value as their title, and a host that passes
  `labels` names a value it read, such as a Verifier Card UID, without
  changing what a row holds or filters by. A row opens its exact execution.
-->
<script lang="ts">
  import type { Snippet } from 'svelte';
  import type { ActionProps, QueryResult } from '../contract.js';
  import { EXECUTION_VERDICTS, KEY_COLUMNS, LIST_LIMIT, STATUS_NAMES, cellText, rowsCsv, columnLabel, isInstant, listSort, severityLevel, shortId, shownColumns, signalColumns, sortColumns, type ListSort, type RecordTableProps } from '../loaders.js';
  import { fmtCount, fmtNumber } from '../format.js';
  import { columnIndex, numeric } from '../plot.js';
  import ActionButton from './ActionButton.svelte';
  import ActionNote from './ActionNote.svelte';
  import StatusMark from './StatusMark.svelte';
  import DurationBar from './DurationBar.svelte';
  import EmptyState from './EmptyState.svelte';
  import StatusPill, { type Tone } from './StatusPill.svelte';

  let {
    input,
    executed,
    result,
    actions = {},
    onaction,
    paused = false,
    oncolumns,
    controls,
    tools: hostTools,
    labels = {},
    more
  }: RecordTableProps &
    ActionProps & { paused?: boolean; oncolumns?: (columns: readonly string[]) => void; controls?: HTMLElement; tools?: Snippet; labels?: Readonly<Record<string, string>>; more?: { total: number; next?: () => void } } = $props();

  /** Keep `node` inside `target` while it is mounted. */
  const placeIn = (target: HTMLElement) => (node: HTMLElement) => {
    target.append(node);
    return () => node.remove();
  };

  const TONES: Record<number, Tone> = { 0: 'neutral', 1: 'ok', 2: 'danger' };
  const NOUNS = { traces: ['trace', 'traces'], spans: ['span', 'spans'], logs: ['record', 'records'], metrics: ['point', 'points'], executions: ['execution', 'executions'] } as const;
  /** An execution's outcome columns stay in view at the right while its identity columns scroll beneath them. */
  const pinned = (column: string) => (signal === 'executions' && (column === 'status' || column === 'verdict') ? `pin pin-${column}` : undefined);
  /** When an execution was accepted: the clock time alone within the last day, else the date too. */
  const recorded = (value: string) => (Date.now() - Date.parse(value) < 86_400_000 ? value.slice(11, 19) : text('recorded_at', value));
  /** A group of executions in words: how many, then how many of each recorded verdict and how many with none. */
  function tally(members: readonly (readonly unknown[])[]) {
    const at = rows ? columnIndex(rows, 'verdict') : -1;
    const n = (verdict: string | null) => members.filter((row) => row[at] === verdict).length;
    return [counted(members.length), ...EXECUTION_VERDICTS.filter((verdict) => n(verdict)).map((verdict) => `${n(verdict)} ${verdict}`), ...(n(null) ? [`${n(null)} no verdict`] : [])].join(' · ');
  }
  /** The executions table's `min-width` in its style: below it the table scrolls sideways and the foot says so. */
  const EXECUTIONS_MIN = 880;
  let width = $state(0);
  /** Groups the reader collapsed, by key. */
  let collapsed = $state.raw<ReadonlySet<string>>(new Set());
  const UNSETTLED = 'No result of this direct execution is retained.';
  /** Execution columns that hold a UUID: shown shortened, or as the name the host read for it. A session id is the caller's own text and is shown whole. */
  const isId = (column: string) => signal === 'executions' && column !== 'group_id' && (column.endsWith('_id') || column.endsWith('_uid'));
  const signal = $derived('signal' in input ? input.signal : undefined);
  const nouns = $derived(signal ? NOUNS[signal] : (['row', 'rows'] as const));
  const noun = $derived(nouns[1]);
  /** `n` rows in words: "1 trace", "2 traces". */
  const counted = (n: number) => `${fmtCount(n)} ${nouns[n === 1 ? 0 : 1]}`;
  /** The columns before which a span row's ids and a trace row's counts render; absent from the view, they end the row. */
  const extrasBefore = $derived(signal === 'spans' ? 'duration_nano' : 'status_code');
  const extraCount = $derived(signal === 'traces' || signal === 'spans' ? 2 : 0);
  const loaded = $derived(result.state === 'populated' ? result.data : result.state === 'empty' ? { rows: result.data.rows } : undefined);
  const latest = $derived(loaded?.rows);

  /** The signal list's column projection; authored SQL has none. */
  const projection = $derived('signal' in input ? shownColumns(input) : undefined);
  /**
   * Rows, counts, columns and executed query on screen while the reader holds
   * a live list. A changed projection replaces the snapshot once a read that
   * carries every new column lands, so headings, cells, CSV and Open in Query
   * always describe one read.
   */
  let held = $state.raw<{ data: NonNullable<typeof loaded>; columns: typeof projection; executed: typeof executed }>();
  let reading = $state(false);
  /** A record opened from this list, until the reader resumes. */
  let opened = $state(false);
  const holding = $derived(input.live === true && (paused || reading || opened));
  const same = (a: readonly string[] | undefined, b: readonly string[] | undefined) => JSON.stringify(a) === JSON.stringify(b);
  $effect.pre(() => {
    if (!holding) held = undefined;
    else if (loaded && (!held || (!same(held.columns, projection) && (projection ?? []).every((column) => columnIndex(loaded.rows, column) >= 0))))
      held = { data: loaded, columns: projection, executed };
  });
  const shown = $derived(held?.data ?? loaded);
  const query = $derived(held ? held.executed : executed);
  const rows = $derived(shown?.rows);
  function resume() {
    held = undefined;
    reading = false;
    opened = false;
  }

  const columns = $derived(rows ? ((held ? held.columns : projection) ?? rows.columns.map((column) => column.name)) : []);
  /** Columns the reader hid with Columns; reads are unchanged. */
  let hidden = $state.raw<ReadonlySet<string>>(new Set());
  const visible = $derived(columns.filter((column) => !hidden.has(column)));
  const extrasLast = $derived(!visible.includes(extrasBefore));
  let wrap = $state(false);
  const heading = (column: string) => (signal ? columnLabel(column) : column);
  /** The order the rows are read in, in words. */
  const ordering = $derived('sort' in input && input.sort ? `by ${heading(input.sort.column)} ${input.sort.desc ? '↓' : '↑'}` : 'newest first');
  const text = (column: string, value: unknown) => cellText(signal ? column : '', value);

  const keyOf = (data: QueryResult, row: readonly unknown[]) => {
    const keys = signal ? KEY_COLUMNS[signal].map((name) => row[columnIndex(data, name)]) : [];
    return JSON.stringify(keys.length ? keys : row);
  };
  const fresh = $derived.by(() => {
    const before = held?.data.rows;
    if (!before || !latest || before === latest) return 0;
    const seen = new Set(before.rows.map((row) => keyOf(before, row)));
    return latest.rows.filter((row) => !seen.has(keyOf(latest, row))).length;
  });

  const counts = $derived(shown?.counts);
  /** A count cell before its read lands, or after it was refused. */
  const pending = $derived(counts?.state === 'denied' || counts?.state === 'error' ? '—' : '…');
  const byTrace = $derived(
    new Map(counts?.state === 'populated' ? counts.data.rows.map((row) => [String(row[0]), [numeric(row[1]), numeric(row[2])]]) : [])
  );
  const longest = $derived(
    rows && signal && columns.includes('duration_nano') ? Math.max(0, ...rows.rows.map((row) => numeric(row[columnIndex(rows, 'duration_nano')]) / 1e6)) : 0
  );
  const durationMs = (data: QueryResult, row: readonly unknown[]) => numeric(row[columnIndex(data, 'duration_nano')]) / 1e6;
  /** The listed rows' 95th-percentile duration; a row above it draws its bar in the p95 colour. */
  const p95 = $derived.by(() => {
    if (!longest || !rows) return Infinity;
    const sorted = rows.rows.map((row) => durationMs(rows, row)).sort((a, b) => a - b);
    return sorted[Math.ceil(sorted.length * 0.95) - 1];
  });
  /** A canonical span row whose recorded status is OTLP error; a listed trace also reads as an error when it counts any error span. */
  const erring = (data: QueryResult, row: readonly unknown[]) =>
    (signal === 'traces' || signal === 'spans') && columnIndex(data, 'status_code') >= 0 && numeric(row[columnIndex(data, 'status_code')]) === 2;

  const page = $derived(shown?.page);
  /** A metric point list that returned its whole limit may have older rows it did not read. */
  const limited = $derived(signal === 'metrics' && rows !== undefined && rows.rows.length >= (input.limit ?? LIST_LIMIT));

  /** Authored SQL's in-page order, until the reader picks another. */
  let local = $state<ListSort>();
  /** The applied order: the list's server sort, or authored SQL's in-page one. */
  const order = $derived(signal ? listSort(signal, 'signal' in input ? input.sort : undefined) : local);
  /** The column a heading sorts by: a log's severity by its number, so levels order by rank. */
  const sortKey = (column: string) => (signal === 'logs' && column === 'severity_text' ? 'severity_number' : column);
  const sortable = (column: string) => (signal ? onaction !== undefined && sortColumns(signal).includes(sortKey(column)) : true);
  /** Sort by `column`: the other direction when it is the sort, else newest or largest first for times and numbers, A to Z otherwise. */
  function sort(heading: string) {
    if (!rows) return;
    const column = sortKey(heading);
    const value = rows.rows.map((row) => row[columnIndex(rows, column)]).find((each) => each !== null);
    const next = { column, desc: order?.column === column ? !order.desc : (signal !== undefined && isInstant(column)) || typeof value === 'number' };
    if (signal) onaction?.({ name: 'record.sort', input: next });
    else local = next;
  }
  /** Rows in their order: as read for a signal list, else sorted in the page with empty values last. */
  const sorted = $derived.by(() => {
    if (!rows) return [];
    if (signal || !local) return rows.rows;
    const { column, desc } = local;
    const at = columnIndex(rows, column);
    const compare = (a: unknown, b: unknown) => (typeof a === 'number' && typeof b === 'number' ? a - b : String(a).localeCompare(String(b)));
    return [...rows.rows].sort((a, b) => (a[at] === null ? (b[at] === null ? 0 : 1) : b[at] === null ? -1 : (desc ? -1 : 1) * compare(a[at], b[at])));
  });

  /** Authored SQL's returned position of each row, kept under an in-page sort. */
  const numbers = $derived(new Map(rows?.rows.map((row, at) => [row, at + 1]) ?? []));
  const NUMERIC = /^(U?Int|Float|Decimal)/;
  const typeOf = (column: string) => (rows ? rows.columns[columnIndex(rows, column)]?.data_type : undefined) ?? '';
  const isNumber = (column: string) => !signal && NUMERIC.test(typeOf(column));
  /** An authored number grouped, at most three fraction digits; an integer too wide for a double keeps every digit. */
  function sqlText(column: string, value: unknown): string {
    if (!isNumber(column)) return text(column, value);
    if (typeof value === 'number') return fmtNumber(value);
    if (typeof value === 'string' && /^-?\d+$/.test(value)) return BigInt(value).toLocaleString('en-US');
    return text(column, value);
  }

  /**
   * Rows split by the groupBy column, groups in first-seen order. Groups are
   * keyed by the typed value; a caption shared by distinct values gains the value's
   * JSON spelling, so formatting never merges or confuses groups.
   */
  const groups = $derived.by(() => {
    if (!rows) return [];
    const at = input.groupBy ? columnIndex(rows, input.groupBy) : -1;
    const grouped = new Map<string, { value: unknown; members: (readonly unknown[])[] }>();
    for (const row of sorted) {
      const key = at < 0 ? '' : JSON.stringify(row[at] ?? null);
      const group = grouped.get(key) ?? { value: row[at] ?? null, members: [] };
      group.members.push(row);
      grouped.set(key, group);
    }
    const captions = [...grouped.values()].map(({ value }) => labels[String(value)] ?? text(input.groupBy ?? '', value));
    return [...grouped].map(([key, { value, members }], index) => {
      const caption = captions[index];
      return { key, members, caption: captions.indexOf(caption) === captions.lastIndexOf(caption) ? caption : `${caption} (${JSON.stringify(value)})` };
    });
  });

  const openState = $derived(actions['record.open']);
  const openable = $derived(signal !== undefined && signal !== 'metrics' && onaction !== undefined);
  function open(data: QueryResult, row: readonly unknown[]) {
    if (!openable || openState?.state === 'pending' || openState?.state === 'unavailable') return;
    const at = (name: string) => row[columnIndex(data, name)];
    const target =
      signal === 'executions'
        ? { execution_id: at('execution_id') }
        : signal === 'logs'
        ? { log: { time_unix_nano: at('time_unix_nano'), observed_time_unix_nano: at('observed_time_unix_nano'), wyrd_request_id: at('wyrd_request_id') } }
        : { trace_id: at('trace_id'), span_id: at('span_id') };
    opened = input.live === true;
    onaction?.({ name: 'record.open', input: target });
  }

  /** Open the review sets of `pull`, a pull request column value (`<Repository Card>#<number>`), at the row's own review set. */
  function openPull(pull: string, generation: unknown) {
    const at = pull.lastIndexOf('#');
    onaction?.({ name: 'pull_request.open', input: { repository: pull.slice(0, at), number: Number(pull.slice(at + 1)), ...(typeof generation === 'string' ? { generation } : {}) } });
  }

  function onscroll(event: Event) {
    reading = (event.currentTarget as HTMLElement).scrollTop > 0;
  }
  /** The columns Columns offers: every column of the signal when the host reads the choice, else the read ones. */
  const offeredColumns = $derived(oncolumns && signal ? signalColumns(signal) : columns);
  const isShown = (column: string) => visible.includes(column);
  /** Show or hide `column`; false when the change was refused because no column would remain. */
  function toggle(column: string): boolean {
    if (oncolumns && signal) {
      const next = offeredColumns.filter((each) => (each === column ? !isShown(each) : isShown(each)));
      if (next.length) oncolumns(next);
      return next.length > 0;
    }
    const next = new Set(hidden);
    if (!next.delete(column)) next.add(column);
    hidden = next;
    return true;
  }
  /** The rows on screen as RFC 4180 CSV, cells as their exact returned text. */
  const csv = $derived(rows ? rowsCsv(rows, visible) : '');
</script>

{#if rows && rows.rows.length > 0}
  <div class="table" data-signal={signal ?? 'sql'}>
    {#if input.live}
      <p class="live" role="status">
        {#if holding}
          <button type="button" onclick={resume}
            >Live paused{opened ? ' while a record is open' : reading ? ' while you read' : ''} · {fresh > 0 ? `↑ ${fresh} new ${noun}` : 'Resume'}</button
          >
        {:else}
          <span class="quiet">Live</span>
        {/if}
      </p>
    {/if}
    {#if counts?.state === 'denied' || counts?.state === 'error'}
      <p class="note" role="note">Span and error counts unavailable: {counts.problem.title} ({counts.problem.code})</p>
    {/if}
    <div class="frame">
      {#if signal && controls}
        <span class="tools" {@attach placeIn(controls)}>{@render hostTools?.()}{@render tools()}</span>
      {:else if signal && !more}
        <div class="bar">
          <span>{counted(rows.rows.length)} · {ordering}</span>
          <span class="tools">{@render hostTools?.()}{@render tools()}</span>
        </div>
      {/if}
      <div
        class="scroll"
        class:wrap
        role="region"
        aria-label="{signal ?? 'Query'} rows"
        bind:clientWidth={width}
        {onscroll}
        onmouseenter={() => (reading = true)}
        onmouseleave={(event) => (reading = event.currentTarget.scrollTop > 0)}
        onfocusin={() => (reading = true)}
        onfocusout={(event) => (reading = event.currentTarget.contains(event.relatedTarget as Node) || event.currentTarget.scrollTop > 0)}
      >
        <table>
          <thead>
            <tr>
              {#if !signal}<th scope="col" class="rn"><span class="sr-only">Row</span></th>{/if}
              {#each visible as column (column)}
                {#if column === extrasBefore}{@render extraHeads()}{/if}<th scope="col" class={pinned(column)} class:number={isNumber(column)} title={signal ? column : `${column} · ${typeOf(column)}`} aria-sort={order?.column === sortKey(column) ? (order.desc ? 'descending' : 'ascending') : undefined}
                  >{#if !signal}<button type="button" class="sort typed" onclick={() => sort(column)}
                      ><span class="hn"><span>{column}</span><span class="ht">{typeOf(column)}</span></span><span class="arrow" aria-hidden="true">{order?.column === column ? (order.desc ? '↓' : '↑') : '↕'}</span></button
                    >{:else if sortable(column)}<button type="button" class="sort" onclick={() => sort(column)}
                      >{heading(column)}{#if order?.column === sortKey(column)}<span aria-hidden="true">{order.desc ? ' ↓' : ' ↑'}</span>{/if}</button
                    >{:else}{heading(column)}{/if}</th
                >
              {/each}
              {#if extrasLast}{@render extraHeads()}{/if}
            </tr>
          </thead>
          <tbody>
            {#each groups as { key, caption, members } (key)}
              {#if input.groupBy}
                {#if signal === 'executions'}
                  {@const shut = collapsed.has(key)}
                  <tr class="group"><th scope="rowgroup" colspan={visible.length + extraCount}><span class="ghead">
                    <button type="button" class="toggle" aria-expanded={!shut} aria-label="{shut ? 'Expand' : 'Collapse'} {caption}" onclick={() => (collapsed = new Set(shut ? [...collapsed].filter((each) => each !== key) : [...collapsed, key]))}>{shut ? '▸' : '▾'}</button>
                    {#if key === 'null'}<b>Ungrouped</b><span class="null">no {heading(input.groupBy).toLowerCase()}</span>{:else}<b>{caption}</b>{/if}
                    <span class="null tally">{tally(members)}</span>
                  </span></th></tr>
                {:else}
                <tr class="group"><th scope="rowgroup" colspan={visible.length + extraCount}>{heading(input.groupBy)} = {caption} · {members.length}</th></tr>
                {/if}
              {/if}
              {#each collapsed.has(key) ? [] : members as row, index (index)}
                {@const traceCounts = byTrace.get(String(row[columnIndex(rows, 'trace_id')]))}
                <tr
                  class:openable
                  class:error={erring(rows, row) || (traceCounts?.[1] ?? 0) > 0}
                  class:slow={longest > 0 && durationMs(rows, row) > p95}
                  tabindex={openable ? 0 : undefined}
                  onclick={() => open(rows, row)}
                  onkeydown={(event) => event.key === 'Enter' && open(rows, row)}
                >
                  {#if !signal}<td class="rn">{numbers.get(row)}</td>{/if}
                  {#each visible as column (column)}
                    {@const value = row[columnIndex(rows, column)]}
                    {#if column === extrasBefore}{@render extras(rows, row, traceCounts)}{/if}<td class:name={signal && column === 'name'} class:number={isNumber(column)} class={pinned(column)}>
                      {#if signal === 'executions' && column === 'verdict'}
                        {#if value != null}<StatusMark value={String(value)} badge />{:else}<span class="null">none</span>{/if}
                      {:else if signal === 'executions' && column === 'status'}
                        <StatusMark value={String(value)} title={value === 'not recorded' ? UNSETTLED : undefined} />
                      {:else if signal === 'executions' && column === 'pull_request' && typeof value === 'string'}
                        <button type="button" class="pull" title="Open the review sets of {value}" onclick={(event) => (event.stopPropagation(), openPull(value, row[columnIndex(rows, 'review_set')]))}>{value}</button>
                      {:else if signal === 'executions' && column === 'head' && typeof value === 'string'}
                        <span class="id" title={value}>{value.slice(0, 7)}</span>
                      {:else if signal === 'executions' && value === null}
                        <span class="null">—</span>
                      {:else if signal === 'executions' && column === 'recorded_at'}
                        <time datetime={String(value)} title={String(value)}>{recorded(String(value))}</time>
                      {:else if signal === 'executions' && column === 'verifier_card_uid'}
                        <span class:id={!labels[String(value)]} title={labels[String(value)] ?? String(value)}>{labels[String(value)]?.split('@')[0] ?? shortId(String(value))}</span>
                      {:else if !signal}
                        {#if value === null}<span class="null sqlnull">NULL</span>{:else}<span title={typeof value === 'string' && String(value).length > 40 ? String(value) : undefined}>{sqlText(column, value)}</span>{/if}
                      {:else if value === null}
                        <span class="null">{text(column, value)}</span>
                      {:else if column === 'duration_nano'}
                        <DurationBar ms={Math.round(numeric(value) / 1e6)} max={longest} />
                      {:else if column === 'status_code' && STATUS_NAMES[numeric(value)]}
                        <StatusPill tone={TONES[numeric(value)]} label={STATUS_NAMES[numeric(value)]} />
                      {:else if signal === 'logs' && column === 'severity_text'}
                        <span class="level-{severityLevel(row[columnIndex(rows, 'severity_number')])}">{text(column, value)}</span>
                      {:else if column === 'service_name'}
                        <span class="chip" title={String(value)}>{String(value)}</span>
                      {:else if isId(column)}
                        <span class:id={!labels[String(value)]} title={String(value)}>{labels[String(value)] ?? shortId(String(value))}</span>
                      {:else if isInstant(column)}
                        <time datetime={String(value)} title={String(value)}>{text(column, value)}</time>
                      {:else}
                        <span title={typeof value === 'string' && value.length > 40 ? value : undefined}>{text(column, value)}</span>
                      {/if}
                    </td>
                  {/each}
                  {#if extrasLast}{@render extras(rows, row, traceCounts)}{/if}
                </tr>
              {/each}
            {/each}
          </tbody>
        </table>
      </div>
      {#if more}
        <p class="foot">
          <span>Showing {fmtCount(rows.rows.length)} of {fmtCount(more.total)} · {ordering}{#if width && width < EXECUTIONS_MIN}{' '}· scroll the table sideways for every column{/if}{#if !more.next && rows.rows.length < more.total}{' '}· narrow the range or filters to read older {noun}{/if}</span>
          {#if more.next}<button type="button" class="next" onclick={more.next}>Show {Math.min(LIST_LIMIT, more.total - rows.rows.length)} more</button>{/if}
        </p>
      {:else if page}
        <nav class="foot pager" aria-label="Pages">
          <span>Showing {counted(rows.rows.length)}{#if signal === 'spans' && openable}{' '}· a trace id opens that trace{/if}</span>
          {#if onaction}
            <span class="pages">
              <button type="button" disabled={!page.newer} onclick={() => page.newer && onaction?.({ name: 'record.page', input: { before: page.newer } })}>‹ Newer</button>
              <button type="button" disabled={!page.older} onclick={() => page.older && onaction?.({ name: 'record.page', input: { after: page.older } })}>Older ›</button>
            </span>
          {/if}
        </nav>
      {:else if !signal}
        <p class="foot sqlfoot">
          <span>{fmtCount(rows.rows.length)} {rows.rows.length === 1 ? 'row' : 'rows'} · {visible.length} {visible.length === 1 ? 'column' : 'columns'}</span>
          <span>{local ? `sorted by ${local.column} in the page` : 'in returned order'}</span>
        </p>
      {:else}
        <p class="foot">
          Showing {counted(rows.rows.length)}{#if limited}{' '}· newest {fmtCount(rows.rows.length)} read, older {noun} not read{/if}
        </p>
      {/if}
    </div>
    <ActionNote state={openState} />
    {#if query && !more && onaction}
      <span class="query">
        <ActionButton
          variant="link"
          label="Open in Query"
          icon="↗"
          state={actions['record.open_in_query']}
          onclick={() => onaction?.({ name: 'record.open_in_query', input: query })}
        />
      </span>
    {/if}
  </div>
{:else if result.state === 'empty'}
  <EmptyState state="empty" title={result.reason} />
{:else if result.state === 'loading'}
  <EmptyState state="loading" title="Loading {signal ?? 'query'} rows" />
{:else if result.state === 'denied' || result.state === 'error'}
  <EmptyState state={result.state} problem={result.problem} />
{/if}

{#snippet extraHeads()}
  {#if signal === 'traces'}<th scope="col" class="number">spans</th><th scope="col" class="number">errors</th>{/if}
  {#if signal === 'spans'}<th scope="col" title="trace_id">Trace</th><th scope="col" title="parent_span_id">Parent</th>{/if}
{/snippet}

{#snippet extras(data: QueryResult, row: readonly unknown[], traceCounts: number[] | undefined)}
  {#if signal === 'traces'}
    <td class="number">{traceCounts ? fmtCount(traceCounts[0]) : pending}</td>
    <td class="number" class:errors={(traceCounts?.[1] ?? 0) > 0}>{traceCounts ? fmtCount(traceCounts[1]) : pending}</td>
  {:else if signal === 'spans'}
    {@const trace = String(row[columnIndex(data, 'trace_id')])}
    {@const parent = row[columnIndex(data, 'parent_span_id')]}
    <td><span class="id" title={trace}>{shortId(trace)}</span></td>
    <td>{#if parent === null}<span class="null">root</span>{:else}<span title={String(parent)}>{shortId(String(parent))}</span>{/if}</td>
  {/if}
{/snippet}

{#snippet tools()}
  <button type="button" aria-pressed={wrap} onclick={() => (wrap = !wrap)}>Wrap lines</button>
  <details class="columns">
    <summary>Columns</summary>
    <fieldset>
      <legend>Shown columns</legend>
      {#each offeredColumns as column (column)}
        <label title={column}><input
            type="checkbox"
            checked={isShown(column)}
            onchange={(event) => {
              // A refused change, hiding the last column, leaves the box as listed.
              if (!toggle(column)) event.currentTarget.checked = isShown(column);
            }}
          /> {heading(column)}</label>
      {/each}
    </fieldset>
  </details>
  <a class="csv" href="data:text/csv;charset=utf-8,{encodeURIComponent(csv)}" download="{signal}.csv">CSV</a>
{/snippet}

<style>
  .pull {
    padding: 0;
    border: 0;
    background: transparent;
    color: var(--declare);
    font: inherit;
    cursor: pointer;
  }
  .pull:hover {
    text-decoration: underline;
  }
  .query {
    align-self: flex-end;
  }
  .table {
    display: flex;
    flex-direction: column;
    gap: 8px;
    min-width: 0;
    color: var(--text);
    font-family: var(--font-sans);
  }
  .frame {
    display: flex;
    flex-direction: column;
    min-width: 0;
    border: 1px solid var(--border);
    border-radius: var(--r);
    background: var(--surface);
  }
  .bar {
    display: flex;
    flex-wrap: wrap;
    justify-content: space-between;
    align-items: center;
    gap: 8px;
    padding: 10px 14px;
    border-bottom: 1px solid var(--border);
    font: 12px var(--font-mono);
  }
  .tools {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    min-width: 0;
  }
  .tools button,
  .csv,
  summary {
    display: inline-flex;
    align-items: center;
    height: 28px;
    box-sizing: border-box;
    border: 1px solid var(--border);
    border-radius: var(--r);
    padding: 0 10px;
    background: var(--surface);
    color: var(--text);
    font: 12px var(--font-sans);
    cursor: pointer;
  }
  .tools button:hover,
  summary:hover {
    background: var(--surface-hover);
  }
  .tools button[aria-pressed='true'] {
    border-color: var(--declare);
    color: var(--declare);
  }
  summary {
    list-style: none;
  }
  summary::-webkit-details-marker {
    display: none;
  }
  .columns {
    position: relative;
  }
  fieldset {
    position: absolute;
    right: 0;
    z-index: 2;
    display: grid;
    gap: 4px;
    min-width: 180px;
    margin: 4px 0 0;
    border: 1px solid var(--border);
    border-radius: var(--r);
    padding: 8px 10px;
    background: var(--surface);
    font: 12px var(--font-mono);
  }
  legend {
    float: left;
    margin-bottom: 4px;
    color: var(--muted);
    font: 11px var(--font-mono);
    letter-spacing: 0.06em;
    text-transform: uppercase;
  }
  fieldset label {
    display: flex;
    gap: 6px;
    align-items: center;
    white-space: nowrap;
  }
  .scroll {
    max-height: 560px;
    overflow: auto;
  }
  table {
    width: 100%;
    border-collapse: collapse;
    font: 12px var(--font-mono);
  }
  th {
    position: sticky;
    top: 0;
    z-index: 1;
    height: 30px;
    padding: 0 14px;
    border-bottom: 1px solid var(--border-soft);
    background: var(--surface);
    color: var(--muted);
    font: 11px var(--font-mono);
    letter-spacing: 0.06em;
    text-align: left;
    text-transform: uppercase;
    white-space: nowrap;
  }
  .group th {
    position: static;
    color: var(--text);
    text-transform: none;
  }
  td {
    max-width: 360px;
    height: 40px;
    padding: 0 14px;
    border-bottom: 1px solid var(--border-soft);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  [data-signal='spans'] td {
    height: 34px;
  }
  [data-signal='logs'] th,
  [data-signal='logs'] td {
    padding: 0 10px;
  }
  [data-signal='logs'] td,
  [data-signal='metrics'] td,
  [data-signal='sql'] td {
    height: 30px;
  }
  .wrap td {
    white-space: normal;
    overflow-wrap: anywhere;
  }
  .number {
    text-align: right;
    font-variant-numeric: tabular-nums;
  }
  td :global(.duration) {
    min-width: 140px;
  }
  .error .name,
  .error :global(.duration .value) {
    color: var(--danger);
  }
  /* Ordinary, p95-or-slower and error durations, as in the Duration chart's key. */
  tr :global(.duration .bar) {
    background: var(--series-3);
  }
  .slow :global(.duration .bar) {
    background: var(--observe);
  }
  .error :global(.duration .bar) {
    background: var(--danger);
  }
  .chip {
    display: inline-block;
    max-width: 100%;
    box-sizing: border-box;
    border: 1px solid color-mix(in srgb, var(--declare) 40%, var(--border));
    border-radius: var(--r);
    padding: 1px 8px;
    background: var(--declare-soft);
    color: var(--declare);
    font: 11px var(--font-mono);
    overflow: hidden;
    text-overflow: ellipsis;
    vertical-align: middle;
  }
  .openable {
    cursor: pointer;
  }
  .openable:hover {
    background: var(--surface-hover);
  }
  .openable:focus-visible {
    outline: 2px solid var(--declare);
    outline-offset: -2px;
  }
  .null {
    color: var(--muted);
  }
  [data-signal='executions'] table {
    min-width: 880px;
  }
  .pin {
    position: sticky;
    width: 112px;
    min-width: 112px;
    box-sizing: border-box;
    background: var(--surface);
  }
  th.pin {
    z-index: 2;
  }
  .pin-status {
    right: 112px;
    box-shadow: -1px 0 0 var(--border-soft);
  }
  .pin-verdict {
    right: 0;
    text-align: right;
  }
  tr:hover .pin {
    background: var(--surface-hover);
  }
  .ghead {
    display: flex;
    align-items: center;
    gap: 8px;
  }
  .ghead .tally {
    margin-left: auto;
    font-size: 11px;
  }
  .next {
    padding: 0;
    border: 0;
    background: none;
    color: var(--declare);
    font: inherit;
    cursor: pointer;
  }
  .toggle {
    width: 18px;
    padding: 0;
    border: 0;
    background: transparent;
    color: var(--muted);
    cursor: pointer;
  }
  .errors,
  .level-error {
    color: var(--danger);
  }
  .level-warn {
    color: var(--warn);
  }
  .id {
    color: var(--declare);
  }
  .foot {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px 12px;
    margin: 0;
    padding: 10px 14px;
    color: var(--muted);
    font: 12px var(--font-mono);
  }
  .pager {
    border-top: 1px solid var(--border);
  }
  .pages {
    display: flex;
    gap: 12px;
    margin-left: auto;
  }
  .pager button,
  .sort {
    border: 0;
    padding: 0;
    background: none;
    color: var(--declare);
    font: inherit;
    letter-spacing: inherit;
    text-transform: inherit;
    cursor: pointer;
  }
  .sort {
    color: inherit;
  }
  .sort:hover {
    color: var(--declare);
  }
  .pager button:disabled {
    color: var(--muted);
    cursor: default;
  }
  .live,
  .note {
    margin: 0;
    color: var(--muted);
    font: 12px var(--font-sans);
  }
  .live {
    display: flex;
    justify-content: center;
  }
  .live button {
    display: inline-flex;
    align-items: center;
    height: 28px;
    box-sizing: border-box;
    border: 1px solid color-mix(in srgb, var(--declare) 40%, var(--border));
    border-radius: var(--r);
    padding: 0 10px;
    background: var(--declare-soft);
    color: var(--declare);
    font: 12px var(--font-sans);
    cursor: pointer;
  }
  .quiet {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip-path: inset(50%);
    white-space: nowrap;
  }
  .note {
    color: var(--warn);
  }
  button:focus-visible,
  summary:focus-visible {
    outline: 2px solid var(--declare);
    outline-offset: 1px;
  }
  /* Authored SQL: the workbench grid. Headings carry the Arrow type, rows their returned position, columns 1px rules. */
  [data-signal='sql'] table {
    border-collapse: separate;
    border-spacing: 0;
    font-variant-numeric: tabular-nums;
  }
  [data-signal='sql'] th {
    height: 44px;
    padding: 0;
    border-bottom: 1px solid var(--border);
    border-right: 1px solid var(--border-soft);
    background: var(--surface-2);
    letter-spacing: 0;
    text-transform: none;
  }
  [data-signal='sql'] td {
    max-width: 480px;
    padding: 0 12px;
    border-right: 1px solid var(--border-soft);
  }
  [data-signal='sql'] th:last-child,
  [data-signal='sql'] td:last-child {
    border-right: 0;
  }
  [data-signal='sql'] tbody tr:last-child td {
    border-bottom: 0;
  }
  [data-signal='sql'] tbody tr:hover td {
    background: var(--surface-hover);
  }
  .typed {
    display: flex;
    align-items: center;
    gap: 8px;
    width: 100%;
    height: 44px;
    padding: 0 12px;
    color: var(--text);
    font: 500 12px var(--font-mono);
  }
  .typed:hover {
    background: var(--surface-hover);
    color: var(--text);
  }
  th.number .typed {
    justify-content: flex-end;
  }
  .hn {
    display: flex;
    flex-direction: column;
    gap: 2px;
    text-align: left;
  }
  th.number .hn {
    text-align: right;
  }
  .ht {
    color: var(--muted);
    font: 400 10.5px var(--font-mono);
  }
  .arrow {
    color: var(--muted);
    visibility: hidden;
  }
  .typed:hover .arrow,
  th[aria-sort] .arrow {
    visibility: visible;
  }
  th[aria-sort] .arrow {
    color: var(--declare);
  }
  .rn {
    position: sticky;
    left: 0;
    width: 1%;
    padding: 0 10px;
    background: var(--surface-2);
    color: var(--muted);
    text-align: right;
  }
  th.rn {
    z-index: 2;
  }
  .sqlnull {
    font-style: italic;
  }
  .sqlfoot {
    justify-content: space-between;
    padding: 8px 12px;
    border-top: 1px solid var(--border);
    font-size: 11px;
  }
  .sr-only {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip: rect(0 0 0 0);
  }
</style>
