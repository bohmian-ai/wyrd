<!--
  A page this preview links to but does not reproduce, usually one of PR 244's administration pages. It says so
  plainly instead of pretending to work.
-->
<script>
  let { title, where, back, note = "Not part of this preview. This page is built in PR 244's administration console; the preview links to it so the new pages can be reviewed in place." } = $props();
</script>

<header class="pagehead"><div><h1>{title}</h1><p>{where}</p></div></header>
<div class="note" role="note" data-testid="reference">
  <span class="g" aria-hidden="true">●</span>
  <div class="grow">{note}</div>
</div>
{#if back}<a class="app-control" href={back[0]}>{back[1]}</a>{/if}
