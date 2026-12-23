// Local design study. All records and trace relationships are illustrative.
const logs=(()=>{
page='trace';variant='c'
const services=['checkout','inventory','billing','events','support-agent','wyrd-gateway']
const levels=['Debug','Info','Warn','Error'], severity=[5,9,13,17], glyphs=['terminal','circle-dot','triangle-alert','circle-x']
let layout=(q.get('layout')==='c'?'c':q.get('layout')==='b'?'b':preferredDock()),picked=q.has('closed')?null:3,tab='Attributes',wrap=false,asc=false,start=0,from=0,to=3600000,where=false,env='Production',trace=null,scroll=0
function preferredDock(){try{return localStorage.getItem('wyrd-study-dock')=='below'?'c':'b'}catch{return 'b'}}
const filters={service:[],level:[]},visible=new Set(['Service','Level']),expanded=new Set(['service','level'])
const b=(label,code,cls='',tip='')=>action(label,'logs.'+code,cls,tip)
const sample=[
 [46557,0,1,'POST /checkout returned 200 in 557 ms',0],
 [46543,3,1,'Published order.created to orders',10],
 [46481,2,1,'Payment authorized on retry · HTTP 201',7],
 [46328,2,3,'POST /v1/charges timed out after 180 ms',6],
 [46138,2,0,'Authorizing payment for order #88213',5],
 [46127,1,1,'Stock reserved for 3 items',3],
 [46037,0,0,'Loaded order #88213 from orders',2],
 [46003,0,1,'Validating cart for checkout',1],
 [45507,5,1,'chat gpt-4.1 completed · 861 input tokens, 181 output tokens'],
 [44402,4,2,'Policy tool response missing an optional field'],
 [44104,4,1,'Support agent started a new conversation'],
 [43420,1,0,'Cache hit for stock lookup'],
 [42401,3,1,'Flushed 42 events to the orders topic'],
 [41933,0,1,'GET /orders/88212 returned 200 in 49 ms'],
 [41206,2,2,'Retrying upstream request in 250 ms'],
 [40082,2,3,'Unable to reach payment provider before the request deadline'],
 [39550,5,1,'Completed streaming response for support-agent']]
const all=sample.map(([t,service,level,msg,span],id)=>({id,t:3540000+t,service,level,msg,span,env:'Production'}))
const random=i=>{let v=Math.imul(2654435761,i+17);return (Math.imul(v^(v>>>15),2246822519)>>>0)/4294967296}
for(let i=0;i<4800;i++){
 const t=Math.floor(random(i)*3579000),surge=Math.exp(-(((t-2480000)/164000)**2))
 if(i>3810&&random(i+57)>surge)continue
 const n=random(i+30000),level=n<.022+surge*.24?3:n<.11+surge*.27?2:n<.84?1:0
 const service=level==3?2:Math.floor(random(i+40000)*6)
 const msg=['Cache lookup completed in 3 ms',['Validated checkout request','Updated inventory snapshot','Payment accepted by provider','Published order.created','Policy lookup completed','Model call completed'][service],'Retry scheduled after upstream throttling','Connection to payments.internal timed out while waiting for response headers'][level]
 all.push({id:i+17,t,level,service,msg,env:i%12?'Production':'Staging'})
}
const clock=(ms,len=12)=>new Date(14*3600000+ms).toISOString().slice(11,11+len)
const mark=n=>`<span class="sev l${n}">${icon(glyphs[n],14)}${levels[n]}</span>`
function passes(r,omit){
 return r.env==env&&r.t>=from&&r.t<to&&(!where||r.level>=2)&&Object.keys(filters).every(k=>k==omit||!filters[k].length||filters[k].includes(r[k]))
}
let rows=[],record=null
function facetsFor(k,title,values){
 return `<details data-key="${k}" ${expanded.has(k)?'open':''}><summary><h3>${title}</h3></summary>${values.map((v,i)=>{
 const on=filters[k].includes(i)
 return b(`<span class="check ${on?'checked':''}">${on?icon('check',12):''}</span><span>${k=='level'?mark(i):v}</span><b>${fmt(all.filter(r=>passes(r,k)&&r[k]==i).length)}</b>`,`filter('${k}',${i})`,'link facet')
 }).reverse().join('')}</details>`
}
function toolbar(){
 const scope=(ic,text,k)=>b(icon(ic,15)+text+down,`menu('${k}')`,'btn scope')
 let svc=filters.service
 return `<section class="toolbar b"><div class="controls">${scope('server',svc.length>1?svc.length+' services':svc.length?services[svc[0]]:'All services','Service')}${scope('layers',env,'Environment')}${scope('clock',clock(from,5)+' – '+clock(to,5)+' UTC','Range')}${space}${filters.level.length?b(filters.level.map(i=>levels[i]).join(', ')+icon('x',13),"clear('level')",'tag'):''}${b(icon('funnel',15)+' Filters',"menu('Level')",'addfilter')}${b(icon(live?'pause':'radio',15)+(live?'Pause':'Live'),'live()','btn')}${b(icon('play',14)+' Run','refresh()','btn primary')}</div>
 <div class="pad"><div class="field">${b('<span class="where">WHERE</span><span class="sql">'+(where?'severity_number &gt;= 13':'<span class="muted">Add a filter expression…</span>')+'</span>',"menu('WHERE')",'expr')}${where?b(icon('x',14),'where(false)','mini'):''}</div></div></section>`
}
function chart(){
 const bins=Array.from({length:90},()=>[0,0,0,0])
 for(const r of rows)bins[Math.floor(90*(r.t-from)/(to-from))][r.level]++
 const max=Math.max(10,Math.ceil(Math.max(...bins.map(a=>a.reduce((x,y)=>x+y)))/10)*10)
 return `<div class="logchart"><div class="legend"><strong>${fmt(rows.length)} logs</strong>${space}${levels.map((n,i)=>`<span><i class="l${i}"></i>${n} ${fmt(rows.filter(r=>r.level==i).length)}</span>`).join('')}</div><div class="plane"><div class="scale"><span>${max}</span><span>0</span></div><div class="canvas">${bins.map((a,i)=>`<div title="${clock(from+i*(to-from)/90,8)} UTC · ${a.map((n,k)=>n+' '+levels[k]).join(' · ')}">${a.map((n,k)=>`<i class="l${k}" style="height:${100*n/max}%"></i>`).join('')}</div>`).join('')}<div class="selection" hidden></div></div><div class="times">${[0,1,2,3,4,5,6].map(i=>'<span>'+clock(from+(to-from)*i/6,5)+'</span>').join('')}</div></div></div>`
}
const trId='5bb5611d8f435af8b6b890be74b89100'
const spanId=i=>(0x41d852a0+i*761).toString(16)+(0x83ac1756+i*7103).toString(16)
function inspector(){
 const r=record,linked=r.span!=null
 const attrs=r.id==3?{'error.type':'TimeoutError','http.request.method':'POST','server.address':'payments.internal','http.request.resend_count':0,'order.id':'88213'}:linked?{...classic[r.span][6],'order.id':'88213'}:{'log.logger':services[r.service]+'.worker'}
 const resource={'service.name':services[r.service],'deployment.environment.name':env,'service.version':'1.8.4'}
 const raw={timestamp:'2026-12-17T'+clock(r.t)+'Z',severity_text:levels[r.level].toUpperCase(),severity_number:severity[r.level],body:r.msg,attributes:attrs,resource,...(linked?{trace_id:trId,span_id:spanId(r.span)}:{})}
 return `<article class="logdetail"><div class="dhead">${mark(r.level)}<b>${services[r.service]}</b>${space}${['a','b','c'].filter(x=>x!=layout&&x!='a').map(x=>b(icon(x=='c'?'panel-bottom':'panel-right',16),`dock('${x}')`,'mini',x=='c'?'Dock below':'Dock right')).join('')}${b(icon('x',16),'open(null)','mini','Close record')}</div>
 <div class="dmsg"><code>${r.msg}</code><span>17 Dec 2026 · ${clock(r.t)} UTC</span></div>
 <div class="spanTabs">${['Attributes','Resource','Raw'].map(t=>b(t,`tab('${t}')`,t==tab?'chosen':'')).join('')}</div>
 <div class="dcontent">${tab=='Raw'?'<pre>'+JSON.stringify(raw,null,2)+'</pre>':`<section>${kv(tab=='Attributes'?attrs:resource)}</section>${linked?`<section class="context"><h3>Trace context</h3>${b(icon('waypoints',15)+' POST /checkout'+space+icon('arrow-up-right',15),'trace()','gothere','Open linked span')}<span>Trace　<code>${trId.slice(0,8)}…</code>　 Span　<code>${spanId(r.span)}</code></span></section>`:''}`}</div></article>`
}
function table(){
 const slice=rows.slice(start,start+50),svc=visible.has('Service'),lev=visible.has('Level')
 return `<div class="resultTable ${wrap?'wrapped':''}"><table><thead><tr><th class="lt">${b('Time'+icon(asc?'arrow-up':'arrow-down',14),'sort()','accent')}</th>${lev?'<th class="ll">Level</th>':''}${svc?'<th class="ls">Service</th>':''}<th>Message</th><th class="lid">Trace</th></tr></thead><tbody>${slice.map(r=>`<tr class="entry ${r==record?'current':''} ${r.level==3?'issue':''}" onclick="logs.open(${r.id})"><td><code>${clock(r.t)}</code></td>${lev?'<td>'+mark(r.level)+'</td>':''}${svc?'<td>'+services[r.service]+'</td>':''}<td><button title="${r.msg}"><small>${clock(r.t)}　${services[r.service]}</small>${r.msg}</button></td><td>${r.span==null?'':b(icon('waypoints',15),'link(event,'+r.id+')','mini','Open linked span')}</td></tr>${false&&r==record?`<tr><td class="expanded" colspan="${3+svc+lev}">${inspector()}</td></tr>`:''}`).join('')}</tbody></table>${!slice.length?'<p class="empty">No logs match these filters.</p>':''}</div>`
}
function render(){
 shellDraw()
 $('#study').innerHTML='<b>Logs study</b>'+space+b(record?'Close record':'Inspect timeout','sample()','choice')+b(icon('sun')+(dark?'Light':'Dark'),'theme()','choice')
 const a=$('aside')
 a.querySelector('.active')?.classList.remove('active')
 const link=[...a.querySelectorAll('.link')].find(el=>el.textContent.trim()==(trace?'Traces':'Logs'))
 link?.classList.add('active')
 a.innerHTML=a.innerHTML.split('<h3>Recent</h3>')[0]+(trace?'':'<div class="separator"></div>'+facetsFor('level','Severity',levels)+facetsFor('service','Service',services))
 a.querySelectorAll('details').forEach(d=>d.ontoggle=()=>{if(d.isConnected)expanded[d.open?'add':'delete'](d.dataset.key)})
 const grip=$('#resize');grip.onpointerdown=e=>{grip.setPointerCapture(e.pointerId);grip.onpointermove=m=>{widths.c=Math.max(190,Math.min(340,m.clientX-56));syncWidth()};grip.onlostpointercapture=()=>grip.onpointermove=null}
 if(trace){showTrace(trace);$('.traceTitle').innerHTML=$('.traceTitle').innerHTML.replace('1 errors','1 error');return}
 const main=$('main')
 main.className='explore logpage'
 main.innerHTML=`<div class="top">${action(icon('panel-left',17),'fold()','sq','Toggle sidebar')}<span class="muted">Observe</span>${right}Logs${space}${b(icon('refresh-cw',15)+' Refresh','refresh()','mini')}</div>${toolbar()}${chart()}
 <div class="resultbar"><strong>Records</strong>${from||to!=3600000?b('Reset zoom','range(0,3600000)','reset'):''}${space}${b(icon('align-left',15)+' Wrap','wrap()',wrap?'on':'')}${b(icon('columns-2',15)+' Columns',"menu('Columns')",'cols')}<span>${rows.length?start+1:0}–${Math.min(start+50,rows.length)}</span>${[-1,1].map(i=>`<button onclick="logs.turn(${i})" ${i<0?!start?'disabled':'':start+50>=rows.length?'disabled':''}>${icon(i<0?'arrow-left':'arrow-right')}</button>`).join('')}</div>
 <div class="logwork ${record?'dock'+layout:'none'}">${table()}${record&&true?'<div id="splitter"></div>'+inspector():''}</div>`
 $('footer').innerHTML=`<span class="pair">${icon('eye',14)} Sample telemetry</span>Northstar / ${env}${space}Newest ${asc?'last':'first'}　·　UTC`
 $('.resultTable').scrollTop=scroll
 const entry=$('.entry.current')
 if(entry&&innerWidth<740)$('.resultTable').scrollTop=entry.offsetTop-90
 const split=$('#splitter')
 if(split)split.onpointerdown=e=>{const w=$('.logwork'),rect=w.getBoundingClientRect();split.setPointerCapture(e.pointerId);split.onpointermove=m=>w.style.setProperty('--size',Math.max(28,Math.min(68,100*(layout=='b'?(rect.right-m.clientX)/rect.width:(rect.bottom-m.clientY)/rect.height)))+'%');split.onlostpointercapture=()=>split.onpointermove=null}
 const c=$('.canvas'),sel=c.querySelector('.selection')
 const pos=e=>Math.max(0,Math.min(1,(e.clientX-c.getBoundingClientRect().left)/c.clientWidth))
 c.onpointerdown=e=>{const x=pos(e);c.setPointerCapture(e.pointerId);c.onpointermove=m=>{sel.hidden=false;sel.style.left=100*Math.min(pos(m),x)+'%';sel.style.width=100*Math.abs(pos(m)-x)+'%'};c.onpointerup=m=>{const y=pos(m);c.onpointermove=null;sel.hidden=true;if(Math.abs(y-x)>.03)range(Math.floor(from+Math.min(x,y)*(to-from)),Math.ceil(from+Math.max(x,y)*(to-from)))}}
}
function drawPage(){
 if($('.resultTable'))scroll=$('.resultTable').scrollTop
 rows=all.filter(r=>passes(r)).sort((a,b)=>asc?a.t-b.t:b.t-a.t)
 record=rows.find(r=>r.id===picked)
 render()
}
function reset(){start=0;picked=null;trace=null;if($('.resultTable'))$('.resultTable').scrollTop=0;drawPage()}
function range(a,z){from=a;to=z;live=false;reset()}
function open(id){picked=picked==id?null:id;tab='Attributes';drawPage()}
function filter(k,i){filters[k]=filters[k].includes(i)?filters[k].filter(v=>v!=i):[...filters[k],i];reset()}
function goTrace(){
 trace={rows:classic,index:record.span,id:trId,start:53986000,duration:557,services:services.slice(0,4),ids:classic.map((_,i)=>spanId(i)),errors:classic.map((_,i)=>i==6),matches:classic.map((_,i)=>i==record.span),colors:[0,1,2,3].map(i=>'var(--s'+i+')')}
 history.pushState({},'','#'+trId+'/'+spanId(record.span));drawPage()
}
window.onpopstate=()=>{trace=null;drawPage()}
function menu(k){
 const d=$('#facets')
 d.innerHTML='<div class="line"><b>'+k+'</b>'+space+action(icon('x'),'this.closest(\'dialog\').close()','mini')+'</div>'
 const choices={Service:services,Level:levels,Range:['Last hour','Last 30 minutes','Last 10 minutes'],WHERE:['All logs','severity_number >= 13'],Environment:['Production','Staging'],Columns:['Service','Level']}
 choices[k].forEach((t,i)=>{
 const el=document.createElement('button');el.className='link'
 const key=k.toLowerCase()
 const tick=()=>el.innerHTML=icon((k=='Columns'?visible.has(t):filters[key]?.includes(i))?'check':'square',15)+t
 tick();el.onclick=()=>{if(k=='Columns'){visible.has(t)?visible.delete(t):visible.add(t);tick();drawPage();return}
 d.close();if(filters[key])filter(key,i);else if(k=='Range')range([0,1800000,3000000][i],3600000);else{if(k=='WHERE')where=!!i;else env=t;reset()}}
 d.append(el)
 });d.showModal()
}
return {draw:drawPage,open,dock:v=>{try{localStorage.setItem('wyrd-study-dock',v=='c'?'below':'right')}catch{}logs.layout(v)},layout:v=>{layout=v;drawPage();$('.entry.current')?.scrollIntoView({block:'nearest'})},filter,clear:k=>{filters[k]=[];reset()},refresh:drawPage,menu,range,where:v=>{where=v;reset()},sort:()=>{asc=!asc;reset()},turn:d=>{start+=d*50;picked=null;$('.resultTable').scrollTop=0;drawPage()},tab:v=>{tab=v;drawPage()},theme:()=>{dark=!dark;drawPage()},wrap:()=>{wrap=!wrap;drawPage()},live:()=>{live=!live;drawPage()},trace:goTrace,link:(e,i)=>{e.stopPropagation();picked=i;record=all.find(r=>r.id==i);goTrace()},sample:()=>{if(record)open(null);else{env='Production';where=false;filters.level=[];filters.service=[];asc=false;range(0,3600000);open(3)}}}
})()
draw=logs.draw
change=logs.layout
draw()
