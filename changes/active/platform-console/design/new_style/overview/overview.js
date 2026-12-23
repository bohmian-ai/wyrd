// Local layout comparison. The same synthetic checkout incident drives every view.
const overview=(()=>{
page='trace';variant='c'
const btn=(name,fn,cls='',hint='')=>action(name,'overview.'+fn,cls,hint)
const data=[
 ['billing','1.8.4',186,.047,813,'POST /charges','Payment upstream timed out'],
 ['checkout','2.6.1',510,.019,627,'POST /checkout','Payment authorization failed'],
 ['wyrd-gateway','3.1.0',291,.007,1240,'POST /v1/chat','Provider deadline exceeded'],
 ['support-agent','1.4.5',177,.004,1710,'invoke_agent support','Tool call timed out'],
 ['inventory','2.0.8',321,.002,92,'GET /stock','Stock lookup failed'],
 ['orders','4.2.0',398,.001,145,'GET /orders','Order lookup failed'],
 ['events','1.9.1',246,0,45,'orders publish','Publish failed'],
 ['policy-api','1.2.3',139,0,86,'GET /policy','Policy unavailable'],
 ['notifications','1.7.6',134,0,58,'notifications send','Send failed']]
let layout='c',service=-1,env='Production',from=0,to=24,focus=null,scroll=0,selectedSort='rate',ascending=false
const num=n=>n.toLocaleString('en-US'),pct=x=>(100*x).toFixed(2)+'%',dur=n=>n>=1000?(n/1000).toFixed(2)+' s':Math.round(n)+' ms'
const time=(i,len=5)=>new Date(Math.round(46800000+i*300000)).toISOString().slice(11,11+len)
const range=()=>time(from)+' – '+time(to)+' UTC'
const noise=n=>{let x=Math.imul(n+881,2654435761);return (Math.imul(x^(x>>>15),2246822519)>>>0)/4294967296}
const sum=(a,key)=>a.reduce((v,r)=>v+r[key],0)
const bucket=(i,k)=>{
 const d=data[k],peak=Math.exp(-(((i-18)/1.7)**2)),impact=k<2&&env=='Production'?peak:0
 const entries=Math.round(d[2]*(.75+noise(50*k+i)*.43+peak*.38)*(env=='Production'?1:.24))
 const roots=Math.round(entries*[.29,1,.37,.79,.25,.83,.19,.12,.15][k])
 const rate=d[3]*(.42+noise(i+10*k)*.54+impact*4.6)*(env=='Production'?1:.22)
 const errors=Math.round(entries*rate),failed=Math.min(errors,Math.round(roots*rate))
 const p95=d[4]*(.64+.34*noise(i*7+13*k)+impact*1.95)
 return {entries,roots,errors,failed,p95,logs:entries*3+Math.round(roots*noise(i+k)),badLogs:errors*2+Math.round(noise(i+4*k)*3)}
}
// Illustrative root and entry duration distributions for a whole-window p95.
function windowP95(bins,count){
 const points=[]
 for(const b of bins){
  for(let i=0;i<b[count];i++){
   const x=(i+.5)/b[count]
   points.push(b.p95*(x<=.95?(x/.95)**2:1+10*(x-.95)))
  }
 }
 points.sort((a,b)=>a-b)
 return Math.round(points[Math.floor(points.length*.95)])
}
function sample(){
 const services=data.map(([name,version],k)=>{
 const bins=Array.from({length:to-from},(_,i)=>bucket(i+from,k))
 const entries=sum(bins,'entries'),errors=sum(bins,'errors')
 return {name,version,k,bins,entries,errors,rate:errors/entries,p95:windowP95(bins,'entries')}
 }).filter(r=>service<0||r.k==service)
 const bins=Array.from({length:to-from},(_,j)=>{
 const a=services.map(r=>r.bins[j]),roots=sum(a,'roots'),failed=sum(a,'failed')
 const p95=service<0?Math.round(520+noise(j+from)*170+(env=='Production'?1140*Math.exp(-(((j+from-18)/1.7)**2)):0)):Math.round(a[0].p95)
 return {roots,failed,rate:failed/roots,p95,p50:Math.round(p95*(.19+noise(j+from+32)*.11)),logs:sum(a,'logs'),badLogs:sum(a,'badLogs')}
 })
 const failures=[]
 for(let i=to-1;i>=from&&failures.length<6;i--){
 const a=services.filter(r=>r.bins[i-from].failed>0)
 for(let j=0;j<Math.max(0,...a.map(r=>r.bins[i-from].failed))&&failures.length<6;j++){
 for(const r of a)if(failures.length<6&&r.bins[i-from].failed>j)failures.push({k:r.k,at:i+.97-(j*data.length+r.k)*.013,d:Math.round(r.bins[i-from].p95*(1.16+noise(i+r.k+j)*.42))})
 }}
 const roots=sum(bins,'roots'),failed=sum(bins,'failed')
 return {bins,services,failures,roots,failed,rate:failed/roots,logs:sum(bins,'logs'),badLogs:sum(bins,'badLogs'),p95:windowP95(bins,'roots')}
}
let current
function scope(){
 const pick=(key,g,v)=>btn(icon(g,15)+v+down,`menu('${key}')`,'btn scope')
 return `<div class="toolbar b"><div class="controls">${pick('Service','server',service<0?'All services':data[service][0])}${pick('Environment','layers',env)}${pick('Time range','clock',range())}${space}${from||to!=24||service>=0||env!='Production'?btn('Reset filters','reset()','mini'):''}${btn(icon('refresh-cw',15)+' Refresh','draw()','btn')}</div></div>`
}
function totals(){
 const r=current
 const list=[['Requests',num(r.roots),'Trace roots'],['Error rate',pct(r.rate),num(r.failed)+' failed requests'],['Latency · p95',dur(r.p95),'Across requests'],['Services',r.services.length,'Distinct names'],['Logs',num(r.logs),num(r.badLogs)+' error logs']]
 return `<section class="numbers">${list.map(([key,v,sub],i)=>`<div><span>${key}</span><b class="${i==1&&r.failed?'bad':''}">${v}</b><small>${sub}</small></div>`).join('')}</section>`
}
function signals(){
 const r=current,a=r.bins
 const items=[['roots','Requests',num(r.roots)],['rate','Error rate',pct(r.rate)],['p95','Latency · p95',dur(r.p95)]]
 return `<section class="trend">${items.map(([key,label,total])=>{
 const peak=Math.max(...a.map(b=>b[key]))
 const ceil=key=='rate'?Math.max(1,Math.ceil(peak*100))*.01:key=='roots'?Math.ceil(peak/100)*100:Math.ceil(peak/50)*50
 const max=key=='roots'?num(ceil):key=='rate'?Math.round(ceil*100)+'%':dur(ceil)
 const line=k=>`<svg viewBox="0 0 1000 100" preserveAspectRatio="none"><path fill="none" stroke="${k=='rate'?'var(--failure)':k=='p50'?'var(--s1)':'var(--s2)'}" stroke-width="${k=='p50'?1.6:2.1}" vector-effect="non-scaling-stroke" stroke-linecap="round" stroke-linejoin="round" d="${a.map((v,i)=>(i?'L':'M')+((i+.5)*1000/a.length).toFixed(1)+' '+(99-97*v[k]/ceil).toFixed(1)).join(' ')}"/></svg>`
 return `<div class="trackrow"><div class="metriclabel"><span>${label}</span>${('<strong>'+total+'</strong>')}<small>${key=='p95'?'<i></i> p95　<i></i> p50':key=='roots'?'Trace roots':'Failed roots'}</small></div><div class="overviewChart"><div class="yscale"><span>${max}</span><span>0</span></div>${key=='roots'?a.map(v=>`<div class="tickbar" style="height:${100*v.roots/ceil}%"></div>`).join(''):line(key)+(key=='p95'?line('p50'):'')}<i class="hair" hidden></i><div class="brush" hidden></div></div></div>`
 }).join('')}<div class="xlabel"><span>5 min intervals</span><div>${Array.from({length:Math.min(6,a.length)+1},(_,j)=>'<span>'+time(from+Math.round(j*a.length/Math.min(6,a.length)))+'</span>').join('')}</div></div><div class="tip" hidden></div></section>`
}
function services(){
 const a=current.services.slice().sort((x,y)=>(typeof x[selectedSort]=='string'?x[selectedSort].localeCompare(y[selectedSort]):x[selectedSort]-y[selectedSort])*(ascending?1:-1)||x.name.localeCompare(y.name))
 const head=(k,v)=>btn(v+(selectedSort==k?icon(ascending?'arrow-up':'arrow-down',13):''),`sort('${k}')`,selectedSort==k?'activeSort':'')
 return `<section class="svc"><div class="sectiontitle"><strong>Services</strong><b>${a.length}</b>${space}<span>Service entry spans</span></div>
 <div class="matrix"><table><thead><tr><th>${head('name','Service')}</th><th>${head('version','Version')}</th><th>${head('entries','Entries')}</th><th>${head('errors','Errors')}</th><th>${head('rate','Error rate')}</th><th>${head('p95','p95')}</th></tr></thead><tbody>${a.map(r=>`<tr onclick="if(!event.target.closest('button'))overview.service(${r.k})"><td>${btn(icon('server',14)+r.name,`service(${r.k})`,'serviceName','Filter overview to '+r.name)}</td><td><code>${r.version}</code></td><td>${num(r.entries)}</td><td>${num(r.errors)}</td><td><div class="ratecell"><i><em style="width:${100*r.rate/Math.max(.0001,...a.map(v=>v.rate))}%"></em></i><span class="${r.errors?'bad':''}">${pct(r.rate)}</span></div></td><td>${dur(r.p95)}</td></tr>`).join('')}</tbody></table></div></section>`
}
function failures(){
 return `<section class="failures"><div class="sectiontitle"><strong>Recent failures</strong>${space}<span>Trace roots</span></div>${current.failures.map(({at,k,d},j)=>`<button class="failureline" onclick="overview.trace(${j})">${icon('circle-x',15)}<div><span><b>${data[k][0]}</b>${data[k][5]}</span><small>${data[k][6]}</small></div><div><code>${time(at,8)}</code><small>${dur(d)}</small></div>${icon('arrow-up-right',14)}</button>`).join('')||'<div class="noerror">'+icon('circle-check',16)+' No failed requests in this window.</div>'}</section>`
}
function drawPage(){
 shellDraw()
 $('#study').innerHTML='<b>Overview study</b>'+space+btn(icon('sun')+(dark?'Light':'Dark'),'theme()','choice')
 const a=$('aside')
 a.innerHTML=a.innerHTML.split('<div class="separator">')[0]
 a.querySelector('.active')?.classList.remove('active')
 ;[...a.querySelectorAll('.link')].find(el=>el.textContent.trim()==(focus?'Traces':'Overview'))?.classList.add('active')
 const grip=$('#resize');grip.onpointerdown=e=>{grip.setPointerCapture(e.pointerId);grip.onpointermove=m=>{widths.c=Math.max(190,Math.min(340,m.clientX-56));syncWidth()};grip.onlostpointercapture=()=>grip.onpointermove=null}
 if(focus){showTrace(focus);return}
 current=sample()
 const main=$('main');main.className='explore overview layout-'+layout
 const tables='<div class="lower">'+services()+failures()+'</div>'
 const summary=`<div class="compacttotals"><span>${icon('waypoints',14)} ${num(current.failed)} failed requests</span><span>${icon('server',14)} ${current.services.length} ${current.services.length==1?'service':'services'}</span><span>${icon('scroll-text',14)} ${num(current.logs)} logs</span><span>${num(current.badLogs)} error logs</span></div>`
 main.innerHTML=`<div class="top">${action(icon('panel-left',17),'fold()','sq','Toggle sidebar')} <span class="muted">Observe</span>${right}Overview${space}<span class="subtle">${env} · UTC</span></div>${scope()}<div class="board">${((signals()+summary+tables))}</div>`
 $('footer').innerHTML=`<span class="pair">${icon('eye',14)} Sample telemetry</span>Northstar / ${env}${space}${range()}`
 $('.board').scrollTop=scroll
 bind()
}
function bind(){
 const charts=[...document.querySelectorAll('.overviewChart')],tip=$('.tip'),a=current.bins,trend=$('.trend')
 const markers=(sel,fn)=>charts.forEach(c=>fn(c.querySelector(sel)))
 charts.forEach(c=>{
 const point=e=>Math.min(a.length-1,Math.max(0,Math.floor((e.clientX-c.getBoundingClientRect().left)/c.clientWidth*a.length)))
 let first=null
 c.onpointermove=e=>{const i=point(e)
 if(first!=null){markers('.brush',b=>{b.hidden=false;b.style.left=100*Math.min(first,i)/a.length+'%';b.style.width=100*(1+Math.abs(first-i))/a.length+'%'});return}
 const v=a[i]
 markers('.hair',b=>{b.hidden=false;b.style.left=100*(i+.5)/a.length+'%'})
 tip.hidden=false;tip.style.left=Math.max(0,Math.min(trend.clientWidth-216,e.clientX-trend.getBoundingClientRect().left+13))+'px'
 tip.innerHTML=`<b>${time(from+i)} – ${time(from+i+1)} UTC</b><div>Requests <span>${num(v.roots)}</span></div><div>Error rate <span>${pct(v.rate)}</span></div><div>p50 <span>${dur(v.p50)}</span></div><div>p95 <span>${dur(v.p95)}</span></div>`}
 c.onpointerleave=()=>{tip.hidden=true;markers('.hair',b=>b.hidden=true)}
 c.onpointerdown=e=>{first=point(e);tip.hidden=true;c.setPointerCapture(e.pointerId)}
 c.onpointerup=e=>{if(first==null)return;let i=point(e),n=Math.abs(i-first)+1
 if(n>=2){from+=Math.min(i,first);to=from+n;refresh()}
 first=null;markers('.brush',b=>b.hidden=true)}
 })
}
function refresh(){scroll=0;drawPage()}
function menu(k){
 const d=$('#facets'),opts=k=='Service'?['All services',...data.map(r=>r[0])]:k=='Environment'?['Production','Staging']:['Last 2 hours','Last hour','Last 30 minutes']
 d.innerHTML='<div class="line"><b>'+k+'</b>'+space+action(icon('x'),'this.closest(\'dialog\').close()','mini')+'</div>'
 opts.forEach((text,i)=>{const el=document.createElement('button');el.className='link';el.textContent=text;el.onclick=()=>{d.close();if(k=='Service')service=i-1;else if(k=='Environment')env=text;else{from=[0,12,18][i];to=24}refresh()};d.append(el)})
 d.showModal()
}
function trace(j){
 const {at,k,d}=current.failures[j],uid=Array.from({length:4},(_,i)=>Math.floor(noise(Math.round(at*1e4)+i)*2**32).toString(16).padStart(8,'0')).join('')
 const name=data[k][0],msg=data[k][6],child=['POST /v1/charges','POST /charges','chat gpt-4.1','execute_tool policy','GET stock','SELECT orders'][k]
 const rows=[[-1,data[k][5],0,d,0,'Server',{'deployment.environment.name':env,'service.version':data[k][1],'error.message':msg}],[0,'validate',3,Math.round(.06*d),0,'Internal',{}],[0,child,Math.round(.09*d),Math.round(.87*d),k==1?1:0,'Client',k==0?{'error.type':'TimeoutError','server.address':'payments.internal'}:k==2?{'gen_ai.operation.name':'chat','gen_ai.request.model':'gpt-4.1'}:k==3?{'gen_ai.operation.name':'execute_tool'}:k>=4?{'db.system.name':k==4?'redis':'postgresql'}:{'error.type':'PaymentError'}]]
 focus={id:uid,index:0,start:Math.round(46800000+at*300000),duration:d,services:k==1?[name,'billing']:[name],ids:rows.map((_,i)=>uid.slice(i*8,16+i*8)),errors:[true,false,true],matches:[true,false,false],rows,colors:['var(--s0)',k==1?'var(--s2)':'var(--s0)']}
 scroll=$('.board').scrollTop
 history.pushState({},'','#'+uid+'/'+focus.ids[0]);drawPage()
}
window.onpopstate=()=>{focus=null;drawPage()}
return {draw:drawPage,layout:v=>{layout=v;focus=null;refresh()},theme:()=>{dark=!dark;drawPage()},service:i=>{service=i;refresh()},menu,reset:()=>{service=-1;env='Production';from=0;to=24;refresh()},trace,sort:k=>{ascending=selectedSort==k?!ascending:k=='name'||k=='version';selectedSort=k;scroll=$('.board').scrollTop;drawPage()}}
})()
draw=overview.draw
change=overview.layout
draw()
