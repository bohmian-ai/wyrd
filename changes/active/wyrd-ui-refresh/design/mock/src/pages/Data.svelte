<!-- Ported from wyrd-ui-main-integration/references/canvas/Data.dc.html; colours and fonts are brand tokens. -->

<div style="background: var(--bg); color: var(--text); font-family: var(--font-sans);">
  
  <header style="display: flex; align-items: center; gap: 14px; padding: 10px 24px; border-bottom: 1px solid var(--border); background: var(--nav-surface); min-height: 34px;">
    <span class="mono" style="font-size: 12px; color: var(--muted);">Cards / Data / latency-baseline</span>
  </header>
  
  <section style="padding: 22px 24px 0; border-bottom: 1px solid var(--border); background: var(--bg);">
    
    <div style="display: flex; align-items: flex-start; gap: 16px;">
      <div style="flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 8px;">
        <div style="display: flex; align-items: center; gap: 10px; flex-wrap: wrap;">
          <h1 style="margin: 0; font-size: 28px; font-weight: 600; letter-spacing: -0.01em;">latency-baseline</h1>
          <span class="kind">
            ● Data
          </span>
          <span class="chip">
            v1.0.0 · current ▾
          </span>
          <span class="ok">
            ✓ ACTIVE
          </span>
        </div>
        <p style="margin: 0; font-size: 15px; color: var(--text);">One hundred healthy request latencies, alternating gold and silver tiers.</p>
        <div class="mono" style="font-size: 11.5px; color: var(--muted); display: flex; gap: 14px; flex-wrap: wrap;">
          <span>default / latency-baseline@1.0.0</span>
          <span>uid 01a39b02…08f44 ⧉</span>
          <span>registered 2h ago by alice</span>
        </div>
      </div>
      <div style="display: flex; gap: 8px;">
        <button class="btn">
          ⧉ Copy ref
        </button>
        <a class="btn primary" href="#/query">
          Open in Query ↗
        </a>
      </div>
    </div>
    
    <nav aria-label="Card" style="display: flex; margin-top: 16px;">
      <a class="tab" href="#/data" aria-current="page">Overview</a>
      <a class="tab" href="#/elsewhere/Unmocked">Versions 1</a>
      <a class="tab" href="#/elsewhere/Unmocked">YAML</a>
    </nav>
  
  </section>  
  <div style="display: grid; grid-template-columns: minmax(0, 1fr) 360px; gap: 20px; padding: 20px 24px 32px;">
    <div style="display: flex; flex-direction: column; gap: 20px; min-width: 0;">
      <div class="panel">
        <div class="ph">
          <span class="h">Schema</span>
          <span class="vs">spec.schema · drift from the latest window of each Verifier that uses this Data as baseline</span>
        </div>
        <table>
          <tbody>
            <tr>
              <th>Column</th>
              <th>dtype</th>
              <th>Drift check</th>
              <th>Latest</th>
            </tr>
            <tr>
              <td>latency</td>
              <td class="sub">float64</td>
              <td class="sub"><a href="#/elsewhere/VerifyDrift">latency-drift</a> · PSI · threshold 0.25</td>
              <td><span class="ok">
                PSI 0.07 · no_drift</span></td>
            </tr>
            <tr>
              <td>tier</td>
              <td class="sub">string</td>
              <td class="sub"><a href="#/elsewhere/Verifier">tier-drift</a> · SPC</td>
              <td><span class="bad">
                baseline failed</span> <span class="sub">SPC cannot fit a text column</span></td>
            </tr>
          </tbody>
        </table>
        <div class="src">
          <span>source</span>
          <code>vala.drift.result_features WHERE requirement_id IN ('latency-stable','tier-stable')</code>
          <a href="#/elsewhere/VerifyDrift">Open in Query ↗</a>
        </div>
      </div>
      <div class="panel">
        <div class="ph">
          <span class="h">latency · PSI per window</span>
          <span class="vs">latency-drift · requirement latency-stable</span>
        </div>
        <div style="padding:14px 16px">
          <svg width="100%" height="80" viewBox="0 0 160 80" preserveAspectRatio="none" aria-hidden="true">
            <path d="M0.0 21.9 L12.3 73.4 L24.6 14.8 L36.9 55.3 L49.2 12.0 L61.5 23.3 L73.8 75.9 L86.2 20.7 L98.5 50.9 L110.8 38.1 L123.1 37.7 L135.4 40.6 L147.7 19.5 L160.0 64.1" fill="none" stroke="var(--declare)" stroke-width="1.5" vector-effect="non-scaling-stroke"></path>
          </svg>
          <div class="mono" style="display:flex;justify-content:space-between;font-size:10.5px;color:var(--muted)">
            <span>10-06</span>
            <span>threshold 0.25 ─ ─</span>
            <span>10-19</span>
          </div>
        </div>
      </div>
      <div class="panel">
        <div class="ph">
          <span class="h">Declared</span>
          <span class="vs">everything else in spec</span>
        </div>
        <div class="pb">
          <dl class="kv" style="margin:0">
            <dt>splits</dt>
            <dd><span style="color:var(--muted)">none declared</span></dd>
            <dt>target_columns</dt>
            <dd><span style="color:var(--muted)">none declared</span></dd>
            <dt>sql</dt>
            <dd><span style="color:var(--muted)">none declared · file-backed Parquet</span></dd>
          </dl>
        </div>
      </div>
    </div>
    <aside style="display:flex;flex-direction:column;gap:16px">
      <div class="panel">
        <div class="ph">
          <span class="h">Relationships</span>
          <span class="vs">server-derived</span>
        </div>
        <a href="#/elsewhere/VerifyDrift" style="display:flex;align-items:center;gap:10px;padding:8px 16px;border-bottom:1px solid var(--border-soft);font:12px var(--font-mono)">
          <span class="edge" style="width:96px">
            baseline for
          </span>
          <span class="kind" style="font-size:10px;padding:1px 6px">
            Verifier
          </span>
          <span style="color:var(--text);overflow:hidden;text-overflow:ellipsis;white-space:nowrap">latency-drift@1.0.0</span>
        </a>
        <a href="#/elsewhere/Verifier" style="display:flex;align-items:center;gap:10px;padding:8px 16px;border-bottom:1px solid var(--border-soft);font:12px var(--font-mono)">
          <span class="edge" style="width:96px">
            baseline for
          </span>
          <span class="kind" style="font-size:10px;padding:1px 6px">
            Verifier
          </span>
          <span style="color:var(--text);overflow:hidden;text-overflow:ellipsis;white-space:nowrap">tier-drift@1.0.0</span>
        </a>
      </div>
      <div class="panel">
        <div class="ph">
          <span class="h">Metadata</span>
          <span class="vs">server-managed</span>
        </div>
        <div class="pb">
          <dl class="kv" style="margin:0">
            <dt>interface</dt>
            <dd>Parquet · Snappy</dd>
            <dt>rows</dt>
            <dd>100 <span class=sub>spec.stats</span></dd>
            <dt>columns</dt>
            <dd>2 <span class=sub>spec.stats</span></dd>
            <dt>bytes</dt>
            <dd>1,213 <span class=sub>spec.stats</span></dd>
            <dt>sha256</dt>
            <dd>c4f7700b…bb9906 ⧉</dd>
            <dt>artifact</dt>
            <dd>data/data.parquet</dd>
            <dt>space</dt>
            <dd>default</dd>
          </dl>
        </div>
      </div>
    </aside>
  </div>

</div>
