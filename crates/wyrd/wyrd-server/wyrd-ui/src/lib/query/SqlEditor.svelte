<!--
  The SQL editor: the text the reader types over the same text highlighted,
  keywords and binds in the declaration colour, line numbers beside it. The
  handle below resizes it by pointer drag or ArrowUp/ArrowDown when focused.
  Mod+Enter asks the host to run.
-->
<script lang="ts" module>
  const KEYWORDS = /^(SELECT|FROM|WHERE|AND|OR|NOT|IN|IS|NULL|AS|GROUP|BY|ORDER|ASC|DESC|LIMIT|FILTER|CAST|JOIN|ON|CASE|WHEN|THEN|ELSE|END|INTERVAL|TIMESTAMP|WITH|DISTINCT|HAVING|UNION|ALL|LEFT|RIGHT|INNER|OUTER|count|sum|avg|min|max|date_bin|date_trunc|approx_percentile_cont)$/i;

  /** One line of SQL as highlighted runs; joined, the runs are exactly the line. */
  export function sqlTokens(line: string): { t: string; c: string }[] {
    return line
      .split(/('[^']*'?|\$\d+|\b\d+(?:\.\d+)?(?:e\d+)?\b|\b\w+\b)/)
      .filter(Boolean)
      .map((t) => ({ t, c: t.startsWith("'") ? 'str' : /^\$\d+$/.test(t) ? 'bind' : /^\d/.test(t) ? 'nb' : KEYWORDS.test(t) ? 'kw' : '' }));
  }

  /** The editor's height bounds and keyboard step, in pixels. */
  export const EDITOR = { min: 96, max: 640, step: 24 } as const;
</script>

<script lang="ts">
  let { value = $bindable(), onrun }: { value: string; onrun: () => void } = $props();

  const clamp = (height: number) => Math.min(Math.max(height, EDITOR.min), EDITOR.max);
  const lines = $derived(value.split('\n'));
  const widest = $derived(Math.max(...lines.map((line) => line.length)));
  let height = $state(clamp(value.split('\n').length * 20 + 20));

  function drag(event: PointerEvent) {
    const offset = event.clientY - height;
    const move = (next: PointerEvent) => (height = clamp(next.clientY - offset));
    addEventListener('pointermove', move);
    addEventListener('pointerup', () => removeEventListener('pointermove', move), { once: true });
  }
  function nudge(event: KeyboardEvent) {
    const step = ({ ArrowUp: -EDITOR.step, ArrowDown: EDITOR.step } as Record<string, number>)[event.key];
    if (step) {
      event.preventDefault();
      height = clamp(height + step);
    }
  }
  function keys(event: KeyboardEvent) {
    if (event.key === 'Enter' && (event.metaKey || event.ctrlKey)) {
      event.preventDefault();
      onrun();
    }
  }
</script>

<div class="editor mono" style:height="{height}px" role="region" aria-label="SQL editor">
  <div class="sheet" style:min-width="calc({widest}ch + 60px)">
    <div class="lines" aria-hidden="true">
      {#each lines as line, n (n)}
        <div class="ln"><span class="no">{n + 1}</span><span class="code-line">{#each sqlTokens(line) as token, i (i)}{#if token.c}<span class={token.c}>{token.t}</span>{:else}{token.t}{/if}{/each}{' '}</span></div>
      {/each}
    </div>
    <textarea aria-label="SQL" bind:value spellcheck="false" autocomplete="off" autocapitalize="off" wrap="off" rows={lines.length} onkeydown={keys}></textarea>
  </div>
</div>
<!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions: a focusable separator is the ARIA window splitter; it resizes by pointer and arrow keys -->
<div
  class="grip"
  role="separator"
  aria-orientation="horizontal"
  aria-label="Resize the SQL editor"
  aria-valuemin={EDITOR.min}
  aria-valuemax={EDITOR.max}
  aria-valuenow={height}
  tabindex="0"
  onpointerdown={drag}
  onkeydown={nudge}
></div>

<style>
  /* A work surface, not a code block: page surface and ink in both modes. Strings and numbers take code colours only
     on the dark field; on the light field they fall back to ink, so keywords and binds carry the highlighting. */
  .editor {
    --str: var(--code-string);
    --num: var(--code-number);
    overflow: auto;
    background: var(--surface);
    color: var(--text);
    font-family: var(--font-mono);
    font-size: 12.5px;
    line-height: 20px;
  }
  :global([data-mode='light']) .editor {
    --str: var(--text);
    --num: var(--text);
  }
  .sheet {
    position: relative;
    padding: 10px 0;
  }
  .ln {
    display: grid;
    grid-template-columns: 44px minmax(0, 1fr);
  }
  .no {
    color: var(--muted);
    text-align: right;
    padding-right: 14px;
    user-select: none;
  }
  .code-line {
    white-space: pre;
  }
  textarea {
    position: absolute;
    inset: 10px 0 10px 44px;
    width: calc(100% - 44px);
    margin: 0;
    padding: 0;
    border: 0;
    outline: none;
    resize: none;
    overflow: hidden;
    background: transparent;
    color: transparent;
    caret-color: var(--text);
    font: inherit;
    line-height: inherit;
    white-space: pre;
  }
  textarea::selection {
    background: var(--declare-soft);
    color: transparent;
  }
  .editor:focus-within {
    outline: 2px solid var(--declare);
    outline-offset: -2px;
  }
  .kw {
    color: var(--declare);
  }
  .str {
    color: var(--str);
  }
  .nb {
    color: var(--num);
  }
  .bind {
    color: var(--declare);
    font-weight: 600;
  }
  .grip {
    height: 8px;
    border-top: 1px solid var(--border);
    cursor: row-resize;
    touch-action: none;
  }
  .grip::after {
    content: '';
    display: block;
    width: 32px;
    height: 2px;
    margin: 2px auto 0;
    background: var(--border);
  }
  .grip:hover::after,
  .grip:focus-visible::after {
    background: var(--declare);
  }
</style>
