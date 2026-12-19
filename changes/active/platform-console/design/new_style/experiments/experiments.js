// Offline comparison of the Runs tab. Each chart uses the visible summaries.
window.experimentStudy=(()=>{
 const names=['refund-evaluation'],versions=['1.0.0'],indices=[[18]]
 const controls=(l,b)=>'<b>Experiments</b>'+space+btn('Reset example','reset()','choice')+b(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 const btn=(s,fn,cls='btn',hint='')=>action(s,'experimentStudy.'+fn,cls,hint)
 const statuses=['Running','Finished','Failed','Killed']
 const metrics=['accuracy','latency_ms','precision','recall']
 const extras=['batch_size','temperature','Ended (UTC)','Source']
 const labels=['policy-grounded','few-shot','baseline','strict-citations','short-context','rerank','policy-only','no-examples','tool-assisted','long-context','citation-check','two-stage']
 const runs=Array.from({length:62},(_,i)=>{
  const status=i===0?'Running':statuses[[1,1,1,1,2,1,1,3,1,1,1,1][i%12]]
  const started=Date.UTC(2026,11,17,15,42)-i*2377000
  const seconds=126+(i*89)%287
  const id=started.toString(16).padStart(12,'0'),suffix=((i+81)*1103515245).toString(16).padStart(12,'0')
  const done=status=='Finished',missing=status=='Failed'||status=='Killed'
  const score=n=>Number((0.81+((i*37+n*43+i*i*13)%149)/1000).toFixed(3))
  return {i,id:id.slice(0,8)+'-'+id.slice(8)+'-7201-8a22-'+suffix,name:labels[i%12]+'-'+String(62-i).padStart(2,'0'),status,started,ended:status=='Running'?null:started+seconds*1000,seconds,step:done?500:status=='Running'?218:missing&&i%2?73:null,
   accuracy:missing?null:score(2),latency_ms:missing&&!(i%2)?null:340+(i*183+98)%405,precision:missing?null:score(1),recall:missing?null:score(3),batch_size:[16,32,64][i%3],temperature:[0,0.2,0.4,0.7][i%4],Source:'git · '+suffix.slice(-7)}
 })
 let selected=q.has('empty')?[]:[1,2],cols=[...metrics],status='',search='',page=0,sort='started',dir=-1,layout
 const returning=[...new Set((q.get('ids')||'').split(',').filter(s=>s.length).map(Number).filter(i=>runs[i]))]
 if([2,3].includes(returning.length))selected=returning
 const stamp=n=>n?new Date(n).toISOString().slice(5,19).replace('T',' '):'—'
 const val=(r,key)=>key=='Ended (UTC)'?stamp(r.ended):r[key]==null?'—':metrics.includes(key)&&key!='latency_ms'?r[key].toFixed(3):r[key]
 const all=()=>runs.filter(r=>!status||r.status==status).sort((x,y)=>x[sort]==null&&y[sort]!=null?1:y[sort]==null&&x[sort]!=null?-1:dir*(x[sort]-y[sort])||x.id.localeCompare(y.id))
 const visible=()=>all().slice(page*50,page*50+50).filter(r=>r.name.includes(search.toLowerCase())||r.id.includes(search.toLowerCase()))
 const symbol=r=>`<span class="eState ${r.status}">${icon(['circle-dot','circle-check','circle-x','circle-dashed'][statuses.indexOf(r.status)],15)}${r.status}</span>`
 const compare=()=>`<button class="btn primary" onclick="experimentStudy.preview()" ${selected.length<2?'disabled':''}>${icon('git-compare',15)} Compare${false&&selected.length?' ('+selected.length+')':''}</button>`
 const selection=()=>selected.length?`<div class="ePick"><strong>${selected.length} of 3 selected</strong>${selected.map(i=>btn(runs[i].name+icon('x',13),'pick('+i+')','eChip','Remove '+runs[i].name)).join('')}${space}${btn('Clear','clear()','eClear')}${compare()}</div>`:''
 function toolbar(){
  return `<div class="eTools"><label>${icon('search',15)}<input aria-label="Search this page" placeholder="Search this page by Run name or ID…" oninput="experimentStudy.search(this.value)"></label><select aria-label="Filter status" onchange="experimentStudy.status(this.value)"><option value="">All statuses</option>${statuses.map(s=>'<option '+(status==s?'selected':'')+'>'+s+'</option>').join('')}</select>${space}${!selected.length?'<small>Select 2 or 3 Runs to compare</small>':''}<details class="eCols"><summary class="btn">${icon('columns-2',15)} Columns ${down}</summary><div>${[['Metrics',metrics],['Parameters',extras.slice(0,2)],['Run',extras.slice(2)]].map(([k,list])=>'<b>'+k+'</b>'+list.map(s=>`<label><input type="checkbox" ${cols.includes(s)?'checked':''} onchange="experimentStudy.column('${s}')">${s}</label>`).join('')).join('')}</div></details>${('')}</div>`
 }
 const sortable=(key,text)=>btn(text+(sort==key?icon(dir<0?'arrow-down':'arrow-up',13):''),`sort('${key}')`,'eSort')
 function table(shown){
  return `<div class="eScroll"><table><thead><tr><th></th><th>Run</th><th>Status</th><th>${sortable('started','Started (UTC)')}</th><th>Duration</th><th>Step</th>${cols.map(k=>'<th>'+(metrics.includes(k)||k=='Ended (UTC)'?sortable(k=='Ended (UTC)'?'ended':k,k):k)+'</th>').join('')}</tr></thead><tbody>${shown.map(r=>{
   const on=selected.includes(r.i)
   return `<tr class="${on?'eOn':''}" onclick="experimentStudy.preview(${r.i})"><td onclick="event.stopPropagation()"><input type="checkbox" aria-label="Select ${r.name}" ${on?'checked':selected.length==3?'disabled':''} onchange="experimentStudy.pick(${r.i})"></td><td>${btn(r.name,'preview('+r.i+');event.stopPropagation()','eName')}<small title="${r.id}">${r.id.slice(0,8)}…${r.id.slice(-5)}</small></td><td>${symbol(r)}</td><td>${stamp(r.started)}</td><td>${r.ended?Math.floor(r.seconds/60)+'m '+String(r.seconds%60).padStart(2,'0')+'s':'—'}</td><td>${r.step??'—'}</td>${cols.map(k=>'<td>'+val(r,k)+'</td>').join('')}</tr>`
  }).join('')||'<tr><td colspan="20">No matching Runs on this page</td></tr>'}</tbody></table></div>`
 }
 function plot(data,key){
  const ordered=[...data].sort((x,y)=>x.started-y.started)
  const lo=key=='accuracy'?0.8:300,hi=key=='accuracy'?1:800
  return `<div class="ePlot"><div><strong>${key}</strong>${space}<small>Latest per Run · by start time</small></div><div class="eGraph">${[hi,(hi+lo)/2,lo].map((n,i)=>`<span style="top:${i*50}%"><i>${n}</i></span>`).join('')}${ordered.map((r,i)=>r[key]==null?'':`<button class="${selected.includes(r.i)?'eDot chosen':'eDot'}" style="left:${100*(r.started-ordered[0].started)/Math.max(1,ordered.at(-1).started-ordered[0].started)}%;bottom:${100*(r[key]-lo)/(hi-lo)}%" title="${r.name} · ${val(r,key)}" aria-label="Select ${r.name} by ${key}" onclick="experimentStudy.pick(${r.i})"></button>`).join('')}</div><div><small>${stamp(ordered[0].started).slice(0,11)}</small>${space}<small>${stamp(ordered.at(-1).started).slice(0,11)} UTC</small></div></div>`
 }
 function results(){
  const shown=visible()
  return `${selection()}${false&&shown.length?'<div class="ePlots">'+plot(shown,'accuracy')+plot(shown,'latency_ms')+'</div>':''}${table(shown)}<div class="eFoot">${shown.length} shown · Page ${page+1}${space}${page?btn('First page','page(0)'):''}${all().length>(page+1)*50?btn('Next page '+right,'page(1)'):'Last page'}</div>`
 }
 function body({view,layout:l,section,meta}){
  layout=l
  if(view.tab=='YAML')return '<div class="pSource">'+promptStudy.source('apiVersion: wyrd/v1\nkind: Experiment\nmetadata:\n  name: refund-evaluation\n  version: 1.0.0\n  labels:\n    team: support\nspec:\n  description: Compare refund policy responses\n  target_refs: []\n  default_parameters: {}\n  card_refs: []\n  details: {}')+'</div>'
  if(view.tab=='Versions')return section('Versions','<div class="versionList"><div>'+btn('v1.0.0','back()','versionName')+'<span>'+meta().registered+'</span>'+space+'<strong>Current</strong></div></div>')
  search=''
  return '<div class="ePage">'+toolbar()+'<div id="eResults">'+results()+'</div><dialog class="ePreview"></dialog></div>'
 }
 function update(reset=false){
  const sc=$('.eScroll'),{scrollTop,scrollLeft}=sc
  $('#eResults').innerHTML=results()
  if(!reset){$('.eScroll').scrollTop=scrollTop;$('.eScroll').scrollLeft=scrollLeft}
  if(!selected.length||$('.eTools small')){
   const input=$('.eTools input'),focus=document.activeElement===input,open=$('.eCols').open
   $('.eTools').outerHTML=toolbar();$('.eTools input').value=search;$('.eCols').open=open
   if(focus)$('.eTools input').focus()
  }
 }
 function preview(i){
  if(i==null){
   location.href='../run-comparison/index.html?layout=c&ids='+selected.join(',')+(dark?'&dark':'')
   return
  }
  if([0,1,4].includes(i)){
   location.href='../runs/index.html?layout=c&state='+runs[i].status.toLowerCase()+(dark?'&dark':'')
   return
  }
  const list=i==null?selected:[i],d=$('.ePreview')
  d.innerHTML=`<div>${i==null?'Compare Runs':'Run overview'} ${space}${btn(icon('x',16),'close()','sq','Close')}</div><small>Preview · refund-evaluation v1.0.0</small><table><thead><tr><th>Run</th>${list.map(n=>'<th>'+runs[n].name+'</th>').join('')}</tr></thead><tbody>${['status','step',...metrics,...extras.slice(0,2)].map(k=>'<tr><td>'+k+'</td>'+list.map(n=>'<td>'+val(runs[n],k)+'</td>').join('')+'</tr>').join('')}</tbody></table>`
  d.showModal()
 }
 return {runs,metrics,val,symbol,controls,body,kinds:['Experiment'],glyph:'flask-conical',names,versions,indices,parent:'Experiments',tabs:['Runs','Versions','YAML'],preview,close:()=>$('.ePreview').close(),back:()=>detailStudy.tab('Runs'),
 pick:i=>{if(selected.includes(i))selected=selected.filter(n=>n!=i);else if(selected.length<3)selected.push(i);update()},
 clear:()=>{selected=[];update()},search:s=>{search=s;$('#eResults').innerHTML=results()},status:s=>{status=s;page=0;search='';$('.eTools input').value='';update(true)},
 sort:k=>{dir=sort==k?-dir:-1;sort=k;page=0;update(true)},column:k=>{cols=[...metrics,...extras].filter(x=>x==k?!cols.includes(k):cols.includes(x));update()},
 page:n=>{page=n;search='';$('.eTools input').value='';update(true)},
 reset:()=>{cols=[...metrics];selected=[1,2];search=status='';sort='started';dir=-1;page=0;detailStudy.tab('Runs')}}
})()
document.addEventListener('click',e=>{const menu=$('.eCols');if(menu&&!e.target.closest('.eCols'))menu.open=false})
