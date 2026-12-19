// Comparison layouts share the Experiment table's sample identities and recorded values.
window.comparisonStudy=(()=>{
 const {runs,metrics,val,symbol,names,versions,indices}=experimentStudy
 const ids=[...new Set((q.get('ids')||'').split(',').filter(s=>/^\d+$/.test(s)).map(Number).filter(i=>runs[i]))]
 let set=([2,3].includes(ids.length)?ids:[2,1,7]).map(i=>runs[i]),axis='Step',diff=true,layout='c'
 const b=(s,fn,c='btn',title='')=>action(s,'comparisonStudy.'+fn,c,title)
 const choices=(labels,value,fn)=>'<div class="cpSeg">'+labels.map(s=>b(s,fn+"('"+s+"')",s==value?'cpActive':'')).join('')+'</div>'
 const controls=(l,button)=>'<b>Compare Runs</b>'+space+
 ['Two Runs','Three Runs','Running'].map((s,i)=>b(s,'example('+i+')','choice '+([2,3,3][i]==set.length&&(i==0||((i==2)==(set[2].status=='Running')))?'picked':''))).join('')+
 button(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 const shown=()=>metrics.filter(k=>set.some(r=>r[k]!=null))
 const marker=i=>`<i class="cpMark cp${i}"></i>`
 const duration=r=>r.ended?Math.floor(r.seconds/60)+'m '+String(r.seconds%60).padStart(2,'0')+'s':'—'
 const legend=()=>`<div class="cpRow cpIdentity" style="--n:${set.length}"><div><h2>Compare Runs</h2><small>${set.length} selected</small></div>${set.map((r,i)=>`<div title="${r.id}"><div class="cpName">${marker(i)}<strong>${r.name}</strong>${i==0?'<em>Reference</em>':''}</div><div class="cpSub">${symbol(r)}<span>${duration(r)}</span><span>${r.step==null?'No steps':'Step '+r.step}</span></div></div>`).join('')}</div>`
 const runHeader=(view,button)=>`<div class="cardBar first cpTrail">${action(icon('panel-left',17),'fold()','sq','Toggle sidebar')}<a class="toCards" href="../registry/index.html?layout=c&kind=Experiment">Experiments</a>${right}<a class="toCards" href="../experiments/index.html?layout=c">${names[0]} <code>v1.0.0</code></a>${right}<strong>Compare</strong>${space}<a class="toCards" href="../experiments/index.html?layout=c&ids=${set.map(r=>r.i).join(',')}${dark?'&dark':''}">${icon('arrow-left',14)} All Runs</a></div>${(legend())}`
 const heading=(title,extra='')=>`<div class="cpHeading"><h3>${title}</h3>${space}${extra}</div>`
 const row=(label,cells,changed=false)=>`<div class="cpRow cpValues ${changed?'cpChanged':''}"><div>${label}</div>${cells.map((s,i)=>'<div>'+marker(i)+s+'</div>').join('')}</div>`
 const missing='<span class="cpMissing">Not recorded</span>'
 function latest(){
  return heading('Latest metric values','<small>Δ from '+set[0].name+'</small>')+shown().map(k=>row(k,set.map((r,i)=>{
   if(r[k]==null)return missing
   const d=set[0][k]==null?null:Number((r[k]-set[0][k]).toFixed(4))
   return `<code>${val(r,k)}</code>${i&&d!=null?'<span class="cpDelta">Δ '+(d>0?'+':'')+d+'</span>':''}`
  }))).join('')+(shown().length?'':'<p class="cpEmpty">No metrics recorded.</p>')
 }
 const params=()=>[['batch_size',set.map(r=>r.batch_size)],['seed',set.map(()=>42)],['temperature',set.map(r=>r.temperature)]]
 const differs=entry=>new Set(entry[1]).size>1
 function parameters(){
  const items=params().filter(entry=>!diff||differs(entry))
  return heading('Parameters',choices(['Differences only','All parameters'],diff?'Differences only':'All parameters','params'))+(items.length?items.map(entry=>row(entry[0],entry[1].map(v=>'<code>'+v+'</code>'),differs(entry))).join(''):'<p class="cpEmpty">All parameters match.</p>')
 }
 const sources=()=>heading('Linked Cards and source')+[['Data · refund-cases',set.map(()=> 'v1.1.0')],['Model · intent-classifier',set.map(()=> 'v1.1.0')],['Source commit',set.map(r=>r.Source.slice(-7))]].map(entry=>row(entry[0],entry[1].map(v=>'<code>'+v+'</code>'),differs(entry))).join('')
 const summary=()=>`<div class="cpSummary">${icon('git-compare',15)}<strong>Differences</strong>${params().filter(differs).map(([k])=>'<code>'+k+'</code>').join('')}<code>Source commit</code>${space}<small>${params().filter(p=>!differs(p)).length} of 3 parameters shared</small></div>`
 function points(r,k){
  if(r[k]==null)return []
  const raw=runStudy.historyPoints(r,k)
  return raw.filter((p,i)=>r.step!=73||i%3==0||i==raw.length-1).map(([step,y],i)=>{
   const elapsed=step/r.step*(r.ended?r.seconds-3:89)
   const v=r.i<2||step==r.step?y:y+(k=='latency_ms'?Math.round(52*Math.cos(i+r.i)):Math.round(19*Math.sin(i*.93+r.i))/1000)
   return {x:axis=='Step'?step:elapsed,y:v,step}
  })
 }
 function chart(k){
  const data=set.map(r=>points(r,k)),all=data.flat(),ms=k=='latency_ms'
  const high=ms?Math.ceil(Math.max(...all.map(p=>p.y))/100)*100:1,low=ms?Math.floor(Math.min(...all.map(p=>p.y))/100)*100:.5
  const max=Math.max(...set.map(r=>axis=='Step'?r.step||0:r.ended?r.seconds-3:89))
  const h=(96),x=p=>100*p.x/max,y=p=>h*(high-p.y)/(high-low)
  const total=data.filter(d=>d.length).length
  return `<article class="cpChart" tabindex="0" aria-label="${k} history. Arrow keys inspect recorded points." onkeydown="comparisonStudy.inspect(event)" onblur="comparisonStudy.clear(this)"><div><code>${k}</code>${space}<small>${total}/${set.length} Runs</small></div>
  <div class="cpPlot" style="height:${h}px">${[0,.5,1].map(t=>`<div class="cpGrid" style="top:${100*t}%"><span>${high-(high-low)*t}</span></div>`).join('')}
  <svg viewBox="0 0 100 ${h}" preserveAspectRatio="none" role="img" aria-label="${k} by ${axis} for ${total} Runs">${data.map((ps,i)=>ps.length?`<polyline class="cp${i}" vector-effect="non-scaling-stroke" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linejoin="round" points="${ps.map(p=>x(p)+','+y(p)).join(' ')}"/>`:'').join('')}</svg>
  ${data.map((ps,i)=>ps.map((p,j)=>`<span class="cpDot cp${i} ${j==ps.length-1?'cpEnd':''}" style="top:${y(p)}px;left:${x(p)}%" title="${set[i].name} · step ${p.step} · ${p.y}"></span>`).join('')).join('')}
  <output aria-live="polite"></output><div class="cpAxis">${[0,.5,1].map(t=>'<span>'+Math.round(t*max)+(axis=='Step'?'':'s')+'</span>').join('')}</div></div></article>`
 }
 const charts=()=>shown().length?heading('Metric history',choices(['Step','Elapsed time'],axis,'axis'))+'<div class="cpCharts">'+shown().map(chart).join('')+'</div>':''
 function body(ctx){
  layout=ctx.layout
  return `<div class="cpBody" style="--n:${set.length}">${('')}${summary()}${(charts()+latest()+parameters()+sources())}</div>`
 }
 function clear(el){
  el.querySelector('output').textContent=''
  el.querySelector('.cpFocus')?.classList.remove('cpFocus')
 }
 function inspect(e){
  if(!['ArrowLeft','ArrowRight','ArrowUp','ArrowDown'].includes(e.key))return
  e.preventDefault()
  const el=e.currentTarget,groups=[0,1,2].map(i=>[...el.querySelectorAll('.cpDot.cp'+i)]).filter(g=>g.length)
  const g=(Number(el.dataset.group||0)+(e.key=='ArrowDown'?1:e.key=='ArrowUp'?-1:0)+groups.length)%groups.length
  const i=Math.min(groups[g].length-1,Math.max(0,Number(el.dataset.point??-1)+(e.key=='ArrowRight'?1:e.key=='ArrowLeft'?-1:0)))
  clear(el);el.dataset.group=g;el.dataset.point=i
  groups[g][i].classList.add('cpFocus')
  el.querySelector('output').textContent=groups[g][i].title
 }
 return {clear,inspect,names,versions,indices,kinds:['Experiment'],controls,runHeader,body,params:s=>{diff=s=='Differences only';const y=$('.reading').scrollTop;detailStudy.draw();$('.reading').scrollTop=y},axis:s=>{axis=s;const y=$('.reading').scrollTop;detailStudy.draw();$('.reading').scrollTop=y},example:i=>{set=[[2,1],[2,1,7],[2,1,0]][i].map(j=>runs[j]);detailStudy.draw()}}
})()
