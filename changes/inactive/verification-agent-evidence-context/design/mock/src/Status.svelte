<script>
  // Status is always glyph + word; hue is never the only channel.
  const MAP = {
    running: ['●', 'Running', 'c-run'], finished: ['✓', 'Finished', 'c-ok'], failed: ['✕', 'Failed', 'c-danger'],
    killed: ['■', 'Killed', 'c-muted'], active: ['✓', 'Active', 'c-ok'], pass: ['✓', 'Pass', 'c-ok'],
    fail: ['✕', 'Fail', 'c-danger'], none: ['○', 'No judgment', 'c-muted'],
  };
  let { status } = $props();
  const s = $derived(MAP[status]);
</script>

<span class="st {s[2]}" data-status={status}><span class="glyph" aria-hidden="true">{s[0]}</span><span class="c-text">{s[1]}</span></span>
