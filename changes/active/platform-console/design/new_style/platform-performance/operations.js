let detail = q.has('detail')
const samplesOps = [
  ['bifrost.gate.query', 'wyrd-02', '14:10:08', 'OK', 3420, 'c2ab5190935ae410'],
  ['bifrost.gate.query.stream', 'wyrd-03', '14:12:34', 'OK', 2860, 'c6118f28ee343179'],
  ['bifrost.gate.write', 'wyrd-01', '14:06:11', 'Error', 1840, 'ef7b2da8b91e02ad'],
  ['bifrost.forge.task.execute', 'wyrd-04', '13:49:17', 'OK', 1230, '60a13c4fe732256d'],
  ['bifrost.oracle.query', 'wyrd-02', '14:16:29', 'OK', 980, '1465b1305610749f'],
]
function traces() {
  const names = [
    null,
    ['bifrost.gate.query', 'verification.run', 'gateway.invoke', 'request', 'gateway.route'],
    [
      'verification.run',
      'verification.execute',
      'verification.step',
      'verification.load',
      'verification.score',
    ],
    null,
    ['gateway.invoke', 'gateway.call', 'gateway.route', 'gateway.admit', 'gateway.call'],
  ][section]
  const rows = samplesOps
    .map(([name, replica, start, outcome, duration, id], i) => {
      name = names?.[i] ?? name
      const linked = name === 'bifrost.gate.query'
      return (
        '<tr ' +
        (!linked ? '' : 'class="open" onclick="openTrace()"') +
        '><td>' +
        (!linked ? '<code>' + name + '</code>' : btn(name, 'event.stopPropagation();openTrace()')) +
        '</td><td><code>' +
        replica +
        '</code></td><td>' +
        start +
        '</td><td><span class="' +
        (outcome === 'OK' ? 'good' : 'bad') +
        '">' +
        ic(outcome === 'OK' ? 'circle-check' : 'circle-x', 14) +
        outcome +
        '</span></td><td><span class="time"><i style="width:' +
        duration / 34.2 +
        '%"></i></span>' +
        (duration >= 1000 ? (duration / 1000).toFixed(2) + ' s' : duration + ' ms') +
        '</td><td><code>' +
        id.slice(0, 12) +
        '…</code></td></tr>'
      )
    })
    .join('')
  return (
    '<section class="traceList"><h2>Slowest sampled traces' +
    gap +
    '<small>' +
    (section === 1 ? 'All subsystems' : sections[section]) +
    '　 ·　 All replicas　 ·　 Last 6 hours</small></h2><p>Ranked by the duration of the first retained server span. Times are UTC.</p><table><thead><tr><th>Operation</th><th>Replica</th><th>Started</th><th>Outcome</th><th>Duration ↓</th><th>Trace ID</th></tr></thead><tbody>' +
    rows +
    '</tbody></table></section>'
  )
}
let scroll = 0
function openTrace() {
  scroll = $('article').scrollTop
  detail = true
  draw()
}
function back() {
  detail = false
  draw()
  $('article').scrollTop = scroll
}
function showOperations() {
  document.body.classList.toggle('traceView', detail)
  if (detail) {
    $('main').innerHTML =
      '<header>' +
      btn(ic('arrow-left', 15) + ' Bifrost', 'back()', 'back') +
      ic('chevron-right', 14) +
      ' Operational trace ' +
      ic('chevron-right', 14) +
      '<code>c2ab5190935ae4108c7ade45b1ac2e21</code>' +
      gap +
      'Platform spans only</header><iframe title="Trace detail" src="detail.html?mode=' +
      (q.get('mode') || 'Waterfall') +
      (dark ? '&dark' : '') +
      (q.has('below') ? '&below' : '') +
      '"></iframe><footer>' +
      ic('shield-check', 14) +
      ' Platform admin' +
      gap +
      'Sampled server diagnostics　 ·　 UTC</footer>'
    return
  }
  if (section) $('.stackP').insertAdjacentHTML('beforeend', traces())
}
draw()
