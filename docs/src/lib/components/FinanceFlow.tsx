import { Fragment, useState, type CSSProperties } from 'react';
import { useBeatLoop } from '@/lib/beat-loop';
import './FinanceFlow.css';

// The landing page's finance figure: the reader's own API calls Wyrd once,
// three requirements settle, the verdict returns, and only then does the
// API release or hold the report. Only the Agent's model call goes through
// the Gateway, and capture to Bifrost starts after the API has continued.
// `code` is the finance API excerpt from examples/finance-release/api.py as
// Shiki tokens, one array per line. `failing` draws the policy violation,
// where the API holds the report.
export type Token = { content: string; color: string };

const BEATS = [250, 200, 250, 200, 1800] as const;

// Requirement rows inside the verification frame: name, check kind, baseline.
const ROWS = [
  { name: 'Recipient authorized', kind: 'ASSERT', y: 48 },
  { name: 'Sharing policy · PDF', kind: 'AGENT', y: 84 },
  { name: 'Destination private', kind: 'ASSERT', y: 120 }
];

const CAPTURES: [number, number][] = [[40, 0.35], [40, 0.8], [740, 0.5], [740, 0.95]];

/** Space-joined class list of the truthy entries. */
const cx = (...names: (string | false)[]): string => names.filter(Boolean).join(' ');

/** A pulse's endpoints, read by the `fig-move` keyframes. */
const travel = (x0: number, y0: number, x1: number, y1: number, delay?: number): CSSProperties =>
  ({
    '--x0': `${x0}px`,
    '--y0': `${y0}px`,
    '--x1': `${x1}px`,
    '--y1': `${y1}px`,
    ...(delay === undefined ? {} : { '--delay': `${delay}s` })
  }) as CSSProperties;

const DESC_LEAD =
  'The code panel, labelled Your Finance API, is a Python excerpt of your own service. It imports WyrdState from wyrd, ' +
  "declares the finance-release Service's state as a dependency, and defines a send_report handler under the route decorator " +
  'api.post for /reports/send. Inside a state.run block the handler makes one synchronous call into Wyrd, ' +
  'run.observe.verify, then releases the report if the verdict passed and holds it for review otherwise. During that ' +
  "call, Wyrd's real-time verification judges three requirements: an assertion that the recipient is authorized, an " +
  'Agent judgment of the sharing policy using the policy PDF, and an assertion that the destination is private.';
const DESC_TAIL =
  'Only the Agent check connects to the Gateway: its model call goes out through the Gateway and returns; the assertions ' +
  'do not use it. After the handler has continued, records, traces and application data supplied for capture, including ' +
  "the verification results, flow asynchronously to Bifrost. The handler's response does not wait for that capture.";

export function FinanceFlow({ code, failing = false }: { code: Token[][]; failing?: boolean }) {
  const loop = useBeatLoop(BEATS);
  const at = loop.at;
  // The reader can switch cases; the prop sets the first one.
  const [pass, setPass] = useState(!failing);

  const pick = (next: boolean) => {
    setPass(next);
    loop.replay();
  };

  return (
    <figure className={cx('fig', !loop.running && 'halt')} ref={loop.ref}>
      <p className="sr" id="flow-desc">
        {`${DESC_LEAD} ${
          pass
            ? 'All three pass, the verdict returns to the handler, and the handler releases the report.'
            : 'The sharing policy check fails while both assertions pass, the verdict returns to the handler, and the handler holds the report.'
        } ${DESC_TAIL}`}
      </p>

      <p className="hint" id="flow-hint">Scroll sideways to see the whole diagram.</p>
      <div className="scroll" role="group" aria-label="Diagram" aria-describedby="flow-hint">
        <svg viewBox="0 0 960 256" role="img" aria-label="Your finance API calls Wyrd to verify a report before releasing it" aria-describedby="flow-desc">
          <g transform="translate(0 14)">
            <rect className="frame" x="10" y="4" width="440" height="166" rx="2" />
            <text className="cap mid" x="230" y="19">YOUR FINANCE API</text>
            <path className="rule" d="M10 26 H450 M36 32 V164" />
            <rect className="stripe" x="37" y="118" width="2" height="11" />
            <rect className={cx('band', at('0-3') && 'on')} x="37" y="118" width="412" height="11" />
            <rect className={cx('band', at('4') && pass && 'on')} x="37" y="140" width="412" height="11" />
            <rect className={cx('band', at('4') && !pass && 'on')} x="37" y="151" width="412" height="11" />
            <g className="ln">
              {code.map((_, i) => (
                <text key={i} x="30" y={38 + 11 * i}>{i + 1}</text>
              ))}
            </g>
            <g className="code src">
              {code.map((line, i) => (
                <text key={i} x="44" y={38 + 11 * i}>
                  {line.map((token, j) => (
                    <tspan key={j} style={{ fill: token.color }}>{token.content}</tspan>
                  ))}
                </text>
              ))}
            </g>
            <rect className={cx('fill call', at('0-4') && 'on')} x="406" y="120" width="26" height="6" rx="2" />
            <rect className="slot" x="406" y="120" width="26" height="6" rx="2" />
            <text className={cx('mark', at('4') && 'on')} x="438" y="126">{pass ? '✓' : '✕'}</text>
            {pass ? (
              <text className={cx('mark out end', at('4') && 'on')} x="444" y="148">→ Release</text>
            ) : (
              <text className={cx('mark out end', at('4') && 'on')} x="444" y="159">‖ Hold</text>
            )}
          </g>

          <path className="link" d="M453 137 H500" />
          <circle className="port" cx="450" cy="137" r="2.5" />
          <text className={cx('cap out mid', at('3-4') && 'on')} x="476" y="155">{pass ? '✓ PASSED' : '✕ FAILED'}</text>

          <g transform="translate(500 38)">
            <rect className="frame wyrd" x="0" y="0" width="280" height="146" rx="2" />
            <text className="cap w" x="12" y="17">WYRD · REAL-TIME VERIFICATION</text>
            <path className="rule w" d="M0 24 H280" />
            {ROWS.map((row) => {
              const agent = row.kind === 'AGENT';
              return (
                <Fragment key={row.name}>
                  <text className="name" x="12" y={row.y}>{row.name}</text>
                  <text className="cap" x="12" y={row.y + 13}>{row.kind}</text>
                  <rect className={cx('fill', agent && 'agent', agent && !pass && 'bad', at('1-4') && 'on')} x="150" y={row.y - 9} width="100" height="8" rx="2" />
                  <rect className="slot" x="150" y={row.y - 9} width="100" height="8" rx="2" />
                  <text className={cx('mark', at(agent ? '3-4' : '1-4') && 'on')} x="258" y={row.y - 1}>{agent && !pass ? '✕' : '✓'}</text>
                </Fragment>
              );
            })}
          </g>

          <path className="link gw" d="M780 117 H870" />
          <rect className="frame gw" x="870" y="108" width="72" height="18" rx="2" />
          <text className="cap gw mid" x="906" y="121">GATEWAY</text>
          <text className="cap gw mid" x="825" y="110">MODEL CALL</text>

          <path className="tap" d="M40 184 V224 M740 184 V224" />
          <circle className="tap-port" cx="40" cy="184" r="1.5" />
          <circle className="tap-port" cx="740" cy="184" r="1.5" />
          <text className="cap bif" x="48" y="208">ASYNC CAPTURE</text>
          <rect className="frame bif" x="10" y="224" width="940" height="26" rx="2" />
          <text className="cap bif" x="24" y="241">BIFROST</text>
          <text className="name" x="96" y="241">Records · traces · app data</text>

          <circle className={cx('dot call', at('0') && 'on')} r="3.5" style={travel(450, 137, 500, 137)} />
          <circle className={cx('dot', pass ? 'ok' : 'bad', at('3') && 'on')} r="3.5" style={travel(500, 137, 450, 137)} />
          <circle className={cx('dot gw', at('1') && 'on')} r="2.5" style={travel(780, 117, 870, 117)} />
          <circle className={cx('dot gw', at('2') && 'on')} r="2.5" style={travel(870, 117, 780, 117)} />
          {CAPTURES.map(([x, delay], i) => (
            <circle key={i} className={cx('dot ev', at('4') && 'on')} r="2" style={travel(x, 184, x, 224, delay)} />
          ))}
        </svg>
      </div>

      <figcaption>
        <p className="status">{pass ? 'All three pass · the API releases the report' : 'Sharing policy fails · the API holds the report'}</p>
        <div className="controls" role="group" aria-label="Animation controls">
          <span className="tag">Illustrative animation</span>
          <label><input type="radio" name="flow-case" checked={pass} onChange={() => pick(true)} /><span>Allowed</span></label>
          <label><input type="radio" name="flow-case" checked={!pass} onChange={() => pick(false)} /><span>Policy violation</span></label>
          <button type="button" onClick={loop.toggle}>{loop.playing ? 'Pause' : 'Play'}</button>
          <button type="button" onClick={loop.replay}>Replay</button>
        </div>
      </figcaption>
    </figure>
  );
}
