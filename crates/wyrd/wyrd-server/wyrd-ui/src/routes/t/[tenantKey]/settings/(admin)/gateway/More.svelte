<!--
  One more page of a select's choices: a bounded read after the last entry it shows, appended in place without
  reloading the page. A refusal is shown beside the button and nothing is appended.
-->
<script lang="ts" generics="T">
  import { enhance } from '$app/forms';
  import type { SubmitFunction } from '@sveltejs/kit';
  import type { WyrdProblem } from '$lib/server/problem';

  interface Props {
    list: 'overview' | 'controls' | 'principals';
    after: string;
    label: string;
    onpage: (items: T[], next: string | null) => void;
  }
  let { list, after, label, onpage }: Props = $props();
  let problem = $state<string | null>(null);
  const page: SubmitFunction = () => async ({ result }) => {
    if (result.type === 'success') {
      const more = (result.data as { more?: { items: T[]; next: string | null } } | undefined)?.more;
      if (more) onpage(more.items, more.next);
      problem = null;
    } else problem = result.type === 'failure' ? ((result.data as { problem?: WyrdProblem } | undefined)?.problem?.title ?? 'Not loaded') : 'Not loaded';
  };
</script>

<form class="more" method="POST" action="?/more" use:enhance={page}>
  <input type="hidden" name="list" value={list} />
  <input type="hidden" name="after" value={after} />
  <button class="app-control" type="submit" data-testid="more-{list}">{label}</button>
  {#if problem}<span role="status" class="small"><span class="bad-g">⊘</span> {problem}</span>{/if}
</form>

<style>
  .more {
    display: inline-flex;
    align-items: center;
    gap: 8px;
  }
</style>
