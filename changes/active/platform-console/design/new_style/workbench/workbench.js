// Design study. All layouts share the same offline result fixture.
const bench=(()=>{
 page='trace';variant='c'
 const b=(label,fn,cls='btn',hint='')=>action(label,'bench.'+fn,cls,hint)
 let layout='c',tab=0,selected=-1,focus='',height=0,expanded=true,running=false
 let dock=localStorage.getItem('wyrd-study-dock')=='below'?'below':'right'
 const sample=`SELECT service_name, name AS operation, service_version,
       deployment_environment, count(*) AS spans,
       count(*) FILTER (WHERE status_code = 2) AS errors,
       approx_percentile_cont(duration_nano, 0.50) / 1e6 AS p50_ms,
       approx_percentile_cont(duration_nano, 0.95) / 1e6 AS p95_ms,
       approx_percentile_cont(duration_nano, 0.99) / 1e6 AS p99_ms,
       max(duration_nano) / 1e6 AS max_ms
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= CAST($1 AS TIMESTAMP)
  AND start_time_unix_nano <  CAST($2 AS TIMESTAMP)
GROUP BY service_name, name, service_version, deployment_environment
ORDER BY p95_ms DESC`
 let sql=sample,range='1h',limit='1000'
 const fields='service_name operation service_version deployment_environment spans errors p50_ms p95_ms p99_ms max_ms'.split(' ')
 const data=['assistant|chat.completions','checkout|POST /checkout','retrieval|vector.search','payments|authorize','orders|POST /orders','gateway|POST /v1/chat','inventory|reserve_items','shipping|quote','catalog|GET /products/:id','policy|check_refund','accounts|user.lookup','search|rerank','cart|update_quantity','notifications|email.send','billing|create_invoice','auth|verify_session','storage|blob.read','cache|redis.get','router|dispatch','worker|ack'].map((s,i)=>{
 const p=[2840,1942,1088,846,731,690,518,477,370,306,271,214,145,128,103,89,73,41,17,8][i]
 return [...s.split('|'),i==4?null:['2.8.1','1.14.0','4.2.3','3.6.0'][i%4],i%6==5?'staging':'production',[1340,8642,2411,7710,4216,6139,9081,3152,17492,982][i%10]+i*3,[12,46,0,19,2,0,6,1,0,4][i%10],...[.24+i%4*.07,1,1.26+i%5*.14,2.2+i%3*.23].map(n=>(n*p).toFixed(1))]})
 const cols='service_name name service_version deployment_environment status_code duration_nano start_time_unix_nano end_time_unix_nano trace_id span_id parent_span_id kind attributes events links gen_ai_operation_name gen_ai_request_model'.split(' ')
 const highlight=()=>escapeText(sql).replace(/\b(SELECT|AS|FROM|WHERE|AND|GROUP BY|ORDER BY|DESC|FILTER|TIMESTAMP|count|approx_percentile_cont|max|CAST)\b|\$[12]|\b\d+(?:\.\d+|e6)?\b/g,t=>`<span class="${/^[\d$]/.test(t)?'num':/^[a-z]/.test(t)?'func':'kw'}">${t}</span>`)
 const value=v=>v===null?'<i>NULL</i>':typeof v=='number'?v.toLocaleString('en-US'):v
 function schema(){return `<div class="link active">${icon('terminal')}SQL Workbench</div><div class="separator"></div><h3>Schema</h3><label class="wbSearch">${icon('search',14)}<input placeholder="Find a column" aria-label="Find a column" oninput="bench.search(this.value)"></label>
 <div class="link">${down}${icon('database',15)}Bifrost</div>${b((expanded?down:right)+icon('table-2',15)+'traces.spans','expand()','link wbTable')}
 <div class="wbCols" ${expanded?'':'hidden'}>${cols.map((c,i)=>`<div title="${c}"><small>${i<4||i>14?'Aa':i==6||i==7?'◷':i>=12?'{}':'#'}</small>${c}</div>`).join('')}</div>
 <div class="separator"></div><h3>Examples</h3>${b(icon('file-code',15)+'Span latency','reset()','link','Restore sample SQL')}`}
 const dropdown=(key,values,v)=>`<select class="btn" aria-label="${key}" onchange="bench.option('${key}',this.value)">${values.map(n=>`<option value="${n}" ${v==n?'selected':''}>${key=='Range'?'Last '+n:Number(n).toLocaleString('en-US')+' rows'}</option>`).join('')}</select>`
 const max=k=>(b(icon(focus?'rows-3':'maximize-2',15),`maximize('${k}')`,'sq',focus?'Restore split':'Expand '+k))
 function editor(){return `<section class="wbEdit"><div class="wbLine">${icon('file-code',15)}<strong>Span latency</strong><span id="wbDirty">${sql==sample?'':'Edited'}</span>${space}${b(icon('copy',15),'copy()','sq','Copy SQL')}${max('editor')}</div><div class="wbText"><pre id="numbers"></pre><pre id="source"></pre><textarea aria-label="SQL editor" spellcheck="false" wrap="off">${escapeText(sql)}</textarea></div></section>`}
 function grid(){return `<div class="resultTable"><table><thead><tr><th>#</th>${fields.map((f,i)=>'<th>'+f+(i==7?' ↓':'')+'</th>').join('')}</tr></thead><tbody>${data.map((r,i)=>`<tr class="${selected==i?'picked':''}" onclick="if(!event.target.closest('button'))bench.row(${i})"><td>${i+1}</td>${r.map((v,j)=>'<td>'+(j==0?b(v,`row(${i})`,'wbName'):value(v))+'</td>').join('')}</tr>`).join('')}</tbody></table></div>`}
 function details(labels,values){return `<dl>${labels.map((k,i)=>'<dt>'+k+'</dt><dd>'+value(values[i])+'</dd>').join('')}</dl>`}
 function inspector(){return `<section class="wbRow"><div class="wbLine"><strong>Row ${selected+1}</strong>${space}${['right','below'].map((k,i)=>b(icon(i?'panel-bottom':'panel-right',15),`dock('${k}')`,'sq '+(k==dock?'active':''),'Dock '+k)).join('')}${b(icon('x',16),'row(-1)','sq','Close row')}</div>${details(fields,data[selected])}</section>`}
 function results(){return `<section class="wbOut"><div class="resultbar">${['Results','Chart','Details','Profile'].map((t,i)=>b(t+(i?'':' <b>20</b>'),`tab(${i})`,tab==i?'on':'')).join('')}${space}<span class="wbTime">${icon('circle-check',14)} 184 ms</span>${b(icon('download',15),'csv()','sq','Download sample CSV')}${max('results')}</div>
 ${tab==0?`<div class="wbGrid ${dock}">${grid()}${selected<0?'':inspector()}</div>`:tab==1?`<div class="wbChart"><strong>p95 latency by service</strong> · ms${data.map(r=>`<div><span>${r[0]}</span><em style="width:${r[7]/38}%"></em>${r[7]}</div>`).join('')}</div>`:tab==2?details(['Source','Rows','Columns','Elapsed','Range','Limit'],['bifrost.traces.spans',20,10,'184 ms','Last '+range,Number(limit)]):details(['Sample plan','Scan','Aggregate','Sort'],['Span latency','122 ms','55 ms','7 ms'])}</section>`}
 function render(){
 shellDraw()
 $('#study').innerHTML='<b>SQL Workbench</b>'+space+b('Inspect row','inspect()','choice')+b(icon('sun')+(dark?'Light':'Dark'),'theme()','choice')
 const a=$('aside');a.innerHTML=a.querySelector('.org').outerHTML+schema()
 document.querySelectorAll('nav .product').forEach((x,i)=>x.classList.toggle('on',i==6))
 const grip=$('#resize')
 grip.onpointerdown=e=>{grip.setPointerCapture(e.pointerId);grip.onpointermove=m=>{widths.c=Math.max(190,Math.min(340,m.clientX-56));syncWidth()};grip.onlostpointercapture=()=>grip.onpointermove=null}
 const main=$('main');main.className='explore workbenchStudy'
 main.innerHTML=`<div class="top"><div class="crumb">${action(icon('panel-left',17),'fold()','sq','Toggle schema')}<span class="muted">Bifrost</span>${right}<strong>SQL Workbench</strong></div>${space}${dropdown('Range',['15m','1h','6h','24h','7d'],range)}${dropdown('Limit',[100,1000,10000],limit)}${b(icon(running?'square':'play',15)+(running?'Cancel':'Run <small>⌘ ↵</small>'),'run()','btn primary')}</div>
 <div class="wbSplit wb-${layout} ${focus?'solo':''}">${focus=='results'?'':editor()}${focus?'':'<div id="wbDivider"></div>'}${focus=='editor'?'':results()}</div>`
 $('footer').innerHTML=`<span class="pair">${icon('eye',14)} Sample results</span><span id="wbMsg">${sql==sample?'Bifrost · traces.spans':'Edited SQL · original sample shown'}</span>${space}UTC`
 const t=$('.wbText textarea')
 if(t){
 t.oninput=()=>{sql=t.value;$('#numbers').textContent=sql.split('\n').map((_,i)=>i+1).join('\n');$('#source').innerHTML=highlight();$('#wbDirty').textContent=sql==sample?'':'Edited';size()}
 t.onscroll=()=>{$('#numbers').style.transform=`translateY(-${t.scrollTop}px)`;$('#source').style.transform=`translate(-${t.scrollLeft}px,-${t.scrollTop}px)`};t.oninput()
 }
 const g=$('#wbDivider')
 if(g&&true){
 g.title='Drag to resize · double-click to fit SQL'
 g.ondblclick=()=>{height=0;size()}
 g.onpointerdown=e=>{g.setPointerCapture(e.pointerId);g.onpointermove=m=>{height=m.clientY-$('.wbSplit').getBoundingClientRect().top;size()};g.onlostpointercapture=()=>g.onpointermove=null}
 }
 }
 function size(){$('.wbSplit').style.setProperty('--edit',(height||sql.split('\n').length*20+68)+'px')}
 let timer
 function run(){clearTimeout(timer);running=!running;render();if(running)timer=setTimeout(()=>{running=false;tab=0;focus='';selected=-1;render();$('#wbMsg').textContent='Preview only · sample rows shown'},620)}
 window.addEventListener('keydown',e=>{if(e.target.tagName=='TEXTAREA'){e.stopImmediatePropagation();if((e.metaKey||e.ctrlKey)&&e.key=='Enter'){e.preventDefault();run()}}},true)
 return {draw:render,layout:v=>{layout=v;focus='';render()},theme:()=>{dark=!dark;render()},option:(k,v)=>{if(k=='Range')range=v;else limit=v},row:i=>{const el=$('.resultTable'),y=el.scrollTop,x=el.scrollLeft;selected=i;render();$('.resultTable').scrollTo(x,y)},inspect:()=>{tab=0;focus='';selected=1;render()},dock:k=>{dock=k;localStorage.setItem('wyrd-study-dock',k);render()},tab:i=>{tab=i;render()},maximize:k=>{focus=focus?'':k;render()},expand:()=>{expanded=!expanded;render()},search:s=>{$('.wbCols').hidden=false;document.querySelectorAll('.wbCols div').forEach(d=>d.hidden=!d.title.includes(s.toLowerCase()))},reset:()=>{sql=sample;height=0;focus='';render()},run,copy:async()=>{await navigator.clipboard.writeText(sql);$('#wbMsg').textContent='SQL copied'},csv:()=>{const a=document.createElement('a');a.download='span-latency-sample.csv';a.href='data:text/csv;charset=utf-8,'+encodeURIComponent([fields,...data].map(r=>r.join(',')).join('\n'));a.click()}}
})()
draw=bench.draw;change=bench.layout;draw()
