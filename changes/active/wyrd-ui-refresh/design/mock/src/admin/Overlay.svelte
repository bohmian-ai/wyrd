<!--
  Stand-in for PR 244's `$lib/Overlay.svelte`: a modal drawer or dialog whose close is a link, so Back and
  Escape both return to the page under it.
-->
<script>
  let { kind = 'drawer', title, close, children, footer } = $props();
  let el = $state();
  $effect(() => { if (el && !el.open) el.showModal(); });
</script>

<dialog class={kind} bind:this={el} aria-labelledby="overlay-title" onclose={() => { if (location.hash !== close) location.hash = close; }}>
  {#if kind === 'drawer'}
    <header><h2 id="overlay-title">{title}</h2><a class="app-control" href={close}>Close</a></header>
    <div class="body">{@render children()}</div>
  {:else}
    <div class="body"><h2 id="overlay-title">{title}</h2>{@render children()}</div>
  {/if}
  {#if footer}<footer>{@render footer()}</footer>{/if}
</dialog>
