function operationSymbol(kind, attrs, failed) {
  if (failed) return 'circle-x'
  return (
    { chat: 'message-square', execute_tool: 'terminal', invoke_agent: 'bot' }[
      attrs['gen_ai.operation.name']
    ] ||
    {
      Server: 'server',
      Client: attrs['db.system.name'] ? 'database' : 'arrow-up-right',
      Producer: 'git-branch',
    }[kind] ||
    'box'
  )
}
const symbol = (i) => operationSymbol(rowsOf()[i][5], rowsOf()[i][6], error(i))
function toggleBranch(i) {
  if (collapsed.has(i)) collapsed.delete(i)
  else collapsed.add(i)
  refreshPlot()
}
function pickView(v) {
  viewName = v
  draw()
}
function tick(ms) {
  if (source) return new Date(source.start + ms).toISOString().slice(11, 23)
  return '14:59:46.' + String(ms).padStart(3, '0')
}
function timeline() {
  return `<div class="scaleRow"><div>Operation ${space}<span>${rowsOf().length} spans</span></div><div class="miniChart" title="Drag to zoom this trace">${rowsOf()
    .map(
      ([p, n, s, d, c], i) =>
        `<i style="top:${3 + i * 2}px;left:${(s / extent()) * 100}%;width:${(d / extent()) * 100}%;background:${ink(c)}"></i>`,
    )
    .join(
      '',
    )}<span id="brush" style="left:${(lo / extent()) * 100}%;width:${((hi - lo) / extent()) * 100}%"></span></div></div><div class="scaleRow axisRow"><div>${lo || hi != extent() ? action('Reset zoom', 'lo=0;hi=extent();refreshPlot()', 'reset') : 'Elapsed time'}</div><div>${[0, 1, 2, 3, 4].map((n) => `<span>${Math.round(lo + ((hi - lo) * n) / 4)}${n == 4 ? ' ms' : ''}</span>`).join('')}</div></div>`
}
function spanMarkup(r, i) {
  let [parent, name, s, d, c, kind, attrs] = r
  for (let a = parent; a >= 0; a = rowsOf()[a][0]) if (collapsed.has(a) && !term) return ''
  const count = children(i).length,
    dep = level(i),
    showService = parent < 0 || rowsOf()[parent][4] != c
  const service = showService ? `<span class="service">${dot(c)}${services()[c]}</span>` : ''
  const label =
    attrs['gen_ai.operation.name'] == 'chat'
      ? 'Inference'
      : attrs['gen_ai.operation.name'] == 'execute_tool'
        ? 'Tool'
        : attrs['gen_ai.operation.name'] == 'invoke_agent'
          ? 'Agent'
          : kind
  const found =
    (source?.matches[i] && !term) ||
    (term && (name + ' ' + services()[c] + ' ' + label).toLowerCase().includes(term.toLowerCase()))
  const x = Math.max(0, ((s - lo) / (hi - lo)) * 100),
    w = Math.min(100, ((s + d - lo) / (hi - lo)) * 100) - x
  const bar =
    w > 0
      ? `<i class="elapsed ${count ? 'cap' : ''}" style="left:${x}%;width:${w}%;--paint:${error(i) ? 'var(--bad)' : ink(c)}"></i><span class="dur" style="left:${x + w}%">${d} ms</span>`
      : ''
  return `<div class="spanRow ${selected == i ? 'active' : ''} ${found ? 'found' : ''} ${error(i) ? 'err' : ''}" data-index="${i}" tabindex="${i == selected ? 0 : -1}" role="treeitem" aria-level="${dep + 1}" aria-selected="${i == selected}" ${count ? 'aria-expanded="' + (!collapsed.has(i) || !!term) + '"' : ''} onclick="chooseSpan(${i})">
 <div class="op" style="--dep:${dep}">${dep ? '<i class="elbow"></i>' : ''}${count ? action(icon(collapsed.has(i) && !term ? 'chevron-right' : 'chevron-down', 12) + count, `event.stopPropagation();toggleBranch(${i})`, 'branch', 'Toggle children of ' + name) : ''}<span class="glyph" style="color:${error(i) ? 'var(--bad)' : ink(c)}">${icon(symbol(i), 14)}</span>
 <span class="opText"><span class="opName" title="${name}">${name}</span>${service}</span></div>
 ${viewName == 'Tree' ? `<span class="treeFacts">${kind}　${d} ms　${status(i)}</span>` : `<div class="trackpad" title="${tick(s)} – ${tick(s + d)} UTC · ${d} ms">${bar}</div>`}</div>`
}
function graph() {
  const list = rowsOf(),
    x = (i) => 18 + level(i) * 209,
    y = (i) => 14 + i * 55
  return `<div class="graphBoard" style="width:${Math.max(...list.map((r, i) => x(i))) + 210}px;height:${list.length * 55 + 30}px"><svg width="100%" height="100%">${list.map(([p], i) => (p < 0 ? '' : `<path d="M${x(p) + 184} ${y(p) + 21} h12 V${y(i) + 21} H${x(i)}" stroke="var(--muted)" stroke-width="1" fill="none"/>`)).join('')}</svg>${list.map(([p, n, s, d, c], i) => `<button class="graphNode ${i == selected ? 'active' : ''}" style="left:${x(i)}px;top:${y(i)}px;--paint:${error(i) ? 'var(--bad)' : ink(c)}" onclick="chooseSpan(${i})"><b>${n}</b><span>${dot(c)}${services()[c]}　${d} ms</span></button>`).join('')}</div>`
}
function fitGraph() {
  const board = $('.graphBoard')
  if (board)
    board.style.zoom = Math.max(0.72, Math.min(1, $('#water').clientWidth / board.offsetWidth))
}
function refreshPlot() {
  const el = $('#water')
  el.innerHTML =
    viewName == 'Graph'
      ? graph()
      : `${viewName == 'Waterfall' ? timeline() : ''}<div role="tree" class="lanes">${rowsOf().map(spanMarkup).join('')}<div id="cross"></div></div>`
  if (viewName == 'Graph') {
    fitGraph()
    $('.graphNode.active')?.scrollIntoView({ block: 'nearest', inline: 'nearest' })
    return
  }
  el.querySelectorAll('.spanRow').forEach(
    (row) =>
      (row.onkeydown = (e) => {
        if (e.target != row) return
        const i = +row.dataset.index,
          k = e.key
        if (!['ArrowLeft', 'ArrowRight', 'ArrowUp', 'ArrowDown', 'Enter'].includes(k)) return
        e.preventDefault()
        if (k == 'Enter') return chooseSpan(i)
        if (k == 'ArrowUp' || k == 'ArrowDown')
          return (k == 'ArrowUp' ? row.previousElementSibling : row.nextElementSibling)?.focus()
        const left = k == 'ArrowLeft'
        if (children(i).length && collapsed.has(i) != left) {
          toggleBranch(i)
          $('#water [data-index="' + i + '"]')?.focus()
        } else $('#water [data-index="' + (left ? rowsOf()[i][0] : children(i)[0]) + '"]')?.focus()
      }),
  )
  const mini = $('.miniChart')
  if (!mini) return
  const point = (e) =>
    Math.min(
      extent(),
      Math.max(
        0,
        Math.round(((e.clientX - mini.getBoundingClientRect().left) * extent()) / mini.clientWidth),
      ),
    )
  mini.onpointerdown = (e) => {
    mini.setPointerCapture(e.pointerId)
    const a = point(e)
    mini.onpointermove = (m) => {
      const b = point(m)
      $('#brush').style.cssText =
        `left:${(Math.min(a, b) * 100) / extent()}%;width:${(Math.abs(b - a) * 100) / extent()}%`
    }
    mini.onpointerup = (m) => {
      const b = point(m)
      if (Math.abs(a - b) > 4) {
        lo = Math.min(a, b)
        hi = Math.max(a, b)
      }
      refreshPlot()
    }
  }
  $('.lanes').onpointermove = (e) => {
    const box = mini.getBoundingClientRect()
    $('#cross').style.display = e.clientX >= box.left && e.clientX <= box.right ? 'block' : 'none'
    $('#cross').style.left = e.clientX - $('.lanes').getBoundingClientRect().left + 'px'
  }
  $('.lanes').onpointerleave = () => ($('#cross').style.display = 'none')
}
function kv(obj) {
  return `<dl>${Object.entries(obj)
    .map(([k, v]) => `<dt>${k}</dt><dd>${typeof v == 'object' ? JSON.stringify(v) : v}</dd>`)
    .join('')}</dl>`
}
