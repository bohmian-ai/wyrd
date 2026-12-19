// Interactive layout study using only local, illustrative telemetry.
const ex = (()=>{
const names=['Overview','Traces','Logs','Metrics','Browser','Dashboards']
const options=['All services','checkout','billing','inventory','support-desk','support-agent','wyrd-gateway']
const palette=['','var(--s0)','var(--s2)','var(--s1)','var(--s0)','var(--s1)','var(--s3)']
const gen=q.has('ai')
let config={layout:'b',spans:q.has('spans'),ai:gen,svc:[],op:[],error:false,env:'Production',lo:0,hi:3600,sort:'time',asc:false,index:0}
let state=config,focus=null,highlight=-1,offset=0,brush=-1,step=30,matched=[],traces=[],bins=[],sorted=[],exclude=[new Set(),new Set()],hot=null
const html=escapeText
const time=t=>[14+Math.floor(t/3600),Math.floor(t/60)%60,Math.floor(t)%60].map(n=>String(n).padStart(2,'0')).join(':')
const short=t=>time(t).slice(0,state.hi-state.lo>=1800&&t%60==0?5:8)
const dur=n=>n==null?'—':n<1000?n+' ms':(n/1000).toFixed(2)+' s'
const hex=i=>{const x=Math.imul(i+1333,2654435761);return Math.imul(x^(x>>>16),2246822519)>>>0}
const traceId=i=>[i,i+72,i+141,i+850].map(j=>hex(j).toString(16).padStart(8,'0')).join('')
const button=(s,call,css='',title='')=>action(s,'ex.'+call,css,title)
const spans=[],all=[]
function createTrace(i,t,ai,slow,err){
 const D=ai?534+hex(i*23)%1921+slow*750:108+hex(i*7)%562+slow*440
 const root=ai?['POST /support','POST /chat','POST /assist'][i%3]:['POST /checkout','GET /orders/{id}','POST /orders','GET /cart'][hex(i+17)%4]
 const tr={i,t,ai,d:D,id:traceId(i),svc:ai?4:1,name:root,list:[],env:(i%13||t>3570)?'Production':'Staging',errors:0}
 function add(parent,svc,name,at,length,kind='Internal',bad=false,op='',model='',input=null,output=null){
 const s={tr,i:tr.list.length,name,svc,kind,t:t+Math.round(at*D)/1000,d:Math.round(length*D),parent,at,err:bad,op,model,input,output,env:tr.env}
 s.id=traceId(i*17+s.i).slice(-16)
 tr.list.push(s);spans.push(s);if(bad)tr.errors++
 }
 add(-1,tr.svc,root,0,1,'Server')
 add(0,tr.svc,'SELECT orders',.02,.08,'Client');tr.list.at(-1).db='postgresql'
 if(ai){
 const m=['gpt-4.1','gpt-4.1-mini','gpt-4o'][hex(i*5)%3]
 add(0,5,'invoke_agent support',.11,.85,'Internal',false,'invoke_agent')
 add(2,5,'execute_tool policy',.13,.12,'Internal',false,'execute_tool')
 add(3,5,'GET /policy',.15,.085,'Client')
 add(2,6,'chat '+m,.28,.62,'Client',err,'chat',m,(i%17||t>3570)?340+hex(i)%2600:null,err?null:44+hex(i*7)%531)
 add(0,4,'record_ticket',.962,.026)
 }else{
 add(0,3,'GET /inventory',.12,.21,'Server')
 add(2,3,'GET stock',.15,.07,'Client');tr.list.at(-1).db='redis'
 add(0,2,'authorize_payment',.35,.55)
 add(4,2,'POST /charges',.38,err?.24:.45,'Client',err)
 if(err)add(4,2,'POST /charges',.68,.19,'Client')
 add(0,1,'orders publish',.93,.05,'Producer')
 }
 all.push(tr)
}
for(let j=0;j<120;j++){
 if(j==26)continue
 const surge=Math.exp(-((j-82)**2)/76)
 const n=6+hex(j*13)%9+Math.round(surge*11)
 for(let k=0;k<n;k++){
 const i=all.length
 createTrace(i,j*30+1+26*k/n,(j==119?k==n-2:i%4==0),Math.round(surge*2),hex(i*23)%100<5+surge*22||(j==119&&k==n-2))
 }
}
function eligible(r,except=''){
 return r.t>=state.lo&&r.t<state.hi&&(!state.ai||r.op)&&r.env==state.env&&(except=='svc'||!state.svc.length||state.svc.includes(r.svc))&&(except=='op'||!state.op.length||state.op.includes(r.op||r.name))&&(except=='error'||!state.error||r.err)
}
function prepare(){
 matched=spans.filter(r=>eligible(r))
 const groups=new Map()
 for(const r of matched){if(!groups.has(r.tr))groups.set(r.tr,[]);groups.get(r.tr).push(r)}
 traces=[...groups].map(([tr,m])=>({...tr,m}))
 step=[1,2,5,10,15,30].reduce((a,b)=>Math.abs((state.hi-state.lo)/a-120)<Math.abs((state.hi-state.lo)/b-120)?a:b)
 bins=Array.from({length:Math.ceil((state.hi-state.lo)/step)},()=>({n:0,err:0,d:[]}))
 for(const s of matched){const b=bins[Math.floor((s.t-state.lo)/step)];b.n++;b.err+=+s.err}
 for(const r of traces){const b=bins[Math.floor((r.t-state.lo)/step)];if(b)b.d.push(r.d)}
 for(const b of bins)b.p=percentile(b.d)
 sorted=[...(state.spans?matched:traces)].sort((a,b)=>((state.sort=='time'?a.t-b.t:a.d-b.d)||a.id.localeCompare(b.id))*(state.asc?1:-1))
}
function percentile(arr){return arr.length?[...arr].sort((a,b)=>a-b)[Math.ceil(arr.length*.95)-1]:null}
const expanded=new Set(['status','service','operation'])
function selected(k,v){return Array.isArray(state[k])?state[k].includes(v):state[k]==v}
function toggle(k,v){set(k,Array.isArray(state[k])?selected(k,v)?state[k].filter(x=>x!=v):[...state[k],v]:!state[k])}
function side(){
 const fields=(key,values)=>values.map(([text,v,n])=>button(`<span class="check ${selected(key,v)?'checked':''}">${selected(key,v)?icon('check',12):''}</span><span>${text}</span><b>${fmt(n)}</b>`,`toggle('${key}',${typeof v=='string'?"'"+v+"'":v})`,'link facet')).join('')
 const ops=spans.filter(r=>eligible(r,'op')).reduce((a,r)=>{let k=r.op||r.name;a[k]=(a[k]||0)+1;return a},{})
 state.op.forEach(k=>ops[k]??=0)
 const svc=options.slice(1).map((n,i)=>[n,i+1,spans.filter(r=>eligible(r,'svc')&&r.svc==i+1).length]).filter(a=>a[2]||state.svc.includes(a[1])).sort((a,b)=>b[2]-a[2])
 return `<h3>Observe</h3>${names.map((s,i)=>`<div class="link ${i==1?'active':''}">${icon(['layout-grid','waypoints','scroll-text','chart-line','panel-left','chart-column'][i])}${s}</div>`).join('')}<div class="separator"></div><details ${expanded.has('status')?'open':''} data-group=+key+><summary><h3>Span status</h3></summary>${fields('error',[['Error',true,spans.filter(r=>eligible(r,'error')&&r.err).length]])}</details><details ${expanded.has('service')?'open':''} data-group=+key+><summary><h3>Service</h3></summary>${fields('svc',svc)}</details><details ${expanded.has('operation')?'open':''} data-group=+key+><summary><h3>Operation</h3></summary>${fields('op',Object.entries(ops).sort((a,b)=>b[1]-a[1]).filter(([k],i)=>i<10||state.op.includes(k)).map(([k,n])=>[k,k,n]))}</details>`
}
function toolbar(){
 const pick=(n,i,t)=>button(icon(i,15)+t+down,`menu('${n}')`,'btn scope')
 const chip=(key,t)=>button(t+icon('x',13),`toggle('${key}',true)`,'tag')
 return `<section class="toolbar b"><div class="controls">${pick('svc','server',state.svc.length>1?state.svc.length+' services':options[state.svc[0]||0])}${pick('env','layers',state.env)}${pick('time','clock',short(state.lo)+' – '+short(state.hi)+' UTC')}${space}${state.op.length?button((state.op.length==1?state.op[0]:state.op.length+' operations')+icon('x',13),"set('op',[])",'tag'):''}${state.error?chip('error','Error'):''}${button(icon('funnel',15)+' Filters',"menu('filters')",'addfilter')}${button(icon(live?'pause':'radio',15)+(live?'Pause':'Live'),'live()','btn '+(live?'watching':''))}${button(icon('play',14)+' Run','refresh()','btn primary')}</div><div class="pad"><div class="field">${button('<span class="where">WHERE</span><span class="sql">'+(state.ai?syntax('gen_ai_operation_name IS NOT NULL'):'<span class="muted">Add a filter expression…</span>')+'</span>',"menu('where')",'expr','Choose a sample predicate')}${state.ai?button(icon('x',14),"set('ai',false)",'mini','Clear predicate'):''}</div></div></section>`
}
function plot(k,cap,value,series,max,unit){
 const points=series.map((v,i)=>v==null?'':`${!i||series[i-1]==null?'M':'L'}${((i+.5)/bins.length*1000).toFixed(2)} ${(100-v/max*100).toFixed(1)}`).join(' ')
 return `<div class="panel ${k}"><div class="metric"><span>${cap}</span><strong>${value}</strong></div><div class="plane"><div class="scale"><span>${max}${unit}</span><span>0</span></div><div class="canvas">${k=='latency'?`<svg viewBox="0 0 1000 100" preserveAspectRatio="none"><path d="${points}" vector-effect="non-scaling-stroke" stroke="currentColor" stroke-width="1.8" fill="none" stroke-linejoin="round"/></svg>`:series.map(n=>`<i style="height:${100*n/max}%"></i>`).join('')}<b class="cursor" hidden></b><div class="selection" hidden></div></div><div class="times">${[0,1,2,3,4].map(i=>`<span>${short(Math.floor(state.lo+(state.hi-state.lo)*i/4))}</span>`).join('')}</div></div></div>`
}
const nice=n=>[1,2,4,5,8,10,15,20,25,40,50,80,100,150,200,300,500].find(v=>v>=n)||n
function charts(){
 const n=matched.length,e=matched.filter(s=>s.err).length,p=percentile(traces.map(t=>t.d)),c=state.layout
 const volume=plot('volume','Matching spans',fmt(n),bins.map(b=>b.n),nice(Math.max(...bins.map(b=>b.n))),'')
 const errors=plot('errors','Span errors',fmt(e),bins.map(b=>b.err),nice(Math.max(...bins.map(b=>b.err))),'')
 const latency=plot('latency','Trace p95',dur(p),bins.map(b=>b.p==null?null:b.p/1000),nice(Math.max(...bins.map(b=>b.p/1000))),'s')
 return `<section class="signals signals-${c}">${volume}${c=='c'?`<div class="stats"><span>Span errors<b class="bad">${fmt(e)}</b></span><span>Trace p95<b>${dur(p)}</b></span></div>`:errors+latency}<div id="tooltip" hidden></div></section>`
}
const headers={time:'Start',service:'Service',name:'Operation',duration:'Duration',spans:'Spans',matched:'Matched',errors:'Errors',status:'Status',trace:'Trace ID',kind:'Kind',model:'Request model',input:'In tokens',output:'Out tokens'}
function fields(){
 const common=state.spans?['time','service','name','duration',...(state.ai?['model','input','output']:['kind']),'status','trace']:['time','service','name','duration','spans','matched','errors','trace']
 return common.filter(k=>!exclude[+state.spans].has(k))
}
const millis=r=>time(r.t)
function cells(r,k,max){
 switch(k){
 case 'time':return `<code>${millis(r)}</code>`
 case 'service':return `<span class="pair"><i class="sw" style="background:${palette[r.svc]}"></i>${options[r.svc]}</span>`
 case 'name':return `<a href="#${state.spans?r.tr.id:r.id}${state.spans?'/'+r.id:''}" class="pair">${state.spans?'<span class="glyph" style="color:'+(r.err?'var(--bad)':palette[r.svc])+'">'+icon(operationSymbol(r.kind,attributes(r),r.err),14)+'</span>':''}${r.name}</a>`
 case 'duration':return `<div class="duration"><span><i style="width:${100*r.d/max}%"></i></span>${dur(r.d)}</div>`
 case 'spans':return r.list.length
 case 'matched':return r.m.length
 case 'errors':return r.errors?`<span class="bad">${icon('circle-x',14)} ${r.errors}</span>`:'0'
 case 'trace':return `<code class="accent">${(state.spans?r.tr.id:r.id).slice(0,8)}</code>`
 case 'status':return r.err?`<span class="pair bad">${icon('circle-x',14)} Error</span>`:'<span class="muted">Unset</span>'
 case 'input':case 'output':return r[k]==null?'—':fmt(r[k])
 default:return r[k]||'—'
 }
}
function list(){
 const cols=fields(),slice=sorted.slice(state.index,state.index+50),max=Math.max(1,...slice.map(r=>r.d))
 const t=state.spans
 const title=k=>k=='name'&&!t?'Root operation':k=='service'&&!t?'Root service':headers[k]
 const group=`<div class="resultbar">${button('Traces <b>'+fmt(traces.length)+'</b>',"set('spans',false)",!t?'on':'')}${button('Spans <b>'+fmt(matched.length)+'</b>',"set('spans',true)",t?'on':'')}${space}${state.lo||state.hi!=3600?button('Reset zoom','range(0,3600)','reset'):''}<span class="muted optional">${step}s buckets</span>${button(icon('columns-2',15)+' Columns',"menu('columns')",'cols')}<span class="pair">${slice.length?state.index+1:0}–${state.index+slice.length}</span>${[-1,1].map(d=>`<button onclick="ex.turn(${d})" aria-label="${d==1?'Next':'Previous'} page" ${(d<0?state.index==0:state.index+50>=sorted.length)?'disabled':''}>${icon(d<0?'arrow-left':'arrow-right')}</button>`).join('')}</div>`
 return group+`<div class="resultTable"><table><thead><tr>${cols.map(k=>`<th class="f-${k}">${['time','duration'].includes(k)?button(title(k)+icon(state.sort==k?state.asc?'arrow-up':'arrow-down':'chevrons-up-down',14),`sort('${k}')`,state.sort==k?'accent':''):title(k)}</th>`).join('')}</tr></thead><tbody>${slice.map((r,i)=>`<tr class="${r.err||r.errors?'issue':''}" data-row="${i}">${cols.map(k=>`<td class="f-${k}">${cells(r,k,max)}</td>`).join('')}</tr>`).join('')}</tbody></table>${slice.length?'':'<p class="empty">No matching spans in this window. Change a filter or reset the time range.</p>'}</div>`
}
function attributes(r){
 return {'deployment.environment.name':r.env,...(r.db?{'db.system.name':r.db}:{}),...(r.op?{'gen_ai.operation.name':r.op}:{}),...(r.model?{'gen_ai.request.model':r.model,'gen_ai.provider.name':'openai'}:{}),...(r.input!=null?{'gen_ai.usage.input_tokens':r.input}:{}),...(r.output!=null?{'gen_ai.usage.output_tokens':r.output}:{}),...(r.err?{'error.type':'TimeoutError'}:{})}
}
function openTrace(tr,index){
 const services=[...new Set(tr.list.map(s=>s.svc))]
 return {index,id:tr.id,duration:tr.d,start:Math.round(tr.t*1000)+14*3600000,services:services.map(i=>options[i]),colors:services.map(i=>palette[i]),
 ids:tr.list.map(s=>s.id),errors:tr.list.map(s=>s.err),matches:tr.list.map(s=>matched.includes(s)),
 rows:tr.list.map(s=>[s.parent,s.name,Math.round(s.at*tr.d),s.d,services.indexOf(s.svc),s.kind,attributes(s)])}
}
function drawPage(){
 shellDraw()
 $('#study').innerHTML='<b>Explorer study</b>'+space+button('All OTel',"set('ai',false)",'choice '+(!state.ai?'picked':''))+button('GenAI only',"set('ai',true)",'choice '+(state.ai?'picked':''))+button(icon('sun')+(dark?'Light':'Dark'),'theme()','choice')
 const aside=$('aside')
 aside.innerHTML=aside.querySelector('.org').outerHTML+button(icon('search')+' Jump to…'+space+'<kbd>⌘ K</kbd>',"menu('filters')",'link finder')+side()
 aside.querySelectorAll('details').forEach(d=>d.ontoggle=()=>{if(d.isConnected)expanded[d.open?'add':'delete'](d.dataset.group)})
 if(focus){showTrace(focus);return}
 $('main').className='explore'
 $('main').innerHTML=`<div class="top">${action(icon('panel-left',17),'fold()','sq','Toggle sidebar')} <span class="muted">Observe</span> ${right} Trace explorer ${space} ${button(icon('refresh-cw',15)+' Refresh','refresh()','mini')} </div>${toolbar()}${charts()}${list()}`
 $('footer').innerHTML=`<span class="pair">${icon('eye',14)} Sample telemetry</span>Northstar / ${state.env}${space}${state.spans?'Matching spans':'Whole traces with matching spans'}　·　UTC`
 const grip=$('#resize');grip.onpointerdown=e=>{grip.setPointerCapture(e.pointerId);grip.onpointermove=ev=>{widths.c=Math.max(190,Math.min(340,ev.clientX-56));syncWidth()};grip.onlostpointercapture=()=>grip.onpointermove=null}
 if(!focus)bind()
}
function refresh(){prepare();drawPage()}
function set(key,v){focus=null;state[key]=v;state.index=0;refresh()}
function range(lo,hi){history.pushState({lo,hi},'','#range-'+lo+'-'+hi);live=false;state.lo=lo;state.hi=hi;state.index=0;refresh()}
function menuBox(key){
 const d=$('#facets')
 const entries=key=='svc'?options.map((s,i)=>[s,'svc',i]):key=='env'?['Production','Staging'].map(s=>[s,'env',s]):key=='time'?[['Last hour','period',0],['Last 30 minutes','period',1800],['Last 10 minutes','period',3000]]:key=='where'?[['All spans','ai',false],['gen_ai_operation_name IS NOT NULL','ai',true]]:[['Errors only','error',!state.error],...Array.from(new Set(spans.filter(r=>eligible(r,'op')).map(s=>s.op||s.name))).map(s=>[s,'op',s])]
 const close=()=>d.close()
 d.innerHTML='<div class="line"><b>'+({svc:'Service',env:'Environment',time:'Time range',where:'Sample WHERE predicates',columns:'Visible columns',filters:'Span filters'})[key]+'</b>'+space+action(icon('x'),'this.closest(\'dialog\').close()','mini')+'</div>'
 if(key=='columns'){
 const e=exclude[+state.spans],saved=[...e];e.clear();const keys=fields();saved.forEach(k=>e.add(k))
 keys.forEach(k=>{const b=document.createElement('button');b.className='link';b.disabled=['name','time'].includes(k);b.innerHTML=icon(e.has(k)?'square':'check')+headers[k];b.onclick=()=>{if(e.has(k))e.delete(k);else e.add(k);b.innerHTML=icon(e.has(k)?'square':'check')+headers[k];drawPage()};d.append(b)})
 }else entries.forEach(([s,k,v])=>{const b=document.createElement('button');b.className='link';b.textContent=s;b.onclick=()=>{close();if(k=='period')range(v,3600);else if(k=='op')toggle(k,v);else if(k=='svc')set(k,v?[v]:[]);else set(k,v)};d.append(b)})
 d.showModal()
}
function inspect(k,x){
 const b=bins[k];if(!b)return
 const el=$('#tooltip');el.hidden=false
 el.innerHTML=`<b>${time(state.lo+k*step)} – ${time(Math.min(state.hi,state.lo+(k+1)*step))} UTC</b><p>Matching spans ${b.n}</p><p>Span errors ${b.err}</p><p>Trace p95 ${dur(b.p)}</p>`
 el.style.left=Math.max(5,Math.min($('.signals').clientWidth-219,x-$('.signals').getBoundingClientRect().left+(x>innerWidth*.69?-220:16)))+'px'
 document.querySelectorAll('.canvas').forEach(c=>{const line=c.querySelector('.cursor');line.hidden=false;line.style.left=(k+.5)*100/bins.length+'%'})
}
function bind(){
 const area=$('.resultTable')
 area.querySelectorAll('tbody tr').forEach(tr=>{
  const obj=sorted[state.index+Number(tr.dataset.row)]
  tr.onclick=e=>{if(e.metaKey||e.ctrlKey||e.shiftKey)return;e.preventDefault();focus=openTrace(state.spans?obj.tr:obj,state.spans?obj.i:0);offset=area.scrollTop;highlight=Number(tr.dataset.row);history.pushState({open:true},'',tr.querySelector('a').hash);drawPage()}
  tr.querySelectorAll('td').forEach(td=>td.title=td.innerText)
 })
 document.querySelectorAll('.canvas').forEach(c=>{
  const pos=e=>Math.max(0,Math.min(bins.length-1,Math.floor((e.clientX-c.getBoundingClientRect().left)/c.clientWidth*bins.length)))
  c.onpointermove=e=>{const k=pos(e);if(brush<0)inspect(k,e.clientX);else document.querySelectorAll('.selection').forEach(b=>{b.hidden=false;b.style.left=100*Math.min(k,brush)/bins.length+'%';b.style.width=100*(1+Math.abs(k-brush))/bins.length+'%'})}
  c.onpointerdown=e=>{brush=pos(e);c.setPointerCapture(e.pointerId);$('#tooltip').hidden=true}
  c.onpointerup=e=>{if(brush<0)return;let a=brush,b=pos(e);brush=-1;if(a!=b)range(state.lo+Math.min(a,b)*step,Math.min(state.hi,state.lo+(Math.max(a,b)+1)*step))}
  c.onpointerleave=()=>{$('#tooltip').hidden=true;document.querySelectorAll('.cursor').forEach(b=>b.hidden=true)}
 })
}
window.onpopstate=()=>{if(focus){focus=null;drawPage();$('.resultTable').scrollTop=offset;$('.resultTable tr[data-row="'+highlight+'"] a')?.focus({preventScroll:true})}else{state.lo=history.state?.lo||0;state.hi=history.state?.hi||3600;state.index=0;refresh()}}
page='trace';variant='c'
return {init:refresh,draw:drawPage,set,range,refresh,layout:v=>{state.layout=v;drawPage()},theme:()=>{dark=!dark;drawPage()},menu:menuBox,toggle,live:()=>{live=!live;drawPage()},turn:d=>{state.index+=d*50;drawPage()},sort:k=>{state.asc=k==state.sort?!state.asc:false;state.sort=k;state.index=0;refresh()},back:()=>history.back()}
})()
draw=ex.draw
change=ex.layout
ex.init()
