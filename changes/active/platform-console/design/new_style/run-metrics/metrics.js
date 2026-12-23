// One offline scale example. The first four latest values match the selected Run.
window.metricStudy=(()=>{
 const run=experimentStudy.runs[1]
 const names=['accuracy','latency_ms','precision','recall',...'abstention_rate citation_accuracy cost_usd coverage exact_match f1 faithfulness format_score groundedness input_tokens output_tokens policy_score refusal_rate relevance retrieval_score success_rate'.split(' '),...['billing','delivery','exchanges','refunds','returns','support','warranty'].flatMap(n=>['accuracy','f1','precision','recall'].map(k=>n+'_'+k))]
 const series=names.map((name,i)=>{
  const units=name.endsWith('tokens'),ms=i==1,cost=i==6
  const latest=i<4?run[name]:units?i==13?1280:364:cost?.014:((i*37)%168+810)/1000
  const step=i<4?500:500-i%4*10
  return {name,i,latest,step,n:ms?501:step/10+1,digits:ms||units?0:3}
 })
 const palette=['var(--accent)','var(--mxTeal)','var(--mxBlue)','var(--mxGold)']
 const points=m=>Array.from({length:Math.min(m.n,loaded[m.i]||200)},(_,i)=>{
   const t=i/(m.n-1),step=Math.round(t*m.step),sec=Number((step*.42+Math.sin(step/21)*.85).toFixed(2))
   const wave=Math.sin(i*2.1+m.i)*.43+Math.cos(i*.91)*.42+Math.sin(i*.52+m.i*3)*.36
   const y=m.i==1?m.latest+wave*82+Math.exp(-t*10)*120+(i%79==32?172:0):m.latest*(1-.27*Math.exp(-t*6)+wave*(.014+.034*(1-t)))
   return {step,sec,y:i==m.n-1?m.latest:Number(y.toFixed(m.digits))}
 })
 let layout,current=0,filter='',axis='Step',view='Chart',page=0,opened=false,filePage=0,plotPage=0,fileQuery='',path='',loaded={}
 const b=(label,fn,c='btn',title='')=>action(label,'metricStudy.'+fn,c,title)
 const controls=(l,button)=>'<b>Metrics</b>'+space+'<span>48 metrics · 150 files · 36 plots</span>'+button(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 const match=()=>series.filter(m=>m.name.includes(filter.trim().toLowerCase()))
 const count=n=>'<span class="mxCount">'+n+'</span>'
 const escaped=s=>s.replaceAll('&','&amp;').replaceAll('"','&quot;').replaceAll('<','&lt;')
 const find=(value,files=false)=>`<label class="mxSearch">${icon('search',15)}<input type="search" value="${escaped(value)}" aria-label="Search ${files?'file paths':'metrics'}" placeholder="Search ${files?'file paths':'metrics'}…" oninput="metricStudy.${files?'files':'search'}(this.value)"></label>`
 const seg=(items,on,method)=>'<div class="mxSeg">'+items.map(s=>b(s,method+"('"+s+"')",s==on?'active':'')).join('')+'</div>'
 const fmt=(m,v)=>v.toFixed(m.digits)
 function graph(m,large=false,overview=false){
  const ps=points(m),values=ps.map(p=>p.y),min=Math.min(...values),max=Math.max(...values)
  const unit=m.i==1?50:m.digits==0?25:m.i==6?.001:.05
  const lo=Math.floor(min/unit)*unit,hi=Math.ceil(max/unit)*unit
  const time=!overview&&axis!='Step',end=time?ps.at(-1).sec:ps.at(-1).step
  const h=large?222:overview?104:115
  const coords=ps.map(p=>[100*(time?p.sec:p.step)/end,h*(hi-p.y)/(hi-lo)])
  const ticks=large?4:2
  return `<div class="mxGraph" style="--line:${palette[m.i%4]};height:${h}px">
   ${Array.from({length:ticks+1},(_,i)=>`<div class="mxGrid" style="top:${100*i/ticks}%"><span>${Number((hi-i*(hi-lo)/ticks).toFixed(4))}</span></div>`).join('')}
   <svg viewBox="0 0 100 ${h}" preserveAspectRatio="none" role="img" aria-label="${m.name} by ${time?'elapsed time':'step'}"><polyline vector-effect="non-scaling-stroke" stroke="currentColor" stroke-width="${large?2:1.6}" stroke-linejoin="round" fill="none" points="${coords.map(p=>p.join(',')).join(' ')}"/></svg>
   <div class="mxAxis">${Array.from({length:5},(_,i)=>'<span>'+Math.round(i*end/4)+(time?'s':'')+'</span>').join('')}</div>
   <span class="mxDot" style="left:100%;top:${coords.at(-1)[1]}px"></span>
   ${large?`<div class="mxTrack" tabindex="0" aria-label="Inspect samples with arrow keys" onkeydown="metricStudy.inspect(event)" onmousemove="metricStudy.inspect(event)" onmouseleave="this.innerHTML=''" onblur="this.innerHTML=''"></div>`:''}</div>`
 }
 function tile(m,overview=false){
  const shown=Math.min(m.n,loaded[m.i]||200)
  return `<button class="mxTile" onclick="metricStudy.open(${m.i},${overview})"><span class="mxTop"><i style="background:${palette[m.i%4]}"></i><code>${m.name}</code>${space}<strong>${fmt(m,m.latest)}</strong></span>${graph(m,false,overview)}<span class="mxCaption">${shown<m.n? 'Steps 0–'+(shown-1)+' shown · Latest step '+m.step:'Latest step '+m.step}${space}${right}</span></button>`
 }
 const none='<p class="mxNone">No matching metrics</p>'
 function rows(){return match().map(m=>`<button class="mxRow ${m.i==current?'chosen':''}" onclick="metricStudy.open(${m.i})"><code>${m.name}</code><span>${fmt(m,m.latest)}</span><span>${m.step}</span>${right}</button>`).join('')||none}
 const list=()=>`<div class="mxList"><div class="mxBar"><strong>Metrics</strong>${count(48)}${space}${find(filter)}</div><div class="mxRow mxLabels"><span>Name</span><span>Latest</span><span>Step</span></div><div class="mxRows">${rows()}</div></div>`
 const samples=(m,ps)=>`<table><thead><tr><th>Step</th><th>Observed (UTC)</th><th>Elapsed</th><th>${m.name}</th></tr></thead><tbody>${ps.slice().reverse().map(p=>`<tr><td>${p.step}</td><td>${new Date(run.started+p.sec*1000).toISOString().slice(11,23)}</td><td>${p.sec.toFixed(2)} s</td><td>${fmt(m,p.y)}</td></tr>`).join('')}</tbody></table>`
 function focus(){
  const m=series[current],ps=points(m)
  return `<div class="mxFocus"><div class="mxBar">${('')}<strong>${m.name}</strong>${space}${view=='Chart'?seg(['Step','Elapsed time'],axis,'axis'):''}${seg(['Chart','Table'],view,'view')}</div>
  <div class="mxRead">Latest <strong>${fmt(m,m.latest)}</strong> at step ${m.step}${space}${ps.length<m.n? 'Showing steps 0–'+ps.at(-1).step+' '+b('Load more','more()') :ps.length+' points'}</div>
  ${view=='Chart'?graph(m,true)+'<div class="mxBar mxRecent">Latest loaded points'+space+b('View table '+right,"view('Table')",'mxLink')+'</div>':''}
  <div class="mxValues">${samples(m,view=='Chart'?ps.slice(-5):ps)}</div></div>`
 }
 function grid(){
  const found=match()
  return `<div class="mxTiles">${found.slice(page*6,page*6+6).map(m=>tile(m)).join('')||none}</div><div class="mxFoot">${found.length?'Metrics '+(page*6+1)+'–'+Math.min(found.length,page*6+6)+' of '+found.length:'0 metrics'}${space}${page?b('Previous','page(-1)'):''}${page*6+6<found.length?b('Next '+right,'page(1)'):''}</div>`
 }
 function workspace(){
  return list()+focus()
  if(opened)return focus()
  return (`<div class="mxGallery"><div class="mxBar"><strong>Metrics</strong>${count(48)}${find(filter)}${space}${seg(['Step','Elapsed time'],axis,'axis')}</div><div class="mxSeries">${grid()}</div></div>`)
 }
 const plots=Array.from({length:36},(_,i)=>'plots/'+['calibration','confusion','latency','precision-recall'][Math.floor(i/9)]+'-'+String(i%9+1).padStart(2,'0')+'.png')
 const files=[...Array.from({length:14},(_,i)=>'config/fold-'+String(i+1).padStart(2,'0')+'.json'),...plots,...Array.from({length:100},(_,i)=>'reports/batch-'+String(i+1).padStart(3,'0')+'.json')]
 const imageFor=f=>'../run-metrics/thumbs/'+plots.indexOf(f)+'.png'
 const pager=(n,total,size,method)=>`<div class="mxFoot">${Math.min(size,total-n*size)} on this page · Page ${n+1}${space}${n?b('Previous',method+'(-1)'):''}${(n+1)*size<total?b('Next '+right,method+'(1)'):''}</div>`
 function gallery(){
  return `<div class="mxBar"><strong>Plots</strong>${space}Stored images</div><div class="mxImages">${plots.slice(plotPage*24,plotPage*24+24).map(f=>`<button onclick="metricStudy.file('${f}',true)"><img loading="lazy" src="${imageFor(f)}" alt="${f}"><code>${f.split('/')[1]}</code><small>${f}</small></button>`).join('')}</div>${pager(plotPage,36,24,'plotPage')}`
 }
 function tree(){
  const found=files.filter(f=>f.includes(fileQuery.toLowerCase())),slice=found.slice(filePage*50,filePage*50+50)
  return '<div class="mxTree">'+[...new Set(slice.map(f=>f.split('/')[0]))].map(folder=>`<details open><summary>${folder}</summary>${slice.filter(f=>f.startsWith(folder+'/')).map(f=>b(icon(f.endsWith('png')?'chart-line':'file-text',15)+f.split('/')[1],`file('${f}')`,path==f?'chosen':'')).join('')}</details>`).join('')+(found.length?'':'No matching files')+'</div>'+pager(filePage,found.length,50,'filePage')
 }
 function preview(){
  if(!path)return '<p class="mxNone">Select a file to preview it.</p>'
  const index=files.indexOf(path)
  return `<div class="mxBar"><strong>${path}</strong></div>${path.endsWith('png')?'<img alt="'+path+'" src="'+imageFor(path)+'">':'<pre>'+JSON.stringify(index<14?{fold:index+1,batch_size:32,temperature:.2}:{batch:index-49,run:run.name},null,2)+'</pre>'}`
 }
 function body(ctx){
  if(layout!==ctx.layout)opened=false
  layout=ctx.layout
  const t=ctx.view.tab

  if(t=='Overview')return `<div class="rPage"><div class="mxBar"><strong>Metric history by step</strong>${space}${b('View all metrics (48) '+right,'all()','mxLink')}</div><div class="mxTiles mxOverview">${series.slice(0,4).map(m=>tile(m,true)).join('')}</div>${runStudy.info()}</div>`
  if(t=='Artifacts')return `<div class="mxWrap"><div class="mxList"><div class="mxBar">${find(fileQuery,true)}</div><div class="mxFiles">${tree()}</div></div><div class="mxPreview">${preview()}</div></div>`
  if(t=='Plots')return '<div class="mxGallery">'+gallery()+'</div>'
  if(t!='Metrics')return runStudy.body(ctx)
  return `<div class="mxWrap">${workspace()}</div>`
 }
 function redraw(){const root=$('.mxWrap'),y=$('.mxRows')?.scrollTop||0;root.innerHTML=workspace();if($('.mxRows'))$('.mxRows').scrollTop=y;if(root.querySelector('input'))root.querySelector('input').value=filter}
 return {...runStudy,sampleFiles:files,samplePlots:plots,initialTab:'Metrics',controls,body,runHeader:(v,b)=>runStudy.runHeader(v,b).replace(/<select.*?<\/select>/,'<strong>few-shot-61</strong>'),
 open:(i,overview)=>{current=i;opened=true;view='Chart';if(overview)detailStudy.tab('Metrics');else {const y=$('.mxRows').scrollTop;redraw();$('.mxRows').scrollTop=y;$('.mxFocus').scrollIntoView({block:'nearest'})}},
 back:()=>{opened=false;redraw()},all:()=>{opened=false;filter='';page=0;detailStudy.tab('Metrics')},
 axis:s=>{axis=s;redraw()},view:s=>{view=s;redraw()},more:()=>{loaded[current]=(loaded[current]||200)+200;redraw()},
 search:s=>{filter=s;page=0;$('.mxRows').innerHTML=rows()},
 page:d=>{page+=d;$('.mxSeries').innerHTML=grid()},
 inspect:e=>{const el=e.currentTarget,ps=points(series[current]),box=el.getBoundingClientRect()
 if(e.type=='keydown'&&!['ArrowRight','ArrowLeft'].includes(e.key))return
 const key=axis=='Step'?'step':'sec',at=(e.clientX-box.left)/box.width*ps.at(-1)[key]
 const i=e.type=='keydown'?Math.max(0,Math.min(ps.length-1,Number(el.dataset.i||0)+(e.key=='ArrowRight'?1:-1))):ps.reduce((j,p,k)=>Math.abs(p[key]-at)<Math.abs(ps[j][key]-at)?k:j,0)
 const p=ps[i];if(!p)return;el.dataset.i=i;el.innerHTML=`<b style="left:${Math.min(75,Math.max(1,100*i/(ps.length-1)))}%">Step ${p.step} · ${p.y}</b>`},
 files:s=>{fileQuery=s;filePage=0;$('.mxFiles').innerHTML=tree()},filePage:d=>{filePage+=d;$('.mxFiles').innerHTML=tree()},
 plotPage:d=>{plotPage+=d;$('.mxGallery').innerHTML=gallery()},
 file:(f,fromPlot)=>{if(window.artifactStudy)return artifactStudy.plot(f);path=f;if(fromPlot){filePage=0;fileQuery='';detailStudy.tab('Artifacts');$('.mxTree .chosen')?.scrollIntoView({block:'nearest'})}else{$('.mxPreview').innerHTML=preview();$('.mxTree .chosen')?.classList.remove('chosen');[...document.querySelectorAll('.mxTree button')].find(el=>el.textContent.trim()==f.split('/')[1])?.classList.add('chosen')}}
 }
})()
