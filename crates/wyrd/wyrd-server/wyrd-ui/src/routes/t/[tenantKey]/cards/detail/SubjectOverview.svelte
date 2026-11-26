<!--
  The main column of one exact Model or Data version's Overview: what the
  version declares, then what was observed about it. Drift is only what the
  bound Verifiers reported; telemetry only the records naming this version.
  An absent report or record is said, never drawn as a zero.
-->
<script lang="ts">
  import { EmptyState, Panel, StatusPill, fmtDuration, fmtNumber, fmtShortId, fmtYaml, type ArtifactTableProps } from 'wyrd-ai-ui';
  import type { RegisteredCard } from 'wyrd-ai-ui/loaders';
  import type { CardTypes } from 'wyrd-ai';
  import { writeDetail } from '$lib/cards-host';
  import { queryHref, type DriftWindow, type Query } from '$lib/overview';
  import { DRIFT_WINDOW, TELEMETRY_WINDOW, driftBindingKey, type SubjectSections } from '$lib/subject-host';
  import Vitals from '$lib/Vitals.svelte';

  interface Props {
    base: string;
    /** Where Query returns to: this page. */
    back: string;
    card: RegisteredCard;
    sections: SubjectSections | undefined;
    artifacts: ArtifactTableProps;
  }

  let { base, back, card, sections, artifacts }: Props = $props();

  const model = $derived(card.kind === 'Model' ? (card.spec as CardTypes.ModelSpec) : undefined);
  const data = $derived(card.kind === 'Data' ? (card.spec as CardTypes.DataSpec) : undefined);
  const drift = $derived(sections?.drift);
  const telemetry = $derived(sections?.telemetry);

  /** The Model's loader as its interface declares it: the custom loader class, or the framework and its version. */
  const loader = $derived.by(() => {
    if (!model) return undefined;
    const meta = model.interface.meta as { framework_version?: string; loader_module?: string; loader_class?: string };
    return meta.loader_module && meta.loader_class
      ? { name: `${meta.loader_module}.${meta.loader_class}`, sub: 'loader_module · loader_class', version: meta.framework_version }
      : { name: model.interface.kind, sub: 'framework', version: meta.framework_version };
  });

  /** Each reported feature with its windows oldest first: the reports as the Drift engine recorded them. */
  const features = $derived.by(() => {
    if (drift?.state !== 'populated') return [];
    const byFeature = new Map<string, { feature: string; verifier: string; requirement: string; windows: { at: DriftWindow; score: number | null; threshold: number | null; verdict: string }[] }>();
    for (const at of [...drift.data].reverse())
      for (const [feature, report] of Object.entries(at.features)) {
        const key = `${at.verifier_card_uid}:${at.requirement}:${feature}`;
        const entry = byFeature.get(key) ?? { feature, verifier: at.verifier_card_uid, requirement: at.requirement, windows: [] };
        entry.windows.push({ at, ...report });
        byFeature.set(key, entry);
      }
    return [...byFeature.values()];
  });
  /** The newest recorded report of every Verifier and requirement that judged `column`, in first-reported order; never one overall verdict. */
  const latest = (column: string) => features.filter((each) => each.feature === column).map((each) => each.windows.at(-1)!);
  const verifier = (uid: string) => sections?.verifiers[uid];

  /**
   * Where each Model drift series ran, as its owner Service declares it: the
   * Verifier, the Service it is bound on and the binding's cadence. A refused
   * or missing context says so; the read horizon is the source line's.
   */
  const driftContext = $derived.by(() => {
    if (drift?.state !== 'populated' || !sections) return '';
    const said = new Map<string, string>();
    for (const window of drift.data) {
      const key = driftBindingKey(window);
      if (said.has(key)) continue;
      const name = verifier(window.verifier_card_uid)?.name ?? window.verifier_card_uid;
      const binding = sections.bindings[key];
      said.set(
        key,
        !window.workload_card_uid || !binding
          ? `${name} · no binding owner recorded`
          : binding.state === 'populated'
            ? `${name} · bound on Service ${binding.data.service.name} · ${binding.data.runsOn ?? 'binding not declared'}`
            : binding.state === 'denied' || binding.state === 'error'
              ? `${name} · binding context unavailable (${binding.problem.code})`
              : name
      );
    }
    return [...said.values()].join('; ');
  });
  const tone = (verdict: string) => (verdict === 'Drift' || verdict === 'Failed' ? ('danger' as const) : verdict === 'NoDrift' || verdict === 'Passed' ? ('ok' as const) : ('neutral' as const));
  const score = (value: number | null) => (value === null ? '—' : value.toFixed(3));
  const method = (window: DriftWindow) => window.method ?? 'drift';
  const day = (instant: string | null) => (instant ? instant.slice(5, 10) : '—');

  /**
   * A polyline over the recorded scores in a 160-wide box, nulls skipped, as
   * the approved plots draw it: the threshold is said beside the plot, never
   * drawn. A single recorded window is a point at the newest edge, never a
   * drawn trend.
   */
  function plot(windows: readonly { score: number | null }[], height: number) {
    const scores = windows.flatMap((each) => (each.score === null ? [] : [each.score]));
    const top = Math.max(...scores, 0) || 1;
    const y = (value: number) => (height - 4 - (value / top) * (height - 8)).toFixed(1);
    const step = scores.length > 1 ? 160 / (scores.length - 1) : 0;
    return {
      single: scores.length === 1,
      path: scores.length === 1 ? `M158 ${y(scores[0])} h0.01` : scores.map((value, index) => `${index ? 'L' : 'M'}${(index * step).toFixed(1)} ${y(value)}`).join(' ')
    };
  }

  /** A record count, or "—" when that source recorded nothing: an absent source is not a zero. */
  const recorded = (count: number) => (count ? fmtNumber(count) : '—');
  const telemetryVitals = $derived(
    telemetry?.state === 'populated'
      ? [
          { label: 'Spans', value: recorded(telemetry.data.spans), sub: telemetry.data.spans ? `${fmtNumber(telemetry.data.errors)} status_code ERROR` : 'traces.spans' },
          { label: 'p95', value: telemetry.data.p95 === null ? '—' : fmtDuration(Math.round(telemetry.data.p95 / 1e6)), sub: 'span duration_nano' },
          { label: 'Logs', value: recorded(telemetry.data.logs), sub: 'logs.records' },
          { label: 'Metric points', value: recorded(telemetry.data.metrics), sub: 'metrics.points' }
        ]
      : []
  );
</script>

{#if model && loader}
  <Panel title="Interface" note="{model.interface.kind}{loader.version ? ` ${loader.version}` : ''} · task {model.task_type} · signature declared">
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling region must be reachable by keyboard -->
    <div class="scroll" role="region" aria-label="Signature" tabindex="0">
      <div class="interface">
        {@render fields('Inputs', model.signature.inputs)}
        <div class="node self"><span>{loader.name}</span><small>{loader.sub}</small></div>
        {@render fields('Outputs', model.signature.outputs)}
      </div>
    </div>
  </Panel>
  {@render files()}
  <Panel title="Telemetry attributed to this Card" note="spans, logs and metrics with subject_card_uid = this Model · last {TELEMETRY_WINDOW}">
    {#if telemetry?.state === 'populated'}
      <Vitals label="Telemetry" items={telemetryVitals} />
    {:else if telemetry?.state === 'empty'}
      <div class="empty">
        <b>Nothing recorded for this Model in the last {TELEMETRY_WINDOW}.</b>
        Records are attributed to a Card only when they carry the wyrd.card_uid attribute. Spans get it automatically inside an SDK Run scope; logs and metrics need it set on each record.
        <pre>{`with state.run(card_uid="${card.metadata.uid}"):\n    ...`}</pre>
      </div>
    {:else if telemetry?.state === 'denied' || telemetry?.state === 'error'}
      <EmptyState state={telemetry.state} problem={telemetry.problem} />
    {/if}
    {#if telemetry}{@render source('traces.spans, logs.records, metrics.points WHERE subject_card_uid = this Model', telemetry.query)}{/if}
  </Panel>
  <Panel title="Drift" note={driftContext || undefined}>
    {#if drift?.state === 'populated'}
      {#each features as feature (`${feature.verifier}:${feature.requirement}:${feature.feature}`)}
        {@const newest = feature.windows.at(-1)!}
        {@const line = plot(feature.windows, 60)}
        <div class="drift flush" data-feature={feature.feature}>
          <div class="vital">
            <span class="h">{feature.feature} · {method(newest.at)}</span>
            <span class="vv">{score(newest.score)}</span>
            <span class="vs">threshold {score(newest.threshold)} · <StatusPill tone={tone(newest.verdict)} label={newest.verdict} /></span>
            <span class="vs">{@render verifierLink(feature.verifier)} · {feature.requirement}</span>
          </div>
          <div class="chart">
            <svg width="100%" height="60" viewBox="0 0 160 60" preserveAspectRatio="none" role="img" aria-label="{feature.feature} {method(newest.at)} score per window">
              <path d={line.path} class="score" class:point={line.single} vector-effect="non-scaling-stroke" />
            </svg>
            <div class="axis"><span>{day(feature.windows[0].at.window_end)}</span><span>window_end</span><span>{day(newest.at.window_end)}</span></div>
          </div>
        </div>
      {/each}
    {:else}
      {@render driftAbsent()}
    {/if}
    {#if drift}{@render source(`verification.results JOIN execution_outputs WHERE subject_card_uid = this Model · last ${DRIFT_WINDOW}`, drift.query)}{/if}
  </Panel>
{:else if data}
  <Panel title="Schema" note="spec.schema · drift from the latest window of each Verifier that uses this Data as baseline">
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling region must be reachable by keyboard -->
    <div class="scroll" role="region" aria-label="Column drift" tabindex="0">
    <table>
      <thead><tr><th>Column</th><th>dtype</th><th>Drift check</th><th>Latest</th></tr></thead>
      <tbody>
        {#each data.schema.columns ?? [] as column (column.name)}
          {@const reports = latest(column.name)}
          <tr data-column={column.name}>
            <td>{column.name}</td>
            <td class="sub">{column.dtype}</td>
            {#if reports.length}
              <td class="sub">
                {#each reports as report, index (index)}<div data-check={report.at.requirement}>{@render verifierLink(report.at.verifier_card_uid)} · {method(report.at)}{report.threshold === null ? '' : ` · threshold ${score(report.threshold)}`}</div>{/each}
              </td>
              <td>
                {#each reports as report, index (index)}<div><StatusPill tone={tone(report.verdict)} label="{method(report.at)} {score(report.score)} · {report.verdict}" /></div>{/each}
              </td>
            {:else}
              <td colspan="2" class="sub">{drift?.state === 'populated' || drift?.state === 'empty' ? 'no drift report names this column' : 'unavailable'}</td>
            {/if}
          </tr>
        {:else}
          <tr><td colspan="4" class="sub">The schema declares no columns.</td></tr>
        {/each}
      </tbody>
    </table>
    </div>
    {#if drift?.state !== 'populated'}{@render driftAbsent()}{/if}
    {#if drift}{@render source('verification.results JOIN execution_outputs WHERE verifier_card_uid IN this Data\'s baseline Verifiers', drift.query)}{/if}
  </Panel>
  {#each features as feature (`${feature.verifier}:${feature.requirement}:${feature.feature}`)}
    {@const newest = feature.windows.at(-1)!}
    {@const line = plot(feature.windows, 80)}
    <Panel title="{feature.feature} · {method(newest.at)} per window" note="{verifier(feature.verifier)?.name ?? feature.verifier} · requirement {feature.requirement}">
      <div class="chart" data-feature={feature.feature}>
        <svg width="100%" height="80" viewBox="0 0 160 80" preserveAspectRatio="none" role="img" aria-label="{feature.feature} {method(newest.at)} score per window">
          <path d={line.path} class="score" class:point={line.single} vector-effect="non-scaling-stroke" />
        </svg>
        <div class="axis"><span>{day(feature.windows[0].at.window_end)}</span><span>{newest.threshold === null ? 'window_end' : `threshold ${score(newest.threshold)} ─ ─`}</span><span>{day(newest.at.window_end)}</span></div>
      </div>
    </Panel>
  {/each}
  <Panel title="Declared" note="everything else in spec">
    <dl class="kv">
      <dt>splits</dt><dd>{#if data.splits && Object.keys(data.splits).length}{fmtYaml(data.splits).trim()}{:else}<span class="sub">none declared</span>{/if}</dd>
      <dt>target_columns</dt><dd>{#if data.target_columns?.length}{data.target_columns.join(', ')}{:else}<span class="sub">none declared</span>{/if}</dd>
      <dt>sql</dt><dd>{#if data.sql}{fmtYaml(data.sql).trim()}{:else}<span class="sub">none declared · file-backed {data.interface.kind}</span>{/if}</dd>
    </dl>
  </Panel>
{/if}

{#snippet fields(side: string, list: CardTypes.ModelSignature['inputs'])}
  <div class="side">
    <span class="h">{side} · {list.length}</span>
    {#each list as field (field.name)}
      <div class="node"><span>{field.name}</span><small>{field.dtype}{field.shape?.length ? ` · ${JSON.stringify(field.shape)}` : ''}{field.nullable ? ' · nullable' : ''}</small></div>
    {:else}
      <span class="sub">none declared</span>
    {/each}
  </div>
{/snippet}

{#snippet files()}
  <Panel title="Artifacts" note="content-addressed">
    {#if artifacts.result.state === 'populated'}
      <table>
        <thead><tr><th>File</th><th>Type</th><th>Hash</th><th><span class="visually-hidden">Download</span></th></tr></thead>
        <tbody>
          {#each artifacts.result.data as file (file.relative_path)}
            <tr>
              <td>{file.relative_path}</td>
              <td class="sub">{file.content_type ?? '—'}</td>
              <td class="sub" title={file.sha256}>
                sha256 {fmtShortId(file.sha256)} <button type="button" class="copy" aria-label="Copy sha256 of {file.relative_path}" onclick={() => navigator.clipboard.writeText(file.sha256).catch(() => {})}>⧉</button>
              </td>
              <td class="download">
                {#if card.metadata.uid}<a href="{base}/cards/artifact?{new URLSearchParams({ uid: card.metadata.uid, path: file.relative_path })}" download>Download</a>{/if}
              </td>
            </tr>
          {/each}
        </tbody>
      </table>
    {:else if artifacts.result.state === 'empty'}
      <EmptyState state="empty" title={artifacts.result.reason} />
    {:else if artifacts.result.state === 'denied' || artifacts.result.state === 'error'}
      <EmptyState state={artifacts.result.state} problem={artifacts.result.problem} />
    {/if}
  </Panel>
{/snippet}

{#snippet verifierLink(uid: string)}
  {@const named = verifier(uid)}
  {#if named}<a href="{base}/cards/detail{writeDetail(named)}">{named.name}</a>{:else}<span>{uid}</span>{/if}
{/snippet}

{#snippet driftAbsent()}
  {#if drift?.state === 'empty'}
    <EmptyState state="empty" title="No drift reported" detail={drift.reason} />
  {:else if drift?.state === 'denied' || drift?.state === 'error'}
    <EmptyState state={drift.state} problem={drift.problem} />
  {/if}
{/snippet}

{#snippet source(text: string, query: Query)}
  <div class="src flush">
    <span>source</span>
    <code>{text}</code>
    <a href={queryHref(base, query, back)}>Open in Query ↗</a>
  </div>
{/snippet}

<style>
  .scroll {
    overflow-x: auto;
  }
  .interface {
    display: grid;
    grid-template-columns: minmax(0, 1fr) 220px minmax(0, 1fr);
    gap: 16px;
    align-items: center;
    min-width: 520px;
  }
  .side {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }
  .h {
    color: var(--muted);
    font: 400 11px var(--font-mono);
    letter-spacing: 0.06em;
    text-transform: uppercase;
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
    font: 12px var(--font-mono);
  }
  .node small {
    color: var(--muted);
    font-size: 10.5px;
  }
  .node.self {
    align-items: center;
    padding: 16px 12px;
    border: 2px solid var(--declare);
    background: var(--declare-soft);
    text-align: center;
  }
  .drift {
    display: grid;
    grid-template-columns: 200px minmax(0, 1fr);
  }
  .drift + .drift {
    border-top: 1px solid var(--border-soft);
  }
  @media (max-width: 767px) {
    .drift {
      grid-template-columns: minmax(0, 1fr);
    }
    .drift .vital {
      border-right: 0;
      border-bottom: 1px solid var(--border-soft);
    }
  }
  .vital {
    display: flex;
    flex-direction: column;
    gap: 4px;
    min-width: 0;
    padding: 14px 16px;
    border-right: 1px solid var(--border);
  }
  .vv {
    color: var(--text);
    font: var(--weight-strong) 22px var(--font-sans);
  }
  .vs,
  .axis {
    color: var(--muted);
    font: 11px var(--font-mono);
  }
  .chart {
    min-width: 0;
    padding: 14px 16px;
  }
  .axis {
    display: flex;
    justify-content: space-between;
    font-size: 10.5px;
  }
  path {
    fill: none;
    stroke-width: 1.5;
  }
  .score {
    stroke: var(--declare);
  }
  .point {
    stroke-linecap: round;
    stroke-width: 6;
  }
  .empty {
    display: flex;
    flex-direction: column;
    gap: 8px;
    border: 1px dashed var(--border);
    padding: 22px 16px;
    color: var(--muted);
    font: 12px var(--font-mono);
  }
  .empty b {
    color: var(--text);
    font: var(--weight-strong) 13px var(--font-sans);
  }
  .empty pre {
    border: 0;
    padding: 0;
    background: none;
    color: var(--text);
    font: inherit;
  }
  .src {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 10px;
    padding: 8px 16px;
    border-top: 1px solid var(--border-soft);
    color: var(--muted);
    font: 11px var(--font-mono);
  }
  .src code {
    min-width: 0;
    overflow: hidden;
    font: inherit;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .src a {
    margin-left: auto;
    white-space: nowrap;
  }
  a {
    color: var(--declare);
  }
  .sub {
    color: var(--muted);
    font-size: 11px;
  }
  .download {
    text-align: right;
  }
  .visually-hidden {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip-path: inset(50%);
  }
  .copy {
    border: 0;
    padding: 0;
    background: none;
    color: var(--muted);
    cursor: pointer;
  }
  .kv {
    display: grid;
    grid-template-columns: 120px minmax(0, 1fr);
    gap: 8px 12px;
    margin: 0;
    font: 12px var(--font-mono);
  }
  dt {
    color: var(--muted);
  }
  dd {
    margin: 0;
    overflow-wrap: anywhere;
    white-space: pre-wrap;
  }
</style>
