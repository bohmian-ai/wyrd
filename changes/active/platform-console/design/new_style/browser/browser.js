const tabs=['Performance','Sessions','Errors']
// Browser layout study. All sample events are synthetic.
const rum=(()=>{
page='trace';variant='c'
const btn=(text,fn,c='',tip='')=>action(text,'rum.'+fn,c,tip)
const spans=['1 hour','6 hours','24 hours','7 days'],hours=[1,6,24,168]
let layout='c',tab=(0),range=2,application=0,below=false,detail=null,group=null,scope=null,slow=0,trace=null,offset=0,position=0,prior=null
try{below=localStorage.getItem('wyrd-study-dock')=='below'}catch{}
const apps=['storefront','customer-portal'],rates=['25%','10%']
const pages=[['/checkout',2840,3840,276,.17],['/cart',3392,3280,213,.11],['/products/:id',5691,2750,186,.08],['/search',4211,2480,152,.07],['/orders/:id',1921,2250,120,.05],['/account',1186,2130,133,.04],['/collections',2971,1920,116,.06],['/help',771,1860,87,.03],['/login',2143,1590,108,.04],['/',6824,1470,91,.02]]
const requests=[['POST /api/checkout',2196,129,1250],['GET /api/cart',4693,118,834],['GET /api/recommendations',3450,41,746],['GET /api/inventory',3137,32,583],['POST /api/search',4147,75,476],['GET /api/products/:id',5620,16,329],['GET /api/orders/:id',1860,15,267],['GET /api/account',1150,4,225],['GET /assets/app.js',6122,9,187],['GET /api/preferences',910,2,145]]
const issues=[['TypeError',"Cannot read properties of undefined (reading 'total')",126,93],['ChunkLoadError','Loading checkout module failed',73,59],['NetworkError','Failed to fetch recommendations',54,48],['ReferenceError','cart is not defined',31,27],['TypeError','Invalid currency code',18,11],['RangeError','Maximum call stack size exceeded',12,9],['SyntaxError','Unexpected end of JSON input',8,7],['AbortError','Search request aborted',3,3]]
const measures=[['LCP','Largest Contentful Paint',2620,28642,'var(--s0)'],['INP','Interaction to Next Paint',186,18930,'var(--s2)'],['CLS','Cumulative Layout Shift',.082,29251,'var(--s1)']]
const scale=()=>[.045,.28,1,6.7][range]*(application?.47:1)
const factor=()=>[1.19,1.08,1,.92][range]*(application?.78:1)
const n=x=>Math.max(1,Math.round(x*scale()))
const fmt=x=>x.toLocaleString('en-US')
const val=(v,i)=>i==0?(v/1000).toFixed(2)+' s':i==1?Math.round(v)+' ms':v.toFixed(3)
const base=Date.UTC(2026,11,17,15)
const stamp=(ms,date=false)=>new Date(ms).toISOString().slice(date?5:11,19).replace('T',' ')
const clock=t=>stamp(t).slice(0,5)
const stampKey=i=>Math.imul(i+91283+application*1321,2654435761).toString(16).replace('-','').padStart(8,'0')
const from=()=>base-hours[range]*3600000
const count=()=>scope==null?200:Math.min(200,n(pages[scope][1]))
const vitals=()=>measures.map(([key,title,value,views,color],i)=>{
 const points=Array.from({length:48},(_,j)=>value*factor()*(.68+((j*37+i*51)%23)/92+.08*Math.sin(j*1.4+i)+Math.exp(-(((j-34-i*.65)/4)**2))*(i==0?.98:i==1?.77:.52)))
 const max=[6000,400,.2][i]*(range==0?1.25:1)
 const path=points.map((v,k)=>(k?'L':'M')+((k+.5)*1000/48).toFixed(2)+' '+(99-97*v/max).toFixed(2)).join(' ')
 return `<div class="vital"><div class="vitalhead"><div><b title="${title}">${key}</b> <span>p75</span></div><strong>${val(value*factor(),i)}</strong><small>${fmt(n(views))} measured views</small></div><div class="vitalbody"><div class="vgraph" data-index="${i}"><div class="vaxis"><span>${val(max,i)}</span><span>0</span></div><svg viewBox="0 0 1000 100" preserveAspectRatio="none"><path fill="${color}" opacity=".075" d="${path} L990 100 H10 Z"/><path fill="none" stroke="${color}" stroke-width="1.9" vector-effect="non-scaling-stroke" d="${path}"/></svg><i hidden></i></div>${i==2||false?`<div class="vticks">${Array.from({length:5},(_,j)=>'<span>'+ (range==3?stamp(from()+(base-from())*j/4,true).slice(0,5):clock(from()+(base-from())*j/4))+'</span>').join('')}</div>`:''}</div></div>`
}).join('')
function table(cols,body,cls=''){
 return `<div class="resultTable ${cls}"><table><thead><tr>${cols.map(c=>'<th>'+c+'</th>').join('')}</tr></thead><tbody>${body}</tbody></table></div>`
}
function ranked(which){
 const pageMode=!which
 const cols=pageMode?['Page','Views','LCP p75 ↓','INP p75','CLS p75']:['Request','Count','Failures','Failure rate','p75 ↓']
 return table(cols,(pageMode?pages:requests).map(([name,num,a,b,c],k)=>`<tr>${pageMode?`<td>${btn('<code>'+name+'</code>'+icon('arrow-up-right',13),'page('+k+')','goto','Show sessions for '+name)}</td><td>${fmt(n(num))}</td>${[a,b,c].map((v,i)=>`<td><span class="readingValue">${i==0?'<i><em style="width:'+100*v/pages[0][2]+'%"></em></i>':''}${val(v*factor(),i)} <small>· ${fmt(n(Math.floor(num*[.94,.62,.97][i])))}</small></span></td>`).join('')}`:`<td><code>${name}</code></td><td>${fmt(n(num))}</td><td>${fmt(n(a))}</td><td class="bad">${(100*n(a)/n(num)).toFixed(2)}%</td><td>${Math.round(b*factor())} ms</td>`} </tr>`).join(''),'ranking')
}
function performance(){
 return `<div class="rumperf"><section class="vitals">${vitals()}<div id="vtip" hidden></div></section>${(`<div class="ranktitle">${['Slowest pages','Slowest requests'].map((t,i)=>btn(t,`rank(${i})`,slow==i?'chosen':'')).join('')}${space}<small>${slow?'Top 10 by p75 duration':'Top 10 by LCP · counts show measured views'}</small></div>${ranked(slow)}`)}</div>`
}
const extras=i=>i==0?0:i*7%17
const session=i=>{
 const last=base-12000-i*(range==0?3400:13543),observed=i==0?81200:14300+i*791%122000
 return {i,last,observed,first:last-observed,err:i%4==0?1:0,release:i%7==5?'2.6.0':'2.6.1',route:scope??(i%4==0?0:i%pages.length)}
}
const makeId=i=>stampKey(i)+'…'
function sessions(){
 const records=Array.from({length:Math.min(50,count()-offset)},(_,j)=>session(offset+j))
 const compact=detail&&!below
 return `<div class="records"><div class="ranktitle"><b>Sessions</b>${scope!=null?btn(pages[scope][0]+icon('x',14),'clear()','tag'):''}${space}${pager(offset,records.length)}</div>${table(compact?['Session','Last seen','Observed','Views','Events','Errors']:['Session','First seen','Last seen','Observed','Views','Events','Errors','Release','Environment','Sampled at'],records.map(r=>`<tr class="clickrow ${detail?.i==r.i?'selectedRow':''}" onclick="rum.session(${r.i})"><td><button><code>${makeId(r.i)}</code></button></td>${compact?'':'<td><code>'+stamp(r.first)+'</code></td>'}<td><code>${stamp(r.last)}</code></td><td>${(r.observed/1000).toFixed(1)} s</td><td>2</td><td>${10+extras(r.i)}</td><td>${r.err?'<span class="bad">'+icon('circle-x',13)+' 1</span>':'0'}</td>${compact?'':'<td>'+r.release+'</td><td>Production</td><td>'+rates[application]+'</td>'}</tr>`).join(''),'sessiontable')}<div class="footnote">Observed time covers events in this window.</div></div>`
}
const pager=(v,l)=>`<span>${v+1}–${v+l}</span>${[-1,1].map(j=>`<button aria-label="${j==1?'Next':'Previous'} page" onclick="rum.turn(${j})" ${j<0&&!offset||j>0&&offset+l>=(group==null?count():n(issues[group][2]))?'disabled':''}>${icon(j<0?'arrow-left':'arrow-right',16)}</button>`).join('')}`
function errors(){
 if(group!=null){
 const [type,msg,total]=issues[group],len=Math.min(50,n(total)-offset)
 return `<div class="records"><div class="ranktitle">${btn(icon('arrow-left',15)+' Groups','groups()','goto')}<b>${type}</b>${space}${pager(offset,len)}</div><div class="groupmsg">${msg} · ${fmt(n(total))} occurrences</div>${table(['Received','Browser time','Session','Release','Environment'],Array.from({length:len},(_,j)=>{const i=(offset+j)*4+group*4,t=session(i)
 return `<tr class="clickrow ${detail?.i===i?'selectedRow':''}" onclick="rum.error(${i},${group})"><td><button><code>${stamp(t.last+1700)}</code></button></td><td><code>${stamp(t.last)}</code></td><td><button onclick="event.stopPropagation();rum.session(${i})"><code>${makeId(i)}</code></button></td><td>${t.release}</td><td>Production</td></tr>`}).join(''))}</div>`
 }
 return `<div class="records"><div class="ranktitle"><b>Error groups</b>${space}<small>Grouped by exact type and message</small></div>${table(['Error','Occurrences ↓','Sessions (est.)','Last received'],issues.map(([type,msg,num,people],k)=>`<tr class="clickrow" onclick="rum.group(${k})"><td><button>${icon('circle-x',15)}<b>${type}</b>${msg}</button></td><td>${fmt(n(num))}</td><td>~${fmt(n(people))}</td><td><code>${stamp(session(k*4).last+1700)}</code></td></tr>`).join(''),'errtable')}</div>`
}
function inspector(){
 const {i,type,k}=detail,r=session(i),url=pages[r.route][0]
 const header=`<div class="dhead"><b>${type=='session'?'Session timeline':'Error occurrence'}</b>${space}${btn(icon(below?'panel-right':'panel-bottom',16),'dock()','mini',below?'Dock right':'Dock below')}${btn(icon('x',16),'close()','mini','Close inspector')}</div>`
 const meta=`<div class="metarow">${btn('<code>'+makeId(i)+'</code>','session('+i+')','goto')}<span>${r.release}</span><span>Production</span><span>${rates[application]} sampled</span></div>`
 if(type=='error'){
 const resolved=i%8==0&&k==0
 return `<article class="rdetail">${header}${meta}<div class="rbody"><h2>${issues[k][0]}</h2><code>${issues[k][1]}</code><p>Browser time　${stamp(r.last)} UTC</p><div class="ranktitle"><b>Stack trace</b>${space}<span class="${resolved?'resolved':'pending'}">${resolved?'Resolved':'Unmatched'}</span></div>${resolved?[['renderTotal','CheckoutSummary.tsx','84:19'],['submitOrder','CheckoutForm.tsx','142:11'],['onSubmit','Cart.tsx','61:7']].map(([fn,file,loc],j)=>`<div class="frame"><b>${fn}</b><code>${file}:${loc}</code><small>app.min.js:1:${4728-j*829}</small></div>`).join(''):'<p>No uploaded source map matches this release and file yet.</p>'}</div></article>`
 }
 const events=[[0,'panel-left','View',r.route==1?'/':'/cart'],[.06,'activity','LCP','1.82 s'],[.36,'zap','Action',r.route==0?'Submit order':'Open page'],[.44,'panel-left','View',url],[.56,'activity','LCP','3.84 s'],[.64,'clock','Long task','243 ms'],[.73,'activity','INP','276 ms'],[.82,'activity','CLS','0.17'],[.99,'waypoints',r.route==0?'POST':'GET',r.route==0?'/api/checkout · 200':url+' · 200'],[1,'circle-x',issues[k??0][0],k?'Client error':'Checkout total']]
 if(!r.err)events[9]=[1,'activity','INP','118 ms']
 events.splice(8,0,...Array.from({length:extras(i)},(_,j)=>[.83+.15*j/17,'waypoints','GET','/assets/chunk-'+(j+1)+'.js · 200']))
 return `<article class="rdetail">${header}${meta}<div class="eventlist">${events.map(([at,ic,t,v],j)=>`<div class="eventrow ${j==events.length-1&&r.err?'problemEvent':''}"><code>${stamp(r.first+at*r.observed)}</code>${icon(ic,15)}<div><b>${t}</b> ${v}${j==8&&i==0&&r.route==0?btn('Open trace '+icon('arrow-up-right',13),'trace()','goto'):j==events.length-1&&r.err?btn('Inspect error '+icon('arrow-up-right',13),'error('+i+','+(k??0)+')','goto'):''}</div></div>`).join('')}</div></article>`
}
function render(){
 shellDraw()
 $('#study').innerHTML='<b>Browser study</b>'+space+btn('Checkout session','sample()','choice')+btn(icon('sun')+(dark?'Light':'Dark'),'theme()','choice')
 const a=$('aside');a.innerHTML=a.innerHTML.split('<div class="separator">')[0]
 a.querySelector('.active')?.classList.remove('active')
 ;[...a.querySelectorAll('.link')].find(el=>el.textContent.trim()==(trace?'Traces':'Browser'))?.classList.add('active')
 const grip=$('#resize');grip.onpointerdown=e=>{grip.setPointerCapture(e.pointerId);grip.onpointermove=m=>{widths.c=Math.max(190,Math.min(340,m.clientX-56));syncWidth()};grip.onlostpointercapture=()=>grip.onpointermove=null}
 if(trace){showTrace(trace);return}
 const main=$('main')
 main.className='explore browser study'+layout+(below?' below':'')
 main.innerHTML=`<div class="top">${action(icon('panel-left',17),'fold()','sq','Toggle sidebar')}<span class="muted">Observe</span>${right}Browser${space}<span class="muted">Real user monitoring</span></div>
 <div class="toolbar b"><div class="controls">${btn(icon('panel-left',15)+apps[application]+down,"menu('Application')",'btn scope')}${btn(icon('clock',15)+'Last '+spans[range]+down,"menu('Time range')",'btn scope')}<small class="window">${stamp(from(),true)} – ${stamp(base,true)} UTC</small>${space}${btn(icon('refresh-cw',15)+' Refresh','draw()','btn')}</div></div>
 <div class="rtabs">${(([0,1,2])).map(i=>btn(tabs[i],'tab('+i+')',i==tab?'chosen':'')).join('')}${space}<small>${rates[application]} of sessions sampled</small></div>
 ${tab==0?performance():`<div class="rwork ${detail?'show':''}">${tab==1?sessions():errors()}${detail?'<div id="splitter"></div>'+inspector():''}</div>`}`
 $('footer').innerHTML=`<span class="pair">${icon('eye',14)} Sample telemetry</span>Northstar / ${apps[application]}${space}Ingestion time　·　UTC`
 if(tab==0)bindCharts()
 else{
 const area=$('.resultTable');area.scrollTop=position
 const split=$('#splitter')
 if(split)split.onpointerdown=e=>{const w=$('.rwork'),rect=w.getBoundingClientRect();split.setPointerCapture(e.pointerId);split.onpointermove=m=>w.style.setProperty('--size',Math.max(30,Math.min(65,100*(below?(rect.bottom-m.clientY)/rect.height:(rect.right-m.clientX)/rect.width)))+'%');split.onlostpointercapture=()=>split.onpointermove=null}
 }
}
function bindCharts(){
 const charts=[...document.querySelectorAll('.vgraph')],tip=$('#vtip')
 charts.forEach(c=>{
 c.onpointermove=e=>{
 const x=Math.max(0,Math.min(47,Math.floor(48*(e.clientX-c.getBoundingClientRect().left)/c.clientWidth)))
 charts.forEach(el=>{el.querySelector('i').hidden=false;el.querySelector('i').style.left=(x+.5)/48*100+'%'})
 tip.hidden=false;tip.style.left=Math.max(0,Math.min($('.vitals').clientWidth-208,e.clientX-$('.vitals').getBoundingClientRect().left+12))+'px'
 tip.innerHTML='<b>'+stamp(from()+(base-from())*x/48,true)+' UTC</b>'+measures.map(([key,title,v],i)=>'<div>'+key+'　'+val(v*factor()*(.68+((x*37+i*51)%23)/92+.08*Math.sin(x*1.4+i)+Math.exp(-(((x-34-i*.65)/4)**2))*(i==0?.98:i==1?.77:.52)),i)+'</div>').join('')}
 c.onpointerleave=()=>{tip.hidden=true;charts.forEach(el=>el.querySelector('i').hidden=true)}
 })
}
function menu(k){
 const d=$('#facets');d.innerHTML='<div class="line"><b>'+k+'</b>'+space+action(icon('x'),'this.closest(\'dialog\').close()','mini')+'</div>'
 ;(k=='Application'?apps:spans.map(v=>'Last '+v)).forEach((v,i)=>{const el=document.createElement('button');el.className='link';el.textContent=v;el.onclick=()=>{d.close();if(k=='Application')application=i;else range=i;reset()};d.append(el)})
 d.showModal()
}
function reset(){offset=position=0;scope=detail=group=prior=trace=null;render()}
function update(){if(tab&&$('.resultTable'))position=$('.resultTable').scrollTop;render()}
function showSession(i){detail={type:'session',i,k:group??0};render()}
function showError(i,k){prior=detail;detail={type:'error',i,k};render()}
function openTrace(){
 trace={rows:classic,index:0,id:'5bb5611d8f435af8b6b890be74b89100',start:base-12810,duration:557,services:['checkout','inventory','billing','events'],ids:classic.map((_,i)=>(0x41d852a0+i*761).toString(16)+(0x83ac1756+i*7103).toString(16)),errors:classic.map((_,i)=>i==6),matches:classic.map((_,i)=>i==0),colors:[0,1,2,3].map(i=>'var(--s'+i+')')}
 history.pushState({},'','#'+trace.id);update()
}
window.onpopstate=()=>{trace=null;render()}
return {draw:update,layout:v=>{layout=v;tab=v=='b'?1:0;slow=0;reset()},tab:i=>{tab=i;reset()},page:k=>{tab=1;reset();scope=k;render()},clear:()=>{scope=null;reset()},turn:j=>{offset=Math.max(0,offset+j*50);position=0;detail=null;render()},session:i=>{position=$('.resultTable')?.scrollTop||0;showSession(i)},sample:()=>{tab=1;reset();scope=0;showSession(0)},error:(i,k)=>{position=$('.resultTable')?.scrollTop||0;showError(i,k)},group:i=>{group=i;offset=position=0;detail=null;render()},groups:reset,close:()=>{detail=detail?.type=='error'&&prior?.type=='session'?prior:null;prior=null;render()},theme:()=>{dark=!dark;update()},rank:i=>{slow=i;render()},menu,dock:()=>{below=!below;try{localStorage.setItem('wyrd-study-dock',below?'below':'right')}catch{}update()},trace:openTrace}
})()
draw=rum.draw
change=rum.layout
draw()
