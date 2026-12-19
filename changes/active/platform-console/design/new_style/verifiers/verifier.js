// Offline Card layouts. The graph describes the example definitions, never runtime state.
window.verifierStudy=(()=>{
 const records=verifierExamples,names=records.slice(0,4).map(x=>x.card.metadata.name)
 const versions=['1.0.0','1.1.0'],indices=[[52,53],[null,54],[9,null],[55,null]]
 const initialAgent=Math.max(0,names.indexOf(q.get('name')))
 if(initialAgent)q.set('version',initialAgent==1?'1.1.0':'1.0.0')
 let current=-1,selected='',layout,items=[],spec,steps,requirements,inputs,rule,queued
 const btn=(t,f,c,h)=>action(t,'verifierStudy.'+f,c,h)
 const controls=(l,b,view)=>'<b>Verifier</b>'+space+['Refund','PR review','Agent judge','Drift','Pass rate'].map((x,i)=>b(x,`visit(${i==4?0:i},${i==1||i==4?1:0})`,'choice '+((view.agent==0&&view.v?4:view.agent)==i?'picked':''))).join('')+b(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 function sidebar(aside){
  aside.innerHTML=aside.querySelector('.org').outerHTML+`<a class="link" href="../tables/index.html?layout=b">${icon('list-checks',15)}Executions</a><a class="link active" href="../registry/index.html?layout=c&kind=Verifier">${icon('shield-check',15)}Verifiers</a><div class="separator"></div><a class="link" href="../registry/index.html?layout=c">${icon('boxes',15)}All Cards</a>`
  document.querySelectorAll('nav .product').forEach((el,i)=>el.classList.toggle('on',i==2))
 }
 const row=(id,category,kind,fields,extra={})=>({id,category,kind,fields,...extra})
 const glyph={Input:'file-text',Step:'layers',Requirement:'shield-check',Decision:'scale'}
 function prepare(i){
  spec=records[i].card.spec;queued=i==1||i==3
  inputs=Object.entries(spec.inputs||{}).map(([id,v])=>row(id,'Input',v.type,v))
  steps=(spec.steps||[]).map(s=>row(s.id,'Step',s.action.kind,s.action,{step:s}))
  const req=(r,owner)=>row(r.id,'Requirement',r.check.kind,r.check,{owner,statement:r.statement})
  requirements=[...steps.flatMap(s=>(s.step.requirements||[]).map(r=>req(r,s.id))),...spec.requirements.map(r=>req(r,''))]
  rule=spec.decide?.pass_rate?'Pass rate ≥ 65%':'All applicable'
  items=[...inputs,...steps,...requirements,row('decide','Decision',rule,{})]
  if(i!==current){selected=spec.requirements[0].id;current=i}
 }
 const label=o=>o.id=='decide'?rule:o.id
 const subtype=o=>o.id=='decide'?'Decision':o.kind+(o.step?.foreach?' × '+o.step.foreach.count:'')+(o.fields.formats?' · '+o.fields.formats.join(', '):'')
 const chip=o=>`<span class="vrGlyph vr${o.category}">${icon(glyph[o.category],15)}</span>`
 
 function graph(){
  // Explicit coordinates keep all references legible across the four example shapes.
  const refund=current==0||current==4,pr=current==1
  let cols,links
  if(refund){
   cols=[['policy','answer'],['policy-text'],['compare'],['policy-format','within-limit','approval-recorded'],['decide']]
   links=[['policy','policy-text'],['policy-text','compare'],['answer','compare'],['policy-text','policy-format'],['compare','within-limit'],['answer','approval-recorded']]
  }else if(pr){
   cols=items.map(x=>[x.id])
   links=[['pr','sweeps'],['sweeps','critic'],['critic','consensus'],['consensus','report'],['report','acceptable-review'],['pr','critic',1],['sweeps','consensus',-1],['pr','acceptable-review',2]]
  }else{
   cols=items.map(x=>[x.id]);links=items.slice(1,-1).map((x,i)=>[items[i].id,x.id])
  }
  requirements.forEach(r=>links.push([r.id,'decide']))
  const large=false,w=pr?152:187,h=large?74:53,gap=large?22:12,pad=pr?62:14
  const height=(refund?3:1)*(h+gap)-gap+2*pad
  const positions={}
  cols.forEach((col,c)=>col.forEach((id,k)=>{
   let y=height/2+(k-(col.length-1)/2)*(h+gap)
   if(refund&&c==0)y=height/2+(k?1:-1)*(h+gap)
   if(id=='policy-text')y=height/2-(h+gap)*.45
   positions[id]=[c*w+w/2,y]
  }))
  const half=w/2-19
  const wires=links.map(([from,to,via])=>{
   const [x,y]=positions[from],[a,b]=positions[to]
   const path=via?`M${x} ${y-Math.sign(via)*h/2} V${via<0?height-23:via==2?9:31} H${a} V${b-Math.sign(via)*h/2}`:`M${x+half} ${y} C${x+w*.54} ${y} ${a-w*.54} ${b} ${a-half} ${b}`
   return `<path d="${path}" class="${[from,to].includes(selected)?'picked':''}" />`
  }).join('')
  const cards=items.map(o=>{
   const [x,y]=positions[o.id]
   const t=`<span>${chip(o)}${large?o.category:subtype(o)}</span><strong>${label(o)}</strong>${large?'<small>'+subtype(o)+'</small>':''}`
   return `<button style="left:${x-half}px;top:${y-h/2}px;width:${2*half}px;height:${h}px" class="vrNode ${selected==o.id?'vrPick':''}" onclick="verifierStudy.choose('${o.id}')">${t}</button>`
  }).join('')
  return `<div class="vrGraph"><div class="vrLegend">Declared dependencies${space}<span>${steps.length} ${steps.length==1?'step':'steps'} · ${requirements.length} ${requirements.length==1?'requirement':'requirements'}</span></div><div class="vrScroll"><div class="vrBoard" style="width:${cols.length*w}px;height:${height}px"><svg width="100%" height="100%" aria-hidden="true">${wires}</svg>${cards}</div></div></div>`
 }
 const explain=()=>spec.decide?.pass_rate?'At least 65% of applicable requirements must pass. Inconclusive outcomes count in the denominator.':'Every applicable requirement must pass. A failure takes precedence over an inconclusive outcome.'
 const renderVal=x=>typeof x=='object'?JSON.stringify(x):String(x)
 function detail(o){
  if(o.category=='Decision')return '<div class="vrExplain">'+explain()+' With no applicable requirements the verdict is inconclusive.</div>'
  let rows=[]
  if(o.category=='Requirement')rows.push(['Requirement ID',o.id])
  if(o.owner)rows.push(['Judged','After '+o.owner+', before dependent steps'])
  if(o.category=='Requirement'&&!o.owner)rows.push(['Judged','After all steps'])
  if(o.step?.depends_on)rows.push(['Explicit dependencies',o.step.depends_on.join(', ')])
  if(o.step?.foreach)rows.push(['For each',o.step.foreach.count+' iterations'])
  for(const [k,v] of Object.entries(o.fields)){
   if(k=='kind'||k=='source')continue
   if(k=='inputs')rows.push(...Object.entries(v).map(([name,x])=>['Input · '+name,x]))
   else if(k=='agent')rows.push(['Agent',v.name+'@'+v.version])
   else rows.push([({path:'Path',operator:'Operator',expected:'Expected',from:'From',entrypoint:'Entrypoint',on:'On',type:'Type',formats:'Formats',features:'Features'})[k]||k,renderVal(v)])
  }
  const src=o.fields.source?.inline
  return `<div class="vrDetail"><dl>${rows.map(([k,v])=>'<dt>'+escapeText(k)+'</dt><dd><code>'+escapeText(String(v))+'</code></dd>').join('')}</dl>${src?'<details><summary>Python source</summary><pre>'+escapeText(src)+'</pre></details>':''}</div>`
 }
 function line(o){
  const open=o.id==selected
  return `<div class="vrEntry ${open?'vrSelected':''}">${btn(chip(o)+'<span class="vrTitle">'+(o.statement||label(o))+'</span><small>'+(o.owner?'After '+o.owner:o.category=='Requirement'?'Whole Verifier':'')+'</small><code>'+subtype(o)+'</code>'+(open?down:right),`choose('${o.id}')`,'vrRow').replace('<button ',`<button aria-expanded="${open}" `)}${open?detail(o):''}</div>`
 }
 const group=(title,list)=>list.length?`<section class="vrGroup"><h2>${title}<span>${list.length}</span></h2>${list.map(line).join('')}</section>`:''
 function body({view,layout:l,section,available,meta,b}){
  layout=l;prepare(view.agent==0&&view.v?4:view.agent)
  if(view.tab=='YAML')return '<div class="pSource">'+promptStudy.source(records[current].yaml)+'</div>'
  if(view.tab=='Versions')return section('Versions','<div class="versionList">'+available().map(i=>'<div>'+b('v'+versions[i],'switchTo('+i+')','versionName')+'<span>'+meta(view.agent,i).registered+'</span>'+space+(view.v==i?'<strong>Current</strong>':'')+'</div>').join('')+'</div>')
  if(view.tab=='Files')return section('Files','No files registered directly on this version.')
  const focus=items.find(o=>o.id==selected)
  const intro=`<div class="vrIntro"><div>${spec.description}</div>${queued?'<span>'+icon('clock',14)+' Queue only</span>':''}</div>`
  const decision=`<div class="vrDecision">${chip(items.at(-1))}<strong>${rule}</strong><span>${explain()} With none applicable, the verdict is inconclusive.</span></div>`
  const inspect=focus?'<section class="vrGroup"><h2>'+focus.category+' · '+focus.id+'</h2>'+line(focus)+'</section>':''
  const mobile='<div class="vrMobile">'+group('Inputs',inputs)+group('Preparation steps',steps)+'</div>'
  const content=(graph()+((mobile+(focus&&['Step','Input'].includes(focus.category)?'<div class="vrDesktop">'+inspect+'</div>':'')+group('Requirements',requirements))))
  return `<div class="vrPage agentPage vr-${l}">${intro}${content}${decision}<details class="vrMetadata"><summary>Metadata</summary>UID　<code>${meta().uid}</code>　Registered ${meta().registered}</details></div>`
 }
 return {initialAgent,names,versions,indices,kinds:names.map(()=>'Verifier'),parent:'Verifiers',glyph:'shield-check',sidebar,controls,body,tabs:['Overview','Versions','Files','YAML'],
 choose:id=>{const y=$('.reading').scrollTop,x=$('.vrScroll')?.scrollLeft||0;selected=id==selected&&true?'':id;detailStudy.draw();$('.reading').scrollTop=y;if($('.vrScroll'))$('.vrScroll').scrollLeft=x;[...document.querySelectorAll(id=='decide'?'div.vrDecision':'.vrSelected')].find(el=>el.offsetHeight)?.scrollIntoView({block:'nearest'})}}
})()
