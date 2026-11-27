<!--
  The dashboard library: every dashboard this session may read, with its
  revision, Service association and the reader's own access. New opens a
  private dashboard ready to edit; archived dashboards stay listed on request.
-->
<script lang="ts">
  import { fmtInstant } from 'wyrd-ai-ui';
  import { page } from '$app/state';
  import { guidance } from '$lib/Entry.svelte';
  import { ICONS } from '$lib/icons';
  import Icon from '$lib/Icon.svelte';
  import Overlay from '$lib/Overlay.svelte';
  import Pill from '$lib/Pill.svelte';
  import type { PageProps } from './$types';

  let { data, form }: PageProps = $props();
  const base = $derived(page.url.pathname);
  const creating = $derived(page.url.searchParams.get('drawer') === 'new');
  const access = (summary: (typeof data.dashboards)[number]) => (summary.access.manage ? 'Manage' : summary.access.edit ? 'Edit' : 'Read');
</script>

<svelte:head><title>Observe · Dashboards · {data.tenant.name} · Wyrd</title></svelte:head>
<header class="pagehead">
  <div><h1>Dashboards</h1><p>Saved charts arranged on one grid and run with your own data access. Each panel pins an exact chart revision.</p></div>
  <div class="actions"><a class="app-control primary lg" href="{base}?drawer=new" data-sveltekit-noscroll><Icon d={ICONS.plus} />New dashboard</a></div>
</header>

{#if form?.problem}
  <div class="app-problem" role="alert" data-state={form.problem.status === 403 ? 'unauthorized' : 'error'}>
    <strong>{form.problem.status === 403 ? '⊘' : '✕'} {form.problem.title}</strong>
    <p>{guidance(form.problem)} Nothing was saved.</p>
    <code>{form.problem.code}</code>
  </div>
{/if}

{#if data.problem}
  <div class="app-problem" role="alert" data-state={data.problem.status === 403 ? 'unauthorized' : 'error'}>
    <strong>{data.problem.status === 403 ? '⊘' : '✕'} Dashboards are not listed</strong>
    <p>{guidance(data.problem)}</p>
    <code>{data.problem.code}</code>
  </div>
{:else}
  <div class="toolbar">
    <span class="seg" role="group" aria-label="Show">
      <a href={base} aria-current={!data.archived ? 'true' : undefined}>Active</a>
      <a href="{base}?archived=1" aria-current={data.archived ? 'true' : undefined}>With archived</a>
    </span>
  </div>
  <!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling table must be reachable by keyboard -->
  <div class="tablewrap" role="region" aria-label="Dashboards" tabindex="0">
    <table>
      <thead><tr><th>Name</th><th>Association</th><th>Revision</th><th>Last saved</th><th>Your access</th></tr></thead>
      <tbody>
        {#each data.dashboards as dashboard (dashboard.id)}
          <tr>
            <td><a href="{base}/{encodeURIComponent(dashboard.id)}"><b>{dashboard.title}</b></a>{#if dashboard.description}<br /><span class="muted small">{dashboard.description}</span>{/if}</td>
            <td>{#if dashboard.association}<span class="mono">{dashboard.association.service_family.name}</span>{:else}<span class="muted">Library</span>{/if}</td>
            <td class="mono">r{dashboard.revision}</td>
            <td><span class="muted">{fmtInstant(Date.parse(dashboard.updated_at))}</span></td>
            <td>{#if dashboard.archived_at}<Pill tone="off" label="Archived" />{:else}<Pill tone="info" label={access(dashboard)} />{/if}</td>
          </tr>
        {:else}
          <tr><td colspan="5" class="muted">No dashboards yet. New dashboard starts one only you can see until you share it.</td></tr>
        {/each}
      </tbody>
    </table>
  </div>
  {#if data.next}
    <div class="toolbar"><a class="app-control" href="{base}?{new URLSearchParams({ ...(data.archived ? { archived: '1' } : {}), after: data.next })}">Older dashboards</a></div>
  {/if}
{/if}

{#if creating}
  <Overlay kind="drawer" title="New dashboard" close={base}>
    <form id="create" method="POST" action="?/create">
      <div class="field"><label for="create-title">Name</label><input id="create-title" class="app-input" name="title" required maxlength="200" autocomplete="off" /><span class="hint">Private to you until you share it. Add charts once it opens.</span></div>
    </form>
    {#snippet footer()}
      <a class="app-control" href={base}>Cancel</a>
      <button class="app-control primary" type="submit" form="create">Create</button>
    {/snippet}
  </Overlay>
{/if}

<style>
  .small {
    font-size: 12px;
  }
  :global(.drawer) form {
    display: grid;
    gap: 14px;
  }
</style>
