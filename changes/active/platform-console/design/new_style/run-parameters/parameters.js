// Offline review fixture. The integer's decimal text must survive display and search.
window.parameterStudy=(()=>{
 const run=experimentStudy.runs[1]
 const base=[
  ['batch_size','int',run.batch_size],['cache_enabled','bool',true],
  ['dataset_split','str','validation'],['evaluation_seed','int','9223372036854775806'],
  ['few_shot','json',{count:5,selection:{strategy:'stratified',group_by:'refund_reason'},exclude_duplicates:true}],
  ['few_shot.count','int',3],['max_output_tokens','int',512],['model','str','refund-classifier-v3'],
  ['policy_version','str','2026-12-01'],['prompt_locale','str','en-US'],
  ['response_labels','json',['refund','review','decline']],['retry_limit','int',2],
  ['sampling','json',{top_p:0.95,stop:['END','<done>'],penalties:{frequency:0,presence:0}}],
  ['shuffle','bool',false],['temperature','float',run.temperature],['timeout_ms','int',30000],
  ['trace_sample_rate','float',0.25],['validation_folds','int',10]
 ]
 const many=base.concat(Array.from({length:222},(_,i)=>['threshold.'+['billing','delivery','exchanges','refunds','returns','support'][i%6]+'.segment_'+String(Math.floor(i/6)+1).padStart(2,'0'),'float',(650+(i*23)%340)/1000])).sort(([a],[b])=>a<b?-1:1)
 const sets=[base,many,[]]
 let sample=0,filter='',layout='c',open=new Set(['few_shot'])
 const btn=(t,f,c='btn',h='')=>action(t,'parameterStudy.'+f,c,h)
 const controls=(l,b)=>'<b>Parameters</b>'+space+['18 parameters','240 parameters','Empty'].map((x,i)=>btn(x,'example('+i+')','choice '+(i==sample?'picked':''))).join('')+b(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 const esc=s=>String(s).replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('>','&gt;').replaceAll('"','&quot;')
 const needle=()=>filter.trim().toLowerCase()
 const match=s=>String(s).toLowerCase().includes(needle())
 function paint(s){
  const text=String(s),n=needle()
  if(!n)return esc(text)
  let out='',start=0,i
  while((i=text.toLowerCase().indexOf(n,start))!=-1){
   out+=esc(text.slice(start,i))+'<mark>'+esc(text.slice(i,i+n.length))+'</mark>';start=i+n.length
  }
  return out+esc(text.slice(start))
 }
 const raw=([,t,v])=>t=='json'?JSON.stringify(v):String(v)
 const entries=()=>sets[sample].filter(r=>match(r[0])||match(raw(r)))
 const type=t=>'<span class="prType">'+t+'</span>'
 const value=(t,v)=>'<span class="prVal pr-'+t+'">'+paint(v)+'</span>'
 const summary=v=>Array.isArray(v)?'['+v.length+' items]':'{ '+Object.keys(v).join(', ')+' }'
 const overrides=new Map()
 const expand=(k,v)=>overrides.get(k)??(open.has(k)||!!needle()&&match(JSON.stringify(v)))
 const disclosure=(label,key,shown,cls='prToggle')=>btn(label,`toggle('${key}',${shown})`,cls).replace('<button ',`<button aria-expanded="${shown}" `)
 function tree(v,key,level=0,t='json',path=key){
  const folder=typeof v=='object',expanded=folder&&expand(path,v)
  const name=`<span class="prKey">${paint(key)}</span>`
  const label=folder?disclosure((expanded?down:right)+name+'<span class="prMuted">'+(Array.isArray(v)?'['+v.length+']':'{'+Object.keys(v).length+'}')+'</span>',path,expanded):name+'<span class="prMuted">:</span>'+value(t=='json'?typeof v:t,t=='json'?JSON.stringify(v):v)
  return `<div class="prBranch ${level?'prChild':''}"><div class="prLine ${folder?'':'prLeaf'}">${label}${space}${level?'':type(t)}</div>${expanded?'<div class="prIndent">'+Object.entries(v).map(([k,x])=>tree(x,k,level+1,'json',path+'/'+k)).join('')+'</div>':''}</div>`
 }
 function code(v){
  return JSON.stringify(v,null,2).split('\n').map(line=>line.split(/("(?:[^"\\]|\\.)*")/g).map((s,i)=>i%2?value(line.includes(s+':')?'key':'str',s):paint(s)).join('')).join('\n')
 }
 function row(r){
  const [k,t,v]=r,fold=t=='json',shown=fold&&expand(k,v)
  const key=fold?disclosure((shown?down:right)+paint(k),k,shown):paint(k)
  const cell=fold?disclosure(paint(summary(v)),k,shown,'prSummary'):value(t,raw(r))
  return `<tr class="${fold?'prObject':''} ${shown?'prOpen':''}"><th scope="row">${key}</th><td>${type(t)}</td><td>${cell}</td></tr>`+(shown?`<tr class="prDetail"><td colspan="3"><pre>${code(v)}</pre></td></tr>`:'')
 }
 function content(rows){
  if(!rows.length)return `<div class="prEmpty">${icon(sample==2?'braces':'search',26)}<strong>${sample==2?'No parameters recorded':'No matching parameters'}</strong>${sample==2?'This Run has no recorded configuration.':btn('Clear search',"search('')")}</div>`
  {}
  return '<table><thead><tr><th>Key</th><th>Type</th><th>Value</th></tr></thead><tbody>'+rows.map(row).join('')+'</tbody></table>'
 }
 const count=rows=>rows.length+' of '+sets[sample].length
 function body(ctx){
  if(ctx.view.tab!='Parameters')return metricStudy.body(ctx)
  layout=ctx.layout
  const rows=entries()
  return `<div class="prPage prMode-${layout}"><div class="prHead"><strong>Parameters</strong><span class="prCount" aria-live="polite">${count(rows)}</span>${space}${sample==2?'':'<label class="prSearch">'+icon('search',15)+'<input type="search" aria-label="Filter keys or values" placeholder="Filter keys or values" value="'+esc(filter)+'" oninput="parameterStudy.search(this.value)"></label>'}</div><div class="prBody">${content(rows)}</div><div class="prFoot">${icon('lock',13)} Read-only · Parameters are fixed when first recorded.</div></div>`
 }
 function update(y=0){
  const rows=entries(),body=$('.prBody')
  $('.prCount').textContent=count(rows);body.innerHTML=content(rows);body.scrollTop=y
 }
 return {...metricStudy,initialTab:'Parameters',controls,body,
  example:i=>{overrides.clear();sample=i;filter='';open=new Set(['few_shot']);detailStudy.tab('Parameters')},
  search:s=>{overrides.clear();filter=s;$('.prSearch input').value=s;update()},
  toggle:(k,shown=open.has(k))=>{
   const old=$('.prBody').scrollTop,active=document.activeElement
   const index=[...document.querySelectorAll('.prToggle,.prSummary')].indexOf(active)
   if(needle())overrides.set(k,!shown)
   else if(shown)open.delete(k)
   else open.add(k)
   update(old)
   document.querySelectorAll('.prToggle,.prSummary')[index]?.focus({preventScroll:true})
  }
 }
})()
