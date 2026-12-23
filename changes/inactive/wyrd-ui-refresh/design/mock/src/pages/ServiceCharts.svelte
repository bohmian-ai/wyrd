<!-- Ported from wyrd-ui-main-integration/references/canvas/ServiceCharts.dc.html; colours and fonts are brand tokens. -->

<div style="background: var(--bg); color: var(--text); font-family: var(--font-sans);">
  
  <header style="display: flex; align-items: center; gap: 14px; padding: 10px 24px; border-bottom: 1px solid var(--border); background: var(--nav-surface); min-height: 34px;">
    <span class="mono" style="font-size: 12px; color: var(--muted);">Cards / Service / support-desk</span>
  </header>
  
  <section style="padding: 22px 24px 0; border-bottom: 1px solid var(--border); background: var(--nav-surface);">
    
    <div style="display: flex; align-items: flex-start; gap: 16px; flex-wrap: wrap;">
      <div style="flex: 1 1 520px; min-width: 0; display: flex; flex-direction: column; gap: 8px;">
        <div style="display: flex; align-items: center; gap: 10px; flex-wrap: wrap;">
          <h1 style="margin: 0; font-size: 28px; font-weight: 600; letter-spacing: -0.01em;">support-desk</h1>
          <span class="kind">
            ● Service
          </span>
          <span class="chip">
            v2.3.0 · current ▾
          </span>
          <span class="bad">
            ✕ NEEDS ATTENTION
          </span>
        </div>
        <p style="margin: 0; font-size: 15px; color: var(--text);">Answers customer support tickets with policy-grounded replies.</p>
        <div class="mono" style="font-size: 11.5px; color: var(--muted); display: flex; gap: 14px; flex-wrap: wrap;">
          <span>default / support-desk@2.3.0</span>
          <span>uid 01a2f0b1…e4c09 ⧉</span>
          <span>registered 3d ago by alice</span>
        </div>
      </div>
      <div style="display: flex; gap: 8px; flex-wrap: wrap;">
        <button class="btn">
          ⧉ Copy ref
        </button>
        <a class="btn primary" href="#/elsewhere/Main">
          Open in Observe ↗
        </a>
      </div>
    </div>
    
    <nav aria-label="Page" style="display: flex; margin-top: 16px; flex-wrap: wrap;">
      <a class="tab" href="#/service">Overview</a>
      <a class="tab" href="#/service/charts" aria-current="page">Charts</a>
      <a class="tab" href="#/elsewhere/Unmocked">Versions 4</a>
      <a class="tab" href="#/elsewhere/Unmocked">YAML</a>
    </nav>
  
  </section>
  
  <div style="display:flex;flex-wrap:wrap;gap:20px;padding:20px 24px 32px;align-items:flex-start">
    <div style="flex:999 1 520px;min-width:0;display:flex;flex-direction:column;gap:16px">
      <div style="display:flex;flex-wrap:wrap;align-items:center;gap:8px">
        <span class="chip">
          Last 24h ▾
        </span>
        <span class="chip">
          bucket 1 hour · auto
        </span>
        <span class="vs" style="margin-left:6px">every chart: service_card_uid = this Service, or its components</span>
        <a class="btn" style="margin-left:auto" href="#/elsewhere/Unmocked">
          + New chart
        </a>
      </div>
      <div class="sec">
        <h2>Built in</h2>
        <span class="vs">same chart definition as custom charts · read-only</span>
      </div>
      <div style="display:grid;grid-template-columns:repeat(auto-fit,minmax(min(100%,300px),1fr));gap:16px">
        <div class="panel cp">
          <div class="ph">
            <span class="h">Verification executions · by verdict</span>
            <a class="vs" href="#/query" style="color:var(--declare)">Open in Query ↗</a>
          </div>
          <div class="cb">
            <svg viewBox="0 0 560 138" width="100%" height="138" aria-hidden="true">
              <line x1="0" x2="560" y1="20" y2="20" stroke="var(--border-soft)"/>
              <line x1="0" x2="560" y1="60" y2="60" stroke="var(--border-soft)"/>
              <line x1="0" x2="560" y1="100" y2="100" stroke="var(--border-soft)"/>
              <text x="0" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">14:00</text>
              <text x="186" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">20:00</text>
              <text x="372" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">02:00</text>
              <text x="520" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">08:00</text>
              <rect x="2.0" y="47.2" width="19.3" height="72.8" fill="var(--ok)"/>
              <rect x="2.0" y="47.2" width="19.3" height="0.0" fill="var(--danger)"/>
              <rect x="2.0" y="44.6" width="19.3" height="2.6" fill="var(--muted)"/>
              <rect x="25.3" y="42.0" width="19.3" height="78.0" fill="var(--ok)"/>
              <rect x="25.3" y="34.2" width="19.3" height="7.8" fill="var(--danger)"/>
              <rect x="25.3" y="31.6" width="19.3" height="2.6" fill="var(--muted)"/>
              <rect x="48.7" y="57.6" width="19.3" height="62.4" fill="var(--ok)"/>
              <rect x="48.7" y="49.8" width="19.3" height="7.8" fill="var(--danger)"/>
              <rect x="48.7" y="49.8" width="19.3" height="0.0" fill="var(--muted)"/>
              <rect x="72.0" y="55.0" width="19.3" height="65.0" fill="var(--ok)"/>
              <rect x="72.0" y="47.2" width="19.3" height="7.8" fill="var(--danger)"/>
              <rect x="72.0" y="47.2" width="19.3" height="0.0" fill="var(--muted)"/>
              <rect x="95.3" y="65.4" width="19.3" height="54.6" fill="var(--ok)"/>
              <rect x="95.3" y="65.4" width="19.3" height="0.0" fill="var(--danger)"/>
              <rect x="95.3" y="65.4" width="19.3" height="0.0" fill="var(--muted)"/>
              <rect x="118.7" y="55.0" width="19.3" height="65.0" fill="var(--ok)"/>
              <rect x="118.7" y="52.4" width="19.3" height="2.6" fill="var(--danger)"/>
              <rect x="118.7" y="52.4" width="19.3" height="0.0" fill="var(--muted)"/>
              <rect x="142.0" y="60.2" width="19.3" height="59.8" fill="var(--ok)"/>
              <rect x="142.0" y="60.2" width="19.3" height="0.0" fill="var(--danger)"/>
              <rect x="142.0" y="60.2" width="19.3" height="0.0" fill="var(--muted)"/>
              <rect x="165.3" y="73.2" width="19.3" height="46.8" fill="var(--ok)"/>
              <rect x="165.3" y="70.6" width="19.3" height="2.6" fill="var(--danger)"/>
              <rect x="165.3" y="65.4" width="19.3" height="5.2" fill="var(--muted)"/>
              <rect x="188.7" y="70.6" width="19.3" height="49.4" fill="var(--ok)"/>
              <rect x="188.7" y="65.4" width="19.3" height="5.2" fill="var(--danger)"/>
              <rect x="188.7" y="60.2" width="19.3" height="5.2" fill="var(--muted)"/>
              <rect x="212.0" y="73.2" width="19.3" height="46.8" fill="var(--ok)"/>
              <rect x="212.0" y="73.2" width="19.3" height="0.0" fill="var(--danger)"/>
              <rect x="212.0" y="73.2" width="19.3" height="0.0" fill="var(--muted)"/>
              <rect x="235.3" y="49.8" width="19.3" height="70.2" fill="var(--ok)"/>
              <rect x="235.3" y="42.0" width="19.3" height="7.8" fill="var(--danger)"/>
              <rect x="235.3" y="42.0" width="19.3" height="0.0" fill="var(--muted)"/>
              <rect x="258.7" y="47.2" width="19.3" height="72.8" fill="var(--ok)"/>
              <rect x="258.7" y="42.0" width="19.3" height="5.2" fill="var(--danger)"/>
              <rect x="258.7" y="39.4" width="19.3" height="2.6" fill="var(--muted)"/>
              <rect x="282.0" y="49.8" width="19.3" height="70.2" fill="var(--ok)"/>
              <rect x="282.0" y="44.6" width="19.3" height="5.2" fill="var(--danger)"/>
              <rect x="282.0" y="42.0" width="19.3" height="2.6" fill="var(--muted)"/>
              <rect x="305.3" y="70.6" width="19.3" height="49.4" fill="var(--ok)"/>
              <rect x="305.3" y="70.6" width="19.3" height="0.0" fill="var(--danger)"/>
              <rect x="305.3" y="68.0" width="19.3" height="2.6" fill="var(--muted)"/>
              <rect x="328.7" y="55.0" width="19.3" height="65.0" fill="var(--ok)"/>
              <rect x="328.7" y="47.2" width="19.3" height="7.8" fill="var(--danger)"/>
              <rect x="328.7" y="44.6" width="19.3" height="2.6" fill="var(--muted)"/>
              <rect x="352.0" y="62.8" width="19.3" height="57.2" fill="var(--ok)"/>
              <rect x="352.0" y="62.8" width="19.3" height="0.0" fill="var(--danger)"/>
              <rect x="352.0" y="62.8" width="19.3" height="0.0" fill="var(--muted)"/>
              <rect x="375.3" y="70.6" width="19.3" height="49.4" fill="var(--ok)"/>
              <rect x="375.3" y="44.6" width="19.3" height="26.0" fill="var(--danger)"/>
              <rect x="375.3" y="42.0" width="19.3" height="2.6" fill="var(--muted)"/>
              <rect x="398.7" y="44.6" width="19.3" height="75.4" fill="var(--ok)"/>
              <rect x="398.7" y="26.4" width="19.3" height="18.2" fill="var(--danger)"/>
              <rect x="398.7" y="23.8" width="19.3" height="2.6" fill="var(--muted)"/>
              <rect x="422.0" y="44.6" width="19.3" height="75.4" fill="var(--ok)"/>
              <rect x="422.0" y="29.0" width="19.3" height="15.6" fill="var(--danger)"/>
              <rect x="422.0" y="23.8" width="19.3" height="5.2" fill="var(--muted)"/>
              <rect x="445.3" y="73.2" width="19.3" height="46.8" fill="var(--ok)"/>
              <rect x="445.3" y="57.6" width="19.3" height="15.6" fill="var(--danger)"/>
              <rect x="445.3" y="52.4" width="19.3" height="5.2" fill="var(--muted)"/>
              <rect x="468.7" y="60.2" width="19.3" height="59.8" fill="var(--ok)"/>
              <rect x="468.7" y="44.6" width="19.3" height="15.6" fill="var(--danger)"/>
              <rect x="468.7" y="39.4" width="19.3" height="5.2" fill="var(--muted)"/>
              <rect x="492.0" y="52.4" width="19.3" height="67.6" fill="var(--ok)"/>
              <rect x="492.0" y="39.4" width="19.3" height="13.0" fill="var(--danger)"/>
              <rect x="492.0" y="34.2" width="19.3" height="5.2" fill="var(--muted)"/>
              <rect x="515.3" y="62.8" width="19.3" height="57.2" fill="var(--ok)"/>
              <rect x="515.3" y="36.8" width="19.3" height="26.0" fill="var(--danger)"/>
              <rect x="515.3" y="36.8" width="19.3" height="0.0" fill="var(--muted)"/>
              <rect x="538.7" y="44.6" width="19.3" height="75.4" fill="var(--ok)"/>
              <rect x="538.7" y="26.4" width="19.3" height="18.2" fill="var(--danger)"/>
              <rect x="538.7" y="21.2" width="19.3" height="5.2" fill="var(--muted)"/>
            </svg>
            <div style="display:flex;flex-wrap:wrap;justify-content:space-between;gap:4px 12px;margin-top:6px">
              <span class="lg">
                <span><i style="background:var(--ok)"></i>passed</span>
                <span><i style="background:var(--danger)"></i>failed</span>
                <span><i style="background:var(--muted)"></i>inconclusive</span>
              </span>
              <span class="vs">verification.results · owner_card_uid</span>
            </div>
          </div>
        </div>
        <div class="panel cp">
          <div class="ph">
            <span class="h">Drift · PSI per feature</span>
            <a class="vs" href="#/query" style="color:var(--declare)">Open in Query ↗</a>
          </div>
          <div class="cb">
            <svg viewBox="0 0 560 138" width="100%" height="138" aria-hidden="true">
              <line x1="0" x2="560" y1="20" y2="20" stroke="var(--border-soft)"/>
              <line x1="0" x2="560" y1="60" y2="60" stroke="var(--border-soft)"/>
              <line x1="0" x2="560" y1="100" y2="100" stroke="var(--border-soft)"/>
              <text x="0" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">14:00</text>
              <text x="186" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">20:00</text>
              <text x="372" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">02:00</text>
              <text x="520" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">08:00</text>
              <line x1="0" x2="560" y1="45.0" y2="45.0" stroke="var(--danger)" stroke-dasharray="4 4"/>
              <text x="470" y="41.0" fill="var(--danger)" font-size="10" font-family="Fragment Mono">threshold 0.25</text>
              <polyline points="0.0,103.1 24.3,102.7 48.7,98.6 73.0,101.6 97.4,99.1 121.7,101.0 146.1,104.2 170.4,103.0 194.8,107.0 219.1,105.3 243.5,107.5 267.8,106.6 292.2,103.3 316.5,99.4 340.9,102.3 365.2,100.8 389.6,98.3 413.9,96.9 438.3,100.3 462.6,102.8 487.0,100.8 511.3,107.4 535.7,102.8 560.0,105.9" fill="none" stroke="var(--declare)" stroke-width="1.6"/>
              <polyline points="0.0,95.1 24.3,93.5 48.7,90.5 73.0,85.7 97.4,87.7 121.7,83.5 146.1,81.4 170.4,81.2 194.8,78.3 219.1,79.4 243.5,77.6 267.8,75.0 292.2,70.3 316.5,70.0 340.9,68.9 365.2,65.5 389.6,64.5 413.9,63.6 438.3,58.8 462.6,57.6 487.0,58.5 511.3,54.8 535.7,53.2 560.0,49.3" fill="none" stroke="var(--observe)" stroke-width="1.6"/>
            </svg>
            <div style="display:flex;flex-wrap:wrap;justify-content:space-between;gap:4px 12px;margin-top:6px">
              <span class="lg">
                <span><i style="background:var(--declare)"></i>answer_length</span>
                <span><i style="background:var(--observe)"></i>retrieval_score</span>
              </span>
              <span class="vs">drift.result_features · refund-policy-drift</span>
            </div>
          </div>
        </div>
        <div class="panel cp">
          <div class="ph">
            <span class="h">Model usage · tokens</span>
            <a class="vs" href="#/query" style="color:var(--declare)">Open in Query ↗</a>
          </div>
          <div class="cb">
            <svg viewBox="0 0 560 138" width="100%" height="138" aria-hidden="true">
              <line x1="0" x2="560" y1="20" y2="20" stroke="var(--border-soft)"/>
              <line x1="0" x2="560" y1="60" y2="60" stroke="var(--border-soft)"/>
              <line x1="0" x2="560" y1="100" y2="100" stroke="var(--border-soft)"/>
              <text x="0" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">14:00</text>
              <text x="186" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">20:00</text>
              <text x="372" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">02:00</text>
              <text x="520" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">08:00</text>
              <rect x="2.0" y="26.4" width="19.3" height="93.6" fill="var(--series-3)"/>
              <rect x="25.3" y="42.8" width="19.3" height="77.2" fill="var(--series-3)"/>
              <rect x="48.7" y="64.8" width="19.3" height="55.2" fill="var(--series-3)"/>
              <rect x="72.0" y="60.0" width="19.3" height="60.0" fill="var(--series-3)"/>
              <rect x="95.3" y="19.6" width="19.3" height="100.4" fill="var(--series-3)"/>
              <rect x="118.7" y="29.2" width="19.3" height="90.8" fill="var(--series-3)"/>
              <rect x="142.0" y="55.2" width="19.3" height="64.8" fill="var(--series-3)"/>
              <rect x="165.3" y="37.2" width="19.3" height="82.8" fill="var(--series-3)"/>
              <rect x="188.7" y="56.8" width="19.3" height="63.2" fill="var(--series-3)"/>
              <rect x="212.0" y="22.0" width="19.3" height="98.0" fill="var(--series-3)"/>
              <rect x="235.3" y="29.2" width="19.3" height="90.8" fill="var(--series-3)"/>
              <rect x="258.7" y="68.0" width="19.3" height="52.0" fill="var(--series-3)"/>
              <rect x="282.0" y="64.4" width="19.3" height="55.6" fill="var(--series-3)"/>
              <rect x="305.3" y="40.0" width="19.3" height="80.0" fill="var(--series-3)"/>
              <rect x="328.7" y="37.2" width="19.3" height="82.8" fill="var(--series-3)"/>
              <rect x="352.0" y="36.4" width="19.3" height="83.6" fill="var(--series-3)"/>
              <rect x="375.3" y="21.2" width="19.3" height="98.8" fill="var(--series-3)"/>
              <rect x="398.7" y="25.6" width="19.3" height="94.4" fill="var(--series-3)"/>
              <rect x="422.0" y="65.2" width="19.3" height="54.8" fill="var(--series-3)"/>
              <rect x="445.3" y="62.8" width="19.3" height="57.2" fill="var(--series-3)"/>
              <rect x="468.7" y="44.4" width="19.3" height="75.6" fill="var(--series-3)"/>
              <rect x="492.0" y="23.6" width="19.3" height="96.4" fill="var(--series-3)"/>
              <rect x="515.3" y="65.6" width="19.3" height="54.4" fill="var(--series-3)"/>
              <rect x="538.7" y="66.0" width="19.3" height="54.0" fill="var(--series-3)"/>
            </svg>
            <div style="display:flex;flex-wrap:wrap;justify-content:space-between;gap:4px 12px;margin-top:6px">
              <span class="lg">
                <span><i style="background:var(--series-3)"></i>tokens (k)</span>
              </span>
              <span class="vs">gateway.calls · service_card_uid · $18.40 total</span>
            </div>
          </div>
        </div>
        <div class="panel cp">
          <div class="ph">
            <span class="h">Signals · records per hour</span>
            <a class="vs" href="#/query" style="color:var(--declare)">Open in Query ↗</a>
          </div>
          <div class="cb">
            <svg viewBox="0 0 560 138" width="100%" height="138" aria-hidden="true">
              <line x1="0" x2="560" y1="20" y2="20" stroke="var(--border-soft)"/>
              <line x1="0" x2="560" y1="60" y2="60" stroke="var(--border-soft)"/>
              <line x1="0" x2="560" y1="100" y2="100" stroke="var(--border-soft)"/>
              <text x="0" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">14:00</text>
              <text x="186" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">20:00</text>
              <text x="372" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">02:00</text>
              <text x="520" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">08:00</text>
              <polyline points="0.0,20.4 24.3,21.6 48.7,37.2 73.0,24.0 97.4,26.4 121.7,22.8 146.1,16.8 170.4,31.2 194.8,37.2 219.1,21.6 243.5,33.6 267.8,14.4 292.2,22.8 316.5,34.8 340.9,48.0 365.2,12.0 389.6,31.2 413.9,34.8 438.3,42.0 462.6,25.2 487.0,44.4 511.3,30.0 535.7,46.8 560.0,40.8" fill="none" stroke="var(--declare)" stroke-width="1.6"/>
              <polyline points="0.0,75.4 24.3,78.2 48.7,83.3 73.0,74.4 97.4,75.4 121.7,72.7 146.1,77.5 170.4,82.1 194.8,78.5 219.1,73.4 243.5,75.8 267.8,73.0 292.2,78.7 316.5,78.7 340.9,81.6 365.2,72.0 389.6,77.3 413.9,79.9 438.3,81.6 462.6,78.5 487.0,87.4 511.3,82.8 535.7,88.3 560.0,85.9" fill="none" stroke="var(--series-4)" stroke-width="1.6"/>
            </svg>
            <div style="display:flex;flex-wrap:wrap;justify-content:space-between;gap:4px 12px;margin-top:6px">
              <span class="lg">
                <span><i style="background:var(--declare)"></i>spans</span>
                <span><i style="background:var(--series-4)"></i>logs</span>
              </span>
              <span class="vs">traces.spans · logs.records · service_card_uid</span>
            </div>
          </div>
        </div>
      </div>
      <div class="panel">
        <div class="ph">
          <span class="h">Custom metrics</span>
          <span class="vs">metrics.points · grouped by metric_name</span>
        </div>
        <div class="pb" style="display:flex;flex-direction:column;gap:8px;padding:22px 16px">
          <span style="font-size:14px">No metric points carry this Service in the last 24h.</span>
          <span class="vs" style="line-height:1.6">Metrics appear here when the process exporting them sets <span style="color:var(--text);overflow-wrap:anywhere">OTEL_RESOURCE_ATTRIBUTES=wyrd.service.card_uid=01a2f0b1…e4c09</span>, or exports with a credential bound to this Service. One chart per metric_name.</span>
        </div>
      </div>
      <div class="sec">
        <h2>Defined in ServiceSpec.charts · 2</h2>
        <span class="vs">versioned with support-desk · edit opens a new version</span>
      </div>
      <div style="display:flex;flex-wrap:wrap;gap:16px">
        <div class="panel cp" style="flex:2 1 0;min-width:min(100%,320px);outline:2px solid var(--declare);outline-offset:-1px">
          <div class="ph">
            <span class="h">Tickets per hour</span>
            <a class="vs" href="#/query" style="color:var(--declare)">Open in Query ↗</a>
          </div>
          <div class="cb">
            <svg viewBox="0 0 560 138" width="100%" height="138" aria-hidden="true">
              <line x1="0" x2="560" y1="20" y2="20" stroke="var(--border-soft)"/>
              <line x1="0" x2="560" y1="60" y2="60" stroke="var(--border-soft)"/>
              <line x1="0" x2="560" y1="100" y2="100" stroke="var(--border-soft)"/>
              <text x="0" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">14:00</text>
              <text x="186" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">20:00</text>
              <text x="372" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">02:00</text>
              <text x="520" y="134" fill="var(--muted)" font-size="10" font-family="Fragment Mono">08:00</text>
              <rect x="2.0" y="105.0" width="19.3" height="15.0" fill="var(--observe)"/>
              <rect x="25.3" y="96.0" width="19.3" height="24.0" fill="var(--observe)"/>
              <rect x="48.7" y="105.0" width="19.3" height="15.0" fill="var(--observe)"/>
              <rect x="72.0" y="99.0" width="19.3" height="21.0" fill="var(--observe)"/>
              <rect x="95.3" y="84.0" width="19.3" height="36.0" fill="var(--observe)"/>
              <rect x="118.7" y="63.0" width="19.3" height="57.0" fill="var(--observe)"/>
              <rect x="142.0" y="57.0" width="19.3" height="63.0" fill="var(--observe)"/>
              <rect x="165.3" y="57.0" width="19.3" height="63.0" fill="var(--observe)"/>
              <rect x="188.7" y="42.0" width="19.3" height="78.0" fill="var(--observe)"/>
              <rect x="212.0" y="36.0" width="19.3" height="84.0" fill="var(--observe)"/>
              <rect x="235.3" y="33.0" width="19.3" height="87.0" fill="var(--observe)"/>
              <rect x="258.7" y="27.0" width="19.3" height="93.0" fill="var(--observe)"/>
              <rect x="282.0" y="21.0" width="19.3" height="99.0" fill="var(--observe)"/>
              <rect x="305.3" y="18.0" width="19.3" height="102.0" fill="var(--observe)"/>
              <rect x="328.7" y="27.0" width="19.3" height="93.0" fill="var(--observe)"/>
              <rect x="352.0" y="30.0" width="19.3" height="90.0" fill="var(--observe)"/>
              <rect x="375.3" y="39.0" width="19.3" height="81.0" fill="var(--observe)"/>
              <rect x="398.7" y="54.0" width="19.3" height="66.0" fill="var(--observe)"/>
              <rect x="422.0" y="69.0" width="19.3" height="51.0" fill="var(--observe)"/>
              <rect x="445.3" y="66.0" width="19.3" height="54.0" fill="var(--observe)"/>
              <rect x="468.7" y="75.0" width="19.3" height="45.0" fill="var(--observe)"/>
              <rect x="492.0" y="90.0" width="19.3" height="30.0" fill="var(--observe)"/>
              <rect x="515.3" y="96.0" width="19.3" height="24.0" fill="var(--observe)"/>
              <rect x="538.7" y="96.0" width="19.3" height="24.0" fill="var(--observe)"/>
            </svg>
            <div style="display:flex;flex-wrap:wrap;justify-content:space-between;gap:4px 12px;margin-top:6px">
              <span class="lg">
                <span><i style="background:var(--observe)"></i>tickets</span>
              </span>
              <span class="vs">datasets.tickets · tickets-per-hour</span>
            </div>
          </div>
        </div>
        <div class="panel cp" style="flex:1 1 0;min-width:min(100%,200px)">
          <div class="ph">
            <span class="h">Tickets today</span>
            <a class="vs" href="#/query" style="color:var(--declare)">Open in Query ↗</a>
          </div>
          <div class="cb" style="flex:1;display:flex;flex-direction:column;justify-content:center;gap:4px">
            <span class="vv" style="font-size:40px">486</span>
            <span class="vs">stat · datasets.tickets · tickets-today</span>
          </div>
        </div>
      </div>
    </div>
    <aside class="panel" aria-label="Edit chart" style="flex:1 1 440px;min-width:0;display:flex;flex-direction:column;border-color:var(--selected-border)">
      <div class="ph">
        <span class="h">Edit chart · tickets-per-hour</span>
        <span class="vs">✕</span>
      </div>
      <div class="pb" style="display:flex;flex-direction:column;gap:14px">
        <div style="display:flex;gap:6px">
          <span class="chip" style="border-color:var(--declare);color:var(--declare)">
            sql (inline)
          </span>
          <span class="chip" style="color:var(--muted)">
            sql_file
          </span>
        </div>
        <pre class="code" tabindex="0" aria-label="Chart definition" style="font-size:11.5px">charts:
  - id: tickets-per-hour
    title: Tickets per hour
    type: timeseries
    sql: |
      SELECT date_bin($3::interval,
               wyrd_ingested_at) AS ts,
             count(*) AS tickets
      FROM vala.datasets.tickets
      WHERE wyrd_ingested_at &gt;= $1::timestamp
        AND wyrd_ingested_at &lt;  $2::timestamp
      GROUP BY ts ORDER BY ts
    x: ts
    y: [tickets]
    unit: count</pre>
        <div>
          <div class="h" style="margin-bottom:6px">Binds · supplied by the page</div>
          <dl class="kv" style="margin:0;grid-template-columns:36px minmax(0,1fr)">
            <dt>$1</dt>
            <dd>2026-10-18T14:00:00Z · range start</dd>
            <dt>$2</dt>
            <dd>2026-10-19T14:00:00Z · range end</dd>
            <dt>$3</dt>
            <dd>1 hour · bucket for the range</dd>
          </dl>
        </div>
        <div>
          <div class="h" style="margin-bottom:6px">Shape · timeseries</div>
        
          <div class="chk">
            <b>✓</b>
            x ts is TIMESTAMP, rows ordered by ts
          </div>
        
          <div class="chk">
            <b>✓</b>
            y tickets is BIGINT
          </div>
        
          <div class="chk">
            <span style="color:var(--muted)">–</span>
            series none · optional, one text column, ≤ 20
          </div>
        
          <div class="chk">
            <b>✓</b>
            time column bounded by $1 and $2
          </div>
        <span class="vs">checked against the result schema · nothing executed</span>
        </div>
        <div style="display:flex;flex-wrap:wrap;gap:8px;justify-content:flex-end;border-top:1px solid var(--border);padding-top:14px">
          <button class="btn">
            Cancel
          </button>
          <button class="btn primary">
            Save chart → registers support-desk v2.4.0
          </button>
        </div>
      </div>
    </aside>
  </div>

</div>

<style>
  /* Narrow widths: headings, legends and links wrap instead of squeezing each other. */
  .ph, .sec, .lg { flex-wrap: wrap; gap: 4px 12px; }
  .ph a { white-space: nowrap; }
</style>
