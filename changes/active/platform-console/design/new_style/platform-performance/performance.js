// Offline samples for a single six-hour window. No tenant dimensions or network calls.
let selected = -1
const colors = ['var(--accent)', 'var(--ocean)', 'var(--jade)', 'var(--ochre)', 'var(--muted)']
const labels = ['Managed memory', 'Verification runs', 'Bifrost requests', 'Gateway calls']
const units = ['GiB', 'runs', 'requests / s', 'calls / s']
const replicas = ['wyrd-01', 'wyrd-02', 'wyrd-03', 'wyrd-04']
const times = Array.from({ length: 37 }, (_, i) => i)
function samples(last, base, peak, seed) {
  return times.map((t) =>
    t === 36
      ? last
      : Math.max(
          0,
          base +
            peak * Math.exp(-(((t - 25) / 4) ** 2)) +
            base * (0.09 * Math.sin(t * 0.72 + seed) + 0.06 * Math.sin(t * 2.51 + seed)),
        ),
  )
}
const memory = [
  samples(4.6, 4.4, 0.6, 4),
  samples(6.9, 4.9, 2.1, 2).map((v, t) => (t > 25 && t < 36 ? 6.9 + 0.12 * Math.sin(t * 1.4) : v)),
  samples(3.1, 3.1, 0.7, 1),
  samples(3.7, 3.7, 0.5, 3),
]
const active = [9, 17, 6, 8].map((v, i) => samples(v, v, i === 1 ? 16 : 3, i).map(Math.round))
const queued = samples(1, 1, 8, 1).map(Math.round)
const bifrost = [42, 78, 29, 35],
  gateway = [11, 22, 8, 9]
const fleet = [
  [
    ['Queries', samples(132, 125, 112, 1)],
    ['Writes', samples(52, 48, 27, 4)],
  ],
  [
    ['Succeeded', samples(49, 44, 38, 2)],
    ['Failed', samples(1, 1, 5, 2)],
  ],
]
function scope(i) {
  selected = i
  draw()
}
function table() {
  const rows = replicas.map((name, i) => {
    const used = memory[i].at(-1)
    return (
      '<tr class="' +
      (selected === i ? 'active' : '') +
      '"><td><button onclick="scope(' +
      (i === selected ? -1 : i) +
      ')"><span class="dotP" style="color:' +
      colors[i] +
      '"></span>' +
      name +
      '</button></td>' +
      '<td><span class="meterP"><b style="width:' +
      used * 12.5 +
      '%"></b></span>' +
      used.toFixed(1) +
      ' <span class="muted">/ 8 GiB</span></td><td>' +
      active[i].at(-1) +
      '</td><td>' +
      bifrost[i] +
      '</td><td>' +
      gateway[i] +
      '</td></tr>'
    )
  })
  return (
    '<section class="replicaP"><h2 class="lineP">Replicas　<span class="muted">4</span>' +
    gap +
    '<small>Latest sample · 16:00 UTC</small></h2><table><thead><tr><th>Replica</th>' +
    '<th>Managed memory</th><th>Active runs</th><th>Bifrost requests / s</th><th>Gateway calls / s</th></tr></thead><tbody>' +
    rows.join('') +
    '</tbody></table></section>'
  )
}
function seriesFor(k) {
  if (k < 2) {
    const rows = replicas.flatMap((name, i) =>
      selected < 0 || selected === i ? [[name, (k ? active : memory)[i], i]] : [],
    )
    if (k) rows.push(['Queued', queued, 4])
    return rows
  }
  if (selected < 0) return fleet[k - 2]
  const total = (k === 2 ? bifrost : gateway)[selected]
  const other = k === 2 ? Math.round(0.28 * total) : Number(selected === 1)
  return fleet[k - 2].map(([label], i) => [
    label,
    samples(
      i ? other : total - other,
      i ? other : total - other,
      i ? 2 : total * 0.64,
      selected + i,
    ),
  ])
}
function chart(label, unit, lines, max, w = 510, h = 90) {
  const x = (t) => 33 + (t * (w - 48)) / 36,
    y = (v) => 9 + h * (1 - v / max)
  const ticks = [0, 0.5, 1]
    .map(
      (f) =>
        '<line class="guide" x1="33" x2="' +
        (w - 15) +
        '" y1="' +
        y(max * f) +
        '" y2="' +
        y(max * f) +
        '"/><text x="24" y="' +
        (y(max * f) + 4) +
        '" text-anchor="end">' +
        max * f +
        '</text>',
    )
    .join('')
  const axis = [0, 6, 12, 18, 24, 30, 36]
    .map(
      (t) =>
        '<text x="' +
        x(t) +
        '" y="' +
        (h + 29) +
        '" text-anchor="middle">' +
        (10 + t / 6) +
        ':00</text>',
    )
    .join('')
  const keys = lines
    .map(
      ([label, values, c], i) =>
        '<span><em style="border-color:' + colors[c ?? i] + '"></em>' + label + '</span>',
    )
    .join('')
  const paths = lines
    .map(
      ([, values, c], i) =>
        '<polyline class="series" stroke="' +
        colors[c ?? i] +
        '" points="' +
        values.map((v, t) => x(t) + ',' + y(v)).join(' ') +
        '"/>',
    )
    .join('')
  return (
    '<section class="chartP">' +
    '<div class="lineP"><h2>' +
    label +
    '</h2>' +
    gap +
    '<small>' +
    unit +
    '</small></div><div class="legend">' +
    keys +
    '</div><svg role="img" aria-label="' +
    label +
    ' from 10:00 to 16:00 UTC" viewBox="0 0 ' +
    w +
    ' ' +
    (h + 34) +
    '">' +
    ticks +
    axis +
    paths +
    '</svg></section>'
  )
}
const sections = ['Overview', 'Memory', 'Verification', 'Bifrost', 'Gateway']
let section = [1, 2, 3, 4].includes(Number(q.get('page'))) ? Number(q.get('page')) : 0
const scoped = (items) => items.filter((_, i) => selected < 0 || selected === i)
const byReplica = (base, peak) =>
  scoped(
    replicas.map((name, i) => [name, samples(base[i], base[i], peak * (i === 1 ? 1 : 0.32), i), i]),
  )
function duration(base, peak) {
  const all = byReplica([base, base * 1.6, base * 0.7, base * 0.9], peak)
  if (selected < 0) return all.map(([name, points, i]) => [name + ' p95', points, i])
  return [
    ['p50', all[0][1].map((v) => v * 0.42), 0],
    ['p95', all[0][1], 1],
  ]
}
function detailsFor(page) {
  const scale = selected < 0 ? 1 : [0.22, 0.4, 0.16, 0.22][selected]
  const count = (n) => Math.round(n * scale)
  const rate = (n, p) => samples(n * scale, n * scale, p * scale, 5)
  const spike = times.map(
    (t) => (Math.max(0, Math.round((1 - Math.abs(25 - t) / 3) * 18)) / 10) * scale,
  )
  if (page === 1)
    return {
      charts: [
        ['Managed memory in use', 'GiB', seriesFor(0), 8],
        ['Memory pressure', 'refusals / s', [['Acquisitions refused', spike, 3]], 2],
        ['Process memory', 'resident GiB', byReplica([5.2, 7.3, 4.2, 4.6], 2.9), 12],
        ['Process CPU', 'cores', byReplica([1.2, 2.3, 0.8, 1.6], 4.4), 8],
      ],
      title: 'Where memory is held',
      fields: ['Pool', 'Now', 'Peak in range', 'Metric'],
      rows: [
        ['Active memtable', 2.3, 3.7, 'active_memtable'],
        ['Immutable memtable', 1.8, 2.6, 'immutable_memtable'],
        ['Staging, live', 1.1, 1.6, 'staging_live'],
        ['Bifrost resources', 12.4, 15.9, 'resources'],
      ].map(([name, n, p, id]) => [
        name,
        (n * scale).toFixed(1) + ' GiB',
        (p * scale).toFixed(1) + ' GiB',
        id === 'resources' ? 'bifrost_resource_current_bytes' : 'bifrost_scribe_' + id + '_bytes',
      ]),
    }
  if (page === 2)
    return {
      charts: [
        ['Queued and active runs', 'runs', seriesFor(1), 40],
        ['Run duration', 'seconds', duration(2.3, 10.2), 16],
        ['Run attempts', 'attempts / s', [['Attempts', rate(12, 19)]], 40],
      ],
      title: 'Unsuccessful runs',
      fields: ['Outcome', 'Runs'],
      rows: [
        ['Retrying', count(37)],
        ['Cancelled', count(9)],
      ],
    }
  if (page === 3)
    return {
      charts: [
        ['Gate requests', 'requests / s', seriesFor(2), 300],
        ['Gate request duration', 'seconds', duration(0.18, 1.35), 2],
        ['Publication latency', 'seconds', duration(0.7, 3.7), 6],
        ['Maintenance', 'tasks', [['Active maintenance tasks', rate(3, 4).map(Math.round)]], 10],
      ],
      title: 'Refusals and failures',
      fields: ['Reason', 'Count', 'Metric'],
      rows: [
        ['Role unavailable', count(18), 'bifrost_gate_rejections_total'],
        ['Maintenance task failures', count(3), 'bifrost_forge_task_failures_total'],
      ],
    }
  return {
    charts: [
      ['Calls by outcome', 'calls / s', seriesFor(3), 100],
      ['Call duration', 'seconds', duration(1.4, 4.7), 8],
    ],
    title: 'Failures by adapter',
    fields: ['Adapter or step', 'Failures', 'Metric'],
    rows: [
      ['Upstream', count(184), 'wyrd_gateway_provider_failures_total'],
      ['Before dispatch', count(43), 'wyrd_gateway_provider_failures_total'],
      ['Rejected', count(17), 'wyrd_gateway_provider_failures_total'],
      ['Credential resolution', count(6), 'wyrd_gateway_secret_resolution_failures_total'],
    ],
  }
}
function tally({ title, fields, rows }) {
  const max = Math.max(...rows.map((r) => r[1]))
  const head = fields
    .map((f) => '<th class="' + (f === 'Metric' ? 'metricP' : '') + '">' + f + '</th>')
    .join('')
  const body = rows
    .map(
      (row) =>
        '<tr>' +
        row
          .map((v, j) => {
            if (fields[j] === 'Metric') return '<td class="metricP"><code>' + v + '</code></td>'
            const bar =
              j === 1 && typeof v === 'number'
                ? '<span class="swatch"><b style="width:' + (100 * v) / max + '%"></b></span>'
                : ''
            return '<td>' + bar + v + '</td>'
          })
          .join('') +
        '</tr>',
    )
    .join('')
  return (
    '<section class="tallyP"><h2>' +
    title +
    gap +
    '<small>Last 6 hours</small></h2><table><thead><tr>' +
    head +
    '</tr></thead><tbody>' +
    body +
    '</tbody></table>' +
    '</section>'
  )
}
function renderPanels() {
  const data = detailsFor(section),
    count = data.charts.length
  const grid = data.charts
    .map((args, i) => {
      const full = count === 3 && i === 2
      const width = full ? 1060 : 510
      const height = count === 2 ? 158 : full ? 85 : 84
      return (
        '<div style="min-width:0;' +
        (full ? 'grid-column:1 / -1' : '') +
        '">' +
        chart(...args, width, height) +
        '</div>'
      )
    })
    .join('')
  return '<div class="gridP analysisP">' + grid + '</div>' + tally(data)
}
draw = () => {
  document.body.className = 'c' + (dark ? ' dark' : '') + (collapsed ? ' collapsed' : '')
  const grid = section
    ? renderPanels()
    : '<div class="gridP">' +
      labels.map((name, i) => chart(name, units[i], seriesFor(i), [8, 40, 300, 100][i])).join('') +
      '</div>'
  const options = ['All replicas', ...replicas]
    .map(
      (name, i) => '<option ' + (selected === i - 1 ? 'selected' : '') + '>' + name + '</option>',
    )
    .join('')
  $('#root').innerHTML =
    navigation(5) +
    '<main><header>' +
    btn(ic('panel-left', 17), 'collapsed=!collapsed;draw()', 'icon', 'Toggle navigation') +
    'Platform admin ' +
    ic('chevron-right', 13) +
    '<b>Performance</b>' +
    gap +
    '<span class="liveP">Live</span>　16:00 UTC</header>' +
    '<article><div class="lineP"><h1>Performance</h1>' +
    gap +
    '<select class="control" aria-label="Chart replica" onchange="scope(this.selectedIndex-1)">' +
    options +
    '</select><span class="control">' +
    ic('clock', 15) +
    'Last 6 hours ' +
    ic('chevron-down', 13) +
    '</span></div>' +
    '<div class="tabsP">' +
    sections
      .map((name, i) => btn(name, 'section=' + i + ';draw()', i === section ? 'on' : ''))
      .join('') +
    '</div>' +
    '<div class="stackP">' +
    (section ? '' : table()) +
    grid +
    '</div></article>' +
    '<footer>' +
    ic('shield-check', 14) +
    ' Platform admin' +
    gap +
    '10 min intervals　 ·　 UTC　 ·　 Sample deployment</footer></main>'
  showOperations()
}
const openPlatformPage = visit
visit = (i) => {
  if (i === 0) location.href = '../platform-overview/index.html' + (dark ? '?dark' : '')
  else if (i > 0 && i < 5) openPlatformPage(i)
}
