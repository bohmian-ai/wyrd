// Dashboard editing study. No SQL is executed and all saves are in memory.
const desk=(()=>{
page='trace';variant='c'
const b=(label,fn,css='btn',tip='')=>action(label,'desk.'+fn,css,tip)
const esc=t=>escapeText(String(t)).replaceAll('"','&quot;')
const initial=[
 ['Requests','Stat',0,0,4,2,5],['Error rate','Stat',4,0,4,2,4],['p95 latency','Stat',8,0,4,2,12],
 ['Request latency','Time series',0,2,7,5,0],['Request volume','Bar',7,2,5,5,7],
 ['Slowest operations','Table',0,7,7,5,3],['Failed requests','Time series',7,7,5,5,6]]
const source=initial.map(([name,type,x,y,w,h,pin],id)=>({id,name,type,x,y,w,h,pin,signal:id,measure:'p95',unit:'ms'}))
let layout=(q.get('layout')==='b'?'b':'c'),editing=q.has('edit'),active=editing?3:null,expanded=false,rev=24,conflict=false,serial=7
let saved=structuredClone(source),draft=structuredClone(source),offset=0,msg='',from=9,to=15,service='checkout',env='Production',region='All regions',previewed=false
const current=()=>draft.find(p=>p.id==active)
const changed=()=>JSON.stringify(saved)!=JSON.stringify(draft)
const sql=p=>`SELECT
  date_bin(INTERVAL '5 minutes',
    start_time_unix_nano) AS time,
  approx_percentile_cont(
    duration_nano, ${p.measure=='p99'?'0.99':p.measure=='p50'?'0.50':'0.95'}
  ) / 1e6 AS ${p.measure},
  approx_percentile_cont(
    duration_nano, ${p.measure=='p50'?'0.95':'0.50'}
  ) / 1e6 AS ${p.measure=='p50'?'p95':'p50'}
FROM bifrost.traces.spans
WHERE start_time_unix_nano >= $1
  AND start_time_unix_nano < $2
  AND parent_span_id IS NULL
GROUP BY 1 ORDER BY 1`
const options=(a,x)=>a.map(v=>`<option ${x==v?'selected':''}>${v}</option>`).join('')
const time=x=>new Date(Date.UTC(2026,11,17)+x*3600000).toISOString().slice(11,16)
const tick=x=>to-from>24?new Date(Date.UTC(2026,11,17)+x*3600000).toISOString().slice(5,10):time(x)
const factor=()=> (env=='Production'?1:.52)*(region=='All regions'?1:.74)*(service=='checkout'?1:.62)
const noise=i=>{const n=Math.sin(i*64.48+5)*5419;return n-Math.floor(n)}
const vals=(key,n=72)=>Array.from({length:n},(_,i)=>{
 const j=72*(from-9+(to-from)*(i+.5)/n)/6,peak=Math.exp(-(((j-51)/5.8)**2)),f=factor()
 const base=1+.15*Math.sin(j/2)+noise(Math.floor(j)*2)*.25+peak*(1.85+.35*Math.cos(j*2))
 return Math.round(f*(key=='Volume'?(310+noise(i)*180+peak*230):key=='Errors'?(1+noise(i)*6+peak*34):base*({p50:94,p95:319,p99:420}[key]||319)))
})
const sum=v=>v.reduce((a,n)=>a+n,0)
const colors={p95:'var(--s0)',p50:'var(--s2)',p99:'var(--s1)',Volume:'var(--bar)',Errors:'var(--failure)'}
function plot(p,small=false){
 const keys=p.signal==6?['Errors']:p.signal==4?['Volume']:p.signal==3?[p.measure,...(p.measure=='p50'?['p95']:['p50'])]:[p.signal==0?'Volume':p.signal==1?'Errors':'p95']
 const bars=p.type=='Bar',n=bars?36:72
 const series=keys.map(k=>vals(k,n)),top=Math.max(...series.flat()),step=top>100?100:5,max=Math.ceil(top/step/2)*step*2
 const body=bars?series[0].map(v=>`<i style="height:${v*100/max}%;background:${colors[keys[0]]}"></i>`).join(''):series.map((v,k)=>{
 const points=v.map((num,i)=>(i?'L':'M')+((i+.5)/n*1000).toFixed(2)+' '+(99-num/max*97).toFixed(2)).join(' ')
 return `<svg viewBox="0 0 1000 100" preserveAspectRatio="none">${k?'':'<path d="'+points+' L993 100 H7 Z" fill="'+colors[keys[k]]+'" opacity=".075"/>'}<path d="${points}" fill="none" stroke="${colors[keys[k]]}" stroke-width="${k?1.6:2}" vector-effect="non-scaling-stroke" stroke-linejoin="round"/></svg>`
 }).join('')
 const unit=keys[0].startsWith('p')?p.unit:''
 return small?`<div class="spark">${body}</div>`:`<div class="plotBox"><div class="graphArea" data-signal="${p.id}"><div class="vlabels"><span>${max}</span><span>${max/2}</span><span>0</span></div>${body}<div class="zoomBox" hidden></div></div><div class="xlabels">${[0,1,2,3,4].map(i=>'<span>'+tick(from+(to-from)*i/4)+'</span>').join('')}</div><div class="seriesKey">${keys.slice(0,bars?1:2).map(k=>'<span><i style="background:'+colors[k]+'"></i>'+k+'</span>').join('')}${space}${unit}</div></div>`
}
function visual(p){
 if(p.type=='Stat'){
 const num=sum(vals('Volume')),err=sum(vals('Errors')),v=p.signal==0?num.toLocaleString('en-US'):p.signal==1?(100*err/num).toFixed(2)+'%':Math.round((p.measure=='p99'?790:p.measure=='p50'?151:584)*factor())+' '+p.unit
 return `<div class="statbody"><strong class="${p.signal==1?'bad':''}">${v}</strong>${plot(p,true)}</div>`
 }
 if(p.type=='Table'){
 const ops=['POST /checkout','POST /charges','GET /inventory','GET /cart','GET /orders/{id}']
 return `<div class="miniTable"><table><thead><tr>${(p.signal==5?['Operation','Requests','Errors','p95 ↓']:['Time','p50','p95','p99']).map(v=>'<th>'+v+'</th>').join('')}</tr></thead><tbody>${ops.map((op,i)=>`<tr>${(p.signal==5?[op,Math.round([6480,5970,4760,3910,2772][i]*factor()).toLocaleString('en-US'),Math.round([93,76,26,8,0][i]*factor()),Math.round([919,620,201,164,97][i]*factor())+' ms']:[time(to-(to-from)*(i+1)/72),...['p50','p95','p99'].map(k=>vals(k)[71-i]+' ms')]).map(v=>'<td>'+v+'</td>').join('')}</tr>`).join('')}</tbody></table></div>`
 }
 return plot(p)
}
function place(){
 const done=[]
 for(const p of draft){
 let r={...p},hit
 while((hit=done.find(a=>a.x<r.x+r.w&&a.x+a.w>r.x&&a.y<r.y+r.h&&a.y+a.h>r.y)))r.y=hit.y+hit.h
 if(editing&&false&&active==p.id){r.h=Math.max(5,r.h)}
 done.push(r)
 }
 return done
}
function box(p){
 const header=`<div class="panelHead">${editing?`<button class="moveGrip" title="Drag or use arrow keys. Shift resizes." aria-label="Move ${esc(p.name)}">${icon('grip-vertical',15)}</button>`:''}<b>${esc(p.name)}</b>${space}${editing?b(icon('sliders-horizontal',15),'select('+p.id+')','mini','Configure panel'):b(icon('maximize-2',14),'inspect('+p.id+')','mini','Expand panel')}</div>`
 const inline=editing&&false&&!expanded&&p.id==active
 return `<article data-board="${p.id}" style="grid-column:${p.x+1}/span ${p.w};grid-row:${p.y+1}/span ${p.h}" class="boardPanel ${editing&&active==p.id?'selectedPanel':''}">${header}${inline?editor(p,'inline'):visual(p)}${editing?'<div class="resizeGrip" title="Resize"></div>':''}</article>`
}
function editor(p,mode){
 const pinned=!!p.pin,full=mode=='full',inline=mode=='inline'
 const title=`<label>Panel title<input maxlength="120" value="${esc(p.name)}" oninput="desk.title(this.value)"></label>`
 const form=pinned?`<div class="pinned"><div>${icon('pin',15)} Saved chart · r${p.pin}</div><b>${esc(source[p.signal].name)}</b>${p.pin==source[p.signal].pin?b('Use r'+(p.pin+1),'repin()','btn'):'<small>Updated in this draft</small>'}</div>`:`<div class="duo"><label>Visualization<select onchange="desk.type(this.value)">${options(['Time series','Bar','Stat','Table'],p.type)}</select></label><label>Measure<select onchange="desk.measure(this.value)">${options(['p50','p95','p99'],p.measure)}</select></label></div>`
 const query=pinned?'':`<div class="queryEdit"><div class="editLine"><b>SQL</b>${space}${b(icon('play',13)+' Preview','preview()','btn previewBtn')}</div><textarea spellcheck="false" aria-label="Chart SQL" oninput="desk.sql(this.value)">${esc(p.query||sql(p))}</textarea><small>${previewed?'Sample preview · SQL is not executed':'$1 start　 $2 end　 ·　 UTC'}</small></div>`
 const remove=b('Remove panel','remove()','remove')
 return `<section class="editor ${mode}">${inline?'':`<div class="editHeading"><b>${full?'Chart editor':'Panel settings'}</b>${space}${!full?b(icon('maximize-2',15),'expand()','mini','Expand editor'):''}${b(icon('x',16),'finish()','mini','Close settings')}</div>`}
 <div class="editForm">${inline?'':`<div class="origin">${icon(pinned?'pin':'chart-line',15)}${pinned?'Pinned revision':'Inline chart'}<span>${p.w} × ${p.h}</span></div>`}${title}${form}${inline?'':`<div class="duo"><label>Width<select onchange="desk.dim('w',+this.value)">${options(Array.from({length:12-p.x},(_,i)=>i+1),p.w)}</select></label><label>Height<select onchange="desk.dim('h',+this.value)">${options(Array.from({length:48},(_,i)=>i+1),p.h)}</select></label></div>`}
 ${!inline&&!full?query:''}${inline&&!pinned?b(icon('file-code',14)+' Edit SQL','expand()','mini'):''}</div>
 <div class="editorActions">${remove}${space}${b('Done','finish()','btn')}</div></section>`+(full?`<section class="focusCanvas"><div class="largePreview"><div class="panelHead"><b>${esc(p.name)}</b>${space}<small>Preview</small></div>${visual(p)}</div>${pinned?'<p class="pinnedNote">This panel uses an exact saved chart revision. Change the pin to update this dashboard.</p>':query}</section>`:'')
}
function selectors(){
 const menu=(key,g,s)=>b(icon(g,15)+s+down,`menu('${key}')`,'btn scope')
 return `<div class="toolbar b"><div class="controls">${menu('Service','server',service)}${menu('Environment','layers',env)}${menu('Region','network',region)}${space}${from!=9||to!=15?b('Reset zoom','resetTime()','mini'):''}${menu('Time range','clock',(to-from==168?'Last 7 days':to-from==24?'Last 24 hours':time(from)+' – '+time(to)+' UTC'))}${b(icon('refresh-cw',15),'refresh()','btn','Refresh dashboard')}</div></div>`
}
function render(){
 shellDraw()
 $('#study').innerHTML='<b>Dashboard workspace</b>'+action('Dashboard',"change('c')",'choice')+action('SQL editor',"change('b')",'choice')+space+b(editing?'View example':'Edit example','toggle()','choice')+b('Conflict','conflict()','choice')+b(icon('sun')+(dark?'Light':'Dark'),'theme()','choice')
 const a=$('aside')
 a.innerHTML=a.innerHTML.split('<h3>Recent</h3>')[0]+'<div class="separator"></div><h3>Recently opened</h3>'+['Checkout health','Payment retries','API traffic'].map(t=>'<div class="link">'+icon('history',14)+t+'</div>').join('')
 a.querySelector('.active')?.classList.remove('active');[...a.querySelectorAll('.link')].find(el=>el.textContent.trim()=='Dashboards')?.classList.add('active')
 const grip=$('#resize');grip.onpointerdown=e=>{grip.setPointerCapture(e.pointerId);grip.onpointermove=m=>{widths.c=Math.max(190,Math.min(340,m.clientX-56));syncWidth();adapt()};grip.onlostpointercapture=()=>grip.onpointermove=null}
 const main=$('main'),p=current(),full=editing&&p&&(layout=='b'||expanded),dock=editing&&p&&!full&&layout=='c'
 main.className='explore dashboardStudy '+(editing?'boardEditing ':'')+(full?'dedicated':dock?'sideEdit':'')+((''))
 const controls=editing?b(icon('plus',15)+' Add panel','add()','btn addBtn')+b('Discard','discard()','btn')+b(conflict?'Save over r'+(rev+1):'Save','save()','btn primary'):b(icon('ellipsis',16),'more()','btn','Dashboard actions')+b(icon('sliders-horizontal',15)+' Edit','edit()','btn primary')
 main.innerHTML=`<div class="top"><div class="crumb">${action(icon('panel-left',17),'fold()','sq','Toggle sidebar')}<span class="muted">Dashboards</span>${right}<strong>Checkout health</strong><code>r${rev}</code></div>${space}<span class="dirty">${editing?(changed()?'Unsaved changes':'Editing'):''}</span>${controls}</div>${selectors()}
 ${conflict?`<div class="conflict">${icon('triangle-alert',16)}<span>Someone saved r${rev+1}. Your draft is still open.</span>${space}${b('Compare','compare()','btn')}${b('Duplicate','duplicate()','btn')}</div>`:''}
 <div class="boardBody">${full?editor(p,'full'):`<div class="gridScroll"><div class="panelGrid">${place().map(box).join('')}</div>${!draft.length?b('Add a panel','add()','btn'):''}</div>${dock?editor(p,'side'):''}`}</div>
 ${msg?`<div class="message">${esc(msg)}</div>`:''}`
 $('footer').innerHTML=`<span class="pair">${icon('eye',14)} Sample data</span>Northstar / ${env}${space}${editing?'Panel layout · '+draft.length+' of 24':'Checkout health · r'+rev}　·　UTC`
 if($('.gridScroll'))$('.gridScroll').scrollTop=offset
 adapt();bind()
}
function adapt(){
 const area=$('.gridScroll')
 const main=$('.dashboardStudy')
 if(main)main.classList.toggle('bottomEdit',main.clientWidth<1086)
 if(area)area.classList.toggle('stacked',area.clientWidth-32<720)
}
function bind(){
 document.querySelectorAll('.boardPanel').forEach(el=>{
 const id=+el.dataset.board
 if(!editing)return
 el.onclick=e=>{if(!e.target.closest('button,input,select,textarea,.editor,.resizeGrip')&&active!=id)select(id)}
 const grip=el.querySelector('.moveGrip')
 grip.onkeydown=e=>{if($('.stacked')||!e.key.startsWith('Arrow'))return;e.preventDefault();const x=(e.key=='ArrowRight')-(e.key=='ArrowLeft'),y=(e.key=='ArrowDown')-(e.key=='ArrowUp');move(id,x,y,e.shiftKey);render();document.querySelector('[data-board="'+id+'"] .moveGrip')?.focus()}
 for(const g of [grip,el.querySelector('.resizeGrip')])g.onpointerdown=e=>{
 if($('.stacked'))return
 e.preventDefault();const col=($('.panelGrid').clientWidth+12)/12,resize=g!=grip
 g.setPointerCapture(e.pointerId);const start=structuredClone(draft)
 g.onpointermove=m=>{draft=structuredClone(start);move(id,Math.round((m.clientX-e.clientX)/col),Math.round((m.clientY-e.clientY)/52),resize)
 for(const r of place()){const box=document.querySelector('[data-board="'+r.id+'"]');box.style.gridColumn=(r.x+1)+'/span '+r.w;box.style.gridRow=(r.y+1)+'/span '+r.h}}
 g.onpointerup=()=>{offset=$('.gridScroll').scrollTop;render()};g.onpointercancel=()=>{draft=start;render()}
 }
 })
 if(!editing)document.querySelectorAll('.graphArea').forEach(el=>{
 const position=e=>Math.min(1,Math.max(0,(e.clientX-el.getBoundingClientRect().left)/el.clientWidth))
 el.onpointerdown=e=>{const a=position(e),z=el.querySelector('.zoomBox');el.setPointerCapture(e.pointerId);el.onpointermove=m=>{const x=position(m);z.hidden=false;z.style.left=100*Math.min(a,x)+'%';z.style.width=100*Math.abs(x-a)+'%'}
 el.onpointerup=m=>{const x=position(m),width=to-from;z.hidden=true;el.onpointermove=null;if(Math.abs(a-x)>.04){to=from+width*Math.max(a,x);from+=width*Math.min(a,x);render()}}}
 })
}
function move(id,x,y,size){
 const p=draft.find(d=>d.id==id)
 if(size){p.w=Math.min(12-p.x,Math.max(1,p.w+x));p.h=Math.min(48,Math.max(1,p.h+y))}
 else {p.x=Math.min(12-p.w,Math.max(0,p.x+x));p.y=Math.max(0,p.y+y)}
}
function select(id){offset=$('.gridScroll')?.scrollTop||0;active=id;expanded=false;previewed=false;render()}
function edit(){editing=true;active=draft.find(d=>d.signal==3)?.id??draft[0]?.id;expanded=false;render()}
function finish(){if(expanded&&layout!='b'){expanded=false;render();return}active=null;expanded=false;render()}
function discard(){draft=structuredClone(saved);conflict=false;expanded=false;editing=false;finish()}
function save(){if(changed()||conflict)rev+=conflict?2:1;saved=structuredClone(draft);discard()}
function show(title,html){
 const d=$('#facets');d.innerHTML='<div class="line"><b>'+title+'</b>'+space+action(icon('x'),'this.closest(\'dialog\').close()','mini')+'</div>'+html;d.showModal()
}
function menu(k){
 const entries={Service:['checkout','billing'],Environment:['Production','Staging'],Region:['All regions','us-east-1','eu-west-1'],'Time range':['Last 15 minutes','Last hour','Last 6 hours','Last 24 hours','Last 7 days']}[k]
 show(k,entries.map((t,i)=>b(t,`pick('${k}',${i})`,'link')).join(''))
}
function add(){
 show('Add panel',draft.length>=24?'<p>All 24 panel positions are in use.</p>':'<p>Saved charts</p>'+[4,5,6,0].map(i=>b(icon('chart-line')+source[i].name+space+'r'+source[i].pin,'place('+i+')','link')).join('')+b(icon('plus')+' New inline chart','place(3)','link'))
}
function placeNew(i){
 $('#facets').close()
 const p={...source[i],id:serial++,x:0,y:Math.max(0,...place().map(r=>r.y+r.h)),w:6,h:5}
 draft.push(p);active=p.id;expanded=false;render();document.querySelector('[data-board="'+p.id+'"]')?.scrollIntoView({block:'nearest'})
}
function pick(k,i){
 $('#facets').close()
 if(k=='Service')service=['checkout','billing'][i]
 if(k=='Environment')env=['Production','Staging'][i]
 if(k=='Region')region=['All regions','us-east-1','eu-west-1'][i]
 if(k=='Time range'){from=15-[.25,1,6,24,168][i];to=15}
 render()
}
function notice(t){msg=t;render();setTimeout(()=>{msg='';$('.message')?.remove()},2200)}
document.addEventListener('keydown',e=>{
 if(e.target.matches('textarea, .editor input, .editor select'))e.stopPropagation()
},true)
window.addEventListener('resize',adapt)
return {draw:render,edit,discard,save,finish,select,add,place:placeNew,menu,pick,layout:v=>{layout=v;if(!editing||!current())edit();else{expanded=false;render()}},toggle:()=>editing?discard():edit(),theme:()=>{dark=!dark;render()},expand:()=>{expanded=true;render()},title:v=>{current().name=v;$('.dirty').textContent=changed()?'Unsaved changes':'Editing';const title=$('.selectedPanel .panelHead b')||$('.largePreview .panelHead b');if(title)title.textContent=v},type:v=>{current().type=v;render()},measure:v=>{current().measure=v;render()},dim:(k,v)=>{current()[k]=v;render()},sql:v=>{current().query=v;previewed=false;$('.dirty').textContent='Unsaved changes'},preview:()=>{previewed=true;render()},repin:()=>{current().pin++;render()},remove:()=>{draft=draft.filter(p=>p.id!=active);finish()},refresh:()=>notice('Sample dashboard refreshed'),resetTime:()=>{from=9;to=15;render()},inspect:id=>{const p=draft.find(r=>r.id==id);show(esc(p.name),'<div class="largePreview">'+visual(p)+'</div>')},more:()=>show('Dashboard actions','<p>Share · Duplicate · Archive</p><p>These actions are outside this layout study.</p>'),conflict:()=>{conflict=true;if(!editing)edit();else render()},compare:()=>show('Compare revisions','<p>r'+(rev+1)+' changed the title of the volume panel. The draft remains open.</p>'),duplicate:()=>{$('#facets').close();notice('Sample copy only · draft preserved')}}
})()
draw=desk.draw
change=desk.layout
draw()
