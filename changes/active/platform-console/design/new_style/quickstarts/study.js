const archive = 'wyrd-starter.zip'
const baseQuick = draw
let topic = q.get('topic') || 'verify',
  lang = q.get('lang') || 'Python',
  yaml = q.has('yaml')
const topics = { verify: 'Verification', table: 'Bifrost', telemetry: 'OpenTelemetry' }
function selectQuick(t) {
  topic = t
  draw()
}
function copyD(button, key) {
  const txt = source[key].text
  navigator.clipboard
    .writeText(txt)
    .then(() => {
      button.innerHTML = icon('check', 15)
      setTimeout(() => {
        button.innerHTML = icon('copy', 15)
      }, 1200)
    })
    .catch(() => window.prompt('Copy the example', txt))
}
const btnD = (label, cmd, c = '') => action(label, cmd, c)
const codeQ = (id, sh = false) =>
  '<div class="qCode ' +
  (sh ? 'qShell' : '') +
  '">' +
  source[id].html +
  action(icon('copy', 14), "copyD(this,'" + id + "')", 'copyQ', 'Copy code') +
  '</div>'
const hintQ = (title, content) =>
  '<details><summary>' + title + '</summary>' + content + '</details>'
const stepQ = (i, h, content, extra = '') =>
  '<div class="qSection"><div class="qRow"><h2><i>' +
  i +
  '</i>' +
  h +
  '</h2>' +
  space +
  extra +
  '</div>' +
  content +
  '</div>'
const toggleQ = (title, v) => action(title, 'yaml=' + v + ';draw()', yaml === v ? 'activeQ' : '')
function guideQ() {
  const which = topic === 'verify' && !yaml ? 'native' : topic
  const run = codeQ('cmd' + which + lang, true)
  const full = codeQ('full' + which + lang)
  const result = (lead, text, fail = false) =>
    '<div class="qResult"><strong class="' +
    (fail ? 'fail' : '') +
    '">' +
    icon(fail ? 'circle-x' : 'circle-check', 15) +
    lead +
    '</strong>' +
    text +
    '</div>'
  let content = ''
  if (topic === 'verify') {
    const form = '<div class="switchQ">' + toggleQ(lang, false) + toggleQ('YAML', true) + '</div>'
    const yamlFiles =
      codeQ('no-refund-promise') +
      hintQ('See how support-reply.yaml attaches this Verifier', codeQ('support-reply'))
    content =
      stepQ(
        1,
        'Create a Verifier',
        '<p>Flag replies that contain the words <code>guaranteed refund</code>.</p>' +
          (yaml ? yamlFiles : codeQ('native' + lang)),
        form,
      ) +
      stepQ(
        2,
        'Run the Verifier',
        codeQ((yaml ? 'yamlRun' : 'run') + lang) +
          run +
          result(
            'Expected: failed',
            '<span>Change the reply to “I’ll check your request.” and run again for <code>passed</code>.</span>',
            true,
          ),
      )
  } else if (topic === 'table') {
    content =
      stepQ(
        1,
        'Create a table',
        '<p>Define the columns and register the table once.</p>' + codeQ('register' + lang),
      ) +
      stepQ(2, 'Write one row', codeQ('write' + lang)) +
      stepQ(
        3,
        'Read it back',
        codeQ('read' + lang) +
          run +
          result('Expected row', '<code>T-42</code> · resolved = true') +
          '<p>If the row hasn’t appeared, retry the read. Running the entire file inserts another row.</p>',
      )
  } else {
    content =
      stepQ(
        1,
        'Set the environment',
        '<p>Wyrd uses your saved login for the server URL and credentials. Label this run as development.</p>' +
          codeQ('env' + lang, true),
      ) +
      stepQ(
        2,
        'Start telemetry and send a span',
        '<p>Configure the state once, before its first use.' +
          (lang === 'Rust'
            ? ' Start the tracing pipeline with <code>start_telemetry</code>.'
            : '') +
          '</p>' +
          codeQ('start' + lang) +
          run +
          result(
            'Check Observe → Traces',
            '<span>Find <code>hello</code> under <code>hello-wyrd</code>.</span>',
          ),
      )
  }
  return (
    content +
    '<div class="qActions">' +
    action(
      icon('file-code', 15) + 'View full file',
      "document.querySelector('#completeQ').showModal()",
      '',
    ) +
    space +
    action('Copy full file ' + icon('copy', 14), "copyD(this,'full" + which + lang + "')", '') +
    '</div><dialog id="completeQ"><div class="qRow"><b>' +
    source['cmd' + which + lang].text +
    '</b>' +
    space +
    action(icon('x'), "document.querySelector('#completeQ').close()", '', 'Close') +
    '</div>' +
    full +
    '</dialog>'
  )
}
draw = () => {
  baseQuick()
  $('#study').innerHTML =
    '<b>Quickstart preview</b>' +
    space +
    'Example workspace　' +
    btnD(icon('sun', 14) + (dark ? 'Light' : 'Dark'), 'dark=!dark;draw()', 'choice')
  if (topic === 'home') {
    $('.barM small').insertAdjacentHTML(
      'beforebegin',
      btnD(icon('book-open', 15) + 'Getting started', "selectQuick('verify')", 'linkQ'),
    )
    return
  }
  $('.barM').innerHTML =
    btnD(icon('panel-left', 17), 'fold()', 'sq') +
    'Northstar' +
    right +
    btnD('Home', "selectQuick('home')") +
    right +
    '<b>Getting started</b>' +
    space +
    btnD('Open Home ' + icon('arrow-right', 14), "selectQuick('home')", 'linkQ')
  $('footer').innerHTML = $('footer').innerHTML.replace(
    'Northstar / Home',
    'Northstar / Getting started',
  )
  $('.scrollH').outerHTML =
    '<div class="quick"><div><div class="qHead"><h1>Get started with Wyrd</h1>' +
    space +
    '<select aria-label="Language" onchange="chooseLanguage(this.value)">' +
    ['Python', 'TypeScript', 'Rust']
      .map((l) => '<option ' + (lang === l ? 'selected' : '') + '>' + l + '</option>')
      .join('') +
    '</select><a download="wyrd-starter.zip" href="' +
    archive +
    '">' +
    icon('download', 15) +
    'Download starter</a></div><div class="qTabs">' +
    Object.entries(topics)
      .map(([k, v]) => btnD(v, "selectQuick(\'" + k + "\')", topic === k ? 'activeQ' : ''))
      .join('') +
    '</div>' +
    hintQ(
      'Install and sign in',
      '<p>Download the starter, unzip it and open <code>' +
        lang.toLowerCase() +
        '/</code>. Replace the example URL and workspace key. Use a development workspace where you can write data.</p>' +
        codeQ('setup' + lang, true),
    ) +
    guideQ() +
    '</div></div>'
}
draw()
function chooseLanguage(value) {
  lang = value
  draw()
}
