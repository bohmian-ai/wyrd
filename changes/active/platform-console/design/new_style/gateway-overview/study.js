// Fictional, deterministic windows. Each range represents one complete sample page.
const gatewayShell=draw
page='execution';variant='c';
const gateway=(()=>{
const catalog=[
 ['agent-prod','gpt-4.1',27450,125,57,1.92,14837,0],
 ['agent-prod','gpt-4.1-mini',53129,83,110,1.14,4490,0],
 ['code-review','claude-sonnet-4',12417,73,12,3.82,19316,0],
 ['embeddings','text-embedding-3-small',63507,22,0,.26,751,0],
 ['eval-judge','gpt-4.1',7401,21,0,2.65,9308,0],
 ['internal-chat','llama-3.3-70b',3842,6,8,1.55,null,3828],
 ['support','claude-haiku-4-5',18268,61,144,1.28,4345,0],
 ['support','gpt-4.1-mini',34122,547,78,2.95,3630,0]
]
let layout='c',days=7,dep=q.get('dep')||'',mode=q.get('mode')||'normal'
const fmt=n=>n.toLocaleString('en-US'),money=n=>n==null?'Unknown':'$'+(n/100).toFixed(2)
const compact=n=>n===null?'—':n>=1e6?(n/1e6).toFixed(2)+'M':fmt(Math.round(n/1000))+'K'
const button=(name,cmd,cls)=>action(name,'gateway.'+cmd,cls)
const sum=a=>a.reduce((x,y)=>x+y,0)
const allocate=(n,weights)=>{let s=0,prev=0;const total=sum(weights);return weights.map(w=>{s+=w;const t=Math.round(n*s/total),piece=t-prev;prev=t;return piece})}
function sample(){
 const length=days===1?24:days===7?28:30
 const ids=Array.from({length},(_,i)=>i)
 const bump=i=>Math.exp(-Math.pow((i-length*.665)/1.4,2))
 const rows=catalog.map(([name,model,count,bad,blocked,p95,cents,unknown],j)=>{
  const scale=n=>Math.round(n*days/7),failed=scale(bad),refused=scale(blocked),requests=scale(count),ok=requests-failed-refused
  const success=allocate(ok,ids.map(i=>1+.26*Math.sin(i*1.51+j*.1)+.14*Math.cos(i*.72)+.55*bump(i)))
  const failures=allocate(failed,ids.map(i=>1+((j*3+i)%7)/5+(j===7?42:3)*bump(i)))
  const refusals=allocate(refused,ids.map(i=>1+((j+i)%4)/3+5*Math.exp(-Math.pow((i-length*.38)/1.5,2))))
  return {name,model,requests,failed,refused,p95,cost:cents===null?null:scale(cents),unpriced:unknown?ok:0,input:ok*(380+j*122),output:j===3?null:ok*(62+j*16),cache:j===3||j===5?null:ok*(80+j*33),success,failures,refusals}
 }).filter(r=>!dep||r.name===dep)
 const total=k=>sum(rows.map(r=>r[k]??0))
 const series=k=>ids.map(i=>sum(rows.map(r=>r[k][i])))
 // Percentiles stand in for independent server values at each bucket.
 const base=({'agent-prod':1.41,'code-review':3.82,embeddings:.26,'eval-judge':2.65,'internal-chat':1.55,support:2.7})[dep]||1.82
 const p95=ids.map(i=>base*(.83+.09*Math.sin(i*1.3)+.07*Math.cos(i*.65)+(dep&&dep!=='support'?.25:1.14)*bump(i)))
 const p50=ids.map(i=>base*(.31+.035*Math.sin(i*.8)+.12*bump(i)))
 return {rows,total,series,p95,p50,length,known:rows.some(r=>r.cost!==null)}
}
function metrics(s){
 const t=s.total,failed=t('failed')
 const entries=[['Requests',fmt(t('requests'))],['Failed',(failed/t('requests')*100).toFixed(2)+'%','fail',fmt(failed)+' calls'],['Refused by policy',fmt(t('refused')),'refuse'],['Known cost · USD',mode==='cost'?'Unavailable':s.known?money(t('cost')):'Unknown'],['Unpriced calls',fmt(t('unpriced')),t('unpriced')?'unpriced':'']]
 return '<div class="statsW">'+(([0,1,2,3,4])).map(i=>{const [label,value,cls,extra]=entries[i];return '<div><span>'+label+'</span><div><b class="'+(cls||'')+'">'+value+'</b>'+(extra?'<small>'+extra+'</small>':'')+'</div></div>'}).join('')+'</div>'
}
const date=i=>new Date(Date.UTC(2026,11,18-days)+i*(days===1?1:days===7?6:24)*3600000)
const stamp=i=>date(i).toLocaleString('en-US',{timeZone:'UTC',month:'short',day:'numeric'})
const tick=i=>days===1?date(i).toISOString().slice(11,16):stamp(i)
const legend=(label,color)=>'<span><i style="background:var(--'+color+')"></i>'+label+'</span>'
function plot(s,title,sets,bars=false){
 const w=960,h=100,n=s.length,step=w/n,max=Math.max(...sets.flatMap(x=>x[1]),.01)
 const unit=title==='Latency',ceil=unit?Math.ceil(max*2)/2:Math.max(1,Math.ceil(max/(max>1000?1000:10))*(max>1000?1000:10))
 const y=v=>h-v/ceil*100
 const grid=[0,50,100].map(v=>'<path d="M0 '+v+'H960" stroke="var(--edge)" vector-effect="non-scaling-stroke"/>').join('')
 const marks=sets.map(([label,values,color])=>bars?values.map((v,i)=>'<rect x="'+(i+.105)*step+'" y="'+y(v)+'" width="'+step*.79+'" height="'+(h-y(v))+'" rx="2" fill="var(--'+color+')"/>').join(''):'<polyline fill="none" stroke="var(--'+color+')" vector-effect="non-scaling-stroke" stroke-width="2" stroke-linejoin="round" points="'+values.map((v,i)=>(i+.5)*step+','+y(v)).join(' ')+'"/>').join('')
 const axis=Array.from({length:days===7?7:6},(_,i)=>'<span>'+tick(i*n/(days===7?7:6))+'</span>').join('')
 const key=bars?'':sets.map(([l,v,c])=>legend(l,c)).join('')
 return '<div class="plotW"><div class="labelW"><b>'+title+'</b><div>'+key+'</div></div><div class="fieldW"><div class="scaleW"><span>'+(unit?ceil+' s':fmt(ceil))+'</span><span>0</span></div><div class="canvasW" tabindex="0" aria-label="'+title+' by interval" onpointermove="gateway.inspect(event,this)" onpointerleave="gateway.clear()" onkeydown="gateway.key(event)" onblur="gateway.clear()"><svg viewBox="0 0 960 100" preserveAspectRatio="none">'+grid+marks+'</svg><div class="hairW"></div><div class="ticksW">'+axis+'</div></div></div></div>'
}
function charts(s){
 const lag=mode==='latency'?'<div class="missingW">'+icon('triangle-alert',16)+'Latency unavailable for this window</div>':plot(s,'Latency',[['p50',s.p50,'median'],['p95',s.p95,'tail']])
 return '<section class="chartsW">'+plot(s,'Successful calls',[['Succeeded',s.series('success'),'bar']],true)+plot(s,'Failures and refusals',[['Failed',s.series('failures'),'failure'],['Refused',s.series('refusals'),'amber']])+lag+'</section>'
}
function table(s){
 const labels=['Deployment','Model','Requests','Failed','Refused','p95','Input','Output','Cache read','Known cost']
 const order=([0,1,2,3,4,5,6,7,8,9])
 const body=s.rows.map(r=>{
  const cells=[r.name,r.model,fmt(r.requests),fmt(r.failed),fmt(r.refused),r.p95.toFixed(2)+' s',compact(r.input),compact(r.output),compact(r.cache),r.cost===null?'<span class="unpriced">Unknown</span>':money(r.cost)]
  return '<tr>'+order.map(i=>'<td class="col'+i+'"'+(i>=6&&i<=8?' title="'+(r[['input','output','cache'][i-6]]?.toLocaleString('en-US')??'Not reported')+'"':'')+'>'+cells[i]+'</td>').join('')+'</tr>'
 }).join('')
 return '<section class="modelsW"><div class="headingW"><h2>Deployment and model</h2>'+space+'<span>Tokens · Input, output and cache read</span></div><div class="scrollTableW"><table><thead><tr>'+order.map(i=>'<th class="col'+i+'">'+labels[i]+'</th>').join('')+'</tr></thead><tbody>'+body+'</tbody></table></div></section>'
}
let active,idx=0
function clear(){document.querySelectorAll('.hairW').forEach(x=>x.hidden=true);$('#tipW').hidden=true}
function show(i,el){
 const s=active;idx=Math.max(0,Math.min(s.length-1,i))
 const fraction=(idx+.5)/s.length
 document.querySelectorAll('.hairW').forEach(x=>{x.hidden=false;x.style.left=(100*fraction)+'%'})
 const tip=$('#tipW'),rect=el.getBoundingClientRect()
 const label=stamp(idx)+' · '+date(idx).toISOString().slice(11,16)+' UTC'
 tip.innerHTML='<b>'+label+'</b>'+[['Succeeded',fmt(s.series('success')[idx])],['Failed',fmt(s.series('failures')[idx])],['Refused by policy',fmt(s.series('refusals')[idx])],...(mode==='latency'?[]:[['p50',s.p50[idx].toFixed(2)+' s'],['p95',s.p95[idx].toFixed(2)+' s']])].map(([l,v])=>'<div>'+l+'<strong>'+v+'</strong></div>').join('')
 tip.hidden=false
 const x=rect.left+fraction*rect.width
 tip.style.left=(x+235>innerWidth?x-230:x+14)+'px'
 tip.style.top=Math.min(innerHeight-195,Math.max(8,rect.top-50))+'px'
}
function inspect(e,el){const rect=el.getBoundingClientRect();show(Math.floor((e.clientX-rect.left)/rect.width*active.length),el)}
function key(e){if(e.key==='Escape')clear();if(['ArrowLeft','ArrowRight'].includes(e.key)){e.preventDefault();show(idx+(e.key==='ArrowLeft'?-1:1),e.currentTarget)}}
function render(){
 gatewayShell()
 document.querySelectorAll('nav .product').forEach(el=>el.classList.toggle('on',el.title==='Gateway'))
 $('#study').innerHTML='<b>Gateway overview</b>'+space+'<select aria-label="Sample state" onchange="gateway.mode(this.value)">'+[['normal','All panels'],['latency','Latency unavailable'],['cost','Cost summary unavailable']].map(([k,v])=>'<option value="'+k+'" '+(mode===k?'selected':'')+'>'+v+'</option>').join('')+'</select>'+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
 $('aside').innerHTML=$('aside .org').outerHTML+[['layout-grid','Overview'],['server','Deployments'],['sliders-horizontal','Controls'],['wallet','Pricing']].map(([ic,n],i)=>i===1||i===2?'<a class="link" href="../gateway-'+n.toLowerCase()+'/index.html">'+icon(ic,16)+n+'</a>':'<div class="link '+(i?'':'active')+'">'+icon(ic,16)+n+'</div>').join('')
 const s=active=sample()
 const top='<div class="barM">'+action(icon('panel-left',17),'fold()','sq','Toggle sidebar')+'Gateway'+right+'<b>Overview</b>'+space+'<small>UTC</small></div>'
 const filters='<div class="filtersW"><label>'+icon('server',16)+'<select aria-label="Deployment" onchange="gateway.deployment(this.value)"><option value="">All deployments</option>'+[...new Set(catalog.map(r=>r[0]))].map(n=>'<option '+(n===dep?'selected':'')+'>'+n+'</option>').join('')+'</select></label><div class="rangeW">'+[1,7,30].map(d=>button(d===1?'24h':d+'d','range('+d+')',d===days?'onW':'offW')).join('')+'</div>'+space+'<small>'+stamp(0)+' – '+stamp(s.length-1)+', 2026　·　'+(days===1?'1h':days===7?'6h':'1d')+' intervals</small></div>'
 const recording='<details class="recordW"><summary>'+right+icon('database',15)+'Call recording <span>This server only</span></summary><div>Rows staged for Bifrost <b>81,346</b> · last Dec 17, 23:59 UTC　 Rows lost <b>0</b></div></details>'
 $('main').className='pullList gatewayW gw-'+layout
 $('main').innerHTML=top+filters+'<div class="bodyW">'+metrics(s)+((charts(s)+table(s)))+recording+'</div><div id="tipW" hidden></div>'
 clear()
 $('footer').innerHTML='<span class="pair">'+icon('eye',14)+' Sample usage</span>Northstar / Gateway'+space+'<span>'+s.rows.length+' deployment and model pairs</span>'
}
return {render,clear,inspect,key,range:n=>{days=n;render()},deployment:n=>{dep=n;render()},layout:l=>{layout=l;render()},mode:m=>{mode=m;render()}}
})()
draw=gateway.render;change=gateway.layout;draw()
