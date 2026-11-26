<!--
  The schema browser: the tables this viewer may query, by namespace, and a
  table's columns once it is opened. A table's own fields list apart from the
  Wyrd envelope the server adds. The filter matches the listed tables'
  names and the columns of tables already described; submitting it asks the
  host for the tables whose `namespace.table` starts with it, and More tables
  asks for the next page. The table the SQL reads is marked. Opening a table
  not yet described asks the host to describe it, once.
-->
<script lang="ts">
  import { untrack } from 'svelte';
  import { EmptyState, type Problem } from 'wyrd-ai-ui';
  import type { DescribedColumns } from '$lib/query-host';

  let {
    namespaces,
    problem,
    described,
    queried,
    more,
    ondescribe,
    onsearch,
    onmore
  }: {
    namespaces: readonly { readonly namespace: string; readonly tables: readonly string[] }[];
    problem?: Problem;
    /** Described tables by `namespace.table`: their columns, a refusal, or `loading`. */
    described: Readonly<Record<string, DescribedColumns | Problem | 'loading'>>;
    queried?: string;
    /** Whether the server holds tables after the last one listed. */
    more: boolean;
    ondescribe: (namespace: string, name: string) => void;
    /** Read the first page of tables whose `namespace.table` starts with the submitted text. */
    onsearch: (text: string) => void;
    onmore: () => void;
  } = $props();

  let search = $state('');
  // The namespace and table the SQL reads start open.
  let open = $state(untrack(() => new Set<string>(queried ? [queried.slice(0, queried.lastIndexOf('.')), queried] : [])));
  const toggle = (key: string) => {
    const next = new Set(open);
    if (!next.delete(key)) next.add(key);
    open = next;
  };
  const columnsOf = (key: string) => {
    const entry = described[key];
    return entry && entry !== 'loading' && 'fields' in entry ? entry : undefined;
  };
  const needle = $derived(search.trim().toLowerCase());
  const visible = $derived(
    namespaces
      .map((ns) => ({
        ...ns,
        tables: ns.tables
          .map((name) => {
            const key = `${ns.namespace}.${name}`;
            const columns = columnsOf(key);
            const keep = (column: readonly [string, string, string]) => !needle || column[0].includes(needle);
            return { name, key, fields: columns?.fields.filter(keep) ?? [], envelope: columns?.envelope.filter(keep) ?? [], count: columns ? columns.fields.length + columns.envelope.length : undefined };
          })
          .filter((table) => !needle || table.key.includes(needle) || table.fields.length + table.envelope.length > 0)
      }))
      .filter((ns) => ns.tables.length)
  );
  const short = (namespace: string) => namespace.replace(/^bifrost\./, '');
  function openTable(namespace: string, name: string, key: string) {
    if (!described[key]) ondescribe(namespace, name);
    toggle(key);
  }
</script>

<div class="side-h"><span class="h">Schema</span><span class="vs">bifrost</span></div>
<form
  class="search"
  role="search"
  onsubmit={(event) => {
    event.preventDefault();
    onsearch(search.trim());
  }}
>
  <label><span class="sr-only">Filter tables and columns; Enter searches every table by namespace.table</span><input class="mono" placeholder="Filter, or Enter to search tables" bind:value={search} /></label>
</form>
<div class="tree" role="tree" aria-label="bifrost tables">
  {#if problem}
    <EmptyState state={problem.status === 401 || problem.status === 403 ? 'denied' : 'error'} {problem} />
  {:else if !visible.length}
    <p class="none">{needle ? `No table or described column matches “${search.trim()}”.` : 'No tables are visible to you.'}</p>
  {/if}
  {#each visible as ns (ns.namespace)}
    {@const nsOpen = open.has(ns.namespace) || !!needle}
    <button class="tn ns" role="treeitem" aria-selected="false" aria-expanded={nsOpen} onclick={() => toggle(ns.namespace)}>
      <span class="car" aria-hidden="true">{nsOpen ? '▾' : '▸'}</span>{short(ns.namespace)}<span class="count">{ns.tables.length}</span>
    </button>
    {#if nsOpen}
      <div class="group" role="group">
        {#each ns.tables as table (table.key)}
          {@const entry = described[table.key]}
          {@const tOpen = open.has(table.key) || (!!needle && table.fields.length + table.envelope.length > 0)}
          <button class="tn tbl" class:on={queried === table.key} role="treeitem" aria-selected={queried === table.key} aria-expanded={tOpen} onclick={() => openTable(ns.namespace, table.name, table.key)}>
            <span class="car" aria-hidden="true">{tOpen ? '▾' : '▸'}</span><span class="tg" aria-hidden="true">▦</span>{table.name}
            {#if table.count !== undefined}<span class="count">{table.count}</span>{/if}
          </button>
          {#if tOpen}
            <div class="group" role="group">
              {#if entry === 'loading'}
                <p class="none" role="status">Describing {table.name}…</p>
              {:else if entry && 'code' in entry}
                <p class="none" role="alert">{entry.title} ({entry.code})</p>
              {:else}
                {#each [['Fields', table.fields], ['Wyrd envelope', table.envelope]] as const as [label, columns] (label)}
                  {#if columns.length}
                    <div class="sub-h">{label} · {columns.length}</div>
                    {#each columns as [name, type, full] (name)}
                      <div class="tn col" role="treeitem" aria-selected="false" title="{name} · {full}">
                        <span class="cn">{name}</span><span class="ty">{type}</span>
                      </div>
                    {/each}
                  {/if}
                {/each}
              {/if}
            </div>
          {/if}
        {/each}
      </div>
    {/if}
  {/each}
  {#if more && !problem}
    <button class="tn more" type="button" onclick={onmore}>More tables</button>
  {/if}
</div>

<style>
  .side-h {
    display: flex;
    justify-content: space-between;
    align-items: center;
    padding: 10px 14px;
    border-bottom: 1px solid var(--border);
  }
  .search {
    padding: 8px 10px;
    border-bottom: 1px solid var(--border-soft);
  }
  .search label {
    display: block;
  }
  .search input {
    width: 100%;
    box-sizing: border-box;
    height: 30px;
    padding: 0 8px;
    border: 1px solid var(--border);
    border-radius: var(--r);
    background: var(--surface);
    color: var(--text);
    font: 12px var(--font-mono);
  }
  .tree {
    flex: 1;
    min-height: 0;
    overflow: auto;
    padding: 6px;
  }
  .none {
    margin: 6px 8px;
    color: var(--muted);
    font: 12px var(--font-sans);
  }
  .tn {
    display: flex;
    align-items: center;
    gap: 6px;
    width: 100%;
    box-sizing: border-box;
    height: 26px;
    padding: 0 12px 0 8px;
    border: 0;
    border-radius: var(--r);
    background: none;
    color: var(--text);
    font: 12px var(--font-mono);
    text-align: left;
    cursor: pointer;
  }
  .tn:hover {
    background: var(--surface-hover);
  }
  .ns {
    font-family: var(--font-sans);
    font-size: 13px;
    font-weight: 600;
  }
  .tbl.on {
    background: var(--declare-soft);
    color: var(--declare);
  }
  .more {
    color: var(--declare);
    font-family: var(--font-sans);
  }
  .col {
    cursor: default;
    padding-left: 26px;
  }
  .group {
    margin-left: 13px;
    padding-left: 6px;
    border-left: 1px solid var(--border-soft);
  }
  .car {
    width: 10px;
    flex: none;
    color: var(--muted);
    font-size: 10px;
  }
  .tg {
    flex: none;
    width: 18px;
    color: var(--muted);
    font: 10.5px var(--font-mono);
    text-align: center;
  }
  .tbl.on .tg {
    color: var(--declare);
  }
  .cn {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .count {
    margin-left: auto;
    color: var(--muted);
    font: 11px var(--font-mono);
    font-weight: 400;
  }
  .ty {
    flex: none;
    margin-left: auto;
    padding-left: 10px;
    color: var(--muted);
    font: 11px var(--font-mono);
    white-space: nowrap;
  }
  .sub-h {
    padding: 8px 8px 2px 26px;
    color: var(--muted);
    font: 10.5px var(--font-mono);
    letter-spacing: 0.06em;
    text-transform: uppercase;
  }
  .h {
    font: 11px var(--font-mono);
    letter-spacing: 0.06em;
    text-transform: uppercase;
    color: var(--muted);
  }
  .vs {
    font: 11px var(--font-mono);
    color: var(--muted);
  }
  .sr-only {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip: rect(0 0 0 0);
  }
</style>
