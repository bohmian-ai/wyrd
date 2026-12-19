// Offline variants share the 36 stored images from the Run Metrics study.
window.plotStudy=(()=>{
 const paths=metricStudy.samplePlots
 const bytes=[51789,51573,51850,51887,51497,51629,51592,51549,51470,23142,24916,25313,24486,25275,25513,23946,25793,25211,84700,89102,76423,90150,91143,85653,84880,83995,87355,45322,46000,45885,45089,45755,45748,45235,45305,45465]
 let start=q.has('second')?24:0,current=start,state=0,layout='c',position=0
 const rows=()=>paths.slice(start,start+24).map((_,i)=>start+i)
 const label=i=>paths[i].split('/')[1]
 const size=i=>(bytes[i]/1024).toFixed(1)+' KiB'
 const time=i=>'15:05:'+String(11+i).padStart(2,'0')+' UTC'
 const missing=i=>state==1&&i==start+1
 const btn=(s,f,c='btn',h='')=>action(s,'plotStudy.'+f,c,h)
 const controls=(l,b)=>'<b>Plots</b>'+space+['36 images','Unavailable preview','Empty'].map((s,i)=>btn(s,'example('+i+')','choice '+(state==i?'picked':''))).join('')+b(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 const image=i=>missing(i)?`<span class="plMissing">${icon('file',19)} No inline preview</span>`:`<img loading="lazy" width="920" height="460" src="../run-metrics/thumbs/${i}.png" alt="${label(i)}">`
 const original=i=>btn('Open in Artifacts '+icon('arrow-up-right',14),'file('+i+')','btn plOpen')
 const zoom=i=>btn(icon('maximize-2',15),'expand('+i+')','plZoom','Expand '+label(i))
 const detail=i=>`<div class="plInfo"><strong>${paths[i]}</strong><span>image/png · ${size(i)} · ${time(i)}</span><span>Artifact · refund-evaluation-plots@1.0.0</span></div>`
 function tile(i){
  return `<div class="plTile">${btn(image(i),'file('+i+')','plImage','Open '+label(i)+' in Artifacts')}<div class="plCaption">${btn(label(i),'file('+i+')','plFile',paths[i])}${space}${!missing(i)?zoom(i):btn(icon('arrow-up-right',15),'file('+i+')','plZoom','Open in Artifacts')}</div><div class="plMeta">${size(i)} · ${time(i)}</div></div>`
 }
 function stepper(){
  const n=current-start+1,total=rows().length
  return `<div class="plSteps"><button class="btn" aria-label="Previous plot" onclick="plotStudy.step(-1)" ${n==1?'disabled':''}>${icon('arrow-left',14)}</button>${n} of ${total}<button class="btn" aria-label="Next plot" onclick="plotStudy.step(1)" ${n==total?'disabled':''}>${icon('arrow-right',14)}</button></div>`
 }
 function navigator(){
  return `<div class="plSplit"><div class="plStrip">${rows().map(i=>btn(image(i)+'<span>'+label(i)+'<small>'+size(i)+'</small></span>','select('+i+')','plItem '+(i==current?'plActive':''))).join('')}</div><div class="plFocus"><div class="plBar">${stepper()}${space}${original(current)}</div><div class="plCanvas">${image(current)}</div>${detail(current)}</div></div>`
 }
 function body(ctx){
  if(ctx.view.tab!='Plots')return artifactStudy.body({...ctx,layout:'c'})
  layout=ctx.layout
  const page=`<div class="plBar"><strong>Plots</strong><span>${rows().length} stored images on this page</span>${space}<span>Page ${start?2:1}</span>${start?btn(icon('arrow-left',14)+' First page','page(0)'):btn('Next page '+right,'page(24)')}</div>`
  const grid=`<div class="plGrid">${rows().map(tile).join('')}</div>`
  requestAnimationFrame(()=>{if($('.plGrid'))$('.plGrid').scrollTop=position;if($('.plStrip'))$('.plActive')?.scrollIntoView({block:'nearest',inline:'nearest'})})
  return `<div class="plPage pl-${layout}">${state==2?'<div class="plEmpty">'+icon('chart-line',26)+'<strong>No plots recorded</strong>few-shot-61 has no stored images.</div>':page+((grid))}<dialog class="plDialog" aria-label="Expanded plot"></dialog></div>`
 }
 function lightbox(){
  const dlg=$('.plDialog')
  dlg.innerHTML=`<div class="plBar"><strong>${label(current)}</strong>${space}${stepper()}${btn(icon('x',16),'close()','btn','Close preview')}</div><div class="plCanvas">${image(current)}</div><div class="plBottom">${detail(current)}${space}${original(current)}</div>`
 }
 function expand(i){
  current=i
  lightbox()
  const dlg=$('.plDialog')
  dlg.onkeydown=e=>{if(['ArrowRight','ArrowLeft'].includes(e.key)){e.preventDefault();step(e.key=='ArrowRight'?1:-1)}}
  dlg.onclick=e=>{if(e.target==dlg)dlg.close()}
  dlg.showModal()
  dlg.querySelector('[aria-label="Close preview"]').focus()
 }
 function select(i){
  current=i
  const y=$('.plStrip').scrollTop,x=$('.plStrip').scrollLeft
  $('.plSplit').outerHTML=navigator()
  $('.plStrip').scrollTo(x,y)
  $('.plActive').focus({preventScroll:true})
  $('.plActive').scrollIntoView({block:'nearest',inline:'nearest'})
 }
 function step(d){
  if(!rows().includes(current+d))return
  if(!$('.plDialog').open)return select(current+d)
  const name=document.activeElement.getAttribute('aria-label')
  current+=d;lightbox()
  const button=$('.plDialog [aria-label="'+name+'"]')
  if(button&&!button.disabled)button.focus();else $('.plDialog [aria-label="Close preview"]').focus()
 }
 return {...artifactStudy,initialTab:'Plots',controls,body,expand,step,select,
  page:i=>{position=0;current=start=i;detailStudy.draw()},
  example:i=>{position=0;state=i;current=start;detailStudy.tab('Plots')},
  close:()=>$('.plDialog').close(),
  file:i=>{position=$('.plGrid')?.scrollTop||0;current=i;$('.plDialog').close();artifactStudy.plot(paths[i])}
 }
})()
