<!-- Ported from wyrd-ui-main-integration/references/canvas/Service.dc.html; colours and fonts are brand tokens. -->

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
      <a class="tab" href="#/service" aria-current="page">Overview</a>
      <a class="tab" href="#/service/charts">Charts</a>
      <a class="tab" href="#/elsewhere/Unmocked">Versions 4</a>
      <a class="tab" href="#/elsewhere/Unmocked">YAML</a>
    </nav>
  
  </section>  
  <div style="display: flex; flex-wrap: wrap; gap: 20px; padding: 20px 24px 32px;">
    <div style="flex: 999 1 640px; min-width: 0; display: flex; flex-direction: column; gap: 20px;">
      <div class="panel">
        <div class="ph">
          <span class="h">Needs attention</span>
          <span class="vs">from failed verification</span>
        </div>
        <div class="pb" style="display:flex;flex-direction:column;gap:8px;font-size:14px">
          <a href="#/elsewhere/Verify" style="color:var(--text)"><span class="bad">
            ✕</span>&nbsp; support-answer-quality · <b>grounded</b> failing in 26% of results since 10:00 →</a>
          <a href="#/elsewhere/ChangeDetail" style="color:var(--text)"><span class="wait">
            CR</span>&nbsp; CR-142 changes this Service and is not verified yet →</a>
        </div>
      </div>
      <div class="panel">
        <div class="ph">
          <span class="h">Signals · last 6h</span>
          <span style="display:flex;gap:14px">
            <span class="vs">service_card_uid = this Service</span>
            <a class="vs" href="#/query" style="color:var(--declare)">Open in Query ↗</a>
          </span>
        </div>
        <div style="display:grid;grid-template-columns:repeat(auto-fit,minmax(min(100%,128px),1fr))">
          <div class="vital">
            <span class="h">Requests</span>
            <span class="vv">12,480</span>
            <span class="vs">root spans · traces.spans</span>
          </div>
          <div class="vital">
            <span class="h">Errors</span>
            <span class="vv">0.4%</span>
            <span class="vs">52 · status_code ERROR</span>
          </div>
          <div class="vital">
            <span class="h">p95</span>
            <span class="vv">1.21 s</span>
            <span class="vs">root span duration_nano</span>
          </div>
          <div class="vital">
            <span class="h">Error logs</span>
            <span class="vv">87</span>
            <span class="vs">severity ≥ ERROR · logs.records</span>
          </div>
          <div class="vital">
            <span class="h">Model usage</span>
            <span class="vv">4.1M tok</span>
            <span class="vs">$18.40 · gateway.calls</span>
          </div>
        </div>
      </div>
      <div class="panel">
        <div class="ph">
          <span class="h">Components</span>
          <span class="vs">each node shows its own verification · click to open</span>
        </div>
        <div class="scroll" role="region" aria-label="Components" tabindex="0">
        <div class="pb" style="display:grid;grid-template-columns:minmax(0,180px) 40px minmax(0,220px) 40px minmax(220px,1fr);align-items:center;padding:24px 16px;min-width:600px">
          <div class="node self">
            <span style="display:flex;justify-content:space-between;gap:6px">
              <span class="kind" style="font-size:10px;padding:0 6px">
                Entry
              </span>
            </span>
            <span>POST /answer</span>
            <small>entry_point</small>
          </div>
          <span class="edge" style="justify-content:center" aria-hidden="true">
            →
          </span>
          <a class="node" href="#/elsewhere/Agent">
            <span style="display:flex;justify-content:space-between;gap:6px">
              <span class="kind" style="font-size:10px;padding:0 6px">
                Agent
              </span>
              <span class="ok">
                ✓
              </span>
            </span>
            <span>support-desk-agent v5</span>
            <small>route wyrd_gateway · 3 tools</small>
          </a>
          <span class="edge" style="justify-content:center" aria-hidden="true">
            →
          </span>
          <div style="display:flex;flex-direction:column;gap:8px">
            <a class="node" href="#/elsewhere/Prompt">
              <span style="display:flex;justify-content:space-between;gap:6px">
                <span class="kind" style="font-size:10px;padding:0 6px">
                  Prompt
                </span>
                <span class="bad">
                  ✕ grounded
                </span>
              </span>
              <span>support-answer v7</span>
              <small>anthropic · 2 messages</small>
            </a>
            <a class="node" href="#/model">
              <span style="display:flex;justify-content:space-between;gap:6px">
                <span class="kind" style="font-size:10px;padding:0 6px">
                  Model
                </span>
                <span class="ok">
                  ✓
                </span>
              </span>
              <span>claude-sonnet-5</span>
              <small>via wyrd_gateway</small>
            </a>
            <a class="node" href="#/data">
              <span style="display:flex;justify-content:space-between;gap:6px">
                <span class="kind" style="font-size:10px;padding:0 6px">
                  Data
                </span>
                <span class="ok">
                  ✓
                </span>
              </span>
              <span>refund-policy-corpus v3</span>
              <small>drift 0.06 · refund-policy-drift</small>
            </a>
            <a class="node" href="#/elsewhere/Unmocked">
              <span style="display:flex;justify-content:space-between;gap:6px">
                <span class="kind" style="font-size:10px;padding:0 6px">
                  Mcp
                </span>
                <span class="ok">
                  ✓
                </span>
              </span>
              <span>policy-search</span>
              <small>2 tools · read scopes</small>
            </a>
          </div>
        </div>
        </div>
      </div>
      <div class="panel">
        <div class="ph">
          <span class="h">By component</span>
          <span style="display:flex;gap:14px">
            <span class="vs">same records, grouped by card_uid</span>
            <a class="vs" href="#/query" style="color:var(--declare)">Open in Query ↗</a>
          </span>
        </div>
        <div class="scroll" role="region" aria-label="By component" tabindex="0"><table>
          <tbody>
            <tr>
              <th>card_uid</th>
              <th>Spans</th>
              <th>Errors</th>
              <th>p95</th>
              <th>Gateway calls</th>
              <th>Tokens · cost</th>
            </tr>
            <tr>
              <td><span class="kind" style="font-size:10px;padding:0 6px">
                Agent</span> <a href="#/elsewhere/Agent">support-desk-agent</a></td>
              <td>38,912</td>
              <td>0.3%</td>
              <td>1.18 s</td>
              <td>12,302</td>
              <td>4.1M · $18.40</td>
            </tr>
            <tr>
              <td><span class="kind" style="font-size:10px;padding:0 6px">
                Prompt</span> <a href="#/elsewhere/Prompt">support-answer</a></td>
              <td colspan="5" class="sub">no records carry this card_uid · Prompts emit no spans unless a Run scope names them</td>
            </tr>
            <tr>
              <td class="sub">no component</td>
              <td>12,480</td>
              <td>0.4%</td>
              <td>1.21 s</td>
              <td>—</td>
              <td>—</td>
            </tr>
          </tbody>
        </table></div>
      </div>
      <div class="panel">
        <div class="ph">
          <span class="h">Verification</span>
          <span style="display:flex;gap:14px">
            <span class="vs">pass rate · verification.results · last 6h</span>
            <a class="vs" href="#/query" style="color:var(--declare)">Open in Query ↗</a>
          </span>
        </div>
        <div class="scroll" role="region" aria-label="Verification" tabindex="0"><table>
          <tbody>
            <tr>
              <th>Verifier</th>
              <th>Bound on</th>
              <th>Runs on</th>
              <th>On failure</th>
              <th>Latest</th>
            </tr>
            <tr>
              <td><a href="#/elsewhere/Verifier">support-answer-quality</a></td>
              <td class="sub">Service</td>
              <td class="sub">when called</td>
              <td class="sub">Slack #support-alerts</td>
              <td><span class="bad">
                ✕ 74%</span></td>
            </tr>
            <tr>
              <td><a href="#/elsewhere/Unmocked">support-desk-latency</a></td>
              <td class="sub">Agent component</td>
              <td class="sub">when called</td>
              <td class="sub">—</td>
              <td><span class="ok">
                ✓ 99%</span></td>
            </tr>
            <tr>
              <td><a href="#/elsewhere/VerifyDrift">refund-policy-drift</a></td>
              <td class="sub">Data component</td>
              <td class="sub">schedule 0 2 * * *</td>
              <td class="sub">PagerDuty</td>
              <td><span class="ok">
                ✓ 0.06</span></td>
            </tr>
          </tbody>
        </table></div>
      </div>
      <div class="panel">
        <div class="ph">
          <span class="h">Change Requests</span>
          <span class="vs">open changes to this Service</span>
        </div>
        <div class="scroll" role="region" aria-label="Change Requests" tabindex="0"><table>
          <tbody>
            <tr>
              <th>Change Request</th>
              <th>Linked work</th>
              <th>Verification</th>
            </tr>
            <tr>
              <td><a href="#/elsewhere/ChangeDetail">CR-142 · Ground refund answers in the 14-day policy</a></td>
              <td class="sub">support-desk#418 · prompt-library#77</td>
              <td><span class="bad">
                ✕ 1 failing</span> <span class="wait">
                1 waiting</span></td>
            </tr>
            <tr>
              <td><a href="#/elsewhere/Changes">CR-139 · Add PII redaction step to gateway</a></td>
              <td class="sub">3 repos · 4 PRs</td>
              <td><span class="ok">
                ✓ verified</span></td>
            </tr>
          </tbody>
        </table></div>
      </div>
    </div>
    <aside style="flex: 1 1 320px; min-width: 0; max-width: 380px; display: flex; flex-direction: column; gap: 16px;">
      <div class="panel">
        <div class="ph">
          <span class="h">Deployment</span>
          <span class="vs">declared</span>
        </div>
        <div class="pb">
          <dl class="kv" style="margin:0">
            <dt>service_type</dt>
            <dd>agent</dd>
            <dt>entry_point</dt>
            <dd>POST /answer</dd>
            <dt>runtime</dt>
            <dd>python 3.12</dd>
            <dt>deployment</dt>
            <dd>support-desk-prod</dd>
            <dt>tables</dt>
            <dd>datasets.tickets</dd>
            <dt>credentials</dt>
            <dd>2 refs · env only</dd>
          </dl>
        </div>
      </div>
      <div class="panel">
        <div class="ph">
          <span class="h">Telemetry correlation</span>
          <span class="ok">
            ✓ receiving
          </span>
        </div>
        <div class="pb" style="display:flex;flex-direction:column;gap:10px">
          <span class="vs" style="line-height:1.5">Set once per deployment. Spans, logs, metrics and gateway calls then carry service_card_uid.</span>
          <pre class="code" style="font-size:11px;padding:8px 10px">OTEL_RESOURCE_ATTRIBUTES=
wyrd.service.card_uid=01a2f0b1…e4c09</pre>
          <span class="vs">or authenticate with a credential bound to this Service</span>
        </div>
      </div>
      <div class="panel">
        <div class="ph">
          <span class="h">Relationships</span>
          <span class="vs">server-derived</span>
        </div>
        <a href="#/elsewhere/Agent" style="display:flex;align-items:center;gap:10px;padding:8px 16px;border-bottom:1px solid var(--border-soft);font:12px var(--font-mono)">
          <span class="edge" style="width:96px">
            component
          </span>
          <span class="kind" style="font-size:10px;padding:1px 6px">
            Agent
          </span>
          <span style="color:var(--text);overflow:hidden;text-overflow:ellipsis;white-space:nowrap">support-desk-agent@5.0.0</span>
        </a>
        <a href="#/elsewhere/Prompt" style="display:flex;align-items:center;gap:10px;padding:8px 16px;border-bottom:1px solid var(--border-soft);font:12px var(--font-mono)">
          <span class="edge" style="width:96px">
            component
          </span>
          <span class="kind" style="font-size:10px;padding:1px 6px">
            Prompt
          </span>
          <span style="color:var(--text);overflow:hidden;text-overflow:ellipsis;white-space:nowrap">support-answer@7.0.0</span>
        </a>
        <a href="#/data" style="display:flex;align-items:center;gap:10px;padding:8px 16px;border-bottom:1px solid var(--border-soft);font:12px var(--font-mono)">
          <span class="edge" style="width:96px">
            component
          </span>
          <span class="kind" style="font-size:10px;padding:1px 6px">
            Data
          </span>
          <span style="color:var(--text);overflow:hidden;text-overflow:ellipsis;white-space:nowrap">refund-policy-corpus@3.0.0</span>
        </a>
        <a href="#/elsewhere/Verifier" style="display:flex;align-items:center;gap:10px;padding:8px 16px;border-bottom:1px solid var(--border-soft);font:12px var(--font-mono)">
          <span class="edge" style="width:96px">
            verified by
          </span>
          <span class="kind" style="font-size:10px;padding:1px 6px">
            Verifier
          </span>
          <span style="color:var(--text);overflow:hidden;text-overflow:ellipsis;white-space:nowrap">support-answer-quality</span>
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
            <dt>labels</dt>
            <dd>team:support</dd>
            <dt>content hash</dt>
            <dd>71c0e2…a8f1 ⧉</dd>
            <dt>updated</dt>
            <dd>today 08:12 UTC</dd>
          </dl>
        </div>
      </div>
    </aside>
  </div>

</div>

<style>
  /* Narrow widths: panel headings wrap instead of squeezing, and dense diagrams and tables scroll inside their panel. */
  .ph { flex-wrap: wrap; gap: 4px 12px; }
  .scroll { overflow-x: auto; }
  .scroll table { min-width: 600px; }
  /* The leaf column above holds the longest badges, so it keeps 220px; a badge row still wraps rather than bleed. */
  .node > span:first-child { flex-wrap: wrap; }
</style>
