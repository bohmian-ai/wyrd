<script>
  // An exact CardRef: kind, name, one version.
  let { card } = $props();
</script>

<span class="ident"><span class="kt">{card.kind}</span><span class="mono small">{card.name}@{card.version}</span></span>
