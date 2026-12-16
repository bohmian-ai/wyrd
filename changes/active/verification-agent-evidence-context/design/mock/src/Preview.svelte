<script>
  import Ref from './Ref.svelte';
  import Code from '../../../../../../crates/wyrd/wyrd-server/wyrd-ui/packages/ui/src/lib/components/Code.svelte';
  import { bytes, num, parseCsv, bigRows, BIG_COLUMNS, artifactRef, clock } from './data.js';
  import { ui, href, go } from './store.svelte.js';

  // The bounded preview for one selected file. Each selection owns an AbortController: leaving the file,
  // changing the server page, or pressing Cancel aborts the request, and an aborted request never writes state.
  let { node, run, path } = $props();

  const TEXT_BOUND = 65536, LINE_BOUND = 400, CSV_BOUND = 262144, CSV_PER = 10, BIG_PER = 50;

  let st = $state({ phase: 'loading' });
  let size = $state('');
  let dims = $state('');
  let retry = $state(0);
  let playing = $state(true);
  let fit = $state(true);
  let img = $state();
  let canvas = $state();
  let cancel = () => {};
  let rendered = $state(true);

  // The policy is parsed before any artifact byte, so it governs the whole document: nothing loads from the
  // network, no script or event handler runs, and only inline CSS and data:/blob: images display. The leading
  // base makes links open a new context, which the frame's sandbox refuses, so a click cannot navigate.
  const HTML_GUARD =
    '<!doctype html><base target="_blank"><meta http-equiv="Content-Security-Policy" content="default-src \'none\'; style-src \'unsafe-inline\'; img-src data: blob:; font-src data:; base-uri \'none\'; form-action \'none\'">';

  const real = $derived(!!node.src && !node.sim);
  /** Entries whose every page is a separate (simulated) server request. */
  const serverPaged = $derived(node.type === 'bigcsv' || (node.type === 'paged' && !!node.sim));
  const pageCount = $derived(
    node.type === 'paged' ? node.pages
    : node.type === 'bigcsv' ? Math.ceil(node.rows / BIG_PER)
    : node.type === 'csv' && st.rows ? Math.max(1, Math.ceil((st.rows.length - 1) / CSV_PER))
    : 0,
  );
  const p = $derived(Math.min(ui.p, pageCount || 1));
  const detail = $derived(
    node.type === 'paged' ? ['Pages', num(node.pages)]
    : node.type === 'bigcsv' ? ['Rows', num(node.rows)]
    : node.type === 'csv' && st.rows ? ['Rows', `${num(st.rows.length - 1)} · ${st.rows[0].length} columns`]
    : node.dims || dims ? ['Dimensions', node.dims ?? dims]
    : null,
  );

  const wait = (ms, signal) =>
    new Promise((ok, no) => {
      const t = setTimeout(ok, ms);
      signal.addEventListener('abort', () => { clearTimeout(t); no(new DOMException('aborted', 'AbortError')); });
    });

  async function fetchText(src, signal, max) {
    const res = await fetch(src, { signal });
    if (!res.ok) throw new Error(`The file request failed with HTTP ${res.status}.`);
    // shortcut: reads the whole small fixture; production needs bounded text windows or parsed CSV row pages.
    const buf = await res.arrayBuffer();
    return { text: new TextDecoder().decode(buf.slice(0, max)), total: buf.byteLength, cut: buf.byteLength > max };
  }

  async function load(n, page, signal) {
    switch (n.type) {
      case 'csv': {
        const r = await fetchText(n.src, signal, CSV_BOUND);
        return { rows: parseCsv(r.text), cut: r.cut, total: r.total };
      }
      case 'text': {
        const r = n.inline != null ? { text: n.inline, total: new Blob([n.inline]).size, cut: false } : await fetchText(n.src, signal, TEXT_BOUND);
        let body = r.text, invalid = false;
        if (n.json) try { body = JSON.stringify(JSON.parse(body), null, 2); } catch { invalid = true; }
        const lines = body.split('\n');
        return { text: lines.slice(0, LINE_BOUND).join('\n'), raw: r.text, cut: r.cut || lines.length > LINE_BOUND, invalid, total: r.total };
      }
      case 'bigcsv': await wait(600, signal); return { rows: bigRows(page, BIG_PER) };
      case 'paged': if (n.sim) await wait(450, signal); return {};
      case 'slow': await wait(4000, signal); return {};
      case 'broken': await wait(600, signal); throw new Error('The stored object could not be decoded as image/png.');
      default: return {};
    }
  }

  $effect(() => {
    const n = node, page = serverPaged ? p : 0;
    retry;
    const ctl = new AbortController();
    st = { phase: 'loading' };
    dims = '';
    size = n.size ?? '';
    if (real && n.type !== 'csv' && n.type !== 'text') {
      fetch(n.src, { method: 'HEAD', signal: ctl.signal })
        .then((r) => { const len = +r.headers.get('content-length'); if (r.ok && len && !ctl.signal.aborted) size = bytes(len); })
        .catch(() => {});
    }
    load(n, page, ctl.signal).then(
      (v) => { if (ctl.signal.aborted) return; if (v.total != null) size = bytes(v.total); st = { phase: 'ready', ...v }; },
      (e) => { if (!ctl.signal.aborted) st = { phase: 'error', message: e.message }; },
    );
    cancel = () => { ctl.abort(); st = { phase: 'cancelled' }; };
    return () => ctl.abort();
  });

  // GIF: a paused GIF is the current frame copied to a canvas, since an <img> cannot be paused.
  function freeze() {
    canvas.width = img.naturalWidth;
    canvas.height = img.naturalHeight;
    canvas.getContext('2d').drawImage(img, 0, 0);
    playing = false;
  }
  function loaded(e) {
    dims = `${e.currentTarget.naturalWidth} × ${e.currentTarget.naturalHeight} px`;
    if (node.type === 'gif' && matchMedia('(prefers-reduced-motion: reduce)').matches) freeze();
  }
  const failed = () => { st = { phase: 'error', message: 'The preview image could not be loaded.' }; };
  function jump(e) {
    e.preventDefault();
    const to = parseInt(new FormData(e.currentTarget).get('p'), 10);
    if (to >= 1 && to <= pageCount) go({ p: to });
  }
</script>

{#snippet pager()}
  <nav class="pager" aria-label="{node.unit ?? 'Page'} navigation" data-testid="pager">
    {#if p > 1}<a class="btn btn-sm" href={href({ p: p - 1 })} data-testid="page-prev">Previous</a>{:else}<button class="btn btn-sm" disabled>Previous</button>{/if}
    <span class="mono small" data-testid="page-pos">Page {num(p)} of {num(pageCount)}</span>
    {#if p < pageCount}<a class="btn btn-sm" href={href({ p: p + 1 })} data-testid="page-next">Next</a>{:else}<button class="btn btn-sm" disabled>Next</button>{/if}
    {#if pageCount > 20}
      <form class="jump" onsubmit={jump}>
        <label class="small muted" for="pg-in">Go to page</label>
        <input id="pg-in" name="p" class="search" type="number" min="1" max={pageCount} value={p} required>
        <button class="btn btn-sm">Go</button>
      </form>
    {/if}
  </nav>
{/snippet}

{#snippet table(columns, rows, first)}
  <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
  <div class="scroll outs-wrap" tabindex="0" role="region" aria-label="{node.name} rows">
    <table class="outs" data-testid="csv">
      <thead><tr><th scope="col" class="num">#</th>{#each columns as c, i (i)}<th scope="col">{c}</th>{/each}</tr></thead>
      <tbody>
        {#each rows as row, i (i)}<tr><td class="num muted">{num(first + i)}</td>{#each row as cell, j (j)}<td>{cell}</td>{/each}</tr>{/each}
      </tbody>
    </table>
  </div>
{/snippet}

<header class="pv-head">
  <nav class="crumbs mono" aria-label="File path">
    <span>{run.name}</span>{#each path.split('/') as part, i (i)} / <span aria-current={i === path.split('/').length - 1 ? 'page' : undefined}>{part}</span>{/each}
  </nav>
  <div class="pv-title">
    <h2 class="mono" data-testid="file-name">{node.name}</h2>
    {#if node.sim}<span class="tag">simulated · metadata only</span>{/if}
    <span class="grow"></span>
    {#if real}
      {#if node.html}<button class="btn btn-sm" disabled title="An HTML original is never opened in this origin; download it instead.">Open original</button>
      {:else}<a class="btn btn-sm" href={node.src} target="_blank" rel="noopener" data-testid="open">Open original</a>{/if}
      <a class="btn btn-sm" href={node.src} download={node.name} data-testid="download">Download</a>
    {:else}
      <button class="btn btn-sm" disabled>Open original</button>
      <button class="btn btn-sm" disabled>Download</button>
    {/if}
  </div>
  <dl class="facts flat">
    <div><dt>Format</dt><dd>{node.fmt}<span class="why mono">{node.mime}</span></dd></div>
    <div><dt>Size</dt><dd class="mono small" data-testid="file-size">{size || '…'}</dd></div>
    {#if detail}<div><dt>{detail[0]}</dt><dd class="mono small" data-testid="file-detail">{detail[1]}</dd></div>{/if}
    <div><dt>Source</dt><dd><Ref card={artifactRef(run, path)} /></dd></div>
    <div><dt>Recorded</dt><dd class="mono small">{run.started.slice(0, 10)} {clock(run, Math.min(node.step ?? 20, run.steps))} UTC</dd></div>
  </dl>
  {#if !real}<p class="muted small">Open and Download are disabled: this entry has no bytes in the preview.</p>{/if}
</header>

<div class="pv-body" data-type={node.type} data-phase={st.phase}>
  {#if node.notice}<p class="bound">{node.notice}</p>{/if}
  {#if pageCount && (node.type !== 'csv' || st.phase === 'ready')}{@render pager()}{/if}

  {#if st.phase === 'loading'}
    <div class="state" role="status" data-state="loading">
      <b>{serverPaged ? `Requesting page ${num(p)} (simulated server request)` : node.type === 'slow' ? 'Loading preview (simulated slow response)' : 'Loading preview'}</b>
      <div class="skel" aria-hidden="true"><i></i><i></i><i></i><i></i></div>
      {#if serverPaged || node.type === 'slow'}<button class="btn btn-sm" data-testid="cancel" onclick={() => cancel()}>Cancel</button>{/if}
    </div>
  {:else if st.phase === 'cancelled'}
    <div class="state" role="status" data-state="cancelled">
      <b>Preview cancelled</b><p>The request was stopped before anything was shown.</p>
      <button class="btn btn-sm" data-testid="retry" onclick={() => (retry += 1)}>Load again</button>
    </div>
  {:else if st.phase === 'error'}
    <div class="state err" role="alert" data-state="error">
      <b><span aria-hidden="true">✕</span> Preview unavailable</b>
      <p>{st.message} The stored file is unchanged; retry the preview or download the original. Production shows the stable problem code here.</p>
      <button class="btn btn-sm" data-testid="retry" onclick={() => (retry += 1)}>Retry</button>
    </div>

  {:else if node.type === 'image'}
    {#if !node.notice}<p class="bound">Bounded preview: images are decoded up to an illustrative 64 MP. This file is inside the bound and is shown as stored.</p>{/if}
    <div class="toolbar"><button class="btn btn-sm" aria-pressed={!fit} onclick={() => (fit = !fit)}>Actual size</button></div>
    <figure class="pv-img" class:actual={!fit}>
      <img src={node.thumb ?? node.src} alt={node.thumb ? `Stand-in picture for ${node.name}` : (node.plot ?? node.name)} onload={loaded} onerror={failed} data-testid="image">
    </figure>

  {:else if node.type === 'gif'}
    <div class="toolbar">
      <button class="btn btn-sm" data-testid="gif-toggle" aria-pressed={!playing} onclick={() => (playing ? freeze() : (playing = true))}>{playing ? 'Pause animation' : 'Play animation'}</button>
      <span class="muted small" role="status">{playing ? 'Playing' : 'Paused on the current frame'}</span>
    </div>
    <figure class="pv-img">
      <img bind:this={img} src={node.src} alt={node.plot ?? node.name} hidden={!playing} onload={loaded} onerror={failed} data-testid="image">
      <!-- svelte-ignore a11y_no_interactive_element_to_noninteractive_role -->
      <canvas bind:this={canvas} hidden={playing} role="img" aria-label="{node.plot ?? node.name}, paused frame"></canvas>
    </figure>

  {:else if node.type === 'paged'}
    {#key p}
      <figure class="pv-img page">
        <img src={node.page(p)} alt="{node.name}, page {p} of {node.pages} ({node.sim ? 'stand-in' : 'pre-rendered'} fixture page image)" onload={loaded} onerror={failed} data-testid="page-image">
      </figure>
    {/key}

  {:else if node.type === 'csv'}
    {@const start = (p - 1) * CSV_PER}
    {@render table(st.rows[0], st.rows.slice(1 + start, 1 + start + CSV_PER), start + 1)}
    <p class="muted small" data-testid="row-bound">Rows {start + 1}–{Math.min(start + CSV_PER, st.rows.length - 1)} of {num(st.rows.length - 1)}. Bounded preview: at most the first {bytes(CSV_BOUND)} of the file is parsed{st.cut ? '; this file was cut at the bound' : ''}.</p>

  {:else if node.type === 'bigcsv'}
    {@const start = (p - 1) * BIG_PER}
    {@render table(BIG_COLUMNS, st.rows, start + 1)}
    <p class="bound" data-testid="row-bound">Sample preview. Rows {num(start + 1)}–{num(start + BIG_PER)} of {num(node.rows)}: one server page of {BIG_PER} rows per request, so the browser never holds the {node.size} file. Simulated: these values are generated in the page and the request delay is a timer.</p>

  {:else if node.type === 'text'}
    {#if st.text === ''}
      <div class="state" role="status" data-state="empty"><b>Empty file</b><p>This file is 0 bytes. There is nothing to preview.</p></div>
    {:else}
      {#if st.invalid}<p class="bound">The content is not valid JSON inside the preview bound, so it is shown as plain text.</p>{/if}
      {#if node.html}
        <div class="toolbar" role="group" aria-label="HTML view">
          <button class="btn btn-sm" aria-pressed={rendered} data-testid="html-rendered" onclick={() => (rendered = true)}>Rendered</button>
          <button class="btn btn-sm" aria-pressed={!rendered} data-testid="html-source" onclick={() => (rendered = false)}>Source</button>
        </div>
      {/if}
      {#if node.html && rendered}
        <!-- sandbox with no tokens: unique origin, no scripts, forms, popups or top navigation. Never innerHTML. -->
        <iframe class="html-frame" data-testid="html-frame" title="{node.name}, rendered in isolation" sandbox="" referrerpolicy="no-referrer" srcdoc={HTML_GUARD + st.raw}></iframe>
      {:else if node.json && !st.invalid && !st.cut}
        <div class="code-json" data-testid="text"><Code text={st.text} /></div>
      {:else}
        <pre class="code" data-testid="text">{st.text}</pre>
      {/if}
      <p class="muted small">Bounded preview: first {bytes(TEXT_BOUND)} and {LINE_BOUND} lines{st.cut ? '; this file continues past the bound' : '; this file fits inside the bound'}.</p>
    {/if}

  {:else if node.type === 'slow'}
    <div class="state" role="status" data-state="slow-done"><b>Loaded</b><p>The simulated 4 second response finished. This entry only demonstrates the loading and cancel states.</p></div>

  {:else}
    <div class="state" role="status" data-state="unsupported">
      <b>No inline preview for {node.mime}</b>
      <p>Wyrd does not interpret this format in the browser. Download the original to inspect it locally.</p>
      <span class="mono small">{node.digest}</span>
    </div>
  {/if}
</div>
