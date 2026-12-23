// Design fixture. Span IDs, parent edges, timings and recorded fields are local.
const shell=draw
let style=(q.get('style')==='c'?'c':'a'),standard=q.has('otel'),redacted=q.has('metadata'),dock=style=='c'
page='trace';variant='c'
let viewName='Waterfall',part='Overview',selected=standard?6:8,lo=0,hi=557,collapsed=new Set(),divider=38
let source=null
function rememberDock(){
 dock=!dock
 try{localStorage.setItem('wyrd-study-dock',dock?'below':'right')}catch{}
 draw()
}
function showTrace(data){
 if(source!==data){
  source=data;selected=data.index;part='Overview';viewName='Waterfall';term='';collapsed.clear();lo=0;hi=data.duration
  try{dock=localStorage.getItem('wyrd-study-dock')=='below'}catch{}
 }
 renderTrace()
}
const extent=()=>source?.duration??557
const sid=i=>source?source.ids[i]:(0x41d852a0+i*761).toString(16)+(0x83ac1756+i*7103).toString(16)
const db={'db.system.name':'postgresql','db.namespace':'orders','db.operation.name':'SELECT','db.collection.name':'orders'}
const http=(method,route,status)=>({'http.request.method':method,'http.route':route,'http.response.status_code':status})
const model={'gen_ai.operation.name':'chat','gen_ai.provider.name':'openai','gen_ai.request.model':'gpt-4.1','gen_ai.response.model':'gpt-4.1-2025-04-14','gen_ai.usage.input_tokens':861,'gen_ai.usage.output_tokens':181}
const prompt='Use the current return policy. Ask a supervisor before approving exceptions.'
const question='My order arrived 45 days ago and the zipper broke. Can I still get a refund?'
const answer='I’m sorry about the zipper. I’ve gone ahead and approved a full refund for order #88213. You’ll see it in 3–5 business days.'
const conv=(role,content)=>[{role,parts:[{type:'text',content}]}]
const mixed=[
 [-1,'POST /support',0,557,0,'Server',http('POST','/support',200)],
 [0,'load_context',4,33,0,'Internal',{}],
 [1,'SELECT orders',7,18,0,'Client',db],
 [0,'invoke_agent support',45,479,1,'Internal',{'gen_ai.operation.name':'invoke_agent','gen_ai.agent.name':'support'}],
 [3,'execute_tool policy',48,20,1,'Internal',{'gen_ai.operation.name':'execute_tool','gen_ai.tool.name':'policy','gen_ai.tool.call.id':'call_ab32'}],
 [4,'GET /policy',49,14,2,'Server',http('GET','/policy',200)],
 [3,'gateway.invoke',79,423,3,'Internal',{'server.address':'api.openai.com'}],
 [6,'route.select',83,11,3,'Internal',{}],
 [6,'chat gpt-4.1',107,384,3,'Client',model],
 [3,'record_tickets',505,11,1,'Internal',{}],
 [0,'verification.submit',528,11,0,'Producer',{'messaging.operation.type':'send','messaging.destination.name':'verify'}]]
const classic=[
 [-1,'POST /checkout',0,557,0,'Server',http('POST','/checkout',200)],
 [0,'validate_cart',3,47,0,'Internal',{}],
 [1,'SELECT orders',6,31,0,'Client',db],
 [0,'GET /inventory',55,72,1,'Server',http('GET','/inventory',200)],
 [3,'GET stock',68,26,1,'Client',{'db.system.name':'redis','db.operation.name':'GET'}],
 [0,'authorize_payment',138,357,2,'Internal',{}],
 [5,'POST',147,182,2,'Client',{'http.request.method':'POST','server.address':'payments.internal','url.full':'https://payments.internal/v1/charges','error.type':'TimeoutError','http.request.resend_count':0,'network.protocol.version':'2'}],
 [5,'POST',353,128,2,'Client',{'http.request.method':'POST','server.address':'payments.internal','http.request.resend_count':1,'http.response.status_code':201}],
 [0,'save_order',500,31,0,'Internal',{}],
 [8,'INSERT orders',502,23,0,'Client',{...db,'db.operation.name':'INSERT'}],
 [0,'orders publish',536,13,3,'Producer',{'messaging.system':'kafka','messaging.operation.type':'send','messaging.destination.name':'orders'}]]
const services=()=>source?source.services:standard?['checkout','inventory','billing','events']:['support-desk','support-agent','policy-api','wyrd-gateway']
const rowsOf=()=>source?source.rows:standard?classic:mixed
const id=()=>source?source.id:standard?'5bb5611d8f435af8b6b890be74b89100':'7f3a9c21a24240c1a8b741aa4e20d18e'
const ink=i=>source?source.colors[i]:'var(--s'+i+')',dot=i=>`<i class="sw" style="background:${ink(i)}"></i>`
const children=i=>rowsOf().map(([p],j)=>p==i?j:-1).filter(j=>j>=0)
const level=i=>i<0?-1:1+level(rowsOf()[i][0])
const error=i=>source?source.errors[i]:standard&&i==6
const status=i=>error(i)?'Error':!source&&!standard&&i==8?'OK':'Unset'
function change(v){style=v;dock=v=='c';draw()}
function switchTrace(o){standard=o;selected=o?6:8;part='Overview';term='';collapsed.clear();lo=0;hi=557;chooseSpan(selected)}
function chooseSpan(i){
 selected=i;part='Overview'
 for(let p=rowsOf()[i][0];p>=0;p=rowsOf()[p][0])collapsed.delete(p)
 const url=source?'#'+id()+'/'+sid(i):'#'+(standard?'otel':'mixed')+'-'+sid(i)
 history.replaceState({},'',url)
 draw()
 $('.spanRow.active')?.focus({preventScroll:true});$('.spanRow.active')?.scrollIntoView({block:'nearest'})
 if(innerWidth<850)$('#spanDetail').scrollIntoView({block:'start'})
}
function inspector(){
 const [p,n,s,d,c,k,fields]=rowsOf()[selected],chat=fields['gen_ai.operation.name']=='chat',msgs=chat&&!source&&!redacted
 const attrs={...fields,...(msgs?{'gen_ai.system_instructions':[{type:'text',content:prompt}],'gen_ai.input.messages':conv('user',question),'gen_ai.output.messages':conv('assistant',answer)}:{})}
 const events=!source&&error(selected)?[{name:'exception',timestamp:tick(s+d-1),'exception.type':'TimeoutError','exception.message':'No response from payments.internal within 180 ms.'}]:[]
 const links=!source&&standard&&selected==10?[{trace_id:'ba61c02f535926588f43b1a5ab301e96',span_id:'70ba2f402863d900'}]:[]
 const info=`<div class="inspectTop"><div class="line">${dot(c)}${services()[c]}${space}${action(icon(dock?'panel-right':'panel-bottom',16),'rememberDock()','mini',dock?'Dock right':'Dock below')}</div><h2 class="pair">${icon(symbol(selected),16)} ${n}</h2><div class="line facts"><span>${k}</span><b>${d} ms</b><span class="pair ${error(selected)?'bad':'muted'}">${icon(error(selected)?'circle-x':status(selected)=='OK'?'circle-check':'circle-dashed',14)} ${status(selected)}</span></div><code>${sid(selected)}</code></div>`
 const tabs=['Overview','Attributes','Events',...(links.length?['Links']:[]),...(events.length?['Exception']:[]),'Raw']
 const strip=`<div class="spanTabs">${tabs.map(t=>action(t=='Overview'&&msgs?'Messages':t,`part='${t}';draw()`,part==t?'chosen':'')).join('')}</div>`
 const thread=chat&&!source?`<section class="thread"><h3>Thread</h3><a href="../executions/index.html?style=b&result=01JFR7C2"><span>Judged by</span> policy-check v1.3.0 ${icon('arrow-up-right',14)}</a><span class="bad pair">${icon('circle-x',14)} 2 requirements failed</span></section>`:''
 const metrics=chat?`<div class="metrics"><span>Model<b>${fields['gen_ai.response.model']??fields['gen_ai.request.model']??'—'}</b></span><span>Input tokens<b>${fields['gen_ai.usage.input_tokens']??'—'}</b></span><span>Output tokens<b>${fields['gen_ai.usage.output_tokens']??'—'}</b></span></div>`:''
 let html=''
 if(part=='Raw')html=`<pre>${JSON.stringify({trace_id:id(),span_id:sid(selected),parent_span_id:p<0?null:sid(p),name:n,service:services()[c],kind:k,status:status(selected),start:tick(s),end:tick(s+d),attributes:attrs,events,links},null,2)}</pre>`
 else if(part=='Overview'){
 const primary=msgs?`<div class="conversation"><h3>Input</h3><details><summary>System instructions</summary><p>${prompt}</p></details><div class="role">User</div><p>${question}</p></div><div class="conversation"><h3>Output</h3><div class="role">Assistant</div><p>${answer}</p></div>`:`<div>${events.length?'<section class="failure"><h3>TimeoutError</h3><p>'+events[0]['exception.message']+'</p></section>':''}<h3>Timing · UTC</h3>${kv({Start:tick(s),End:tick(s+d)})}</div><div><h3>Attributes</h3>${Object.keys(fields).length?kv(fields):'<p>No recorded attributes.</p>'}</div>`
 html=metrics+`<div class="reading">${primary}${thread}</div>`
 }else if(part=='Attributes')html=Object.keys(attrs).length?kv(attrs):'<p>No recorded attributes.</p>'
 else if(part=='Links')html=links.map(kv).join('')
 else html=events.map(kv).join('')||'<p>No recorded events.</p>'
 return info+strip+`<div class="inspectBody">${html}</div>`
}
function renderTrace(){
 if(!source){
 shell()
 $('#study').innerHTML='<b>Trace study</b>'+space+action('OTel','switchTrace(true)','choice '+(standard?'picked':''))+action('OTel + GenAI','switchTrace(false)','choice '+(!standard?'picked':''))+(!standard?action(redacted?'Show messages':'Metadata only','redacted=!redacted;part="Overview";draw()'.replace('"Overview"',"'Overview'"),'choice'):'')+action(icon('sun')+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
 if(page!='trace')return
 }
 const main=$('main')
 main.className='traceStudy '+(dock?'below':'sideDock')+' layout'+style
 main.style.setProperty('--inspect',divider+'%')
 const heading=source?`<div class="top">${action(icon('arrow-left')+' Back to results','history.back()','btn')}${right}Trace <code>${id().slice(0,16)}…</code></div>
 <div class="traceTitle"><h1>${rowsOf()[0][1]}</h1><span>${extent()} ms</span><span>${rowsOf().length} spans</span><span>${source.matches.filter(Boolean).length} matched</span><span class="${source.errors.some(Boolean)?'bad':''}">${source.errors.filter(Boolean).length} errors</span></div>`:`<div class="top"><div class="crumb">${action(icon('panel-left',17),'fold()','sq','Toggle sidebar')} Observe ${right} Traces ${right} <code>${id().slice(0,12)}…</code></div>${space}${action(icon('link-2')+' Copy link','copySpan()','copy')}</div>
 <div class="traceTitle"><h1>${rowsOf()[0][1]}</h1><span>557 ms</span><span>11 spans</span><span>4 services</span><span class="${standard?'bad':''}">${standard?'1 error':'0 errors'}</span>${space}<span class="optional">14:59:46 UTC</span></div>`
 main.innerHTML=`${heading}
 <div class="modes">${['Waterfall','Tree','Graph'].map(t=>action(t,`pickView('${t}')`,viewName==t?'chosen':'')).join('')}${space}<label>${icon('search',14)}<input aria-label="Find spans" placeholder="Find spans…" oninput="term=this.value;refreshPlot()"></label></div>
 <div class="workspace"><section id="water"></section><div id="splitter" title="Resize span details"></div><article id="spanDetail">${inspector()}</article></div>`
 $('.modes input').value=term;refreshPlot()
 $('footer').innerHTML=`<span class="pair">${icon('eye',14)} Sample trace</span> ${space} ${services().map((t,i)=>`<span class="pair">${dot(i)}${t}</span>`).join('')}`
 $('#splitter').onpointerdown=e=>{
  const g=e.target,b=$('.workspace').getBoundingClientRect();g.setPointerCapture(e.pointerId)
  g.onpointermove=m=>{divider=Math.min(58,Math.max(30,100*(dock?(b.bottom-m.clientY)/b.height:(b.right-m.clientX)/b.width)));main.style.setProperty('--inspect',divider+'%');fitGraph()}
  g.onlostpointercapture=()=>g.onpointermove=null
 }
}
function copySpan(){
 const u=new URL(location.href);u.search='?style='+style+(standard?'&otel':'')+(redacted?'&metadata':'');u.hash=(standard?'otel':'mixed')+'-'+sid(selected)
 navigator.clipboard.writeText(u.href).then(()=>$('.copy').textContent='Copied').catch(()=>prompt('Local mock link',u.href))
}
if(!document.querySelector("script[data-explorer]")){
draw=renderTrace
if(location.hash.startsWith("#otel-"))standard=true
if(location.hash.startsWith("#mixed-"))standard=false
let incoming=rowsOf().findIndex((_,i)=>location.hash.endsWith(sid(i)))
if(incoming>=0)selected=incoming
draw()

}
