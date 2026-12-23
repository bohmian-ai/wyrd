const $ = (s) => document.querySelector(s),
  q = new URLSearchParams(location.search)
let dark = q.has('dark'),
  term = ''
const icon = (name, size = 16) =>
  `<svg width="${size}" height="${size}" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">${ICONS[name]}</svg>`
const space = '<span class="grow"></span>',
  down = icon('chevron-down', 14),
  right = icon('chevron-right', 15)
const action = (label, fn, cls = 'btn', title = '') =>
  `<button class="${cls}" onclick="${fn}" ${title ? 'title="' + title + '" aria-label="' + title + '"' : ''}>${label}</button>`
let draw,
  dock = q.has('below'),
  viewName = q.get('mode') || 'Waterfall',
  selected = 8,
  lo = 0,
  collapsed = new Set(),
  divider = 38
function rememberDock() {
  dock = !dock
  draw()
}
const extent = () => source.duration
const sid = (i) => source.ids[i]
const services = () => source.services
const rowsOf = () => source.rows
const id = () => source.id
const ink = (i) => source.colors[i],
  dot = (i) => `<i class="sw" style="background:${ink(i)}"></i>`
const children = (i) =>
  rowsOf()
    .map(([p], j) => (p == i ? j : -1))
    .filter((j) => j >= 0)
const level = (i) => (i < 0 ? -1 : 1 + level(rowsOf()[i][0]))
const error = (i) => source.errors[i]
const status = (i) => error(i) ? "Error" : "OK"
function chooseSpan(i) {
  selected = i
  for (let p = rowsOf()[i][0]; p >= 0; p = rowsOf()[p][0]) collapsed.delete(p)
  draw()
  $('.spanRow.active')?.focus({ preventScroll: true })
}
const ops = [
  [-1, 'gate.query', 0, 3420, 1],
  [0, 'oracle.query', 12, 3394, 1],
  [1, 'oracle.admission', 16, 43, 1],
  [1, 'oracle.graph_lease', 60, 72, 1],
  [1, 'oracle.source', 150, 203, 1],
  [1, 'oracle.analytical.stage', 366, 2824, 1],
  [5, 'oracle.analytical.attempt', 380, 2794, 1],
  [6, 'oracle.peer', 443, 2540, 1],
  [7, 'oracle.peer.fragment', 466, 2300, 0],
  [6, 'oracle.peer', 482, 1460, 1],
  [9, 'oracle.peer.fragment', 515, 1370, 2],
  [1, 'oracle.stream', 3204, 181, 1],
]
const source = {
  id: 'c2ab5190935ae4108c7ade45b1ac2e21',
  start: Date.parse('2026-12-18T14:10:08.000Z'),
  duration: 3420,
  services: ['wyrd-01', 'wyrd-02', 'wyrd-03'],
  colors: ['var(--s0)', 'var(--s1)', 'var(--s2)'],
  rows: ops.map(([p, n, s, d, c]) => [p, 'bifrost.' + n, s, d, c, 'Internal', {}]),
  matches: [],
  errors: [],
  ids: ops.map(
    (_, i) => (0xb8429a71 + i * 23471).toString(16) + (0xc5819403 + i * 41231).toString(16),
  ),
}
let hi = source.duration
document.body.className = dark ? 'dark' : ''
function inspector() {
  const [p, n, s, d, c] = rowsOf()[selected]
  const info = `<div class="inspectTop"><div class="line">${dot(c)}${services()[c]}${space}${action(icon(dock ? 'panel-right' : 'panel-bottom', 16), 'rememberDock()', 'mini', dock ? 'Dock right' : 'Dock below')}</div><h2 class="pair">${icon(symbol(selected), 16)} ${n}</h2><div class="line facts"><span>Platform span</span><b>${d} ms</b><span class="pair ${error(selected) ? 'bad' : 'muted'}">${icon(error(selected) ? 'circle-x' : status(selected) == 'OK' ? 'circle-check' : 'circle-dashed', 14)} OK</span></div><code>${sid(selected)}</code></div>`
  const fields = {
    Subsystem: 'Bifrost',
    Replica: services()[c],
    Role: 'bifrost-query',
    Version: '0.1.0',
    'Started (UTC)': tick(s),
    'Ended (UTC)': tick(s + d),
    Duration: d + ' ms',
    'Span ID': sid(selected),
  }
  if (p >= 0) fields['Parent ID'] = sid(p)
  return (
    info +
    '<div class="spanTabs"><button class="chosen">Overview</button></div><div class="inspectBody">' +
    kv(fields) +
    '</div>'
  )
}
draw = () => {
  const main = $('main')
  main.className = 'traceStudy ' + (dock ? 'below' : 'sideDock') + ' layouta'
  main.style.cssText = 'height:100dvh;display:flex;flex-direction:column;--inspect:' + divider + '%'
  const heading =
    '<div class="traceTitle"><h1>bifrost.gate.query</h1><span>3.42 s</span><span>12 spans</span><span>3 replicas</span>' +
    space +
    '<span>14:10:08 UTC</span></div>'
  main.innerHTML = `${heading}
 <div class="modes">${['Waterfall', 'Tree', 'Graph'].map((t) => action(t, `pickView('${t}')`, viewName == t ? 'chosen' : '')).join('')}${space}<label>${icon('search', 14)}<input aria-label="Find spans" placeholder="Find spans…" oninput="term=this.value;refreshPlot()"></label></div>
 <div class="workspace"><section id="water"></section><div id="splitter" title="Resize span details"></div><article id="spanDetail">${inspector()}</article></div>`
  $('.modes input').value = term
  refreshPlot()
  $('#splitter').onpointerdown = (e) => {
    const g = e.target,
      b = $('.workspace').getBoundingClientRect()
    g.setPointerCapture(e.pointerId)
    g.onpointermove = (m) => {
      divider = Math.min(
        58,
        Math.max(
          30,
          100 * (dock ? (b.bottom - m.clientY) / b.height : (b.right - m.clientX) / b.width),
        ),
      )
      main.style.setProperty('--inspect', divider + '%')
      fitGraph()
    }
    g.onlostpointercapture = () => (g.onpointermove = null)
  }
}
draw()
