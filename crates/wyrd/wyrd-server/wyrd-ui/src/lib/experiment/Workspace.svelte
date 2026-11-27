<!--
  One exact Experiment version's workspace: its Runs, then the selected Run's
  Metrics, Parameters, Artifacts, Plots, Hardware and Lineage, as the approved
  mock lays them out. The URL holds every view, selection, filter and page.
  Run summaries are read once and carried across pages: a tab change reuses
  the listed page, and a direct link to Runs that page does not hold reads
  exactly those Runs, once. Following the workspace rereads only the reads
  the visible page holds, on the boards' Live interval.
-->
<script lang="ts">
  import './experiment.css';
  import { goto } from '$app/navigation';
  import { page } from '$app/state';
  import { untrack } from 'svelte';
  import { EmptyState, StatusPill } from 'wyrd-ai-ui';
  import type { CardRef, CardTypes } from 'wyrd-ai';
  import {
    ExperimentData,
    LIVE_MS,
    RUN_VIEWS,
    namedRunsRead,
    patchState,
    readState,
    runsRead,
    writeState,
    type ExperimentState,
    type TrackingPage
  } from '$lib/experiment-host.svelte';
  import { holdReads, runTone, runLabel, type Workspace } from './workspace.svelte';
  import Runs from './Runs.svelte';
  import Metrics from './Metrics.svelte';
  import Parameters from './Parameters.svelte';
  import Artifacts from './Artifacts.svelte';
  import Plots from './Plots.svelte';
  import Hardware from './Hardware.svelte';
  import Lineage from './Lineage.svelte';

  let { experiment, base }: { experiment: CardRef & { uid: string }; base: string } = $props();

  const data = untrack(() => new ExperimentData(`${base}/cards/experiment`));
  const ui = $derived(readState(page.url.searchParams));
  const list = $derived(runsRead(experiment, ui));
  const listed = $derived(data.get<TrackingPage<CardTypes.RunSummary>>(list));
  const listItems = $derived(new Map((listed.state === 'populated' ? listed.data.items : []).map((run) => [run.run_id, run])));
  /** Overview lists Runs; another page lists them only to choose a default Run. */
  const needsList = $derived(ui.view === 'overview' || !ui.run);
  const runId = $derived(ui.run ?? (listed.state === 'populated' ? listed.data.items[0]?.run_id : undefined));
  const ids = $derived(runId ? [runId, ...ui.cmp] : [...ui.cmp]);
  /**
   * The Runs the listed page does not hold. A followed Run page rereads its
   * own Runs, since the list it came from is not visible to refresh.
   */
  const outside = $derived(
    needsList && listed.state === 'loading' ? [] : ids.filter((id) => (ui.live && ui.view !== 'overview') || !listItems.has(id))
  );
  const named = $derived(outside.length ? namedRunsRead(experiment, outside) : undefined);
  const namedHeld = $derived(named ? data.get<TrackingPage<CardTypes.RunSummary>>(named) : undefined);
  const summaries = $derived(new Map([...listItems, ...(namedHeld?.state === 'populated' ? namedHeld.data.items.map((run) => [run.run_id, run] as const) : [])]));
  const selected = $derived(runId ? summaries.get(runId) : undefined);
  const compared = $derived(ui.cmp.flatMap((id) => summaries.get(id) ?? []));

  holdReads(
    () => data,
    () => [needsList ? list : undefined, named]
  );

  // The one refresh owner: while followed, every held read that can change is reread, each after the last finished.
  $effect(() => {
    if (!ui.live) return;
    const controller = new AbortController();
    let timer: ReturnType<typeof setTimeout>;
    const tick = () => (timer = setTimeout(() => void data.refresh(controller.signal).finally(() => controller.signal.aborted || tick()), LIVE_MS));
    tick();
    return () => {
      clearTimeout(timer);
      controller.abort();
    };
  });

  const href = (patch: Partial<ExperimentState>) => `${page.url.pathname}${writeState(page.url.searchParams, patchState(ui, patch))}`;
  const go = (patch: Partial<ExperimentState>) => goto(href(patch), { keepFocus: true, noScroll: true });

  const ws: Workspace = {
    data,
    href,
    go,
    get experiment() {
      return experiment;
    },
    get base() {
      return base;
    },
    get state() {
      return ui;
    },
    get listed() {
      return listed;
    },
    get selected() {
      return selected;
    },
    get compared() {
      return compared;
    }
  };
  /** Pages that compare Runs; the others describe the selected Run alone. */
  const comparable = $derived(ui.view === 'overview' || ui.view === 'metrics' || ui.view === 'parameters');
  /** A refused Runs read the selected Run depends on, shown as its own problem rather than as loading. */
  const refused = $derived([needsList ? listed : undefined, namedHeld].find((held) => held?.state === 'denied' || held?.state === 'error'));
  /** The selected Run's state: still loading, refused, answered, or absent from this Experiment. */
  const lookup = $derived(
    selected
      ? 'found'
      : refused
        ? 'refused'
        : (named && namedHeld?.state !== 'populated') || (needsList && listed.state === 'loading')
          ? 'loading'
          : runId
            ? 'missing'
            : 'none'
  );
</script>

<div class="xw" data-testid="experiment-workspace" data-view={ui.view}>
  <nav class="scopes" aria-label="Experiment views">
    <div class="scope-group">
      <span class="h">Experiment · all runs</span>
      <div class="tabs"><a class="tab" href={href({ view: 'overview' })} data-tab="overview" aria-current={ui.view === 'overview' ? 'page' : undefined}>Runs</a></div>
    </div>
    <div class="scope-group run">
      <label class="h" for="run-pick">
        Selected run
        <select id="run-pick" class="vsel" data-testid="run-pick" value={runId} onchange={(event) => go({ run: event.currentTarget.value })} disabled={!summaries.size}>
          {#if runId && !summaries.has(runId)}<option value={runId}>{runId}</option>{/if}
          {#each summaries.values() as run (run.run_id)}<option value={run.run_id}>{runLabel(run)} · {run.status}</option>{/each}
        </select>
      </label>
      <div class="tabs">
        {#each RUN_VIEWS as tab (tab.id)}
          <a class="tab" href={href({ view: tab.id, run: runId })} data-tab={tab.id} aria-current={ui.view === tab.id ? 'page' : undefined}>{tab.label}</a>
        {/each}
      </div>
    </div>
    <span class="grow"></span>
    <button type="button" class="btn btn-sm live" data-testid="live-toggle" aria-pressed={ui.live} onclick={() => go({ live: !ui.live })}>
      <span aria-hidden="true">{ui.live ? '●' : '○'}</span> Live
    </button>
  </nav>

  <p class="scope-line" data-testid="scope">
    {#if ui.view === 'overview'}
      <b>Experiment scope.</b> Every Run recorded under <span class="mono small">{experiment.name}@{experiment.version}</span>. Choosing a Run sets the selected Run the
      Run pages describe.
    {:else if selected}
      <b>Run scope.</b>
      {runLabel(selected)} <span class="mono small muted">{selected.run_id}</span>
      <StatusPill tone={runTone(selected.status)} label={selected.status} />
      <span class="tag">recording <b>{selected.recording}</b></span>
      {#if ui.cmp.length && !comparable}<span class="muted small">Comparison ({ui.cmp.length}) applies to Runs, Metrics and Parameters.</span>{/if}
    {/if}
    {#if compared.length && comparable}
      <span class="muted small">compared with</span>
      {#each compared as run (run.run_id)}
        <span class="chip" data-compared={run.run_id}
          >{runLabel(run)}<a href={href({ cmp: ui.cmp.filter((id) => id !== run.run_id) })} aria-label="Remove {runLabel(run)} from comparison">✕</a></span
        >
      {/each}
    {/if}
  </p>

  {#if ui.view === 'overview'}
    <Runs {ws} />
  {:else if refused}
    <EmptyState state={refused.state} problem={'problem' in refused ? refused.problem : undefined} />
  {:else if lookup === 'loading'}
    <EmptyState state="loading" title="Loading the selected Run" />
  {:else if lookup === 'missing'}
    <EmptyState state="empty" title="Not a Run of this Experiment" detail="{runId} is not recorded under {experiment.name}@{experiment.version}." />
  {:else if lookup === 'none' || !selected}
    <EmptyState state="empty" title="No Runs recorded" detail="{experiment.name}@{experiment.version} has no recorded Run to describe yet." />
  {:else if ui.view === 'metrics'}
    <Metrics {ws} run={selected} />
  {:else if ui.view === 'parameters'}
    <Parameters {ws} run={selected} />
  {:else if ui.view === 'artifacts'}
    {#key selected.run_id}<Artifacts {ws} run={selected} />{/key}
  {:else if ui.view === 'plots'}
    <Plots {ws} run={selected} />
  {:else if ui.view === 'hardware'}
    <Hardware {ws} run={selected} />
  {:else}
    <Lineage {ws} run={selected} />
  {/if}
</div>

<style>
  .scopes {
    align-items: flex-end;
  }
  .live {
    align-self: center;
    margin-bottom: 6px;
  }
</style>
