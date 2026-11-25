<!--
  The one code block: JSON, YAML or TOML coloured by its structure, or source
  highlighted for a language named by metadata (a path's extension), with an
  optional line gutter. Light in light mode, the dark field in dark mode.
  Colour is decoration only: the text is exactly the source, selectable and
  copyable, and never becomes markup. A long block keeps a bounded height and
  scrolls, so machine text never pushes the page's own content out of view.
-->
<script lang="ts">
  import { codeTokens } from '../format.js';
  import { tokenize, type GutterLine, type Language, type Token } from '../highlight.js';

  interface Props {
    /** The text to show. */
    text: string;
    /** Read the text as TOML. */
    toml?: boolean;
    /** Highlight the text as this source language instead of as JSON or YAML. */
    language?: Language;
    /** One entry per line of `text`: draw a line-number gutter and line marks. */
    gutter?: readonly GutterLine[];
    /** The block's accessible name. */
    label?: string;
  }

  let { text, toml = false, language, gutter, label }: Props = $props();
  const lines = $derived(language ? tokenize(text, language) : undefined);
</script>

<!-- Inside <pre> every character is text, so the block renders through these snippets, whose own newlines are not. -->
{#snippet line(tokens: Token[])}
  {#each tokens as token, index (index)}
    {#if token.role}<span data-role={token.role}>{token.text}</span>{:else}{token.text}{/if}
  {/each}
{/snippet}
{#snippet numbered(tokens: Token[], index: number)}
  <span class="ln" data-mark={gutter?.[index]?.mark}><span class="no" aria-hidden="true">{gutter?.[index]?.no}</span>{@render line(tokens)}{@render end(index)}</span>
{/snippet}
{#snippet end(index: number)}
  {#if lines && index < lines.length - 1}{'\n'}{/if}
{/snippet}
{#snippet body()}
  {#if lines}
    {#each lines as tokens, index (index)}
      {#if gutter}{@render numbered(tokens, index)}{:else}{@render line(tokens)}{@render end(index)}{/if}
    {/each}
  {:else}
    {#each codeTokens(text, toml) as token, index (index)}
      {#if token.kind === 'text'}{token.text}{:else}<span data-token={token.kind}>{token.text}</span>{/if}
    {/each}
  {/if}
{/snippet}
<!-- svelte-ignore a11y_no_noninteractive_tabindex -- a scrolling block must be reachable by keyboard -->
<pre class="code" tabindex="0" data-language={language} aria-label={label}>{@render body()}</pre>

<style>
  pre.code {
    margin: 0;
    border: 1px solid var(--border-soft);
    border-radius: var(--r);
    padding: 10px 12px;
    background: var(--code-bg);
    color: var(--code-text);
    font: 12px/1.55 var(--font-mono);
    font-variant-ligatures: none;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    max-height: 20em;
    overflow-y: auto;
  }
  pre.code:focus-visible {
    outline: 2px solid var(--declare);
    outline-offset: 2px;
  }
  pre.code:has(.ln) {
    padding-left: 0;
    padding-right: 0;
  }
  .ln {
    display: block;
    border-left: 2px solid transparent;
    padding-right: 12px;
  }
  .no {
    display: inline-block;
    width: 3.5em;
    padding-right: 10px;
    text-align: right;
    color: var(--code-muted);
    user-select: none;
  }
  .ln[data-mark='hit'] {
    border-left-color: var(--declare);
    background: var(--code-hit);
  }
  .ln[data-mark='del'] {
    border-left-color: var(--danger);
  }
  .ln[data-mark='add'] {
    border-left-color: var(--ok);
  }
  [data-token='key'],
  [data-role='keyword'] {
    color: var(--code-keyword);
  }
  [data-token='string'],
  [data-role='string'] {
    color: var(--code-string);
  }
  [data-token='number'],
  [data-token='literal'],
  [data-role='constant'],
  [data-role='function'] {
    color: var(--code-number);
  }
  [data-token='comment'],
  [data-token='punct'],
  [data-role='comment'],
  [data-role='punctuation'] {
    color: var(--code-muted);
  }
  [data-role='comment'] {
    font-style: italic;
  }
</style>
