<!--
  One exact Card version: breadcrumb, header, then the selected tab. Every Card has
  Overview (facts and relationships), Files and YAML; an Agent shows each
  exact Prompt it references; a Prompt adds its authored definition,
  variables and using Agents, with an explicit version comparison on its own
  tab; a Verifier's overview is its declared graph and where that version
  runs. The URL holds the exact reference, tab, open version chooser, pages
  and comparison, so every navigation keeps the selected version until the
  reader picks another. Navigations are real links, preloaded on hover.
-->
<script lang="ts">
  import { goto } from '$app/navigation';
  import { navigating, page } from '$app/state';
  import {
    ArtifactTable,
    CardFacts,
    CardHeader,
    EmptyState,
    PromptMessages,
    PromptVariables,
    RelationshipList,
    RunsOn,
    UsedBy,
    VerifierDefinition,
    VersionDiff,
    type ActionIntent,
    type ActionState,
    type CardRef
  } from 'wyrd-ai-ui';
  import { validateIntent, type ComponentName } from 'wyrd-ai-ui/loaders';
  import { writeDetail } from '$lib/cards-host';
  import ServiceCharts from './ServiceCharts.svelte';
  import ServiceDeclared from './ServiceDeclared.svelte';
  import ServiceOverview from './ServiceOverview.svelte';
  import SubjectOverview from './SubjectOverview.svelte';
  import VersionList from './VersionList.svelte';
  import type { CardTypes } from 'wyrd-ai';
  import type { PageProps } from './$types';

  let { data, form }: PageProps = $props();
  const base = $derived(`/t/${encodeURIComponent(data.tenant.key)}`);
  let actions = $state<Record<string, ActionState>>({});
  /** A Prompt records no telemetry; its primary action opens the first Agent that uses it. */
  const agent = $derived(data.prompt?.usedBy.result.state === 'populated' ? data.prompt.usedBy.result.data.users[0] : undefined);
  /** The exact Card shown, by the UID its records and executions carry. */
  const uid = $derived(data.header?.result.state === 'populated' ? data.header.result.data.card.metadata.uid : undefined);

  /**
   * The edge names a Service, Model or Data page gives its relationships:
   * declared components, the Service a component belongs to, and the
   * Verifiers a Service or Model declares. A Verifier referencing a Data
   * Card keeps the direction: the reference alone does not say its role.
   */
  function relationshipLabel(direction: 'references' | 'used by', relationship: { readonly ref: { readonly kind: string }; readonly alias?: string | null }) {
    const kind = data.cardRef?.kind;
    if (kind !== 'Service' && kind !== 'Model' && kind !== 'Data') return undefined;
    if (relationship.ref.kind === 'Verifier') return kind === 'Data' && direction === 'used by' ? undefined : 'verified by';
    if (direction === 'references' && relationship.alias) return 'component';
    if (direction === 'used by' && relationship.ref.kind === 'Service') return 'component of';
    return undefined;
  }

  /** The declared facts a Model or Data page's Metadata shows before the server-managed ones. */
  const declaredFacts = $derived.by((): (readonly [string, string | undefined, boolean?])[] => {
    const card = data.header?.result.state === 'populated' ? data.header.result.data.card : undefined;
    if (card?.kind === 'Model') {
      const spec = card.spec as CardTypes.ModelSpec;
      const version = (spec.interface.meta as { framework_version?: string }).framework_version;
      return [['interface', `${spec.interface.kind}${version ? ` ${version}` : ''}`], ['task', spec.task_type]];
    }
    if (card?.kind === 'Data') {
      const { stats, interface: declared } = card.spec as CardTypes.DataSpec;
      const stat = (value: number | null | undefined) => (value === null || value === undefined ? undefined : `${value.toLocaleString('en-US')} · spec.stats`);
      const compression = (declared.meta as { compression?: string } | undefined)?.compression;
      const files = data.artifacts?.result.state === 'populated' ? data.artifacts.result.data.map((file) => file.relative_path).join(', ') : undefined;
      return [
        ['interface', `${declared.kind}${compression ? ` · ${compression}` : ''}`],
        ['rows', stat(stats.row_count)],
        ['columns', stat(stats.col_count)],
        ['bytes', stat(stats.byte_count)],
        ['sha256', stats.sha256 ?? undefined, true],
        ['artifact', files]
      ];
    }
    return [];
  });

  /** The server-managed Metadata rows a Model or Data page's design names; every page else shows them all. */
  const metadataRows = $derived(data.cardRef?.kind === 'Model' ? ['spec hash', 'updated'] : data.cardRef?.kind === 'Data' ? [] : undefined);

  /** Navigating to another version clears this version's content until the new one loads. */
  const switching = $derived.by(() => {
    const to = navigating.to?.url;
    if (!to || to.pathname !== page.url.pathname || !data.cardRef) return false;
    return ['kind', 'name', 'version'].some((key) => to.searchParams.get(key) !== (data.cardRef as Record<string, unknown>)[key]);
  });

  /**
   * The URL of each navigation `component` offers: another exact version or
   * Card, a tab, a version or related-Card page, or a Prompt comparison. A
   * version resets the pages; a page or comparison keeps the others.
   */
  function link(component: ComponentName) {
    return (intent: ActionIntent): string | undefined => {
      if (!data.cardRef || !data.state) return undefined;
      const state = data.state;
      const input = intent.input as { card_ref?: CardRef; tab?: string; cursor?: string; other_version?: string; other_uid?: string };
      const detail = (ref: CardRef, extra: Parameters<typeof writeDetail>[1]) => `${base}/cards/detail${writeDetail(ref, extra)}`;
      switch (intent.name) {
        case 'card.version':
          return detail({ ...input.card_ref!, uid: undefined }, { tab: data.tab });
        case 'card.open':
          return detail(input.card_ref!, {});
        case 'card.tab':
          return detail(data.cardRef, { ...state, tab: input.tab, chooser: undefined });
        case 'card.versions':
          return component === 'CardHeader'
            ? detail(data.cardRef, { ...state, tab: data.tab, chooser: { cursor: input.cursor } })
            : detail(data.cardRef, { ...state, tab: 'versions', chooser: undefined, versions: input.cursor });
        case 'related.more':
          return detail(data.cardRef, { ...state, tab: data.tab, chooser: undefined, ...(component === 'RelationshipList' ? { inbound: input.cursor } : { related: input.cursor }) });
        case 'prompt.compare':
          return detail(data.cardRef, { ...state, tab: 'versions', chooser: undefined, compare: input.other_version, compareUid: input.other_uid });
      }
      return undefined;
    };
  }

  async function navigate(name: string, href: string) {
    actions[name] = { state: 'pending' };
    await goto(href, { keepFocus: true, noScroll: name !== 'card.open' });
    delete actions[name];
  }

  /** A component's intents: each navigation goes to its link; Open in Observe to this Card's workload records. */
  function onaction(component: ComponentName) {
    return (intent: ActionIntent) => {
      const valid = validateIntent(component, intent);
      if ('code' in valid) return void (actions[intent.name] = { state: 'error', problem: valid });
      const href =
        valid.name === 'card.open_in_observe'
          ? uid && `${base}/observe?${new URLSearchParams({ where: JSON.stringify([{ column: 'workload_card_uid', value: uid }]) })}`
          : link(component)(valid);
      if (href) void navigate(valid.name, href);
    };
  }
</script>

<svelte:head><title>{data.cardRef ? `${data.cardRef.name}@${data.cardRef.version}` : 'Card'} · Cards · Wyrd</title></svelte:head>
<header class="bar">
  <h1 class="sr-only">{data.cardRef ? `${data.cardRef.name} (${data.cardRef.kind})` : 'Card'}</h1>
  <a href="{base}/cards">Cards</a>
  {#if data.cardRef}<span>/</span><span>{data.cardRef.kind}</span><span>/</span><span class="here">{data.cardRef.name}</span>{/if}
</header>
{#if data.problem}
  <div class="content"><EmptyState state="error" problem={data.problem} /></div>
{:else if switching}
  <div class="content">
    <EmptyState state="loading" title="Loading {navigating.to?.url.searchParams.get('name')}@{navigating.to?.url.searchParams.get('version')}" />
  </div>
{:else if data.header}
  <section class="hero">
    <CardHeader
      {...data.header}
      {actions}
      onaction={onaction('CardHeader')}
      link={link('CardHeader')}
      primary={agent ? openAgent : data.verifier && uid ? resultsInVerify : data.ranges && uid ? observeSubject : undefined}
    />
  </section>
  {#if data.charts}
    <div class="content"><ServiceCharts {base} back="{page.url.pathname}{page.url.search}" {...data.charts} {form} /></div>
  {:else if data.files}
    <div class="content"><ArtifactTable {...data.files} /></div>
  {:else if data.yaml}
    <div class="content"><CardFacts {...data.yaml} /></div>
  {:else if data.diff}
    <div class="content">
      {#if 'code' in data.diff}<EmptyState state="error" problem={data.diff} />{:else}<VersionDiff {...data.diff} {actions} onaction={onaction('VersionDiff')} link={link('VersionDiff')} />{/if}
    </div>
  {:else if data.versions && data.cardRef}
    <div class="content"><VersionList {base} current={data.cardRef} cursor={data.state?.versions} versions={data.versions} /></div>
  {:else if data.facts && data.relationships}
    <div class="content columns">
      <div class="main">
        {#if data.verifier}
          <VerifierDefinition {...data.verifier.definition} />
        {:else if data.service && data.header.result.state === 'populated'}
          <ServiceOverview
            {base}
            spec={data.header.result.data.card.spec as CardTypes.ServiceSpec}
            selection={data.service.selection}
            bindings={data.service.bindings}
            range={data.service.range}
          />
        {:else if data.artifacts && data.header.result.state === 'populated'}
          <SubjectOverview {base} card={data.header.result.data.card} artifacts={data.artifacts} verification={data.ranges?.verify} />
        {:else if data.prompt}
          <PromptMessages {...data.prompt.messages} />
          <PromptVariables {...data.prompt.variables} />
          <UsedBy {...data.prompt.usedBy} {actions} onaction={onaction('UsedBy')} link={link('UsedBy')} />
        {:else}
          {#if data.prompts?.result.state === 'populated'}
            {@const prompts = data.prompts.result.data}
            {#each prompts.prompts as prompt (`${prompt.input.cardRef.name}@${prompt.input.cardRef.version}`)}
              <section class="referenced" aria-label="Prompt {prompt.input.cardRef.name}@{prompt.input.cardRef.version}">
                <a href="{base}/cards/detail{writeDetail(prompt.input.cardRef)}">{prompt.input.cardRef.name}@{prompt.input.cardRef.version}</a>
                <PromptMessages {...prompt} />
              </section>
            {/each}
            {#if prompts.next}<a class="next" href="{base}/cards/detail{writeDetail(data.cardRef!, { ...data.state, chooser: undefined, related: prompts.next })}">Next page of Prompts</a>{/if}
          {:else if data.prompts}
            <EmptyState state={data.prompts.result.state} problem={data.prompts.result.problem} />
          {/if}
          <CardFacts {...data.facts} />
        {/if}
      </div>
      <aside>
        {#if data.verifier}<RunsOn {...data.verifier.runsOn} {actions} onaction={onaction('RunsOn')} />{/if}
        {#if data.service && data.header.result.state === 'populated'}<ServiceDeclared spec={data.header.result.data.card.spec as CardTypes.ServiceSpec} selection={data.service.selection} />{/if}
        <RelationshipList {...data.relationships} {actions} onaction={onaction('RelationshipList')} link={link('RelationshipList')} label={relationshipLabel} />
        {#if data.prompt || data.verifier || data.service || data.artifacts}<CardFacts {...data.facts} extra={declaredFacts} only={metadataRows} />{/if}
      </aside>
    </div>
  {/if}
{/if}

{#snippet resultsInVerify()}
  <a class="results" href="{base}/verify?{new URLSearchParams({ where: JSON.stringify([{ column: 'verifier_card_uid', value: uid }]) })}">Results in Verify</a>
{/snippet}

{#snippet observeSubject()}
  <!-- The records naming this exact Model as their subject, over the range the page resolved. -->
  {#if data.ranges && uid}
    <a class="results" href="{base}/observe?{new URLSearchParams({ from: data.ranges.observe.from, to: data.ranges.observe.to, where: JSON.stringify([{ column: 'subject_card_uid', value: uid }]) })}">Open in Observe ↗</a>
  {/if}
{/snippet}

{#snippet openAgent()}
  {#if agent}<a class="results" href="{base}/cards/detail{writeDetail(agent)}">Open {agent.name}</a>{/if}
{/snippet}

<style>
  /* The primary action's look, as a link: it navigates, so it is an anchor. */
  .results {
    display: inline-flex;
    align-items: center;
    height: 32px;
    padding: 0 12px;
    border: 1px solid var(--declare);
    border-radius: var(--r);
    background: var(--declare);
    color: var(--declare-ink);
    font: 600 13px var(--font-sans);
    text-decoration: none;
    white-space: nowrap;
  }
  .bar {
    display: flex;
    align-items: center;
    gap: 8px;
    min-height: 55px;
    padding: 10px 24px;
    border-bottom: 1px solid var(--border);
    background: var(--nav-surface);
    color: var(--muted);
    font: 12px var(--font-mono);
  }
  .bar a {
    color: inherit;
  }
  .bar a:hover {
    color: var(--declare);
  }
  .here {
    color: var(--text);
  }
  .hero {
    padding: 22px 24px 0;
    border-bottom: 1px solid var(--border);
  }
  .content {
    display: flex;
    flex-direction: column;
    gap: 20px;
    padding: 20px 24px 32px;
  }
  .columns {
    display: grid;
    grid-template-columns: minmax(0, 1fr) 360px;
    align-items: start;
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
  .referenced {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .referenced a {
    color: var(--declare);
    font: 12px var(--font-mono);
  }
  @media (max-width: 1023px) {
    .columns {
      grid-template-columns: minmax(0, 1fr);
    }
  }
  @media (max-width: 767px) {
    .bar,
    .hero,
    .content {
      padding-inline: 16px;
    }
  }
</style>
