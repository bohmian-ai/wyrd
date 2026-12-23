<!-- Ported from wyrd-ui-main-integration/references/canvas/Home.dc.html; colours and fonts are brand tokens. -->

<div style="background: var(--bg); color: var(--text); font-family: var(--font-sans);">
  
  <header style="display: flex; align-items: center; gap: 14px; padding: 10px 24px; border-bottom: 1px solid var(--border); background: var(--nav-surface);">
    <span class="mono" style="font-size: 12px; color: var(--muted); ">Home</span>
    <span style="margin-left: auto; display: flex; gap: 8px; align-items: center;"></span>
  </header>
  
  <section style="padding: 22px 24px; display: flex; flex-wrap: wrap; align-items: center; gap: 16px; border-bottom: 1px solid var(--border);">
    <div style="flex: 1 1 280px; min-width: 0;">
      <h1 style="margin: 0; font-size: 28px; font-weight: 600;">Good evening, alice</h1>
      <p style="margin: 4px 0 0; color: var(--muted); font-size: 14px;">ui-live · 12 Services · <span style="color:var(--danger)">4 need attention</span> · last checked 12s ago</p>
    </div>
    <a class="btn primary" href="#/elsewhere/Unmocked">
      + New Change Request
    </a>
  </section>
  
  <div class="cols">
    <div style="display: flex; flex-direction: column; gap: 20px; min-width: 0;">
      <div class="panel" style="border-top: 2px solid var(--danger);">
        <div class="ph">
          <span class="h">Requires your action · 3</span>
          <span style="display:flex;gap:14px">
            <span class="vs">failed verdicts · verification.results · by owner_card_uid</span>
            <a class="vs" href="#/query" style="color:var(--declare)">Open in Query ↗</a>
          </span>
        </div>
        <a href="#/elsewhere/Unmocked" style="display:grid;grid-template-columns:24px minmax(0,1fr) auto;gap:10px;align-items:center;padding:11px 16px;border-bottom:1px solid var(--border-soft);color:var(--text)">
          <span style="color:var(--danger);font-size:15px">●</span>
          <span><span style="font-size:14px">sim-failing-3 · answer verification failing</span><br><span class="vs">sim-failing-3-answer · grounded failed in 100 of 100 results</span></span>
          <span class="vs">4m</span>
        </a>
        <a href="#/elsewhere/Unmocked" style="display:grid;grid-template-columns:24px minmax(0,1fr) auto;gap:10px;align-items:center;padding:11px 16px;border-bottom:1px solid var(--border-soft);color:var(--text)">
          <span style="color:var(--danger);font-size:15px">●</span>
          <span><span style="font-size:14px">sim-drifting-4 · drift over threshold</span><br><span class="vs">sim-drifting-4-drift · features_stable: PSI 0.31 > 0.20 on prediction</span></span>
          <span class="vs">12m</span>
        </a>
        <a href="#/elsewhere/Unmocked" style="display:grid;grid-template-columns:24px minmax(0,1fr) auto;gap:10px;align-items:center;padding:11px 16px;border-bottom:1px solid var(--border-soft);color:var(--text)">
          <span style="color:var(--danger);font-size:15px">●</span>
          <span><span style="font-size:14px">sim-slow-6 · real-time verification failing</span><br><span class="vs">sim-slow-6-latency · latency_ms &lt; 500 failed in 62 of 100 results</span></span>
          <span class="vs">1m</span>
        </a>
      </div>
      <div class="panel">
        <div class="ph">
          <span class="h">Services</span>
          <span style="display:flex;gap:14px">
            <span class="vs">root spans by service_card_uid · last 6h</span>
            <a class="vs" href="#/query" style="color:var(--declare)">Open in Query ↗</a>
            <a class="vs" href="#/elsewhere/Unmocked" style="color:var(--declare)">All 12 ↗</a>
          </span>
        </div>
        <!-- svelte-ignore a11y_no_noninteractive_tabindex: a scrollable table region must take focus so keyboard users can scroll it -->
        <div class="scroll" role="region" aria-label="Services" tabindex="0"><table>
          <tbody>
            <tr>
              <th>Service</th>
              <th>Requests · 6h</th>
              <th>Errors</th>
              <th>p95</th>
              <th>Verification</th>
            </tr>
            <tr>
              <td><a href="#/service">sim-failing-3</a></td>
              <td style="width:130px">
                <svg width="100%" height="20" viewBox="0 0 120 20" preserveAspectRatio="none" aria-hidden="true">
                  <path d="M0.0 12.5 L5.2 5.0 L10.4 14.0 L15.7 9.5 L20.9 6.5 L26.1 15.5 L31.3 17.0 L36.5 6.5 L41.7 11.0 L47.0 5.0 L52.2 12.5 L57.4 12.5 L62.6 6.5 L67.8 5.0 L73.0 5.0 L78.3 6.5 L83.5 8.0 L88.7 14.0 L93.9 12.5 L99.1 14.0 L104.3 5.0 L109.6 8.0 L114.8 17.0 L120.0 15.5" fill="none" stroke="var(--series-3)" stroke-width="1.5" vector-effect="non-scaling-stroke"></path>
                </svg>
              </td>
              <td style="color:var(--muted)">0.0%</td>
              <td style="color:var(--text)">231 ms</td>
              <td><span class="bad">
                ✕ 0% passed</span></td>
            </tr>
            <tr>
              <td><a href="#/service">sim-drifting-4</a></td>
              <td style="width:130px">
                <svg width="100%" height="20" viewBox="0 0 120 20" preserveAspectRatio="none" aria-hidden="true">
                  <path d="M0.0 14.0 L5.2 17.0 L10.4 11.0 L15.7 17.0 L20.9 11.0 L26.1 6.5 L31.3 8.0 L36.5 8.0 L41.7 8.0 L47.0 6.5 L52.2 14.0 L57.4 9.5 L62.6 15.5 L67.8 17.0 L73.0 14.0 L78.3 6.5 L83.5 12.5 L88.7 11.0 L93.9 8.0 L99.1 11.0 L104.3 8.0 L109.6 5.0 L114.8 8.0 L120.0 9.5" fill="none" stroke="var(--series-3)" stroke-width="1.5" vector-effect="non-scaling-stroke"></path>
                </svg>
              </td>
              <td style="color:var(--muted)">0.0%</td>
              <td style="color:var(--text)">244 ms</td>
              <td><span class="bad">
                ✕ drift 0.31 > 0.20</span></td>
            </tr>
            <tr>
              <td><a href="#/service">sim-flaky-2</a></td>
              <td style="width:130px">
                <svg width="100%" height="20" viewBox="0 0 120 20" preserveAspectRatio="none" aria-hidden="true">
                  <path d="M0.0 5.0 L5.2 8.0 L10.4 12.5 L15.7 9.5 L20.9 17.0 L26.1 11.0 L31.3 14.0 L36.5 9.5 L41.7 5.0 L47.0 15.5 L52.2 12.5 L57.4 11.0 L62.6 11.0 L67.8 15.5 L73.0 15.5 L78.3 6.5 L83.5 6.5 L88.7 15.5 L93.9 9.5 L99.1 15.5 L104.3 8.0 L109.6 14.0 L114.8 17.0 L120.0 11.0" fill="none" stroke="var(--series-3)" stroke-width="1.5" vector-effect="non-scaling-stroke"></path>
                </svg>
              </td>
              <td style="color:var(--danger)">10.0%</td>
              <td style="color:var(--text)">288 ms</td>
              <td><span class="neutral">
                no bindings</span></td>
            </tr>
            <tr>
              <td><a href="#/service">sim-slow-6</a></td>
              <td style="width:130px">
                <svg width="100%" height="20" viewBox="0 0 120 20" preserveAspectRatio="none" aria-hidden="true">
                  <path d="M0.0 8.0 L5.2 8.0 L10.4 15.5 L15.7 17.0 L20.9 17.0 L26.1 8.0 L31.3 9.5 L36.5 5.0 L41.7 11.0 L47.0 5.0 L52.2 12.5 L57.4 17.0 L62.6 11.0 L67.8 17.0 L73.0 15.5 L78.3 15.5 L83.5 5.0 L88.7 17.0 L93.9 12.5 L99.1 8.0 L104.3 11.0 L109.6 11.0 L114.8 14.0 L120.0 17.0" fill="none" stroke="var(--series-3)" stroke-width="1.5" vector-effect="non-scaling-stroke"></path>
                </svg>
              </td>
              <td style="color:var(--muted)">0.0%</td>
              <td style="color:var(--observe)">1690 ms</td>
              <td><span class="bad">
                ✕ latency verify 38%</span></td>
            </tr>
            <tr>
              <td><a href="#/service">sim-flaky-7</a></td>
              <td style="width:130px">
                <svg width="100%" height="20" viewBox="0 0 120 20" preserveAspectRatio="none" aria-hidden="true">
                  <path d="M0.0 9.5 L5.2 9.5 L10.4 9.5 L15.7 14.0 L20.9 8.0 L26.1 8.0 L31.3 6.5 L36.5 5.0 L41.7 8.0 L47.0 5.0 L52.2 15.5 L57.4 5.0 L62.6 11.0 L67.8 8.0 L73.0 12.5 L78.3 11.0 L83.5 8.0 L88.7 11.0 L93.9 5.0 L99.1 11.0 L104.3 5.0 L109.6 9.5 L114.8 17.0 L120.0 8.0" fill="none" stroke="var(--series-3)" stroke-width="1.5" vector-effect="non-scaling-stroke"></path>
                </svg>
              </td>
              <td style="color:var(--danger)">9.0%</td>
              <td style="color:var(--text)">271 ms</td>
              <td><span class="ok">
                ✓ 97% passed</span></td>
            </tr>
            <tr>
              <td><a href="#/service">sim-slow-1</a></td>
              <td style="width:130px">
                <svg width="100%" height="20" viewBox="0 0 120 20" preserveAspectRatio="none" aria-hidden="true">
                  <path d="M0.0 8.4 L5.2 17.0 L10.4 6.7 L15.7 13.6 L20.9 17.0 L26.1 8.4 L31.3 5.0 L36.5 8.4 L41.7 8.4 L47.0 10.1 L52.2 5.0 L57.4 17.0 L62.6 17.0 L67.8 17.0 L73.0 8.4 L78.3 10.1 L83.5 5.0 L88.7 10.1 L93.9 8.4 L99.1 13.6 L104.3 8.4 L109.6 13.6 L114.8 8.4 L120.0 8.4" fill="none" stroke="var(--series-3)" stroke-width="1.5" vector-effect="non-scaling-stroke"></path>
                </svg>
              </td>
              <td style="color:var(--muted)">0.0%</td>
              <td style="color:var(--observe)">1290 ms</td>
              <td><span class="bad">
                ✕ latency verify 41%</span></td>
            </tr>
            <tr>
              <td><a href="#/service">sim-healthy-0</a></td>
              <td style="width:130px">
                <svg width="100%" height="20" viewBox="0 0 120 20" preserveAspectRatio="none" aria-hidden="true">
                  <path d="M0.0 11.0 L5.2 11.0 L10.4 8.0 L15.7 15.5 L20.9 17.0 L26.1 14.0 L31.3 11.0 L36.5 5.0 L41.7 12.5 L47.0 11.0 L52.2 12.5 L57.4 9.5 L62.6 14.0 L67.8 8.0 L73.0 15.5 L78.3 15.5 L83.5 9.5 L88.7 9.5 L93.9 12.5 L99.1 6.5 L104.3 14.0 L109.6 15.5 L114.8 9.5 L120.0 12.5" fill="none" stroke="var(--series-3)" stroke-width="1.5" vector-effect="non-scaling-stroke"></path>
                </svg>
              </td>
              <td style="color:var(--muted)">0.0%</td>
              <td style="color:var(--text)">247 ms</td>
              <td><span class="ok">
                ✓ verified</span></td>
            </tr>
            <tr>
              <td><a href="#/service">sim-healthy-5</a></td>
              <td colspan="3" class="sub">no records carry its service_card_uid · set wyrd.service.card_uid on the deployment</td>
              <td><span class="ok">
                ✓ verified</span></td>
            </tr>
          </tbody>
        </table></div>
      </div>
    </div>
    <aside style="display: flex; flex-direction: column; gap: 16px; min-width: 0;">
      <div class="panel">
        <div class="ph">
          <span class="h">Observe · last 1h</span>
          <span class="vs">traces.spans · all Services</span>
        </div>
        
        <div class="pb" style="display:flex;flex-direction:column;gap:10px">
          <div style="display:flex;gap:18px">
            <div>
              <div class="vv">32.4</div>
              <div class="vs">spans / min</div>
            </div>
            <div>
              <div class="vv" style="color:var(--danger)">3.1%</div>
              <div class="vs">error rate</div>
            </div>
            <div>
              <div class="vv">1.69s</div>
              <div class="vs">p95</div>
            </div>
          </div>
          <div aria-hidden="true" style="display:flex;align-items:flex-end;gap:2px;height:40px">
            <span style="flex:1;height:23px;background:var(--series-3)"></span>
            <span style="flex:1;height:33px;background:var(--series-3)"></span>
            <span style="flex:1;height:27px;background:var(--series-3)"></span>
            <span style="flex:1;height:28px;background:var(--series-3)"></span>
            <span style="flex:1;height:23px;background:var(--series-3)"></span>
            <span style="flex:1;height:35px;background:var(--series-3)"></span>
            <span style="flex:1;height:38px;background:var(--danger)"></span>
            <span style="flex:1;height:37px;background:var(--series-3)"></span>
            <span style="flex:1;height:33px;background:var(--series-3)"></span>
            <span style="flex:1;height:37px;background:var(--series-3)"></span>
            <span style="flex:1;height:28px;background:var(--series-3)"></span>
            <span style="flex:1;height:23px;background:var(--series-3)"></span>
            <span style="flex:1;height:35px;background:var(--series-3)"></span>
            <span style="flex:1;height:40px;background:var(--series-3)"></span>
            <span style="flex:1;height:37px;background:var(--series-3)"></span>
            <span style="flex:1;height:30px;background:var(--series-3)"></span>
            <span style="flex:1;height:37px;background:var(--series-3)"></span>
            <span style="flex:1;height:32px;background:var(--danger)"></span>
            <span style="flex:1;height:28px;background:var(--series-3)"></span>
            <span style="flex:1;height:25px;background:var(--series-3)"></span>
            <span style="flex:1;height:38px;background:var(--series-3)"></span>
            <span style="flex:1;height:30px;background:var(--series-3)"></span>
            <span style="flex:1;height:25px;background:var(--series-3)"></span>
            <span style="flex:1;height:28px;background:var(--series-3)"></span>
            <span style="flex:1;height:23px;background:var(--series-3)"></span>
            <span style="flex:1;height:23px;background:var(--danger)"></span>
            <span style="flex:1;height:37px;background:var(--series-3)"></span>
            <span style="flex:1;height:28px;background:var(--series-3)"></span>
            <span style="flex:1;height:33px;background:var(--series-3)"></span>
            <span style="flex:1;height:38px;background:var(--series-3)"></span>
            <span style="flex:1;height:23px;background:var(--series-3)"></span>
            <span style="flex:1;height:23px;background:var(--series-3)"></span>
            <span style="flex:1;height:35px;background:var(--series-3)"></span>
            <span style="flex:1;height:25px;background:var(--danger)"></span>
            <span style="flex:1;height:27px;background:var(--series-3)"></span>
            <span style="flex:1;height:37px;background:var(--series-3)"></span>
            <span style="flex:1;height:30px;background:var(--series-3)"></span>
            <span style="flex:1;height:28px;background:var(--series-3)"></span>
            <span style="flex:1;height:40px;background:var(--series-3)"></span>
            <span style="flex:1;height:23px;background:var(--series-3)"></span>
          </div>
          <a class="mono" href="#/elsewhere/Main" style="font-size:12px">Open Traces →</a>
        </div>
      </div>
      <div class="panel">
        <div class="ph">
          <span class="h">Cards · 96 registered</span>
          <a class="vs" href="#/elsewhere/Unmocked" style="color:var(--declare)">Open Cards ↗</a>
        </div>
        
        <div class="pb">
          <div style="display:flex;height:8px;gap:2px;margin-bottom:12px">
            <span style="flex:36;background:var(--declare)"></span>
            <span style="flex:12;background:var(--observe)"></span>
            <span style="flex:12;background:var(--series-3)"></span>
            <span style="flex:12;background:var(--series-4)"></span>
            <span style="flex:12;background:var(--series-5)"></span>
            <span style="flex:12;background:var(--selected-border)"></span>
          </div>
          <a href="#/elsewhere/Unmocked" style="display:flex;justify-content:space-between;font:12px var(--font-mono);color:var(--text);padding:3px 0">
            <span><span style="display:inline-block;width:8px;height:8px;background:var(--declare);margin-right:8px"></span>Verifier</span>
            <span style="color:var(--muted)">36</span>
          </a>
          <a href="#/elsewhere/Unmocked" style="display:flex;justify-content:space-between;font:12px var(--font-mono);color:var(--text);padding:3px 0">
            <span><span style="display:inline-block;width:8px;height:8px;background:var(--observe);margin-right:8px"></span>Service</span>
            <span style="color:var(--muted)">12</span>
          </a>
          <a href="#/elsewhere/Unmocked" style="display:flex;justify-content:space-between;font:12px var(--font-mono);color:var(--text);padding:3px 0">
            <span><span style="display:inline-block;width:8px;height:8px;background:var(--series-3);margin-right:8px"></span>Agent</span>
            <span style="color:var(--muted)">12</span>
          </a>
          <a href="#/elsewhere/Unmocked" style="display:flex;justify-content:space-between;font:12px var(--font-mono);color:var(--text);padding:3px 0">
            <span><span style="display:inline-block;width:8px;height:8px;background:var(--series-4);margin-right:8px"></span>Prompt</span>
            <span style="color:var(--muted)">12</span>
          </a>
          <a href="#/elsewhere/Unmocked" style="display:flex;justify-content:space-between;font:12px var(--font-mono);color:var(--text);padding:3px 0">
            <span><span style="display:inline-block;width:8px;height:8px;background:var(--series-5);margin-right:8px"></span>Model</span>
            <span style="color:var(--muted)">12</span>
          </a>
          <a href="#/elsewhere/Unmocked" style="display:flex;justify-content:space-between;font:12px var(--font-mono);color:var(--text);padding:3px 0">
            <span><span style="display:inline-block;width:8px;height:8px;background:var(--selected-border);margin-right:8px"></span>Data</span>
            <span style="color:var(--muted)">12</span>
          </a>
        </div>
      </div>
      <div class="panel">
        <div class="ph">
          <span class="h">Recently registered</span>
        </div>
        
        <div class="pb mono" style="font-size:12px;display:flex;flex-direction:column;gap:8px">
          <a href="#/model">sim-slow-6-model <span style="color:var(--muted)">· Model · 2h</span></a>
          <a href="#/elsewhere/Prompt">sim-healthy-5-prompt <span style="color:var(--muted)">· Prompt · 2h</span></a>
          <a href="#/elsewhere/Agent">sim-healthy-5-agent <span style="color:var(--muted)">· Agent · 2h</span></a>
        </div>
      </div>
    </aside>
  </div>

</div>

<style>
  .cols { display: grid; grid-template-columns: minmax(0, 1fr) 360px; gap: 20px; padding: 20px 24px 32px; }
  /* Panel headings wrap instead of squeezing; the Services table scrolls inside its panel. */
  .ph { flex-wrap: wrap; row-gap: 4px; }
  .scroll { overflow-x: auto; }
  .scroll table { min-width: 560px; }
  /* Below the shell's own breakpoint the summaries stack under the action work instead of crushing it. */
  @media (max-width: 900px) {
    .cols { grid-template-columns: minmax(0, 1fr); padding: 16px 16px 24px; }
  }
</style>
