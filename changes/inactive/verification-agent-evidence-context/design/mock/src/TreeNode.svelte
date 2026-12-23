<script>
  import TreeNode from './TreeNode.svelte';
  import { ui, href } from './store.svelte.js';

  // One directory level. Children render only while their directory is open, so a deep inventory is never
  // built eagerly. A search query (already lower-cased) forces matching branches open.
  let { nodes, base = '', q = '' } = $props();

  const visible = (n, path) =>
    !q || (n.children ? n.children.some((c) => visible(c, `${path}/${c.name}`)) : path.toLowerCase().includes(q));
  const ext = (name) => name.slice(name.lastIndexOf('.') + 1);
</script>

<ul>
  {#each nodes as n (n.name)}
    {@const path = base + n.name}
    {#if visible(n, path)}
      <li>
        {#if n.children}
          {@const open = q ? true : !!ui.open[path]}
          <details {open} data-dir={path} ontoggle={(e) => { if (!q) ui.open[path] = e.currentTarget.open; }}>
            <summary><span class="fname">{n.name}/</span><span class="fn">{n.children.length}</span></summary>
            {#if open}
              {#if n.children.length}<TreeNode nodes={n.children} base="{path}/" {q} />
              {:else}<p class="tree-empty">Empty directory</p>{/if}
            {/if}
          </details>
        {:else}
          <a class="file" href={href({ path, p: 1 })} data-path={path} aria-current={ui.path === path ? 'true' : undefined}>
            <span class="ext" aria-hidden="true">{ext(n.name)}</span><span class="fname">{n.name}</span>{#if n.sim}<span class="fn" title="Simulated entry: metadata only">sim</span>{/if}
          </a>
        {/if}
      </li>
    {/if}
  {/each}
</ul>
