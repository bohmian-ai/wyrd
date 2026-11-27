<!--
  What the selected Run declared: its exact input and output Cards, native
  table outputs and source provenance, all from the one Run record, and the
  verification judgments recorded against the exact Model versions it
  produced since it started. Nothing is inferred: an output with no judgment
  says so, and a judgment of another version is never shown as this Run's.
-->
<script lang="ts">
  import { CardRefChip, EmptyState, StatusMark, StatusPill } from 'wyrd-ai-ui';
  import { cardLabel, JUDGMENT_PAGE, type ExperimentRead, type QueryResult } from 'wyrd-ai-ui/loaders';
  import type { CardTypes } from 'wyrd-ai';
  import { holdReads, runLabel, runTone, utc, type Workspace } from './workspace.svelte';

  let { ws, run }: { ws: Workspace; run: CardTypes.RunSummary } = $props();

  const ui = $derived(ws.state);
  const recordRead = $derived<ExperimentRead>({ read: 'run', run_id: run.run_id });
  const held = $derived(ws.data.get<CardTypes.RunRecord>(recordRead));
  const record = $derived(held.state === 'populated' ? held.data : undefined);
  const inputs = $derived(record?.cards.filter((each) => each.role === 'input') ?? []);
  const outputs = $derived(record?.cards.filter((each) => each.role === 'output') ?? []);
  const models = $derived(outputs.flatMap((each) => (each.card.kind === 'Model' && each.card.uid ? [each.card.uid] : [])).slice(0, 20));
  const judgmentsRead = $derived<ExperimentRead | undefined>(
    models.length ? { read: 'judgments', models, since: run.started_at, ...(ui.jc ? { after: [...ui.jc] as [string, string] } : {}) } : undefined
  );
  holdReads(() => ws.data, () => [recordRead, judgmentsRead]);
  const judgments = $derived(judgmentsRead ? ws.data.get<QueryResult>(judgmentsRead) : undefined);
  const rows = $derived(judgments?.state === 'populated' ? judgments.data.rows : []);
  const next = $derived(rows.length >= JUDGMENT_PAGE ? ([String(rows.at(-1)?.[4]), String(rows.at(-1)?.[3])] as const) : undefined);
  const source = $derived(record?.source);
</script>

{#snippet refs(list: readonly CardTypes.RunCardAssociation[], empty: string)}
  <ul>
    {#each list as each (`${each.card.kind}:${each.card.name}@${each.card.version}:${each.context ?? ''}`)}
      <li data-card={`${each.card.kind}:${cardLabel(each.card)}`}>
        <CardRefChip cardRef={each.card} /><span class="sub">role {each.role}{each.context ? ` · context ${each.context}` : ''}</span>
      </li>
    {:else}
      <li><span class="muted">{empty}</span></li>
    {/each}
  </ul>
{/snippet}

{#if held.state !== 'populated'}
  <EmptyState state={held.state === 'empty' ? 'empty' : held.state} title={held.state === 'loading' ? 'Loading the Run record' : undefined} problem={'problem' in held ? held.problem : undefined} />
{:else if record}
  <section class="panel" aria-labelledby="ln-h">
    <header class="panel-bar"><h2 id="ln-h" class="ph">Recorded associations</h2><span class="muted small">exact references this run declared; nothing is inferred</span></header>
    <ol class="thread" data-testid="lineage">
      <li><h3 class="h">Inputs</h3>{@render refs(inputs, 'No input Card recorded')}</li>
      <li class="edge" aria-hidden="true">consumed by →</li>
      <li>
        <h3 class="h">Run</h3>
        <ul>
          <li><b>{runLabel(run)}</b> <StatusPill tone={runTone(run.status)} label={run.status} /><span class="sub">{run.run_id} · started {utc(run.started_at)} UTC</span></li>
          <li><CardRefChip cardRef={record.experiment_ref} /><span class="sub">the Experiment version this run belongs to</span></li>
        </ul>
      </li>
      <li class="edge" aria-hidden="true">produced →</li>
      <li>
        <h3 class="h">Outputs</h3>
        {@render refs(outputs, run.status === 'running' ? 'No output yet: the run is still recording' : `No output Card recorded; the run ended ${run.status}`)}
        {#if record.table_outputs.length}
          <ul data-testid="table-outputs">
            {#each record.table_outputs as table (table.name)}
              <li><a href={ws.href({ view: 'artifacts', table: table.name, path: undefined })}>{table.name}</a><span class="sub mono">native table {table.table_name}</span></li>
            {/each}
          </ul>
        {/if}
      </li>
    </ol>
  </section>

  <section class="panel" aria-labelledby="ev-h">
    <header class="panel-bar"><h2 id="ev-h" class="ph">Verification evidence by exact Model version</h2></header>
    {#if !models.length}
      <p class="banner warn flush" data-testid="evidence-note">
        This run has not produced a Model, so no judgment exists for it. Judgments of other versions are evidence for those versions only.
      </p>
    {:else if !judgments || judgments.state !== 'populated'}
      <EmptyState
        state={!judgments || judgments.state === 'loading' ? 'loading' : judgments.state === 'empty' ? 'empty' : judgments.state}
        problem={judgments && 'problem' in judgments ? judgments.problem : undefined}
      />
    {:else if !rows.length}
      <p class="banner info flush" data-testid="evidence-note">No Verifier has judged {outputs.filter((each) => each.card.kind === 'Model').map((each) => cardLabel(each.card)).join(', ')} since this run started.</p>
    {:else}
      <div class="outs-wrap flush">
        <table class="outs" data-testid="judgments">
          <thead><tr><th scope="col">Model version</th><th scope="col">Execution</th><th scope="col">Verifier</th><th scope="col">Judgment</th><th scope="col">Status</th><th scope="col">Recorded (UTC)</th></tr></thead>
          <tbody>
            {#each rows as row (String(row[3]))}
              <tr data-execution={String(row[3])}>
                <td>{row[0]}@{row[1]}</td>
                <td class="mono small">{row[3]}</td>
                <td class="mono small">{row[5]}</td>
                <td>{#if row[6] !== null}<StatusMark value={String(row[6])} badge />{:else}<span class="muted">no verdict yet</span>{/if}</td>
                <td><StatusMark value={String(row[7])} /></td>
                <td>{utc(String(row[4]))}</td>
              </tr>
            {/each}
          </tbody>
        </table>
      </div>
    {/if}
    {#if ui.jc || next}
      <nav class="foot pager" aria-label="Judgment pages">
        {#if ui.jc}<a class="btn btn-sm" href={ws.href({ jc: undefined })}>Newest judgments</a>{/if}
        {#if next}<a class="btn btn-sm" href={ws.href({ jc: next })} data-testid="judgments-next">Older judgments</a>{/if}
      </nav>
    {/if}
    <p class="foot muted small">Evidence is attached to the version it judged. A newer commit, parameter set or Model version starts with no judgment until a Verifier runs against it.</p>
  </section>

  <section class="panel" aria-labelledby="src-h">
    <header class="panel-bar"><h2 id="src-h" class="ph">Source provenance</h2></header>
    {#if source}
      <dl class="dkv pad" data-testid="source">
        <dt>Repository</dt><dd>{#if source.repository}<CardRefChip cardRef={source.repository} />{:else}<span class="muted">not recorded</span>{/if}</dd>
        <dt>Commit</dt><dd>{source.commit ?? 'not recorded'}</dd>
        <dt>Dirty</dt><dd>{source.dirty === undefined ? 'not recorded' : source.dirty ? 'true: results may not be reproducible from the commit alone' : 'false'}</dd>
        <dt>URI</dt><dd>{source.uri ?? 'not recorded'}</dd>
      </dl>
    {:else}
      <p class="note box pad-m" role="status">{runLabel(run)} recorded no source provenance.</p>
    {/if}
  </section>
{/if}
