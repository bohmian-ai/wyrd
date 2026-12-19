// Offline styling study. Only the chosen table's metadata is presented.
const catalog=(()=>{
page='trace';variant='c'
const b=(text,fn,cls='btn',hint='')=>action(text,'catalog.'+fn,cls,hint)
const managed='workload_card_uid subject_card_uid run_id sub_principal_id act_principal_id wyrd_request_id wyrd_ingested_at wyrd_row_id'.split(' ').map((n,i)=>[n,i==6?'Timestamp (µs, UTC)':i==7?'Binary(16)':'Utf8',i<3])
const tables=Object.keys(signalFields)
const sample=`SELECT service_name,
       gen_ai_request_model,
       gen_ai_usage_output_tokens,
       start_time_unix_nano
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= CAST($1 AS TIMESTAMP)
  AND start_time_unix_nano <  CAST($2 AS TIMESTAMP)
  AND gen_ai_request_model IS NOT NULL
ORDER BY start_time_unix_nano DESC
LIMIT 100`
let layout='c',full=false,table='traces.spans',column='gen_ai_usage_input_tokens',needle='gen_ai',prefix='',group=0,sql=sample,ran=false,start=0,end=0,flash=''
const fields=()=>group?managed:signalFields[table]
const visible=()=>fields().filter(f=>f[0].includes(needle.toLowerCase().trim()))
const typeMark=t=>t=='Utf8'?'Aa':t.startsWith('Timestamp')?'◷':t=='Bool'?'◐':/Int|Float/.test(t)?'#':'{}'
const input=(id,hint)=>`<label class="findDashboard">${icon('search',14)}<input id="${id}" type="search" placeholder="${hint}" aria-label="${hint}"></label>`
const tabs=()=>`<div class="segments">${['Declared','Managed'].map((s,i)=>b(s,'group('+i+')',group==i?'on':'')).join('')}</div>`
function tree(){
 const list=tables.filter(t=>t.startsWith(prefix.trim().toLowerCase().replace(/^bifrost\./,'')))
 $('#tree').innerHTML=[...new Set(list.map(t=>t.split('.')[0]))].map(ns=>`<details open><summary>${icon('folder',14)}${ns}</summary>${list.filter(t=>t.startsWith(ns+'.')).map(t=>b(icon('table-2',14)+t.split('.')[1],`table('${t}')`,'link '+(t==table?'active':''))).join('')}</details>`).join('')||'<p>No matching tables</p>'
}
function sidebar(){
 const a=$('aside')
 a.innerHTML=a.querySelector('.org').outerHTML+b(icon('terminal',16)+'SQL Workbench','editor()','link '+(!full?'active':''))+((b(icon('table-2',16)+'Tables','full()','link '+(full?'active':''))))+'<a class="link" href="../saved/index.html?layout=c" target="_blank">'+icon('bookmark',16)+'Saved</a><div class="separator"></div>'
 if(!full&&false){a.innerHTML+='<h3>Current draft</h3><div class="link">'+icon('file-code',15)+'Model usage</div>';return}
 if(full||false){
 a.innerHTML+='<h3>Bifrost</h3>'+input('prefix','Table prefix')+'<div id="tree"></div>'
 const p=$('#prefix');p.value=prefix;p.oninput=()=>{prefix=p.value;tree()};tree()
 }
 if(!full)a.insertAdjacentHTML('beforeend','<div class="recentSchema"><h3>Recently opened</h3><div class="link">'+icon('chart-column',14)+'Checkout latency</div><div class="link">'+icon('file-code',14)+'Payment retries</div></div>')
 if(full){a.innerHTML+='<div class="separator"></div><h3>Current draft</h3>'+b(icon('file-code',15)+'Model usage','editor()','link');return}
 a.innerHTML+=`<div class="schemaTitle">${icon('table-2',14)}<strong>${table}</strong>${space}${(b(icon('maximize-2',14),'full()','sq','View table'))}</div>${input('column','Filter columns')}${tabs()}<div id="compactFields"></div>${(b('View table '+icon('arrow-up-right',14),'full()','fullLink'))}`
}
function columns(){
 const rows=visible()
 if(!rows.some(f=>f[0]==column))column=rows[0]?.[0]
 const sel=rows.find(f=>f[0]==column)
 const empty='<p class="emptyFields">No matching columns. '+b('Clear filter','clear()','mini')+'</p>'
 if(!full){
 const el=$('#compactFields');if(!el)return
 el.innerHTML=rows.map(([n,t,nullable])=>`<div class="fieldItem ${column==n?'chosen':''}">${b('<span>'+typeMark(t)+'</span><code>'+n.replaceAll('_','_<wbr>')+'</code>',`choose('${n}')`,'fieldName',n+' · '+t)}${column==n?`<div class="fieldMeta">${t} · ${nullable?'Nullable':'Required'}</div>${b(icon('plus',13)+' Insert','insert()','fieldInsert')}`:''}</div>`).join('')||empty
 return
 }
 $('#countFields').textContent=rows.length+' of '+fields().length
 $('#schemaRows').innerHTML=rows.length?`<table><thead><tr><th>Column</th><th>Type</th><th>Nullable</th></tr></thead><tbody>${rows.map(([n,t,nullable])=>`<tr class="${n==column?'chosen':''}" onclick="catalog.choose('${n}')"><td>${b('<span>'+typeMark(t)+'</span>'+n,`choose('${n}')`,'columnName')}</td><td>${t}</td><td>${nullable?'Yes':'No'}</td></tr>`).join('')}</tbody></table>`:empty
 $('#columnDetail').innerHTML=sel?`<div class="wbLine">${icon('panel-right',15)}<strong>Column</strong>${space}${b(icon('copy',15),'copy()','sq','Copy column name')}</div><div class="properties"><code>${sel[0]}</code><dl><dt>Data type</dt><dd>${sel[1]}</dd><dt>Nullable</dt><dd>${sel[2]?'Yes':'No'}</dd><dt>Source</dt><dd>${group?'Managed':'Declared'}</dd></dl><div class="toDraft">${icon('file-code',15)} Model usage</div>${b(icon('plus',15)+' Insert into draft','insert()','btn primary')}</div>`:''
}
function detail(){return `<div class="schemaHead"><div>${icon('table-2',19)}<strong>bifrost.${table}</strong><span class="statusOk">${icon('circle-check',14)} Active</span></div>${space}${b(icon('terminal',15)+' Return to draft','editor()')}</div>
 <div class="scTools">${tabs()}${input('column','Filter columns')}<span id="countFields"></span></div>
 <div class="splitFields"><div class="resultTable" id="schemaRows"></div><section id="columnDetail"></section></div>`}
function editor(){
 const example=[['assistant','gpt-4.1',1120,238,'15:29:48.173'],['support-agent','gpt-4.1-mini',825,109,'15:29:47.608'],['assistant','gpt-4.1',1678,415,'15:29:45.016'],['checkout','gpt-4.1-mini',712,93,'15:29:43.224'],['support-agent','gpt-4.1-mini',938,219,'15:29:41.730'],['assistant','gpt-4.1',1023,182,'15:29:39.005']]
 const showInput=sql.includes('gen_ai_usage_input_tokens')
 return `<div class="wbSplit wb-c" style="--edit:${sql.split('\n').length*20+68}px"><div class="wbEdit"><div class="wbLine">${icon('file-code',15)}<strong>Model usage</strong>${sql==sample?'':'Edited'}${space}${('')}</div>
 <div class="wbText"><pre id="numbers"></pre><pre id="source"></pre><textarea aria-label="SQL draft" spellcheck="false" wrap="off">${escapeText(sql)}</textarea></div></div><div id="wbDivider"></div>
 <section class="wbOut"><div class="resultbar"><strong>Results</strong>${space}<span id="outputLabel">${ran?'Illustrative output':'Previous result · Run to update'}</span></div><div class="resultTable"><table><thead><tr>${['service_name','gen_ai_request_model','gen_ai_usage_input_tokens','gen_ai_usage_output_tokens','start_time_unix_nano'].filter((_,i)=>i!=2||showInput&&ran).map(s=>'<th>'+s+'</th>').join('')}</tr></thead><tbody>${example.map(r=>'<tr>'+r.filter((_,i)=>i!=2||showInput&&ran).map(v=>'<td>'+v+'</td>').join('')+'</tr>').join('')}</tbody></table></div></section></div>`
}
function render(){
 shellDraw()
 $('#study').innerHTML='<b>Bifrost Tables</b>'+space+b('Reset example','reset()','choice')+b(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 document.querySelectorAll('nav .product').forEach((x,i)=>x.classList.toggle('on',i==6))
 const grip=$('#resize');grip.onpointerdown=e=>{grip.setPointerCapture(e.pointerId);grip.onpointermove=m=>{widths.c=Math.max(190,Math.min(340,m.clientX-56));syncWidth()};grip.onlostpointercapture=()=>grip.onpointermove=null}
 sidebar()
 const main=$('main');main.className='explore workbenchStudy schemaStudy '+(full?'dedicated':'')
 main.innerHTML=`<div class="top">${action(icon('panel-left',17),'fold()','sq','Toggle sidebar')}<span class="muted">Bifrost</span>${right}<strong>${full?'Tables':'SQL Workbench'}</strong>${space}${full?'<span class="draftNote">'+icon('file-code',14)+' Model usage · Draft</span>':'<span class="draftNote">'+icon('clock',14)+' Last 1h　 100 rows</span>'+b(icon('play',14)+' Run','run()','btn primary')}</div>`+(full?detail():editor())
 const c=$('#column');if(c){c.value=needle;c.oninput=()=>{needle=c.value;columns()};columns()}
 const t=$('textarea[aria-label="SQL draft"]')
 if(t){
 const paint=()=>{$('#numbers').textContent=sql.split('\n').map((_,i)=>i+1).join('\n');$('#source').innerHTML=escapeText(sql).replace(/\b(SELECT|AS|FROM|WHERE|AND|ORDER BY|DESC|LIMIT|CAST|IS|NOT|NULL|TIMESTAMP)\b|\$[12]|\b100\b/g,v=>`<span class="${/^[A-Z]/.test(v)?'kw':'num'}">${v}</span>`)}
 paint();t.setSelectionRange(start,end)
 t.oninput=()=>{sql=t.value;paint();ran=false;$('#outputLabel').textContent='Previous result · Run to update'}
 t.onselect=t.onkeyup=t.onclick=t.onblur=()=>{start=t.selectionStart;end=t.selectionEnd}
 t.onscroll=()=>{$('#numbers').style.transform=`translateY(-${t.scrollTop}px)`;$('#source').style.transform=`translate(-${t.scrollLeft}px,-${t.scrollTop}px)`}
 }
 $('footer').innerHTML=`<span class="pair">${icon('eye',14)} Sample data</span><span id="scMsg">${flash||'Northstar / Bifrost'}</span>${space}${full?'Schema only':'UTC'}`
}
function go(v){layout=v;full=v=='b';folded=innerWidth<=1030&&!full;flash='';render()}
function reset(){sql=sample;start=sql.indexOf('gen_ai_usage_output_tokens');end=start;table='traces.spans';prefix='';group=0;needle='gen_ai';column='gen_ai_usage_input_tokens';ran=true;go(layout)}
function insert(){
 const extra=sql==sample&&start==end&&start==sample.indexOf('gen_ai_usage_output_tokens')?',\n       ':''
 sql=sql.slice(0,start)+column+extra+sql.slice(end);start+=column.length;end=start;full=false;ran=false;flash='Inserted '+column+' · SQL has not run';if(innerWidth<=1030)folded=false;render();$('.wbText textarea').focus()
}
window.addEventListener('keydown',e=>{if(e.target.tagName=='TEXTAREA')e.stopImmediatePropagation()},true)
return {draw:render,layout:go,reset,theme:()=>{dark=!dark;render()},full:()=>{full=true;folded=false;render()},editor:()=>{full=false;folded=false;render()},table:t=>{if(t!=table){table=t;group=0;needle='';column=null};render()},group:i=>{group=i;needle='';render()},clear:()=>{needle='';render()},choose:n=>{column=n;columns()},insert,copy:async()=>{await navigator.clipboard.writeText(column);$('#scMsg').textContent='Copied '+column},run:()=>{ran=true;flash='Sample output only';render()}}
})()
draw=catalog.draw;change=catalog.layout;catalog.layout('c');catalog.reset()
