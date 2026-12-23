<!-- Ported from wyrd-ui-main-integration/references/canvas/Model.dc.html; colours and fonts are brand tokens. -->

<div style="background: var(--bg); color: var(--text); font-family: var(--font-sans);">
  
  <header style="display: flex; align-items: center; gap: 14px; padding: 10px 24px; border-bottom: 1px solid var(--border); background: var(--nav-surface); min-height: 34px;">
    <span class="mono" style="font-size: 12px; color: var(--muted);">Cards / Model / latency-model</span>
  </header>
  
  <section style="padding: 22px 24px 0; border-bottom: 1px solid var(--border); background: var(--bg);">
    
    <div style="display: flex; align-items: flex-start; gap: 16px;">
      <div style="flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 8px;">
        <div style="display: flex; align-items: center; gap: 10px; flex-wrap: wrap;">
          <h1 style="margin: 0; font-size: 28px; font-weight: 600; letter-spacing: -0.01em;">latency-model</h1>
          <span class="kind">
            ● Model
          </span>
          <span class="chip">
            v1.0.0 · current ▾
          </span>
          <span class="ok">
            ✓ ACTIVE
          </span>
        </div>
        <div class="mono" style="font-size: 11.5px; color: var(--muted); display: flex; gap: 14px; flex-wrap: wrap;">
          <span>default / latency-model@1.0.0</span>
          <span>uid 01a39b02…c51e7 ⧉</span>
          <span>registered 2h ago by alice</span>
        </div>
      </div>
      <div style="display: flex; gap: 8px;">
        <button class="btn">
          ⧉ Copy ref
        </button>
        <a class="btn primary" href="#/elsewhere/Main">
          Open in Observe ↗
        </a>
      </div>
    </div>
    
    <nav aria-label="Card" style="display: flex; margin-top: 16px;">
      <a class="tab" href="#/model" aria-current="page">Overview</a>
      <a class="tab" href="#/elsewhere/Unmocked">Versions 1</a>
      <a class="tab" href="#/elsewhere/Unmocked">YAML</a>
    </nav>
  
  </section>  
  <div style="display: grid; grid-template-columns: minmax(0, 1fr) 360px; gap: 20px; padding: 20px 24px 32px;">
    <div style="display: flex; flex-direction: column; gap: 20px; min-width: 0;">
      <div class="panel">
        <div class="ph">
          <span class="h">Interface</span>
          <span class="vs">Custom 0.1.0 · task Other · signature declared</span>
        </div>
        <div class="pb" style="display: grid; grid-template-columns: minmax(0,1fr) 220px minmax(0,1fr); gap: 16px; align-items: center;">
          <div>
            <div class="h" style="margin-bottom:8px">Inputs · 1</div>
            <div class="node">
              <span>latency</span>
              <small>float64</small>
            </div>
          </div>
          <div class="node self" style="align-items:center;text-align:center;padding:16px 12px">
            <span style="font-size:13px">assistant.LatencyModel</span>
            <small>loader_module · loader_class</small>
          </div>
          <div>
            <div class="h" style="margin-bottom:8px">Outputs · 1</div>
            <div class="node">
              <span>score</span>
              <small>float64</small>
            </div>
          </div>
        </div>
      </div>
      <div class="panel">
        <div class="ph">
          <span class="h">Artifacts</span>
          <span class="vs">content-addressed</span>
        </div>
        <table>
          <tbody>
            <tr>
              <th>File</th>
              <th>Type</th>
              <th>Hash</th>
              <th></th>
            </tr>
            <tr>
              <td>latency-model.bin</td>
              <td class="sub">application/octet-stream</td>
              <td class="sub">sha256 e9b8735d…01bd39 ⧉</td>
              <td style="text-align:right"><a href="#/elsewhere/Unmocked">Download</a></td>
            </tr>
          </tbody>
        </table>
      </div>
      <div class="panel">
        <div class="ph">
          <span class="h">Telemetry attributed to this Card</span>
          <span class="vs">spans, logs and metrics with card_uid = this Model</span>
        </div>
        <div class="empty">
          <b>Nothing recorded for this Model in the last 6h.</b>
          Records are attributed to a Card only when they carry the wyrd.card_uid attribute. Spans get it automatically inside an SDK Run scope; logs and metrics need it set on each record.
          <pre>with state.run(card_uid="01a39b02…c51e7"):
    score = latency_model(latency)</pre>
        </div>
        <div class="src">
          <span>source</span>
          <code>vala.traces.spans, vala.logs.records, vala.metrics.points WHERE card_uid = '01a39b02…c51e7'</code>
          <a href="#/query">Open in Query ↗</a>
        </div>
      </div>
      <div class="panel">
        <div class="ph">
          <span class="h">Drift</span>
          <span class="vs">latency-drift · bound on Service assistant · daily 00:00</span>
        </div>
        <div style="display:grid;grid-template-columns:200px minmax(0,1fr)">
          <div class="vital">
            <span class="h">latency · PSI</span>
            <span class="vv">0.07</span>
            <span class="vs">threshold 0.25 · no_drift</span>
            <div style="margin-top:6px"></div>
          </div>
          <div style="padding:14px 16px">
            <svg width="100%" height="60" viewBox="0 0 160 60" preserveAspectRatio="none" aria-hidden="true">
              <path d="M0.0 22.2 L12.3 13.5 L24.6 38.5 L36.9 9.6 L49.2 32.8 L61.5 24.3 L73.8 8.9 L86.2 31.4 L98.5 7.9 L110.8 27.7 L123.1 9.5 L135.4 10.5 L147.7 27.2 L160.0 47.3" fill="none" stroke="var(--declare)" stroke-width="1.5" vector-effect="non-scaling-stroke"></path>
            </svg>
            <div class="mono" style="display:flex;justify-content:space-between;font-size:10.5px;color:var(--muted)">
              <span>10-06</span>
              <span>window_end</span>
              <span>10-19</span>
            </div>
          </div>
        </div>
        <div class="src">
          <span>source</span>
          <code>vala.drift.result_features WHERE owner_card_uid = '01a39b02…c51e7' AND feature = 'latency'</code>
          <a href="#/elsewhere/VerifyDrift">Open in Query ↗</a>
        </div>
      </div>
    </div>
    <aside style="display:flex;flex-direction:column;gap:16px">
      <div class="panel">
        <div class="ph">
          <span class="h">Relationships</span>
          <span class="vs">server-derived</span>
        </div>
        <a href="#/service" style="display:flex;align-items:center;gap:10px;padding:8px 16px;border-bottom:1px solid var(--border-soft);font:12px var(--font-mono)">
          <span class="edge" style="width:96px">
            component of
          </span>
          <span class="kind" style="font-size:10px;padding:1px 6px">
            Service
          </span>
          <span style="color:var(--text);overflow:hidden;text-overflow:ellipsis;white-space:nowrap">assistant@1.0.0</span>
        </a>
        <a href="#/elsewhere/Verifier" style="display:flex;align-items:center;gap:10px;padding:8px 16px;border-bottom:1px solid var(--border-soft);font:12px var(--font-mono)">
          <span class="edge" style="width:96px">
            verified by
          </span>
          <span class="kind" style="font-size:10px;padding:1px 6px">
            Verifier
          </span>
          <span style="color:var(--text);overflow:hidden;text-overflow:ellipsis;white-space:nowrap">latency-drift@1.0.0</span>
        </a>
      </div>
      <div class="panel">
        <div class="ph">
          <span class="h">Metadata</span>
          <span class="vs">server-managed</span>
        </div>
        <div class="pb">
          <dl class="kv" style="margin:0">
            <dt>space</dt>
            <dd>default</dd>
            <dt>interface</dt>
            <dd>Custom 0.1.0</dd>
            <dt>task</dt>
            <dd>Other</dd>
            <dt>spec hash</dt>
            <dd>a41f0c93…7be2 ⧉</dd>
            <dt>updated</dt>
            <dd>today 19:41 UTC</dd>
          </dl>
        </div>
      </div>
    </aside>
  </div>

</div>
