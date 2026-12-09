import type { CSSProperties } from 'react';
import { useBeatLoop } from '@/lib/beat-loop';
import './WorkflowStrip.css';

// The landing page's workflow strip: four things people build on the one
// verification engine, driven by one shared loop so they move together.
// Grey dashed frames are the application's steps and turn solid when they
// run; amber is agent work, lime recorded evidence, periwinkle the Verifier.
const BEATS = [280, 280, 280, 280, 280, 280, 1900] as const;

/** A pulse's endpoints, read by the `ws-move` keyframes. */
const travel = (x0: number, y0: number, x1: number, y1: number): CSSProperties =>
  ({ '--x0': `${x0}px`, '--y0': `${y0}px`, '--x1': `${x1}px`, '--y1': `${y1}px` }) as CSSProperties;

/** A pulse that turns one corner at (xm, ym), read by the `ws-move-via` keyframes. */
const via = (x0: number, y0: number, xm: number, ym: number, x1: number, y1: number): CSSProperties =>
  ({ ...travel(x0, y0, x1, y1), '--xm': `${xm}px`, '--ym': `${ym}px` }) as CSSProperties;

export function WorkflowStrip() {
  const loop = useBeatLoop(BEATS);
  // Attributes of a beat element: `classes`, plus `on` during the beats in `spec`.
  const b = (classes: string, spec: string) => ({
    'data-b': '',
    className: [classes, loop.at(spec) && 'on'].filter(Boolean).join(' ') || undefined
  });

  return (
    <>
      <div className={loop.running ? 'panels' : 'panels halt'} ref={loop.ref}>
        <article className="panel">
          <h3>Real-time verification</h3>
          <p>Your API asks, Wyrd answers, your code decides.</p>
          <svg viewBox="0 0 270 196" role="img" aria-label="A request reaches your API. Your API calls the Wyrd Verifier and gets a passed verdict back, then your API releases the response.">
            <path className="edge" d="M77 39 H97 M173 39 H193" />
            <path className="edge w" d="M135 54 V112" />

            <rect className="frame" x="1" y="24" width="76" height="30" rx="2" />
            <rect {...b('hot', '0-6')} x="1" y="24" width="76" height="30" rx="2" />
            <text className="t mid" x="39" y="43">Request</text>

            <rect className="frame" x="97" y="24" width="76" height="30" rx="2" />
            <rect {...b('hot', '0-6')} x="97" y="24" width="76" height="30" rx="2" />
            <text className="t mid" x="135" y="43">Your API</text>

            <rect className="frame" x="193" y="24" width="76" height="30" rx="2" />
            <rect {...b('hot ok', '4-6')} x="193" y="24" width="76" height="30" rx="2" />
            <text className="t mid" x="231" y="43">Release</text>

            <text {...b('m out', '3-6')} x="143" y="88">✓ passed</text>

            <rect className="frame wyrd" x="45" y="112" width="180" height="52" rx="2" />
            <text className="t mid" x="135" y="133">Wyrd · Verifier</text>
            <rect {...b('fill', '1-6')} x="75" y="143" width="120" height="7" rx="2" style={{ transitionDuration: '.5s,.05s' }} />
            <rect className="slot" x="75" y="143" width="120" height="7" rx="2" />
            <text {...b('mark', '3-6')} x="201" y="151">✓</text>

            <circle {...b('dot', '0')} r="3" style={travel(77, 39, 97, 39)} />
            <circle {...b('dot w', '1')} r="3" style={travel(135, 54, 135, 112)} />
            <circle {...b('dot ok', '3')} r="3" style={travel(135, 112, 135, 54)} />
            <circle {...b('dot ok', '4')} r="3" style={travel(173, 39, 193, 39)} />
          </svg>
        </article>
        <article className="panel">
          <h3>Agent evaluation</h3>
          <p>Your agent runs its steps. A Verifier judges the recorded run.</p>
          <svg viewBox="0 0 270 196" role="img" aria-label="Your agent runs three steps in order: plan, retrieve, compose. Each step is added to a run record. The record is submitted to a Verifier, which judges each of the three steps and returns a passed verdict.">
            <text className="m" x="1" y="12">YOUR AGENT</text>
            <path className="edge a" d="M77 37 H97 M173 37 H193" />
            <path className="tap" d="M39 52 V96 M135 52 V96 M231 52 V96" />
            <path className="edge e" d="M91 122 V150" />
            <path className="edge w" d="M181 170 H199" />

            <rect className="frame" x="1" y="22" width="76" height="30" rx="2" />
            <rect {...b('hot a', '0-6')} x="1" y="22" width="76" height="30" rx="2" />
            <text className="t mid" x="39" y="41">Plan</text>

            <rect className="frame" x="97" y="22" width="76" height="30" rx="2" />
            <rect {...b('hot a', '1-6')} x="97" y="22" width="76" height="30" rx="2" />
            <text className="t mid" x="135" y="41">Retrieve</text>

            <rect className="frame" x="193" y="22" width="76" height="30" rx="2" />
            <rect {...b('hot a', '2-6')} x="193" y="22" width="76" height="30" rx="2" />
            <text className="t mid" x="231" y="41">Compose</text>

            <rect className="frame bif" x="1" y="96" width="268" height="26" rx="2" />
            <text className="t" x="12" y="113">Run record</text>
            <rect {...b('pip', '1-6')} x="196" y="105" width="8" height="8" />
            <rect {...b('pip', '2-6')} x="212" y="105" width="8" height="8" />
            <rect {...b('pip', '3-6')} x="228" y="105" width="8" height="8" />
            <path className="slot" d="M196 105 h8 v8 h-8 z M212 105 h8 v8 h-8 z M228 105 h8 v8 h-8 z" />
            <text className="m" x="99" y="140">submit · queued</text>

            <rect className="frame wyrd" x="1" y="150" width="180" height="40" rx="2" />
            <text className="t" x="13" y="174">Verifier</text>
            <text {...b('mark', '4-6')} x="118" y="174">✓</text>
            <text {...b('mark', '5-6')} x="138" y="174">✓</text>
            <text {...b('mark', '5-6')} x="158" y="174" style={{ transitionDelay: '.12s' }}>✓</text>

            <rect className="frame" x="199" y="155" width="70" height="30" rx="2" />
            <rect {...b('hot ok', '6')} x="199" y="155" width="70" height="30" rx="2" />
            <text className="t mid" x="228" y="174">Verdict</text>
            <text {...b('mark', '6')} x="253" y="174">✓</text>

            <circle {...b('dot a', '1')} r="3" style={travel(77, 37, 97, 37)} />
            <circle {...b('dot a', '2')} r="3" style={travel(173, 37, 193, 37)} />
            <circle {...b('dot ev', '1')} r="2.5" style={travel(39, 52, 39, 96)} />
            <circle {...b('dot ev', '2')} r="2.5" style={travel(135, 52, 135, 96)} />
            <circle {...b('dot ev', '3')} r="2.5" style={travel(231, 52, 231, 96)} />
            <circle {...b('dot ev', '4')} r="3.5" style={travel(91, 122, 91, 150)} />
            <circle {...b('dot ok', '5')} r="3" style={travel(181, 170, 199, 170)} />
          </svg>
        </article>
        <article className="panel">
          <h3>Code review</h3>
          <p>Fan a change out to agent reviewers, then verify the combined result.</p>
          <svg viewBox="0 0 270 196" role="img" aria-label="A change fans out to three agent reviewers working in parallel: correctness, security, and tests. Their three results arrive at different times and fan in to one Verifier, which returns a combined passed verdict.">
            <path className="edge a" d="M31 83 V33 H92 M61 98 H92 M31 113 V163 H92" />
            <path className="edge w" d="M178 33 H238 V60 M178 98 H206 M178 163 H238 V136" />

            <rect className="frame" x="1" y="83" width="60" height="30" rx="2" />
            <rect {...b('hot', '0-6')} x="1" y="83" width="60" height="30" rx="2" />
            <text className="t mid" x="31" y="102">Change</text>

            <rect className="frame" x="92" y="18" width="86" height="30" rx="2" />
            <rect {...b('hot a', '1-6')} x="92" y="18" width="86" height="30" rx="2" />
            <rect {...b('fill a', '1-6')} x="93" y="44" width="84" height="3" style={{ transitionDuration: '.3s,.05s' }} />
            <text className="t mid" x="135" y="37">Correctness</text>

            <rect className="frame" x="92" y="83" width="86" height="30" rx="2" />
            <rect {...b('hot a', '1-6')} x="92" y="83" width="86" height="30" rx="2" />
            <rect {...b('fill a', '1-6')} x="93" y="109" width="84" height="3" style={{ transitionDuration: '.8s,.05s' }} />
            <text className="t mid" x="135" y="102">Security</text>

            <rect className="frame" x="92" y="148" width="86" height="30" rx="2" />
            <rect {...b('hot a', '1-6')} x="92" y="148" width="86" height="30" rx="2" />
            <rect {...b('fill a', '1-6')} x="93" y="174" width="84" height="3" style={{ transitionDuration: '.55s,.05s' }} />
            <text className="t mid" x="135" y="167">Tests</text>

            <rect className="frame wyrd" x="206" y="60" width="63" height="76" rx="2" />
            <text className="t mid" x="237.5" y="82">Verifier</text>
            <rect {...b('pip ok', '2-6')} x="216" y="92" width="8" height="8" />
            <rect {...b('pip ok', '4-6')} x="233" y="92" width="8" height="8" />
            <rect {...b('pip ok', '3-6')} x="250" y="92" width="8" height="8" />
            <path className="slot" d="M216 92 h8 v8 h-8 z M233 92 h8 v8 h-8 z M250 92 h8 v8 h-8 z" />
            <text {...b('m out mid', '5-6')} x="237.5" y="124">✓ passed</text>

            <circle {...b('dot a via', '0')} r="3" style={via(31, 83, 31, 33, 92, 33)} />
            <circle {...b('dot a', '0')} r="3" style={travel(61, 98, 92, 98)} />
            <circle {...b('dot a via', '0')} r="3" style={via(31, 113, 31, 163, 92, 163)} />
            <circle {...b('dot ok via', '2')} r="3" style={via(178, 33, 238, 33, 238, 60)} />
            <circle {...b('dot ok via', '3')} r="3" style={via(178, 163, 238, 163, 238, 136)} />
            <circle {...b('dot ok', '4')} r="3" style={travel(178, 98, 206, 98)} />
          </svg>
        </article>
        <article className="panel">
          <h3>Session evaluation</h3>
          <p>Turns and events accumulate. Once the session goes quiet, a Verifier judges it whole.</p>
          <svg viewBox="0 0 270 196" role="img" aria-label="Four session events arrive one after another and stack up as session evidence: a user turn, a tool call, an agent turn, and another user turn. When the session goes quiet it is marked ready, the whole group flows through one Verifier, and the Verifier returns a session verdict of passed.">
            <path className="edge e" d="M129 83 H160" />
            <path className="edge w" d="M214 111 V138" />

            <rect className="frame bif" x="1" y="8" width="128" height="150" rx="2" />
            <text className="t" x="12" y="27">Session</text>
            <path className="rule e" d="M1 34 H129" />
            <path className="slot" d="M11 42 h108 v18 h-108 z M11 64 h108 v18 h-108 z M11 86 h108 v18 h-108 z M11 108 h108 v18 h-108 z" />
            <g {...b('', '0-6')}><circle className="pip" cx="20" cy="51" r="3" /><text className="m out" x="30" y="55">user turn</text></g>
            <g {...b('', '1-6')}><circle className="pip" cx="20" cy="73" r="3" /><text className="m out" x="30" y="77">tool call</text></g>
            <g {...b('', '2-6')}><circle className="pip" cx="20" cy="95" r="3" /><text className="m out" x="30" y="99">agent turn</text></g>
            <g {...b('', '3-6')}><circle className="pip" cx="20" cy="117" r="3" /><text className="m out" x="30" y="121">user turn</text></g>
            <text {...b('m e', '4-6')} x="12" y="147">quiet · ready</text>

            <rect className="frame wyrd" x="160" y="55" width="109" height="56" rx="2" />
            <text className="t mid" x="214.5" y="78">Verifier</text>
            <rect {...b('fill', '5-6')} x="180" y="90" width="70" height="7" rx="2" style={{ transitionDuration: '.25s,.05s' }} />
            <rect className="slot" x="180" y="90" width="70" height="7" rx="2" />

            <rect className="frame" x="160" y="138" width="109" height="30" rx="2" />
            <rect {...b('hot ok', '6')} x="160" y="138" width="109" height="30" rx="2" />
            <text className="t mid" x="208" y="157">Verdict</text>
            <text {...b('mark', '6')} x="240" y="157">✓</text>

            <circle {...b('dot ev', '0')} r="2.5" style={travel(20, 34, 20, 51)} />
            <circle {...b('dot ev', '1')} r="2.5" style={travel(20, 34, 20, 73)} />
            <circle {...b('dot ev', '2')} r="2.5" style={travel(20, 34, 20, 95)} />
            <circle {...b('dot ev', '3')} r="2.5" style={travel(20, 34, 20, 117)} />
            <circle {...b('dot ev', '4')} r="4.5" style={travel(129, 83, 160, 83)} />
            <circle {...b('dot ok', '5')} r="3" style={travel(214, 111, 214, 138)} />
          </svg>
        </article>
      </div>
      <div className="controls">
        <span>Illustrative animation</span>
        <button type="button" onClick={loop.toggle}>{loop.playing ? 'Pause' : 'Play'}</button>
      </div>
    </>
  );
}
