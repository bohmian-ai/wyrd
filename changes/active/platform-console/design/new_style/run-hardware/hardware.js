// Offline Hardware study. Each value belongs to the displayed sample page.
window.hardwareStudy=(()=>{
 const examples=['Recorded','Gaps','Disabled']
 let sample=Math.max(0,examples.findIndex(s=>s.toLowerCase()==q.get('sample'))),focus=0,expanded=false,chosen=[],layout='c',times=[],groups=[],cores=[]
 const enabled=()=>sample!=2
 const b=(label,fn,cls='btn',title='')=>action(label,'hardwareStudy.'+fn,cls,title)
 const controls=(l,button)=>'<b>Hardware</b>'+space+examples.map((s,i)=>b(s,'example('+i+')','choice '+(i==sample?'picked':''))).join('')+button(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 const colors=['var(--hwPlum)','var(--hwGreen)','var(--hwBlue)','var(--hwGold)']
 const last=s=>s.values.findLast(n=>n!=null)
 const number=n=>n==null?'Unavailable':n.toLocaleString('en-US',{maximumFractionDigits:1})
 const fmt=(g,n)=>n==null?'Unavailable':number(n)+(g.unit=='%'?'%':' MiB')
 const series=(label,fn)=>({label,values:times.map((t,i)=>fn(i,t))})
 function fixture(){
  const r=runStudy.current(),end=r.ended?r.seconds:90
  times=Array.from({length:24},(_,i)=>Math.floor(i*(end-2)/23))
  const wave=[12,18,28,24,30,44,49,42,50,46,57,75,88,82,69,45,49,52,44,39,51,29,19,14]
  const gap=i=>sample==1&&i>=10&&i<=13
  cores=Array.from({length:64},(_,n)=>series('CPU '+n,i=>gap(i)?null:Math.min(100,Math.max(1,Math.round(wave[i]+15*Math.sin(n*1.12+i*.7)+12*Math.cos(i*2+n)+((n==17||n==38)?46:0))))))
  const interval=(label,a)=>series(label,i=>i==0||gap(i)?null:a[i])
  groups=[
   {name:'CPU utilization',scope:'Host',unit:'%',max:100,lines:[series('Utilization',i=>gap(i)?null:Math.round(cores.reduce((n,c)=>n+c.values[i],0)/64*10)/10)]},
   {name:'Memory',scope:'Process',unit:'MiB',max:2048,lines:[series('Resident',i=>[314,405,493,667,711,802,805,882,916,930,1124,1344,1639,1650,1630,1374,1325,1409,1416,1485,1494,1508,1278,1072][i])]},
   {name:'Network',scope:'Host',unit:'MiB per interval',max:80,lines:[interval('Received',[0,25,49,21,13,17,32,20,19,21,26,54,72,37,27,16,21,15,9,13,20,19,6,4]),interval('Sent',[0,5,11,6,3,6,9,6,6,9,10,12,14,18,15,6,4,8,9,7,8,11,15,7])]},
   {name:'Disk I/O',scope:'Process',unit:'MiB per interval',max:160,lines:[interval('Read',[0,83,127,49,21,32,15,27,9,14,26,34,69,26,17,12,14,7,24,12,11,7,6,4]),interval('Written',[0,1,5,8,4,22,38,19,6,12,6,8,15,25,29,17,10,19,13,8,12,59,136,46])]}
  ]
 }
 const labelTime=t=>Math.floor(t/60)+':'+String(t%60).padStart(2,'0')
 const scope=g=>g.scope+' · '+g.unit
 const stats=()=>{
  const all=[...cores,...groups.flatMap(g=>g.lines)]
  const total=all.reduce((n,s)=>n+s.values.filter(v=>v!=null).length,0)
  return `<div class="hwStats"><strong>Hardware</strong><span>${total.toLocaleString('en-US')} samples</span><span>${all.length} series</span><span>64 CPU cores</span>${space}<span>${icon('clock',14)} Elapsed time · 0:00 – ${labelTime(times.at(-1))}</span></div>`
 }
 function plot(g,h,index){
  const x=i=>100*times[i]/times.at(-1),y=v=>h*(1-v/g.max)
  const curves=g.lines.map((s,j)=>{
   const d=s.values.map((v,i)=>v==null?'':((i==0||s.values[i-1]==null)?'M':'L')+x(i)+','+y(v)).join(' ')
   return `<path d="${d}" vector-effect="non-scaling-stroke" fill="none" stroke="${colors[j%4]}" stroke-width="1.9" stroke-linejoin="round" />`
  }).join('')
  return `<div class="hwPlot" tabindex="0" aria-label="${g.name}, ${scope(g)}. Arrow keys inspect points." data-group="${index}" style="height:${h}px" onmousemove="hardwareStudy.track(event)" onkeydown="hardwareStudy.track(event)" onmouseleave="hardwareStudy.clear()" onblur="hardwareStudy.clear()">
  ${[0,.5,1].map(t=>`<div class="hwGrid" style="top:${100*t}%"><span>${number(g.max*(1-t))}</span></div>`).join('')}
  ${sample==1&&index!=1?`<div class="hwGap" style="left:${x(10)}%;width:${x(13)-x(10)}%"></div>`:''}
  <svg viewBox="0 0 100 ${h}" preserveAspectRatio="none" aria-hidden="true">${curves}</svg>
  ${g.lines.map((s,j)=>`<i style="top:${y(last(s))}px;background:${colors[j%4]}"></i>`).join('')}
  <div class="hwAxis">${[0,1,2,3,4].map(i=>'<span>'+labelTime(Math.round(times.at(-1)*i/4))+'</span>').join('')}</div><div class="hwGuide" hidden></div></div>`
 }
 const legend=g=>`<div class="hwLegend">${g.lines.map((s,i)=>`<span><i style="background:${colors[i%4]}"></i>${s.label}<b data-latest="${fmt(g,last(s))}">${fmt(g,last(s))}</b></span>`).join('')}</div>`
 const figure=(g,i,h)=>`<section class="hwFig"><div class="hwLabel"><h3>${g.name}</h3><small>${scope(g)}</small>${legend(g)}</div>${plot(g,h,i)}</section>`
 function focusView(){
  const g=groups[focus]
  return `<div class="hwFocus"><div class="hwNav">${groups.map((m,i)=>b('<strong>'+m.name+'</strong><small>'+scope(m)+'</small>'+legend(m),'choose('+i+')',i==focus?'selected':'')).join('')}</div><div class="hwMain">${figure(g,focus,215)}<div class="hwSamples"><table><thead><tr><th>Elapsed</th>${g.lines.map(s=>'<th>'+s.label+'</th>').join('')}</tr></thead><tbody>${times.map((t,i)=>'<tr><td>'+labelTime(t)+'</td>'+g.lines.map(s=>'<td>'+fmt(g,s.values[i])+'</td>').join('')+'</tr>').reverse().join('')}</tbody></table></div></div></div>`
 }
 function coreView(){
  const busy=cores.reduce((a,b)=>last(a)>last(b)?a:b)
  const g={name:'Selected cores',scope:'Host',unit:'%',max:100,lines:chosen.map(i=>cores[i])}
  return `<section class="hwCores"><button class="hwToggle" aria-expanded="${expanded}" onclick="hardwareStudy.toggle()">${icon(expanded?'chevron-down':'chevron-right',15)}<strong>Per-core utilization</strong><span>64 cores</span>${space}<span>Highest latest reading　${busy.label} · ${last(busy)}%</span></button>
  ${expanded?`<div class="hwPicker"><div>Latest reading per core ${space}${chosen.length?b('Clear selection','reset()','hwLink'):'Select cores to inspect'}</div><div class="hwMatrix">${cores.map((s,i)=>b('CPU '+i+'<strong>'+last(s)+'%</strong>','core('+i+')',chosen.includes(i)?'selected':'','CPU '+i+' · '+last(s)+'%')).join('')}</div></div>${chosen.length?figure(g,4,140):''}`:''}</section>`
 }
 function body(ctx){
  layout=ctx.layout
  if(ctx.view.tab!='Hardware')return runStudy.body({...ctx,layout:'c'})
  if(!enabled())return `<div class="hwEmpty">${icon('chart-line',23)}<div><h3>Hardware recording was disabled</h3><p>${runStudy.current().name} has no recorded hardware samples.</p></div></div>`
  fixture()
  return `<div class="hwPage">${stats()}${sample==1?`<div class="hwNotice">${icon('circle-alert',15)} CPU, network and disk samples unavailable from ${labelTime(times[10])} to ${labelTime(times[13])}. Memory recording continued.</div>`:''}
  ${(`<div class="hwStack">${groups.map((g,i)=>figure(g,i,(77))).join('')}</div>`)}
  ${coreView()}</div>`
 }
 let active=-1
 function track(e){
  const el=e.currentTarget
  if(e.type=='keydown'){
   if(!['ArrowRight','ArrowLeft'].includes(e.key))return
   e.preventDefault();active=Math.max(0,Math.min(times.length-1,active+(e.key=='ArrowRight'?1:-1)))
  }else{
   const box=el.getBoundingClientRect(),t=(e.clientX-box.left)/box.width*times.at(-1)
   active=times.reduce((a,v,i)=>Math.abs(v-t)<Math.abs(times[a]-t)?i:a,0)
  }
  document.querySelectorAll('.hwPlot').forEach(p=>{
   const index=Number(p.dataset.group)
   const g=groups[index]||{unit:'%',lines:chosen.map(i=>cores[i])}
   const guide=p.querySelector('.hwGuide')
   guide.hidden=false;guide.classList.toggle('atEnd',times[active]>.8*times.at(-1));guide.style.left=100*times[active]/times.at(-1)+'%';guide.textContent=labelTime(times[active])
   p.parentElement.querySelectorAll('.hwLegend b').forEach((v,i)=>v.textContent=fmt(g,g.lines[i].values[active]))
  })
 }
 function clear(){active=-1;document.querySelectorAll('.hwGuide').forEach(el=>el.hidden=true);document.querySelectorAll('.hwLegend b').forEach(el=>el.textContent=el.dataset.latest)}
 function redraw(){const y=$('.reading').scrollTop;detailStudy.draw();$('.reading').scrollTop=y}
 return {...runStudy,initialTab:'Hardware',controls,body,enabled,track,clear,example:i=>{sample=i;expanded=false;chosen=[];detailStudy.tab('Hardware')},choose:i=>{focus=i;redraw()},toggle:()=>{expanded=!expanded;redraw();if(expanded)$('.hwCores').scrollIntoView({block:'start'})},core:i=>{chosen=chosen.includes(i)?chosen.filter(x=>x!=i):[...chosen,i];redraw()},reset:()=>{chosen=[];redraw()}}
})()
