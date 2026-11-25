<!--
  The main column of one exact Model or Data version's Overview: what the
  version declares, then what was observed about it. Drift is only what the
  bound Verifiers reported; telemetry only the records naming this version.
  An absent report or record is said, never drawn as a zero.
-->
<script lang="ts">
  import { ArtifactTable, EmptyState, Panel, Sparkline, StatStrip, StatusPill, fmtAgo, fmtYaml, parseInstant, type ArtifactTableProps } from 'wyrd-ai-ui';
  import type { RegisteredCard } from 'wyrd-ai-ui/loaders';
  import type { CardTypes } from 'wyrd-ai';
  import { writeDetail } from '$lib/cards-host';
  import type { DriftWindow } from '$lib/overview';
  import { DRIFT_WINDOW, TELEMETRY_WINDOW, type SubjectSections } from '$lib/subject-host';

  interface Props {
    base: string;
    card: RegisteredCard;
    sections: SubjectSections | undefined;
    artifacts: ArtifactTableProps;
  }

  let { base, card, sections, artifacts }: Props = $props();

  const model = $derived(card.kind === 'Model' ? (card.spec as CardTypes.ModelSpec) : undefined);
  const data = $derived(card.kind === 'Data' ? (card.spec as CardTypes.DataSpec) : undefined);
  const drift = $derived(sections?.drift);

  /** Each reported feature with its windows oldest first and its newest report; the reports as the Drift engine recorded them. */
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
  const latest = (feature: string) => features.find((each) => each.feature === feature)?.windows.at(-1);
  const verifier = (uid: string) => sections?.verifiers[uid];
  const tone = (verdict: string) => (verdict === 'Drift' || verdict === 'Failed' ? ('danger' as const) : verdict === 'NoDrift' || verdict === 'Passed' ? ('ok' as const) : ('neutral' as const));
  const score = (value: number | null) => (value === null ? '—' : value.toFixed(3));
</script>

{#if model}
  <Panel title="Interface" note="{model.interface.kind} · task {model.task_type} · declared">
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling region must be reachable by keyboard -->
    <div class="scroll" role="region" aria-label="Signature" tabindex="0">
      <table>
        <thead><tr><th>Signature</th><th>Field</th><th>dtype</th><th>Shape</th><th>Nullable</th></tr></thead>
        <tbody>
          {#each [...model.signature.inputs.map((field) => ['input', field] as const), ...model.signature.outputs.map((field) => ['output', field] as const)] as [side, field] (`${side}:${field.name}`)}
            <tr>
              <td class="sub">{side}</td>
              <td>{field.name}</td>
              <td>{field.dtype}</td>
              <td class="sub">{field.shape?.length ? JSON.stringify(field.shape) : '—'}</td>
              <td class="sub">{field.nullable ? 'yes' : 'no'}</td>
            </tr>
          {:else}
            <tr><td colspan="5" class="sub">The signature declares no fields.</td></tr>
          {/each}
        </tbody>
      </table>
    </div>
  </Panel>
{:else if data}
  <Panel title="Schema" note="spec.schema · drift from each baseline Verifier's newest report">
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling region must be reachable by keyboard -->
    <div class="scroll" role="region" aria-label="Schema" tabindex="0">
      <table>
        <thead><tr><th>Column</th><th>dtype</th><th>Nullable</th><th>Drift check</th><th>Latest</th></tr></thead>
        <tbody>
          {#each data.schema.columns ?? [] as column (column.name)}
            {@const report = latest(column.name)}
            <tr data-column={column.name}>
              <td>{column.name}</td>
              <td>{column.dtype}</td>
              <td class="sub">{column.nullable ? 'yes' : 'no'}</td>
              {#if report}
                <td class="sub">{verifier(report.at.verifier_card_uid)?.name ?? report.at.verifier_card_uid} · {report.at.method ?? 'drift'}</td>
                <td><StatusPill tone={tone(report.verdict)} label="{score(report.score)} · {report.verdict}" /></td>
              {:else}
                <td colspan="2" class="sub">{drift?.state === 'populated' || drift?.state === 'empty' ? 'no drift report names this column' : 'unavailable'}</td>
              {/if}
            </tr>
          {:else}
            <tr><td colspan="5" class="sub">The schema declares no columns.</td></tr>
          {/each}
        </tbody>
      </table>
    </div>
  </Panel>
{/if}

{#if model}
  <ArtifactTable {...artifacts} />
  <Panel title="Telemetry attributed to this Card" note="subject_card_uid = this {card.kind} · last {TELEMETRY_WINDOW}">
    {#if sections?.telemetry}<StatStrip {...sections.telemetry} />{/if}
  </Panel>
{/if}

<Panel title="Drift" note="reported by the bound Verifiers · last {DRIFT_WINDOW}">
  {#if drift?.state === 'populated'}
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling region must be reachable by keyboard -->
    <div class="scroll" role="region" aria-label="Drift" tabindex="0">
      <table>
        <thead><tr><th>Feature</th><th>Verifier · requirement</th><th>Per window</th><th>Latest</th><th>Threshold</th><th>Reported</th></tr></thead>
        <tbody>
          {#each features as feature (`${feature.verifier}:${feature.requirement}:${feature.feature}`)}
            {@const newest = feature.windows.at(-1)!}
            {@const named = verifier(feature.verifier)}
            <tr data-feature={feature.feature}>
              <td>{feature.feature}</td>
              <td>
                {#if named}<a href="{base}/cards/detail{writeDetail(named)}">{named.name}</a>{:else}<span class="sub">{feature.verifier}</span>{/if}
                <span class="sub">· {feature.requirement}</span>
              </td>
              <td>
                <Sparkline points={feature.windows.flatMap((each) => (each.score === null ? [] : [each.score]))} label="{feature.feature} {newest.at.method ?? 'drift'} score per window" width={100} height={20} />
              </td>
              <td><StatusPill tone={tone(newest.verdict)} label="{score(newest.score)} · {newest.verdict}" /></td>
              <td class="sub">{score(newest.threshold)}</td>
              <td class="sub">{fmtAgo(parseInstant(newest.at.ended_at))}</td>
            </tr>
          {/each}
        </tbody>
      </table>
    </div>
  {:else if drift?.state === 'empty'}
    <EmptyState state="empty" title="No drift reported" detail={drift.reason} />
  {:else if drift?.state === 'denied' || drift?.state === 'error'}
    <EmptyState state={drift.state} problem={drift.problem} />
  {/if}
</Panel>

{#if data}
  <Panel title="Declared" note="everything else in spec">
    <dl class="kv">
      <dt>interface</dt><dd>{data.interface.kind}</dd>
      <dt>rows</dt><dd>{data.stats.row_count ?? '—'}</dd>
      <dt>columns</dt><dd>{data.stats.col_count ?? '—'}</dd>
      <dt>bytes</dt><dd>{data.stats.byte_count}</dd>
      <dt>sha256</dt><dd>{data.stats.sha256}</dd>
      {#if data.target_columns?.length}<dt>target_columns</dt><dd>{data.target_columns.join(', ')}</dd>{/if}
      {#if data.splits && Object.keys(data.splits).length}<dt>splits</dt><dd>{fmtYaml(data.splits).trim()}</dd>{/if}
      {#if data.sql}<dt>sql</dt><dd>{fmtYaml(data.sql).trim()}</dd>{/if}
    </dl>
  </Panel>
  <ArtifactTable {...artifacts} />
{/if}

<style>
  .scroll {
    overflow-x: auto;
  }
  table {
    width: 100%;
    min-width: 560px;
    border-collapse: collapse;
    font: 12px var(--font-mono);
  }
  th,
  td {
    padding: 6px 8px;
    border-bottom: 1px solid var(--border);
    text-align: left;
    vertical-align: middle;
  }
  th {
    color: var(--muted);
    font-weight: 500;
  }
  a {
    color: var(--declare);
  }
  .sub {
    color: var(--muted);
    font-size: 11px;
  }
  .kv {
    display: grid;
    grid-template-columns: max-content minmax(0, 1fr);
    gap: 6px 12px;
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
