<script lang="ts">
  import Workbench from '$lib/query/Workbench.svelte';
  import type { PageProps } from './$types';

  let { data, form }: PageProps = $props();
</script>

<svelte:head><title>Query · {data.tenant.name} · Wyrd</title></svelte:head>
<Workbench {data} {form} />
