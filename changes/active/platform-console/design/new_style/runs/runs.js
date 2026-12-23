// Offline Run overview study. Keep exact identities and latest values from the Runs table.
window.runStudy=(()=>{
 const {runs,metrics,val,symbol,names,versions,indices}=experimentStudy
 const examples=[runs[1],runs[0],runs[4]]
 const tabs=['Overview','Metrics','Parameters','Artifacts','Plots','Hardware','Lineage']
 let r=examples.find(x=>x.status.toLowerCase()==q.get('state'))||examples[0]
 const btn=(t,f,c='btn',h='')=>action(t,'runStudy.'+f,c,h)
 const tab=t=>btn((t=='Parameters'?'View all':t)+right,`tab('${t}')`,'rLink')
 const utc=n=>new Date(n).toISOString().slice(0,19).replace('T',' ')
 const duration=()=>r.ended?Math.floor(r.seconds/60)+'m '+String(r.seconds%60).padStart(2,'0')+'s':'—'
 const controls=(l,b)=>'<b>Run</b>'+space+examples.map((x,i)=>btn(x.status,'switchRun('+i+')','choice '+(r==x?'picked':''))).join('')+b(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 function runHeader(view,b){
  const back='../experiments/index.html?layout=c'+(dark?'&dark':'')
  return `<div class="cardBar first rTrail">${action(icon('panel-left',17),'fold()','sq','Toggle sidebar')}<a class="toCards" href="../registry/index.html?layout=c&kind=Experiment">Experiments</a>${right}<a class="toCards" href="${back}">${names[0]} <code>v1.0.0</code></a>${right}<a class="toCards" href="${back}">Runs</a>${space}${btn(icon('copy',14)+' Copy Run ID','copyId()','btn')}</div>
  <div class="rHero"><div class="rTitle"><select aria-label="Switch Run" onchange="runStudy.switchRun(Number(this.value))">${examples.map((x,i)=>`<option value="${i}" ${x==r?'selected':''}>${x.name}</option>`).join('')}</select>${symbol(r)}</div>
  <div class="rMeta"><span title="${r.id}">${icon('hash',13)}<code>${r.id.slice(0,8)}…${r.id.slice(-5)}</code></span><span>Started <b>${utc(r.started)} UTC</b></span><span>Duration <b>${duration()}</b></span>${r.status=='Running'?btn(icon('refresh-cw',14)+' Refresh','refresh()','btn'):''}</div></div>
  <div class="cardBar tabBar"><div class="cardTabs">${tabs.map(t=>btn(t,`tab('${t}')`,view.tab==t?'current':'')).join('')}</div></div>`
 }
 const available=()=>metrics.filter(k=>r[k]!=null)
 const head=(title,link='')=>`<div class="rHead"><h2>${title}</h2>${space}${link}</div>`
 const facts=items=>`<dl>${items.map(([k,v])=>`<div><dt>${k}</dt><dd>${v}</dd></div>`).join('')}</dl>`
 const params=()=>`<section>${head('Parameters',tab('Parameters'))}${facts([['batch_size',r.batch_size],['temperature',r.temperature]])}</section>`
 const cards=()=>`<section>${head('Linked Cards',tab('Lineage'))}${(window.lineageStudy?.associations()||[['database','Data','refund-cases','1.1.0'],['box','Model','intent-classifier','1.1.0']]).map(([g,k,n,v])=>`<div class="rCard">${icon(g,15)}<span>${k}</span><strong>${n}</strong>${space}<code>v${v}</code></div>`).join('')}</section>`
 const source=()=>`<section>${head('Run details')}${facts([['Source',icon('git-commit-horizontal',15)+' '+r.Source.slice(-7)],['Last step',r.step??'—'],['Ended',r.ended?utc(r.ended)+' UTC':'Still running'],['Hardware',window.hardwareStudy?.enabled()?'Recorded':'Not enabled']])}</section>`
 const info=()=>`<div class="rInfo">${params()}${cards()}${source()}</div>`
 const empty=()=>`<div class="rBlank">${icon('chart-line',22)}<div><strong>No metrics recorded</strong><p>${r.name} ended without recording a metric.</p></div></div>`
 function historyPoints(r,k){
  const m=metrics.indexOf(k),lat=m==1,last=r[k],maxStep=r.step
  const n=maxStep==500?50:22
  return Array.from({length:n+1},(_,i)=>{
   const t=i/n,step=Math.round(maxStep*t),wave=Math.sin(i*1.61+m*4)*.48+Math.cos(i*2.38+m)*.29+Math.sin(i*.48)*.42
   const y=lat?last+(Math.sin(i*2.96)+wave)*55+125*Math.exp(-i/5):last-.235*Math.exp(-i/7)+wave*(.012+.026*(1-t))
   return [step,i==n?last:lat?Math.round(y):Number(y.toFixed(3))]
  })
 }
 function chart(k,l){
  const m=metrics.indexOf(k),lat=m==1,maxStep=r.step,points=historyPoints(r,k),n=points.length-1
  const low=lat?Math.floor((Math.min(...points.map(p=>p[1]))-10)/50)*50:.5
  const high=lat?Math.ceil((Math.max(...points.map(p=>p[1]))+10)/50)*50:1
  const h=(104)
  const x=s=>100*s/maxStep,y=v=>h*(high-v)/(high-low)
  const ticks=[0,.5,1]
  return `<article class="rChart tone-${m}"><div class="rChartTitle"><i></i><code>${k}</code>${space}<strong>${val(r,k)}</strong><small>step ${maxStep}</small></div>
  <div class="rPlot" style="height:${h}px">${ticks.map(t=>`<div class="rGrid" style="top:${100*t}%"><span>${high-(high-low)*t}</span></div>`).join('')}
  <svg viewBox="0 0 100 ${h}" preserveAspectRatio="none" role="img" aria-label="${k} by step, latest ${val(r,k)} at step ${maxStep}"><polyline vector-effect="non-scaling-stroke" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" points="${points.map(([s,v])=>x(s)+','+y(v)).join(' ')}"/></svg>
  ${points.map(([s,v],i)=>`<span class="rPoint ${i==n?'end':''}" style="left:${x(s)}%;top:${y(v)}px" title="Step ${s} · ${v}"></span>`).join('')}
  <div class="rAxis">${[0,.25,.5,.75,1].map(t=>'<span>'+Math.round(maxStep*t)+'</span>').join('')}</div></div></article>`
 }
 const charts=l=>`<section class="rResults">${head('Metric history by step',tab('Metrics'))}${available().length?'<div class="rCharts">'+available().map(k=>chart(k,l)).join('')+'</div>':empty()}</section>`
 const summary=()=>`<section>${head('Latest metrics',tab('Metrics'))}${available().length?'<table><thead><tr><th>Metric</th><th>Value</th><th>Step</th></tr></thead><tbody>'+available().map(k=>'<tr><td>'+k+'</td><td>'+val(r,k)+'</td><td>'+r.step+'</td></tr>').join('')+'</tbody></table>':empty()}</section>`
 function body({view,layout:l}){
  const overview=(charts(l)+info())
  const views={Overview:overview,Metrics:available().length?charts('b'):empty(),Parameters:params(),Lineage:cards(),Hardware:'Hardware recording was not enabled for this Run.'}
  return '<div class="rPage">'+(views[view.tab]||'<div class="rBlank">'+view.tab+' are outside this Overview study.</div>')+'</div>'
 }
 return {current:()=>r,historyPoints,info,names,versions,indices,kinds:['Experiment'],tabs,controls,runHeader,body,switchRun:i=>{r=examples[i];detailStudy.draw()},tab:t=>{
  if(t=='Plots'&&!window.metricStudy&&r==examples[0]){location.href='../run-plots/index.html?layout=c'+(dark?'&dark':'');return}
  if(t=='Parameters'&&!window.parameterStudy&&r==examples[0]){location.href='../run-parameters/index.html?layout=c'+(dark?'&dark':'');return}
  if(t=='Artifacts'&&!window.metricStudy&&r==examples[0]){location.href='../run-artifacts/index.html?layout=c&empty'+(dark?'&dark':'');return}
  if(t=='Hardware'&&!window.hardwareStudy){location.href='../run-hardware/index.html?layout=c&sample=disabled&state='+r.status.toLowerCase()+(dark?'&dark':'');return}
  if(t=='Lineage'&&!window.lineageStudy){location.href='../run-lineage/index.html?layout=c&state='+r.status.toLowerCase()+(dark?'&dark':'');return}
  detailStudy.tab(t)
 },
 refresh:()=>{$('#detailMsg').textContent='Offline sample · No new points'},copyId:async()=>{await navigator.clipboard.writeText(r.id);$('#detailMsg').textContent='Run ID copied'}}
})()
