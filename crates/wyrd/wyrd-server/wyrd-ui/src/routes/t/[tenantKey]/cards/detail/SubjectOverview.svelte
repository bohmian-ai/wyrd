<!--
  The main column of one exact Model or Data version's Overview: what the
  version declares, from the Card and its file manifest the page already
  read. Nothing here reads telemetry or results. A Model links to Verify
  over its own exact subject and range; a Data Card's Verifiers are in its
  Relationships, whose definitions link to their results.
-->
<script lang="ts">
  import { EmptyState, Panel, fmtShortId, fmtYaml, type ArtifactTableProps } from 'wyrd-ai-ui';
  import type { AbsoluteRange, RegisteredCard } from 'wyrd-ai-ui/loaders';
  import type { CardTypes } from 'wyrd-ai';
  import { VERIFY_WINDOW } from '$lib/subject-host';

  interface Props {
    base: string;
    card: RegisteredCard;
    artifacts: ArtifactTableProps;
    /** The resolved range a Model's Verify link keeps. */
    verification?: AbsoluteRange;
  }

  let { base, card, artifacts, verification }: Props = $props();

  const model = $derived(card.kind === 'Model' ? (card.spec as CardTypes.ModelSpec) : undefined);
  const data = $derived(card.kind === 'Data' ? (card.spec as CardTypes.DataSpec) : undefined);

  /** The Model's loader as its interface declares it: the custom loader class, or the framework and its version. */
  const loader = $derived.by(() => {
    if (!model) return undefined;
    const meta = model.interface.meta as { framework_version?: string; loader_module?: string; loader_class?: string };
    return meta.loader_module && meta.loader_class
      ? { name: `${meta.loader_module}.${meta.loader_class}`, sub: 'loader_module · loader_class', version: meta.framework_version }
      : { name: model.interface.kind, sub: 'framework', version: meta.framework_version };
  });

  /** Verify over the executions judging this exact Model within the range. */
  const verify = $derived(
    verification && card.metadata.uid
      ? `${base}/verify?${new URLSearchParams({ from: verification.from, to: verification.to, where: JSON.stringify([{ column: 'subject_card_uid', value: card.metadata.uid }]) })}`
      : undefined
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
  <Panel title="Verification" note="executions judging this exact Model · last {VERIFY_WINDOW}">
    {#if verify}<a href={verify}>Results in Verify</a>{:else}<p class="sub">This version has no Card UID to filter by.</p>{/if}
  </Panel>
{:else if data}
  <Panel title="Schema" note="spec.schema">
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling region must be reachable by keyboard -->
    <div class="scroll" role="region" aria-label="Schema columns" tabindex="0">
    <table>
      <thead><tr><th>Column</th><th>dtype</th></tr></thead>
      <tbody>
        {#each data.schema.columns ?? [] as column (column.name)}
          <tr data-column={column.name}><td>{column.name}</td><td class="sub">{column.dtype}</td></tr>
        {:else}
          <tr><td colspan="2" class="sub">The schema declares no columns.</td></tr>
        {/each}
      </tbody>
    </table>
    </div>
  </Panel>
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
