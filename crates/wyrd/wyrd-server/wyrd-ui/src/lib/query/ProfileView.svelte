<!--
  Profile: one execution's operator graph, row flow and stages, the selected
  operator's measured detail, operators ranked by the compute they reported,
  scan, pruning, spill and memory statistics, and observations the evidence
  supports. Elapsed wall time stays apart from summed operator compute,
  which overlaps across partitions and stages. A value no operator reported
  reads as unknown. Expressions arrive redacted; nothing here holds a row.
-->
<script lang="ts">
  import type { QueryExecutionProfile } from 'wyrd-ai-ui';
  import { FAMILIES, NODE, computeRanking, insights, layout, metricText, nanos, nodeName, statistics } from '$lib/query-profile';

  let { profile, recordedAt }: { profile: QueryExecutionProfile; recordedAt?: string } = $props();

  const graph = $derived(layout(profile));
  const compute = $derived(computeRanking(profile));
  const stats = $derived(statistics(profile));
  const notes = $derived(insights(profile));
  const shareOf = $derived(new Map(compute.ranked.map((each) => [each.node.id, each.share])));
  let selected = $state<number | undefined>();
  const node = $derived(profile.nodes.find((each) => each.id === (selected ?? profile.nodes[0]?.id)));

  // Pan and zoom: the graph's offset in screen pixels and its scale.
  let view = $state({ x: 16, y: 16, k: 1 });
  let box = $state<HTMLDivElement>();
  const ZOOM = { min: 0.2, max: 2.5, step: 1.25 };
  function fit() {
    if (!box) return;
    const { width, height } = box.getBoundingClientRect();
    const k = Math.min(ZOOM.max, Math.max(ZOOM.min, Math.min((width - 32) / graph.width, (height - 32) / graph.height, 1)));
    view = { k, x: (width - graph.width * k) / 2, y: Math.max(16, (height - graph.height * k) / 2) };
  }
  $effect(() => {
    void graph;
    fit();
  });
  function zoom(by: number, at?: { x: number; y: number }) {
    const k = Math.min(ZOOM.max, Math.max(ZOOM.min, view.k * by));
    const centre = at ?? (box ? { x: box.clientWidth / 2, y: box.clientHeight / 2 } : { x: 0, y: 0 });
    view = { k, x: centre.x - ((centre.x - view.x) * k) / view.k, y: centre.y - ((centre.y - view.y) * k) / view.k };
  }
  function pan(event: PointerEvent) {
    if ((event.target as Element).closest('[data-node]')) return;
    const start = { px: event.clientX, py: event.clientY, x: view.x, y: view.y };
    const move = (next: PointerEvent) => (view = { ...view, x: start.x + next.clientX - start.px, y: start.y + next.clientY - start.py });
    addEventListener('pointermove', move);
    addEventListener('pointerup', () => removeEventListener('pointermove', move), { once: true });
  }
  function wheel(event: WheelEvent) {
    event.preventDefault();
    const rect = box!.getBoundingClientRect();
    zoom(event.deltaY < 0 ? ZOOM.step : 1 / ZOOM.step, { x: event.clientX - rect.left, y: event.clientY - rect.top });
  }
  function keys(event: KeyboardEvent) {
    const step = 48;
    const moves: Record<string, [number, number]> = { ArrowLeft: [step, 0], ArrowRight: [-step, 0], ArrowUp: [0, step], ArrowDown: [0, -step] };
    if (event.target !== event.currentTarget) return;
    if (moves[event.key]) {
      event.preventDefault();
      view = { ...view, x: view.x + moves[event.key][0], y: view.y + moves[event.key][1] };
    } else if (event.key === '+' || event.key === '=') zoom(ZOOM.step);
    else if (event.key === '-') zoom(1 / ZOOM.step);
    else if (event.key === '0') fit();
  }
  function choose(id: number) {
    selected = id;
  }
  const rowsText = (rows: number | null | undefined) => (rows == null ? 'rows unknown' : metricText(rows, 'rows'));
  const percent = (share: number) => `${share < 0.01 && share > 0 ? '<1' : Math.round(share * 100)}%`;
  const PHASES: Record<string, string> = {
    cut_read: 'Read the source cut',
    cut_materialize: 'Materialize the cut',
    scribe_listing: 'List live Scribes',
    provider_setup: 'Set up table providers',
    physical_planning: 'Plan',
    scan_sizing: 'Size scans',
    admission: 'Admission',
    audit_bind: 'Bind the read audit'
  };
</script>

<div class="profile">
  <section class="panel summary" aria-label="Profile summary">
    <div class="ph">
      <span class="h">Profile</span>
      <span class="vs mono">{profile.request_id}{recordedAt ? ` · recorded ${recordedAt.slice(0, 19).replace('T', ' ')} UTC` : ''}</span>
    </div>
    <dl class="kv pb">
      <dt>outcome</dt><dd>{profile.outcome}</dd>
      <dt>query_class</dt><dd>{profile.query_class}</dd>
      <dt>wall time</dt><dd>{nanos(profile.wall_time_ns)} <span class="sub">elapsed, start to terminal</span></dd>
      <dt>summed compute</dt>
      <dd>{compute.summed === undefined ? 'unknown' : nanos(compute.summed)} <span class="sub">operators' elapsed_compute added up; parallel work overlaps, so it can exceed wall time</span></dd>
      <dt>coverage</dt>
      <dd>{profile.coverage.metrics}{profile.coverage.gaps.length ? ` · ${profile.coverage.gaps.join(', ')}` : ''}{profile.coverage.truncated_nodes ? ` · ${profile.coverage.truncated_nodes} operators truncated` : ''}</dd>
      <dt>stages</dt>
      <dd>{profile.stages.length ? profile.stages.map((stage) => `stage ${stage.id} · ${stage.tasks == null ? 'tasks unknown' : `${stage.tasks} tasks`}`).join(' · ') : 'none · ran in one process'}</dd>
    </dl>
  </section>

  <div class="main">
    <section class="panel graph" aria-label="Operator graph">
      <div class="ph">
        <span class="h">Operators</span>
        <span class="tools">
          <button type="button" class="btn sm" onclick={() => zoom(1 / ZOOM.step)} aria-label="Zoom out">−</button>
          <button type="button" class="btn sm" onclick={() => zoom(ZOOM.step)} aria-label="Zoom in">+</button>
          <button type="button" class="btn sm" onclick={fit}>Fit</button>
        </span>
      </div>
      <!-- svelte-ignore a11y_no_noninteractive_tabindex, a11y_no_noninteractive_element_interactions: the graph pans with arrow keys and zooms with + and -, so it takes focus -->
      <div class="canvas" bind:this={box} role="application" aria-label="Operator graph: arrow keys pan, + and − zoom, 0 fits" tabindex="0" onpointerdown={pan} onwheel={wheel} onkeydown={keys}>
        <svg width="100%" height="100%" aria-hidden="false">
          <g transform="translate({view.x},{view.y}) scale({view.k})">
            {#each graph.edges as edge (`${edge.from}-${edge.to}`)}
              <path class="edge" class:exchange={edge.exchange} d={edge.path} />
              <text class="flow" x={edge.label.x + 6} y={edge.label.y + 4}>{rowsText(edge.rows)}</text>
            {/each}
            {#each graph.nodes as placed (placed.node.id)}
              {@const share = shareOf.get(placed.node.id)}
              <g
                data-node={placed.node.id}
                class="node"
                class:on={node?.id === placed.node.id}
                role="button"
                tabindex="0"
                aria-pressed={node?.id === placed.node.id}
                aria-label="{nodeName(placed.node)}{placed.node.stage != null ? `, stage ${placed.node.stage}` : ''}"
                transform="translate({placed.x},{placed.y})"
                onclick={() => choose(placed.node.id)}
                onkeydown={(event) => (event.key === 'Enter' || event.key === ' ') && (event.preventDefault(), choose(placed.node.id))}
              >
                <rect width={NODE.width} height={NODE.height} rx="2" />
                {#if share !== undefined}<rect class="share" y={NODE.height - 3} width={NODE.width * share} height="3" />{/if}
                <text class="op" x="10" y="21">{placed.node.operator.length > 26 ? `${placed.node.operator.slice(0, 25)}…` : placed.node.operator}</text>
                <text class="meta" x="10" y="41">#{placed.node.id}{placed.node.stage != null ? ` · stage ${placed.node.stage}` : ''} · {share === undefined ? 'compute unknown' : `${percent(share)} compute`}</text>
              </g>
            {/each}
          </g>
        </svg>
      </div>
      <p class="legend vs"><span class="key solid"></span>row flow, rows each input produced <span class="key dashed"></span>exchange between stages · bar: share of summed compute</p>
    </section>

    {#if node}
      <section class="panel detail" aria-label="Selected operator">
        <div class="ph"><span class="h">Selected</span><span class="vs">{nodeName(node)}</span></div>
        <dl class="kv pb">
          <dt>operator</dt><dd title={node.operator}>{node.operator}</dd>
          <dt>id</dt><dd>{node.id}</dd>
          <dt>parent</dt><dd>{node.parent == null ? 'none · root' : `#${node.parent}`}</dd>
          <dt>stage</dt><dd>{node.stage == null ? 'none' : node.stage}</dd>
          <dt>rows in</dt><dd>{profile.edges.filter((edge) => edge.to === node.id).map((edge) => `#${edge.from} ${rowsText(edge.rows)}`).join(' · ') || 'none · a source'}</dd>
          <dt>compute</dt><dd>{shareOf.has(node.id) ? percent(shareOf.get(node.id)!) + ' of summed' : 'unknown'}</dd>
        </dl>
        <div class="ph bt"><span class="h">Expressions</span><span class="vs">literals and binds shown as ?</span></div>
        {#if node.expressions.length}
          <pre class="code">{node.expressions.join('\n')}</pre>
        {:else}
          <p class="pb sub">None rendered for this operator.</p>
        {/if}
        <div class="ph bt"><span class="h">Metrics</span><span class="vs">{node.metrics.length}</span></div>
        {#if node.metrics.length}
          <div class="scroll" role="region" aria-label="Metrics of {nodeName(node)}" tabindex="-1">
            <table>
              <thead><tr><th scope="col">metric</th><th scope="col" class="num">value</th><th scope="col">basis</th></tr></thead>
              <tbody>
                {#each node.metrics as metric (metric.name + metric.basis)}
                  <tr><td>{metric.name}</td><td class="num">{metricText(metric.value, metric.unit)}</td><td>{metric.basis}</td></tr>
                {/each}
              </tbody>
            </table>
          </div>
        {:else}
          <p class="pb sub">Unknown: this operator reported no metrics.</p>
        {/if}
      </section>
    {/if}
  </div>

  <div class="cards">
    <section class="panel" aria-label="Expensive operators">
      <div class="ph"><span class="h">Most compute</span><span class="vs">share of summed reported compute</span></div>
      {#if compute.ranked.length}
        <ol class="ranked">
          {#each compute.ranked.slice(0, 8) as each (each.node.id)}
            <li>
              <button type="button" class:on={node?.id === each.node.id} onclick={() => choose(each.node.id)}>
                <span class="name">{nodeName(each.node)}</span>
                <span class="mono">{nanos(each.compute)} · {percent(each.share)}</span>
                <span class="bar" aria-hidden="true"><i style:width="{each.share * 100}%"></i></span>
              </button>
            </li>
          {/each}
        </ol>
        {#if compute.unreported}<p class="pb sub">{compute.unreported} operators reported no compute; their share is unknown.</p>{/if}
      {:else}
        <p class="pb sub">Unknown: no operator reported elapsed_compute.</p>
      {/if}
    </section>

    <section class="panel" aria-label="Statistics">
      <div class="ph"><span class="h">Scan, pruning, spill and memory</span></div>
      {#each FAMILIES as family (family.id)}
        <div class="family">
          <span class="h">{family.label}</span>
          {#if stats[family.id].length}
            <table>
              <tbody>
                {#each stats[family.id] as stat (stat.name)}
                  <tr><td>{stat.name}</td><td class="num">{metricText(stat.value, stat.unit)}</td><td class="sub">{stat.aggregate} · {stat.reporting} {stat.reporting === 1 ? 'operator' : 'operators'}</td></tr>
                {/each}
              </tbody>
            </table>
          {:else}
            <p class="sub">Unknown: no operator reported a {family.label.toLowerCase()} metric.</p>
          {/if}
        </div>
      {/each}
    </section>

    <section class="panel" aria-label="Insights">
      <div class="ph"><span class="h">Insights</span><span class="vs">from measured values only</span></div>
      {#if notes.length}
        <ul class="insights">
          {#each notes as note, index (index)}
            <li>
              {#if note.node !== undefined}<button type="button" class="link" onclick={() => choose(note.node!)}>{note.text}</button>{:else}{note.text}{/if}
              <span class="vs">{note.evidence}</span>
            </li>
          {/each}
        </ul>
      {:else}
        <p class="pb sub">The measured values support no observation beyond the figures above.</p>
      {/if}
    </section>

    <section class="panel" aria-label="Oracle steps">
      <div class="ph"><span class="h">Before execution</span><span class="vs">Oracle's measured steps</span></div>
      {#if profile.phases.length}
        <table>
          <tbody>
            {#each profile.phases as phase, index (index)}
              <tr><td>{PHASES[phase.phase] ?? phase.phase} <span class="sub">{phase.phase}</span></td><td class="num">{nanos(phase.elapsed_ns)}</td></tr>
            {/each}
          </tbody>
        </table>
      {:else}
        <p class="pb sub">Unknown: no step was measured.</p>
      {/if}
    </section>
  </div>
</div>

<style>
  .profile {
    display: flex;
    flex-direction: column;
    gap: 16px;
  }
  .panel {
    min-width: 0;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: var(--r);
  }
  .ph {
    display: flex;
    flex-wrap: wrap;
    gap: 4px 12px;
    justify-content: space-between;
    align-items: center;
    padding: 10px 16px;
    border-bottom: 1px solid var(--border);
  }
  .bt {
    border-top: 1px solid var(--border);
  }
  .pb {
    margin: 0;
    padding: 14px 16px;
  }
  .h {
    font: 11px var(--font-mono);
    letter-spacing: 0.06em;
    text-transform: uppercase;
    color: var(--muted);
  }
  .vs {
    font: 11px var(--font-mono);
    color: var(--muted);
    overflow-wrap: anywhere;
  }
  .sub {
    color: var(--muted);
    font-size: 11px;
  }
  .mono {
    font-family: var(--font-mono);
  }
  .kv {
    display: grid;
    grid-template-columns: 120px minmax(0, 1fr);
    gap: 8px 12px;
    font: 12px var(--font-mono);
  }
  .kv dt {
    color: var(--muted);
  }
  .kv dd {
    margin: 0;
    color: var(--text);
    overflow-wrap: anywhere;
  }
  .main {
    display: grid;
    grid-template-columns: minmax(0, 1fr) 340px;
    gap: 16px;
    align-items: start;
  }
  .tools {
    display: flex;
    gap: 6px;
  }
  .btn {
    height: 28px;
    min-width: 28px;
    box-sizing: border-box;
    padding: 0 10px;
    background: var(--surface);
    border: 1px solid var(--border);
    border-radius: var(--r);
    color: var(--text);
    font: 12px var(--font-sans);
    cursor: pointer;
  }
  .btn:hover {
    background: var(--surface-hover);
  }
  .canvas {
    height: 460px;
    overflow: hidden;
    cursor: grab;
    touch-action: none;
    background: var(--bg);
  }
  .canvas:focus-visible {
    outline: 2px solid var(--declare);
    outline-offset: -2px;
  }
  .edge {
    fill: none;
    stroke: var(--muted);
    stroke-width: 1.25;
  }
  .edge.exchange {
    stroke-dasharray: 5 4;
  }
  .flow {
    fill: var(--muted);
    font: 10.5px var(--font-mono);
  }
  .node {
    cursor: pointer;
    outline: none;
  }
  .node rect {
    fill: var(--surface);
    stroke: var(--border);
  }
  .node rect.share {
    fill: var(--declare);
    stroke: none;
  }
  .node.on > rect:first-child {
    fill: var(--declare-soft);
    stroke: var(--declare);
    stroke-width: 2;
  }
  .node:focus-visible > rect:first-child {
    stroke: var(--declare);
    stroke-width: 2;
  }
  .op {
    fill: var(--text);
    font: 600 12px var(--font-mono);
  }
  .meta {
    fill: var(--muted);
    font: 10.5px var(--font-mono);
  }
  .legend {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px 8px;
    margin: 0;
    padding: 8px 16px;
    border-top: 1px solid var(--border);
  }
  .key {
    display: inline-block;
    width: 18px;
    border-top: 1.5px solid var(--muted);
  }
  .key.dashed {
    border-top-style: dashed;
    margin-left: 8px;
  }
  .code {
    margin: 12px 16px;
    padding: 10px 12px;
    background: var(--nav-surface);
    border: 1px solid var(--border);
    font: 12px/1.6 var(--font-mono);
    color: var(--text);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .scroll {
    max-height: 280px;
    overflow: auto;
  }
  table {
    width: 100%;
    border-collapse: collapse;
    font: 12px var(--font-mono);
  }
  th {
    text-align: left;
    font-weight: 400;
    color: var(--muted);
    font-size: 11px;
    letter-spacing: 0.06em;
    text-transform: uppercase;
    padding: 8px 16px;
    border-bottom: 1px solid var(--border);
  }
  td {
    padding: 7px 16px;
    border-bottom: 1px solid var(--border-soft);
    color: var(--text);
    overflow-wrap: anywhere;
  }
  tr:last-child td {
    border-bottom: 0;
  }
  .num {
    text-align: right;
    white-space: nowrap;
  }
  .cards {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(min(100%, 340px), 1fr));
    gap: 16px;
    align-items: start;
  }
  .ranked {
    margin: 0;
    padding: 6px;
    list-style: none;
  }
  .ranked button {
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto;
    gap: 4px 12px;
    width: 100%;
    padding: 8px 10px;
    border: 0;
    border-radius: var(--r);
    background: none;
    color: var(--text);
    font: 12px var(--font-sans);
    text-align: left;
    cursor: pointer;
  }
  .ranked button:hover,
  .ranked button.on {
    background: var(--surface-hover);
  }
  .ranked .name {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-family: var(--font-mono);
  }
  .bar {
    grid-column: 1 / -1;
    height: 3px;
    background: var(--border-soft);
  }
  .bar i {
    display: block;
    height: 100%;
    background: var(--declare);
  }
  .family {
    display: flex;
    flex-direction: column;
    gap: 6px;
    padding: 12px 16px;
    border-bottom: 1px solid var(--border-soft);
  }
  .family:last-child {
    border-bottom: 0;
  }
  .family p {
    margin: 0;
  }
  .family td {
    padding: 4px 0;
  }
  .family td + td {
    padding-left: 12px;
  }
  .insights {
    margin: 0;
    padding: 6px 16px 12px;
    list-style: none;
    font: 13px var(--font-sans);
  }
  .insights li {
    display: flex;
    flex-direction: column;
    gap: 2px;
    padding: 8px 0;
    border-bottom: 1px solid var(--border-soft);
  }
  .insights li:last-child {
    border-bottom: 0;
  }
  .link {
    padding: 0;
    border: 0;
    background: none;
    color: var(--declare);
    font: inherit;
    text-align: left;
    cursor: pointer;
  }
  @media (max-width: 1100px) {
    .main {
      grid-template-columns: minmax(0, 1fr);
    }
  }
  @media (max-width: 600px) {
    .canvas {
      height: 360px;
    }
    .kv {
      grid-template-columns: 96px minmax(0, 1fr);
    }
  }
</style>
