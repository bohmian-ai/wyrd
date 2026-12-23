<script>
  import { tokenize } from './highlight.js';

  // A code block: exact `code` text, highlighted for `lang`. `gutter`, when given, has one `{ no, cls }` per line and
  // renders the line-number column and the hit/current/replacement line marks; the token text stays the source text.
  let { code, lang, gutter = null, class: cls = '', ...rest } = $props();
  const lines = $derived(tokenize(code, lang));
</script>

{#snippet toks(line)}{#each line as t, k (k)}{#if t.role}<span class="t-{t.role}">{t.text}</span>{:else}{t.text}{/if}{/each}{/snippet}
<pre class="code {cls}" data-lang={lang} {...rest}>{#each lines as line, i (i)}{#if gutter}<span class="ln {gutter[i].cls}"><span class="no">{gutter[i].no}</span>{@render toks(line)}{'\n'}</span>{:else}{@render toks(line)}{#if i < lines.length - 1}{'\n'}{/if}{/if}{/each}</pre>
