// Design fixtures. Reuse the Run and its 150 files from the Metrics study.
window.artifactStudy=(()=>{
 const {sampleFiles:files,samplePlots:plots}=metricStudy
 const tables=['evaluation/decisions','evaluation/exceptions','evaluation/reviewer_notes']
 const samples=[tables[0],plots[24],files[2],tables[1],tables[2],'']
 let selected=q.has('empty')?'':samples[0],layout='c',page=0,query='',list='Tables',full=false
 const closed=new Set(['plots','reports'])
 const btn=(label,fn,cls='btn',title='')=>action(label,'artifactStudy.'+fn,cls,title)
 const controls=(l,b)=>'<b>Artifacts</b>'+space+['Table','Image','JSON','Zero rows','Restricted','No selection'].map((x,i)=>btn(x,'sample('+i+')','choice '+(selected==samples[i]?'picked':''))).join('')+b(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 const leaf=f=>f.split('/')[1],kind=f=>tables.includes(f)?'Table':f.endsWith('.png')?'PNG':'JSON'
 const glyph=f=>icon({Table:'table-2',PNG:'chart-line',JSON:'braces'}[kind(f)],15)
 const matches=()=>files.filter(f=>f.includes(query.toLowerCase().trim()))
 const slice=()=>matches().slice(page*50,page*50+50)
 const row=(f,flat=false)=>btn(glyph(f)+'<span>'+ (flat?f:leaf(f))+'</span>'+space+(flat?'<small>'+kind(f)+'</small>':f==selected?right:''),`choose('${f}')`,'arRow '+(f==selected?'arOn':''),f)
 const search=()=>`<label class="arSearch">${icon('search',15)}<input aria-label="Search file paths" placeholder="Search file paths" value="${query.replaceAll('&','&amp;').replaceAll('"','&quot;').replaceAll('<','&lt;')}" oninput="artifactStudy.search(this.value)"></label>`
 function tree(items){
  return [...new Set(items.map(f=>f.split('/')[0]))].map(dir=>{
   const entries=items.filter(f=>f.startsWith(dir+'/')),show=!closed.has(dir)
   return btn((show?down:right)+icon('folder',15)+dir+space+'<small>'+entries.length+'</small>',`toggle('${dir}')`,'arDir')+(show?'<div class="arChildren">'+entries.map(f=>row(f)).join('')+'</div>':'')
  }).join('')||'<p class="arHint">No matching files</p>'
 }
 function navigator(){
  const flat=false,hybrid=true,showFiles=!flat||list=='Files'
  const tabs=['Tables','Files'].map(t=>btn(t,`list('${t}')`,'arTab '+(t==list?'arOn':''))).join('')
  const top=flat?'<div class="arBar">'+tabs+'</div>':hybrid?'<div class="arLabel">'+icon('database',15)+' Bifrost tables '+space+'<small>3</small></div>'+tables.map(f=>row(f,true)).join('')+'<div class="arLabel arBreak">'+icon('folder',15)+' Files</div>':'<div class="arLabel">Run outputs</div>'
  const content=flat?(showFiles?slice():tables).map(f=>row(f,true)).join('')||'<p class="arHint">No matching files</p>':tree(hybrid?slice():[...tables,...slice()])
  return `<div class="arNav">${top}${showFiles?search():''}${flat?'<div class="arCols">Path'+space+'Type</div>':''}<div class="arItems">${content}</div>${showFiles?'<div class="arFoot">'+slice().length+(slice().length==1?' file':' files')+' · Page '+(page+1)+space+(page?btn('Previous','page(-1)'):'')+((page+1)*50<matches().length?btn('Next '+right,'page(1)'):'')+'</div>':''}</div>`
 }
 const columns=[['case_id','Utf8'],['reason','Utf8'],['expected','Utf8'],['predicted','Utf8'],['confidence','Float64'],['latency_ms','Int64']]
 const data=Array.from({length:50},(_,i)=>{
  const reason=['Duplicate charge','Late delivery','Damaged item','Outside window','Missing parcel','Wrong item','Partial return','Change of mind'][i%8]
  const expected=['refund','review','refund','decline','review','refund','review','decline'][i%8]
  const predicted=i%11==3?'review':expected
  return ['RF-'+(1042+i),reason,expected,predicted,(predicted==expected ? .91+(i*23%89)/1000:.674).toFixed(3),184+(i*83)%357]
 })
 function grid(empty){
  const th=columns.map(([k,t])=>'<th>'+k+'<small>'+t+'</small></th>').join('')
  const rows=empty?'':data.map((r,i)=>'<tr><td>'+(i+1)+'</td>'+r.map(v=>'<td>'+v+'</td>').join('')+'</tr>').join('')
  return `<div class="arGrid"><table><thead><tr><th>#</th>${th}</tr></thead><tbody>${rows}</tbody></table>${empty?notice('table-2','No rows for this Run','The table was registered with these six columns.'):''}</div><div class="arFoot">${icon('rows-3',14)} ${empty?'0 rows':'First 50 rows · Preview truncated'}${space}6 columns</div>`
 }
 const notice=(g,title,text)=>`<div class="arNotice">${icon(g,26)}<strong>${title}</strong><span>${text}</span></div>`
 function preview(){
  if(!selected)return notice('panel-left','Select an output','Choose a file or Bifrost table to preview it here.')
  const f=selected,t=tables.indexOf(f),isTable=t>=0,image=kind(f)=='PNG',index=files.indexOf(f)
  const json=JSON.stringify(index<14?{fold:index+1,batch_size:32,temperature:.2}:{batch:index-49,run:'few-shot-61'},null,2)
  const url=image?'../run-metrics/thumbs/'+plots.indexOf(f)+'.png':'data:application/json;charset=utf-8,'+encodeURIComponent(json)
  const download=isTable?'':`<a class="btn" href="${url}" download="${leaf(f)}">${icon('download',14)} Download</a>`
  const meta=isTable?'Bifrost table':'File · '+kind(f)
  const head=`<div class="arTitle">${glyph(f)}<strong>${f}</strong>${space}${download}${btn(icon(full?'panel-left':'maximize-2',15),'expand()','btn',full?'Show navigator':'Expand preview')}</div><div class="arMeta">${meta}<span>·</span>few-shot-61${isTable?'<span>·</span>Recorded 15:05:49 UTC':''}</div>`
  const content=t==2?notice('lock','Table access required','You can see this reference. The table rows require separate access.'):isTable?grid(t==1):image?`<div class="arImage"><img src="${url}" alt="${leaf(f)}"></div>`:'<pre class="arCode">'+json.split('\n').map((line,i)=>'<div><span>'+(i+1)+'</span>'+line.replace(/("[^"]+"):/,'<b>$1</b>:')+'</div>').join('')+'</pre>'
  return head+content
 }
 function body(ctx){
  if(ctx.view.tab!='Artifacts')return metricStudy.body(ctx)
  if(layout!=ctx.layout){layout=ctx.layout;full=false;if(selected)list=tables.includes(selected)?'Tables':'Files'}
  return `<div class="arPage ar-${layout} ${full?'arFull':''} ${selected?'arSelected':''}">${navigator()}<div class="arPreview">${preview()}</div></div>`
 }
 function refresh(){const el=$('.arNav');el.outerHTML=navigator()}
 function choose(f){
  selected=f;list=tables.includes(f)?'Tables':'Files'
  const y=$('.arItems')?.scrollTop||0
  detailStudy.draw()
  $('.arItems').scrollTop=y
  $('.arItems .arOn')?.scrollIntoView({block:'nearest'})
 }
 function sample(i){
  full=false;page=0;query='';closed.clear();closed.add('reports')
  closed.add(i==1?'config':'plots')
  if(i==1)query='latency'
  choose(samples[i])
 }
 return {...metricStudy,initialTab:'Artifacts',controls,body,
  choose,sample,plot:f=>{query=leaf(f);page=0;closed.delete('plots');selected=f;list='Files';full=false;detailStudy.tab('Artifacts')},
  toggle:d=>{const y=$('.arItems').scrollTop;closed.has(d)?closed.delete(d):closed.add(d);refresh();$('.arItems').scrollTop=y},
  page:n=>{page+=n;refresh()},list:t=>{list=t;refresh()},
  search:value=>{query=value;page=0;closed.clear();const pos=$('.arSearch input').selectionStart;refresh();const input=$('.arSearch input');input.focus();input.setSelectionRange(pos,pos)},
  expand:()=>{full=!full;$('.arPage').classList.toggle('arFull',full);$('.arTitle button').outerHTML=btn(icon(full?'panel-left':'maximize-2',15),'expand()','btn',full?'Show navigator':'Expand preview')}
 }
})()
