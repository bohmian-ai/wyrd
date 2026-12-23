// Standalone layout study with illustrative, locally generated series.
const study=(()=>{
page='trace';variant='c'
const catalog=[
 ['http.server.request.duration','Histogram','s',.24,'http.route',['POST /checkout','GET /orders','GET /cart']],
 ['http.server.active_requests','UpDownCounter','requests',87,'http.request.method',['GET','POST']],
 ['http.client.request.duration','Histogram','s',.18,'server.address',['inventory.internal','payments.internal']],
 ['gen_ai.client.operation.duration','Histogram','s',1.8,'gen_ai.request.model',['gpt-4.1','gpt-4.1-mini','gpt-4o']],
 ['gen_ai.client.token.usage','Histogram','tokens',1190,'gen_ai.token.type',['input','output']],
 ['gen_ai.client.operation.time_to_first_chunk','Histogram','s',.37,'gen_ai.request.model',['gpt-4.1','gpt-4o']],
 ['db.client.operation.duration','Histogram','s',.012,'db.system.name',['postgresql','redis']],
 ['process.memory.usage','Gauge','MiB',340,'service.name',['checkout','billing','support-agent']],
 ['process.cpu.time','Counter','s',.36,'service.name',['checkout','billing','support-agent']]]
const btn=(s,fn,css='',title='')=>action(s,'study.'+fn,css,title)
const pal=['var(--s0)','var(--s2)','var(--s1)','var(--s3)']
const seriesNames=['p95','p50','p99','Mean']
let layout='c',idx=q.has('ai')?4:0,grid=false,search='',view='Percentiles',group=q.has('ai'),measure='p95',tab='Series',env='Production',svc='All services',predicate=false,mins=60,end=60,muted=new Set(),offset=0
const fmtValue=(v,u)=>v==null?'—':u=='s'&&v<1?Math.round(v*1000)+' ms':(v>=100?Math.round(v).toLocaleString('en-US'):Number(v.toFixed(2)))+' '+u
const clock=m=>new Date(50400000+m*60000).toISOString().slice(11,16)
const hour=()=>clock(end-mins)+' – '+clock(end)+' UTC'
const hist=()=>catalog[idx][1]=='Histogram'
const noise=n=>{let x=Math.imul(n+211,2654435761);return (Math.imul(x^(x>>>15),2246822519)>>>0)/4294967296}
function values(i,factor=1,k=0,rate=false){
 const data=catalog[i],size=rate?44:data[3]
 return Array.from({length:mins},(_,j)=>{
 const t=end-mins+j,peak=Math.exp(-(((t-41-i%4)/4)**2))
 const n=.72+noise(t+i*41)*.32+Math.sin(t*.5+i)*.07+peak*(1.2+noise(t+56)*.65)
 return size*factor*n*(1+noise(k*102+t)*.13)*(env=='Production'?1:.6)*(svc=='All services'?1:.83)*(predicate?.89:1)
 })
}
const unit=()=>view=='Rate'?'observations/s':catalog[idx][1]=='Counter'?'s/s':catalog[idx][2]
function series(){
 const d=catalog[idx],h=hist()&&view=='Percentiles'
 const labels=group?d[5]:h?seriesNames:[view=='Rate'?'Observations per second':d[1]=='Counter'?'Rate':view]
 return labels.map((label,k)=>({label,k,values:values(idx,group?[1,.45,.72][k]*(h?[1,.43,1.36,.6][seriesNames.indexOf(measure)]:1):h?[1,.43,1.36,.6][k]:view=='Sum'?2.1:view=='Max'?1.28:view=='Min'?.65:1,k,view=='Rate')}))
}
function path(v,max,height=100){
 return v.map((n,j)=>(j?'L':'M')+(1000*(j+.5)/v.length).toFixed(2)+' '+(height*(1-n/max)).toFixed(2)).join(' ')
}
function spark(v,k){
 const d=path(v,Math.max(...v)*1.1)
 return `<svg class="spark" viewBox="0 0 1000 100" preserveAspectRatio="none" style="color:${pal[k]}"><path d="${d} L1000 100 H0 Z" fill="currentColor" opacity=".09"/><path d="${d}" stroke="currentColor" stroke-width="1.7" vector-effect="non-scaling-stroke" fill="none"/></svg>`
}
const searchBox=()=>`<label class="lookup">${icon('search',15)}<input placeholder="Find a metric…" aria-label="Find a metric" autocomplete="off"></label>`
const kind=i=>catalog[i][1]+' · '+catalog[i][2]
function metricList(cards=false){
 return `<div class="${cards?'catalog':'metricList'}">${catalog.map(([name,type,u],i)=>{
 const v=cards?values(i):[]
 return `<button data-metric="${i}" class="${idx==i&&!cards?'picked':''}" onclick="study.pick(${i})"><strong>${name.replaceAll('.','.<wbr>').replaceAll('_','_<wbr>')}</strong><span>${kind(i)}</span>${cards?`<div class="preview"><div><small>${type=='Histogram'?'p95':type=='Counter'?'Rate':'Mean'}</small><b>${fmtValue(v.at(-1),type=='Counter'?'s/s':u)}</b></div>${spark(v,i%3)}</div>`:''}</button>`
 }).join('')}<p hidden>No matching metrics</p></div>`
}
function bindSearch(root){
 const input=root.querySelector('.lookup input');if(!input)return
 input.value=search
 input.oninput=()=>{search=input.value;let count=0
 root.querySelectorAll('[data-metric]').forEach(el=>{el.hidden=!catalog[+el.dataset.metric][0].includes(search.trim().toLowerCase());if(!el.hidden)count++})
 root.querySelector('[data-metric]').parentElement.querySelector('p').hidden=!!count}
 input.oninput()
}
function scope(){
 const pick=(n,g,t)=>btn(icon(g,15)+t+down,`menu('${n}')`,'btn scope')
 return `<section class="toolbar b"><div class="controls">${pick('Service','server',svc)}${pick('Environment','layers',env)}${pick('Range','clock',hour())}${space}${btn(icon(live?'pause':'radio',15)+(live?'Pause':'Live'),'live()','btn')}${btn(icon('play',14)+' Run','draw()','btn primary')}</div><div class="pad"><div class="field">${btn('<span class="where">WHERE</span><span class="sql">'+(predicate?"service_name = <span class='literal'>'checkout'</span>":'<span class="muted">Add a filter expression…</span>')+'</span>',"menu('WHERE')",'expr')}${predicate?btn(icon('x',14),'resetWhere()','mini'):''}</div></div></section>`
}
function controls(){
 const d=catalog[idx],builder=false
 const pick=(n,t)=>btn('<span>'+n+'</span><b>'+t+'</b>'+down,`menu('${n}')`,'selector')
 return `<div class="queryline">${builder?pick('Metric',d[0]):btn(d[0]+down,"menu('Metric')",'metricTitle')}<span class="type">${kind(idx)}</span>${space}${d[1]=='Counter'?'<span>Rate</span>':pick(hist()?'View':'Aggregation',view)}${view=='Distribution'?'':pick('Group by',group?d[4]:'None')}${group&&view=='Percentiles'?pick('Measure',measure):''}</div>`
}
function plot(ss){
 const maxValue=Math.max(...ss.flatMap(r=>r.values))
 const step=10**Math.floor(Math.log10(maxValue/4))
 const max=Math.ceil(maxValue/4/step)*4*step
 const distribution=view=='Distribution'
 const bands=[8,35,120,233,418,291,166,58,22,9]
 const chart=distribution?`<div class="bars">${bands.map((n,i)=>`<i style="height:${n/5}%" title="${n} observations"></i>`).join('')}</div>`:ss.map(r=>muted.has(r.k)?'':`<svg viewBox="0 0 1000 100" preserveAspectRatio="none"><path d="${path(r.values,max)}" fill="none" stroke="${pal[r.k]}" stroke-width="2" stroke-linejoin="round" vector-effect="non-scaling-stroke"/></svg>`).join('')
 const u=unit(),ms=u=='s'&&max<1
 return `<section class="metricplot"><div class="plothead"><b>${distribution?'Observations':ms?'Duration (ms)':u=='s'?'Duration (s)':u=='tokens'?'Tokens per operation':u=='s/s'?'CPU time (s/s)':u=='MiB'?'Memory (MiB)':u=='requests'?'Active requests':'Observations / s'}</b>${space}${distribution?'Full window':(mins!=60?btn('Reset zoom','resetTime()','reset'):'')+'1 min intervals'}</div>
 <div class="plotbody"><div class="metricaxis">${[4,3,2,1,0].map(j=>'<span>'+Number(((distribution?500:max)*(ms&&!distribution?1000:1)*j/4).toFixed(4)).toLocaleString('en-US')+'</span>').join('')}</div>${chart}<i id="needle" hidden></i><div id="selectrange" hidden></div><div id="valuebox" hidden></div></div>
 <div class="metricticks">${distribution?bands.map((_,i)=>'<span>'+ (i==9?'∞':fmtValue(catalog[idx][3]*2**(i-5),u))+'</span>').join(''):[0,1,2,3,4,5,6].map(j=>'<span>'+clock(end-mins+mins*j/6)+'</span>').join('')}</div>
 <div class="legend">${distribution?'Upper bucket bound':ss.map(r=>btn(`<i style="background:${pal[r.k]}"></i>${r.label}`,`mute(${r.k})`,muted.has(r.k)?'dim':'')).join('')}${space}${view=='Percentiles'?'<span>Percentiles estimated from histogram buckets</span>':''}</div></section>`
}
function breakdown(ss){
 const points=tab=='Recorded points',distribution=view=='Distribution',d=catalog[idx],u=unit()
 const first=group?d[4]:view=='Percentiles'?'Measure':'Series'
 const th=points?['Time','Service','Type','Temporality',hist()?'Count':'Value',hist()?'Sum':'Unit']:[first,'Trend','Latest','Min','Max']
 const body=points?Array.from({length:Math.min(mins-offset,20)},(_,j)=>{
 const t=end-1-j-offset,n=20+Math.floor(noise(t)*50)
 return `<tr><td><code>${clock(t,8)}</code></td><td>${svc!='All services'?svc:predicate?'checkout':idx>=3&&idx<=5?'wyrd-gateway':'checkout'}</td><td>${d[1]}</td><td>${d[1]=='Gauge'?'—':d[1]=='Histogram'?'Delta':'Cumulative'}</td><td>${hist()?n:Math.round(d[3]*(1+noise(t)))}</td><td>${hist()?fmtValue(d[3]*n*.6,d[2]):d[2]}</td></tr>`
 }).join(''):ss.map(r=>`<tr><td>${btn(`<i style="background:${pal[r.k]}"></i>${r.label}`,`mute(${r.k})`,muted.has(r.k)?'dim':'')}</td><td>${spark(r.values,r.k)}</td>${[r.values.at(-1),Math.min(...r.values),Math.max(...r.values)].map(n=>'<td>'+fmtValue(n,u)+'</td>').join('')}</tr>`).join('')
 return `<div class="resultbar">${(distribution?['Recorded points']:['Series','Recorded points']).map(t=>btn(t+(t=='Series'?' <b>'+ss.length+'</b>':''),`tab('${t}')`,t==tab?'on':'')).join('')}${space}${points?`<span>${offset+1}–${Math.min(mins,offset+20)}</span>${[-1,1].map(j=>`<button onclick="study.page(${j})" ${(j<0?!offset:offset+20>=mins)?'disabled':''}>${icon(j<0?'arrow-left':'arrow-right')}</button>`).join('')}`:'<span class="muted">Across displayed intervals</span>'}</div><div class="resultTable"><table><thead><tr>${th.map(t=>'<th>'+t+'</th>').join('')}</tr></thead><tbody>${body}</tbody></table></div>`
}
function drawPage(){
 shellDraw()
 $('#study').innerHTML='<b>Metrics study</b>'+space+btn('HTTP','example(0)','choice '+(idx==0?'picked':''))+btn('GenAI','example(4)','choice '+(idx==4?'picked':''))+btn(icon('sun')+(dark?'Light':'Dark'),'theme()','choice')
 const a=$('aside')
 a.querySelector('.active')?.classList.remove('active')
 ;[...a.querySelectorAll('.link')].find(el=>el.textContent.trim()=='Metrics')?.classList.add('active')
 const nav=a.innerHTML.split('<h3>Recent</h3>')[0]
 a.innerHTML=(nav+'<div class="separator"></div><h3>Metrics</h3>'+searchBox()+metricList())
 const grip=$('#resize');grip.onpointerdown=e=>{grip.setPointerCapture(e.pointerId);grip.onpointermove=m=>{widths.c=Math.max(190,Math.min(340,m.clientX-56));syncWidth()};grip.onlostpointercapture=()=>grip.onpointermove=null}
 const main=$('main');main.className='explore metricpage'
 const ss=series()
 main.innerHTML=`<div class="top">${action(icon('panel-left',17),'fold()','sq','Toggle sidebar')}<span class="muted">Observe</span>${right}Metrics${space}${false&&!grid?btn(icon('arrow-left')+' All metrics',"layout('a')",'mini'):''}${btn(icon('refresh-cw',15)+' Refresh','draw()','mini')}</div>${scope()}${grid?'<div class="gridTitle"><h2>Metric catalog</h2>'+space+searchBox()+'</div>'+metricList(true):controls()+plot(ss)+breakdown(ss)}`
 bindSearch(grid?main:a)
 if(!grid&&view!='Distribution')bindPlot(ss)
 $('footer').innerHTML=`<span class="pair">${icon('eye',14)} Sample telemetry</span>Northstar / ${env}${space}${grid?'Metric previews':'Selected metric'}　·　UTC`
}
function bindPlot(ss){
 const el=$('.plotbody'),tip=$('#valuebox'),line=$('#needle'),sel=$('#selectrange')
 const pos=e=>Math.max(0,Math.min(mins-1,Math.floor((e.clientX-el.getBoundingClientRect().left)/el.clientWidth*mins)))
 let anchor=null
 el.onpointermove=e=>{const j=pos(e),x=(j+.5)/mins*100
 if(anchor!=null){sel.hidden=false;sel.style.left=100*Math.min(anchor,j)/mins+'%';sel.style.width=100*(1+Math.abs(anchor-j))/mins+'%';return}
 tip.hidden=line.hidden=false;line.style.left=x+'%';tip.style.left=x>65?'calc('+x+'% - 210px)':'calc('+x+'% + 10px)'
 tip.innerHTML='<b>'+clock(end-mins+j)+' UTC</b>'+ss.map(r=>muted.has(r.k)?'':'<div>'+r.label+'　'+fmtValue(r.values[j],unit())+'</div>').join('')}
 el.onpointerleave=()=>{tip.hidden=line.hidden=true}
 el.onpointerdown=e=>{el.setPointerCapture(e.pointerId);anchor=pos(e);tip.hidden=line.hidden=true}
 el.onpointerup=e=>{if(anchor==null)return;const j=pos(e),a=Math.min(j,anchor),n=Math.abs(j-anchor)+1;anchor=null;sel.hidden=true;if(n>=5){end=end-mins+a+n;mins=n;live=false;offset=0;drawPage()}}
}
function menu(k){
 const d=$('#facets')
 d.innerHTML='<div class="line"><b>'+k+'</b>'+space+action(icon('x'),'this.closest(\'dialog\').close()','mini')+'</div>'
 if(k=='Metric'){search='';d.innerHTML+=searchBox()+metricList();bindSearch(d);d.showModal();d.querySelector('input').focus();return}
 const opts={Service:['All services','checkout','wyrd-gateway'],Environment:['Production','Staging'],Range:['Last hour','Last 30 minutes','Last 10 minutes'],WHERE:['All metrics',"service_name = 'checkout'"],View:['Percentiles','Rate','Distribution'],Aggregation:['Mean','Min','Max','Sum'],'Group by':['None',catalog[idx][4]],Measure:seriesNames}
 opts[k].forEach((v,i)=>{const el=document.createElement('button');el.className='link';el.textContent=v;el.onclick=()=>{d.close()
 if(k=='Service'){svc=v;predicate=false}else if(k=='Environment')env=v;else if(k=='Range'){end=60;mins=[60,30,10][i]}else if(k=='WHERE'){predicate=!!i;svc='All services'}else if(k=='Group by')group=!!i;else if(k=='Measure')measure=v;else{view=v;if(view=='Distribution'){group=false;tab='Recorded points'}else tab='Series'}
 muted.clear();offset=0;drawPage()};d.append(el)})
 d.showModal()
}
function pick(i){$('#facets').close();grid=false;idx=i;group=i==4;view=hist()?'Percentiles':catalog[i][1]=='Counter'?'Rate':'Mean';measure='p95';muted.clear();offset=0;tab='Series';drawPage()}
return {draw:drawPage,layout:v=>{layout=v;grid=v=='a';search='';drawPage()},theme:()=>{dark=!dark;drawPage()},menu,pick,example:i=>{search='';pick(i)},mute:k=>{muted.has(k)?muted.delete(k):muted.add(k);drawPage()},tab:t=>{tab=t;offset=0;drawPage()},page:i=>{offset+=20*i;drawPage()},live:()=>{live=!live;drawPage()},resetWhere:()=>{predicate=false;drawPage()},resetTime:()=>{end=60;mins=60;offset=0;drawPage()}}
})()
draw=study.draw
change=study.layout
draw()
