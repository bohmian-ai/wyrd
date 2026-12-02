<!--
  One exact Repository Card version: the viewed version apart from the
  selected policy, the three separate facts, its exact Verifier bindings and
  the read-only declaration. Viewing a version never selects it, and nothing
  here edits, activates, pauses or rolls back policy.
-->
<script lang="ts">
  import { navigation, type ActionIntent, type ActionProps, type CardRef, type IntentLink } from '../contract.js';
  import { ACCESS_WORDS, READINESS_WORDS, accessWhy, readinessWhy, type RepositoryPolicyProps } from '../repositories.js';
  import ActionNote from './ActionNote.svelte';
  import Code from './Code.svelte';
  import CopyButton from './CopyButton.svelte';
  import EmptyState from './EmptyState.svelte';
  import RepositorySheet from './RepositorySheet.svelte';

  /** `link` is the URL a routing host gives an intent: each navigation is then a real link. Without one, it is a button. */
  let { input, result, actions = {}, onaction, link }: RepositoryPolicyProps & ActionProps & { link?: IntentLink } = $props();

  const viewed = $derived(input.cardRef.version);
  const identity = $derived(`Repository/${input.cardRef.name}@${viewed}`);
  const declaration = $derived(input.declaration ?? 'yaml');
  const disabled = $derived(!onaction);
  const BINDING = { active: ['●', 'ok'], 'inactive · no access': ['⊘', 'warn'], 'not selected': ['○', 'muted'] } as const;
  const view = (version: string): ActionIntent => ({ name: 'card.version', input: { card_ref: { ...input.cardRef, version } } });
</script>

{#snippet nav(intent: ActionIntent, text: string, extra = 'link')}{@const to = navigation(intent, link, onaction, actions[intent.name]?.state === 'pending')}<svelte:element
    this={to.tag}
    class={extra}
    {...to.attrs}>{text}</svelte:element
  >{/snippet}

<RepositorySheet>
  {#if result.state === 'populated'}
    {@const data = result.data}
    {@const host = (data.card.spec as { host: string }).host}
    <div class="xhead">
      <div class="xtitle">
        <div class="xname">
          <span class="kt">Repository</span>
          <h1 class="mono">{data.card.metadata.name}</h1>
          {#if data.versions}
            {@render nav({ name: 'card.version', input: { card_ref: input.cardRef } }, `${viewed} ▴`, 'vsel')}
          {:else}
            {@render nav({ name: 'card.versions', input: {} }, `${viewed} ▾`, 'vsel')}
          {/if}
          {#if data.selected}<span class="badge c-ok">✓ selected</span>{:else}<span class="tag">not selected · viewing only</span>{/if}
        </div>
        <div class="xmeta">
          <span>{identity}</span>
          {#if data.card.metadata.uid}<span class="sep">·</span>uid {data.card.metadata.uid}{/if}
        </div>
        {#if data.versions}
          <nav class="choices" aria-label="Versions of {data.card.metadata.name}">
            {#if data.versions.state === 'populated'}
              {#if !data.versions.data.items.some((item) => item.version === viewed)}<span aria-current="page" class="mono">{viewed} · viewing</span>{/if}
              {#each data.versions.data.items as item (item.card_uid)}
                <span aria-current={item.version === viewed ? 'page' : undefined}>{@render nav(view(item.version), item.version === data.selectedVersion ? `${item.version} · selected` : item.version, 'link mono')}</span>
              {/each}
              {#if data.versions.data.next}{@render nav({ name: 'card.versions', input: { cursor: data.versions.data.next } }, 'More versions')}{/if}
            {:else}
              <span>versions unavailable: {data.versions.problem.title} ({data.versions.problem.code})</span>
            {/if}
          </nav>
        {/if}
      </div>
      <div class="xactions">
        <CopyButton label="Copy identity" text={identity} />
        <CopyButton label="Copy link" text={() => location.href} />
        {#if data.fullName}
          <a class="btn btn-sm" href="https://{host}/{data.fullName}" target="_blank" rel="noopener noreferrer">{data.fullName} ↗</a>
        {:else}
          <span class="tag">repository_id {(data.card.spec as { repository_id: string }).repository_id}</span>
        {/if}
        <ActionNote state={actions['card.version'] ?? actions['card.open'] ?? actions['repository.declaration'] ?? actions['connection.open']} />
      </div>
    </div>
    {#if !data.selected && data.selectedVersion}
      {@const selected = data.selectedVersion}
      <div class="banner" role="status">
        You are viewing {viewed}. Automatic verification uses the selected version {selected}; viewing does not change it. To select {viewed} again, declare it with wyrd declare.
        {@render nav(view(selected), `View ${selected}`)}
      </div>
    {/if}
    <dl class="facts">
      <div>
        <dt>Card</dt>
        <dd>
          <span class="st c-text"><span aria-hidden="true">●</span>Registered</span>
          <span class="why">{data.readiness === undefined ? 'selection unavailable' : data.selectedVersion ? `selected ${data.selectedVersion}` : 'none selected'}</span>
        </dd>
      </div>
      <div>
        <dt>GitHub access</dt>
        <dd>
          <span class="st c-{ACCESS_WORDS[data.access].tone}"><span aria-hidden="true">{ACCESS_WORDS[data.access].glyph}</span>{ACCESS_WORDS[data.access].word}</span>
          <span class="why">{accessWhy(data.access, data.fullName)}</span>
          {@render nav({ name: 'connection.open', input: {} }, 'Manage connection', 'link small')}
        </dd>
      </div>
      <div>
        <dt>Automatic verification</dt>
        <dd>
          {#if data.readiness}
            <span class="st c-{READINESS_WORDS[data.readiness].tone}"><span aria-hidden="true">{READINESS_WORDS[data.readiness].glyph}</span>{READINESS_WORDS[data.readiness].word}</span>
            <span class="why">{readinessWhy(data.readiness, data.selectedBindings ?? 0, data.selectedVersion)}</span>
          {:else}
            <span class="st c-muted"><span aria-hidden="true">○</span>Unavailable</span>
            <span class="why">This version carries no Repository status.</span>
          {/if}
        </dd>
      </div>
    </dl>
    <div class="split">
      <section class="section" aria-labelledby="bindings-heading">
        <div class="section-head"><h2 class="h" id="bindings-heading">verified_by · {identity}</h2></div>
        {#if data.bindings.length}
          <div class="outs-wrap" role="region" aria-label="Verifier bindings" tabindex="-1">
            <table class="outs">
              <thead>
                <tr><th scope="col">Verifier</th><th scope="col">Exact version</th><th scope="col">Starts on</th><th scope="col">Binding</th><th scope="col">Definition</th></tr>
              </thead>
              <tbody>
                {#each data.bindings as binding, index (index)}
                  {@const ref = binding.ref}
                  <tr>
                    <td><div class="cellbox"><span class="mono">{binding.name}</span></div></td>
                    <td><div class="cellbox"><span class="mono">{binding.version ?? '—'}</span></div></td>
                    <td><div class="cellbox"><span class="mono">{binding.startsOn}</span></div></td>
                    <td><div class="cellbox"><span class="st c-{BINDING[binding.state][1]}"><span aria-hidden="true">{BINDING[binding.state][0]}</span>{binding.state}</span></div></td>
                    <td>
                      <div class="cellbox">
                        {#if ref}{@const to = navigation({ name: 'card.open', input: { card_ref: ref } }, link, onaction)}<svelte:element this={to.tag} class="link" title="Verifier/{ref.name}@{ref.version}" {...to.attrs}>Verifier definition</svelte:element>{:else}<span class="muted">not an exact Card</span>{/if}
                      </div>
                    </td>
                  </tr>
                {/each}
              </tbody>
            </table>
          </div>
        {:else}
          <p class="note box">Version {viewed} declares verifier = []. Pull requests start no automatic verification; GitHub access is unaffected.</p>
        {/if}
      </section>
      <section class="panel" aria-label="Declaration (read-only)">
        <div class="tabs" role="tablist">
          {#each [['yaml', 'Card YAML'], ['toml', 'wyrd.toml']] as const as [key, label] (key)}
            <button type="button" class="tab" role="tab" aria-selected={declaration === key} {disabled} onclick={() => onaction?.({ name: 'repository.declaration', input: { declaration: key } })}>{label}</button>
          {/each}
        </div>
        <div class="tabpanel" role="tabpanel">
          <Code text={data.declaration} language={declaration === 'toml' ? 'toml' : 'yaml'} />
          {#if declaration === 'toml'}<p class="note small">Reconstructed from the Card: a projection of its bindings, not the file that was declared.</p>{/if}
          <p class="note small">Read-only. Change policy by editing the declaration and running wyrd declare.</p>
        </div>
      </section>
    </div>
  {:else if result.state === 'loading'}
    <EmptyState state="loading" title="Loading {input.cardRef.name}@{viewed}" />
  {:else if result.state !== 'empty'}
    <EmptyState state={result.state} problem={result.problem} />
  {/if}
</RepositorySheet>
