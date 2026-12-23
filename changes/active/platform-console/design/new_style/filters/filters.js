// Layout prototype only. Example expressions never execute against a backend.
const shellDraw=draw
const examples=["lower(verifier_name) NOT LIKE 'sandbox-%'", "lower(verifier_name) NOT LIKE 'sandbox-%' AND card_name LIKE 'support-%'\nAND (status = 'completed' OR status = 'running')\nAND (verdict IS NULL OR verdict IN ('passed', 'failed', 'inconclusive'))"]
let mode='b',long=q.has('long'),open=q.has('edit'),live=false
let applied=examples[+long],draft=applied
const menu=[['Service','server',['support-desk','All services']],['Environment','layers',['Production','All environments']],['Time range','clock',['Last hour','Last 6 hours','Last 24 hours']]]
const chosen=[0,0,0]
filter=''
let cardSelected=true
variant='c'
folded=q.has('fold')
const escapeText=s=>s.replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('>','&gt;')
const syntax=s=>escapeText(s).replace(/'[^']*'|\b(?:AND|OR|IN|LIKE|lower|NOT|IS|NULL)\b|\b\d+\b/g,t=>`<span class="${t.startsWith("'")?'literal':/^\d/.test(t)?'numeric':'op'}">${t}</span>`)
function sample(n){long=n;draft=applied=examples[+n];open=false;draw()}
function choose(v){mode=v;open=false;draw()}
function change(v){choose(v)}
function pick(i){
 const d=$('#facets')
 d.innerHTML='<h2>'+menu[i][0]+'</h2>'+menu[i][2].map((v,k)=>action(v+space+(k==chosen[i]?icon('check'):''),`chosen[${i}]=${k};this.closest('dialog').close();draw()`,'link')).join('')
 d.showModal()
}
function edit(){open=true;draw();const t=$('#predicate');t.focus();t.setSelectionRange(t.value.length,t.value.length)}
function runDraft(){applied=draft;open=false;draw();$('.expr')?.focus()}
function closeDraft(){draft=applied;open=false;draw();$('.expr')?.focus()}
function removeExpr(){draft=applied='';open=false;draw()}
function field(){
 const multiline=true||open
 const label=`<span class="where">WHERE</span>`
 const preview=`<span class="sql">${draft?syntax(multiline?draft:draft.replaceAll('\n',' ')):'<span class="muted">Add a filter expression…</span>'}</span>`
 return `<div class="field">${open?label+'<textarea id="predicate" aria-label="WHERE expression" spellcheck="false" oninput="draft=this.value">'+escapeText(draft)+'</textarea>':action(label+preview,'edit()','expr','Edit WHERE expression')}${open?'':action(icon('maximize-2',14),'edit()','mini','Expand editor')+(draft?action(icon('x',14),'removeExpr()','mini','Clear expression'):'')}</div>`
}
function toolbar(){
 const scope=menu.map(([key,glyph,options],i)=>action(icon(glyph,15)+options[chosen[i]]+down,`pick(${i})`,'btn scope',key)).join('')
 const execute=action(icon(live?'pause':'radio',15)+(live?'Pause':'Live'),'live=!live;draw()','btn '+(live?'watching':''))+action(icon('play',14)+'Run','runDraft()','btn primary')
 const chips=(cardSelected?action('Card <b>support-agent</b>'+icon('x',14),'cardSelected=false;draw()','tag','Remove Card filter'):'')+action(icon('funnel',15)+' Filters','facets()','addfilter')+(filter?action('Verdict <b>'+filter+'</b>'+icon('x',14),"filter='';draw()",'tag','Remove verdict filter'):'')
 const hints=open?`<div class="editing">${action('Discard','closeDraft()','mini')}<span>⌘ / Ctrl + Enter to run</span></div>`:''
 const stack=true||open||window.innerWidth<1160
 let html=''
 if(!stack&&false)html=`<div class="controls">${scope}${field()}${execute}</div><div class="tags">${chips}</div>`
 else if(!stack&&false)html=`<div class="controls">${scope}${space}${chips}${execute}</div><div class="summary">${field()}</div>`
 else html=`<div class="controls">${scope}${space}${chips}${execute}</div>${('')}<div class="pad">${field()}${hints}${open&&false?action('Run','runDraft()','btn primary'):''}</div>`
 return `<section class="toolbar ${mode} ${open?'open':''}">${html}</section>`
}
draw=function(){
 shellDraw()
 $('#study').innerHTML='<b>Toolbar study</b>'+space+action('Short','sample(false)','choice '+(!long?'picked':''))+action('Long','sample(true)','choice '+(long?'picked':''))+action(icon('sun')+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
 if(page!='verify')return
 $('.tools').outerHTML=toolbar()
 $('.legend h1').textContent=filter?fmt(counts[verdicts.indexOf(filter)])+' '+filter.toLowerCase()+' executions':fmt(total)+' executions'
 $('.legend').querySelectorAll('span').forEach(el=>{if(filter&&!el.textContent.toLowerCase().startsWith(filter.toLowerCase()))el.remove()})
 $('footer').innerHTML=`<span class="pair">${icon('eye',14)} Sample data</span>Northstar　/　${menu[1][2][chosen[1]]}${space}${live?'Live preview · 10s':'Snapshot'} ${icon('clock',13)} ${menu[2][2][chosen[2]]} · UTC`
 const grip=$('#resize');grip.onpointerdown=e=>{grip.setPointerCapture(e.pointerId);grip.onpointermove=ev=>{widths.c=Math.max(190,Math.min(340,ev.clientX-56));syncWidth()};grip.onlostpointercapture=()=>grip.onpointermove=null}
}
document.addEventListener('keydown',e=>{
 if(e.target.id=='predicate'){
  e.stopImmediatePropagation()
  if(e.key=='Escape')closeDraft()
  if(e.key=='Enter'&&(e.ctrlKey||e.metaKey)){e.preventDefault();runDraft()}
 }
},true)
let narrow=window.innerWidth<1160
window.addEventListener('resize',()=>{if(narrow!=(window.innerWidth<1160)){narrow=!narrow;draw()}})
draw()
