// Registry Artifact review. All inventory data is local to the study.
window.artifactCardStudy=(()=>{
 const names=['refund-evaluation-plots','reply-weights'],versions=['1.0.0','0.9.0','1.3.0'],indices=[[49,47,null],[null,null,48]]
 const initialAgent=Number(q.has('external'))
 if(!indices[initialAgent][versions.indexOf(q.get('version'))])q.set('version',versions[initialAgent?2:0])
 const controls=(l,b,view)=>'<b>Artifact Card</b>'+space+['Stored files','External only'].map((x,i)=>b(x,`visit(${i},${i?2:0})`,'choice '+(view.agent==i?'picked':''))).join('')+b(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 const external='models:/reply-generator/17',digest='sha256:4f7f91a10562b976cc98b76f0b464b1606f81c9cd4175fcab7a739312f482ce2'
 const btn=(s,fn,c='btn',title='')=>action(s,'artifactCardStudy.'+fn,c,title)
 const short=s=>s.slice(0,10)+'…'+s.slice(-7)
 const leaf=f=>f.path.split('/').at(-1)
 const size=n=>n>=1048576?(n/1048576).toFixed(2)+' MiB':(n/1024).toFixed(1)+' KiB'
 let version,files,selected,filter='',closed=false,wide=false,more=false,total
 const copy=(text,label)=>btn(icon('copy',13),`copy('${text}')`,'mini','Copy '+label)
 function definition(){
  const spec=version==2?`  artifact_kind: model-weights
  content_type: application/octet-stream
  integrity: ${digest}
  schema_ref: {kind: Data, name: reply-features, version: 1.0.0}
  framework_adapter:
    name: transformers
    version: 4.48.0
  external_uri: ${external}
  metadata:
    format: {type: str, value: safetensors}`:`  artifact_kind: evaluation-plots
  content_type: image/png
  size_bytes: ${total}
  metadata:
    split: {type: str, value: validation}
    task: {type: str, value: refund-classification}`
  return `apiVersion: wyrd/v1
kind: Artifact
metadata:
  name: ${names[version==2?1:0]}
  version: ${versions[version]}
  labels:
    team: support
spec:
${spec}`
 }
 function summary(){
  const items=version==2?[['Artifact kind','model-weights'],['Content type','application/octet-stream'],['Framework adapter','transformers 4.48.0'],['Stored files','0']]:[['Artifact kind','evaluation-plots'],['Content type','image/png'],['Declared size',size(total)],['Stored files',files.length]]
  return '<div class="acSummary">'+items.map(([k,v])=>'<div><span>'+k+'</span><strong>'+v+'</strong></div>').join('')+space+btn('Details '+(more?icon('chevron-up',15):down),'details()')+'</div>'
 }
 function metadata({section,facts,identityBlock},compact=false){
  const spec=version==2?[['Artifact kind','model-weights'],['Content type','application/octet-stream'],['Framework adapter','transformers 4.48.0']]:[['Artifact kind','evaluation-plots'],['Content type','image/png'],['Declared size',total.toLocaleString('en-US')+' bytes']]
  const extra=version==2?[['Schema reference','<code>Data/reply-features@1.0.0</code>'],['Declared integrity','<code class="acDigest">'+digest+'</code>'+copy(digest,'declared integrity')],['format','safetensors']]:[['split','validation'],['task','refund-classification']]
  return (compact?'':section('Declaration',facts(spec)))+section('Artifact metadata',facts(extra))+identityBlock()
 }
 const reference=()=>`<div class="acExternal"><div>${icon('link-2',17)}<strong>External reference</strong></div><div><code>${external}</code>${copy(external,'external URI')}</div><p>This version points to an external registry. No files are stored with the Card.</p></div>`
 function list(){
  const found=files.filter(f=>f.path.includes(filter.toLowerCase().trim()))
  return found.length?btn((closed?right:down)+icon('folder',15)+'plots'+space+'<small>'+found.length+'</small>','toggle()','arDir')+(closed?'':'<div class="arChildren">'+found.map(f=>btn(icon('chart-line',15)+'<span>'+leaf(f)+'</span>'+space+'<small>'+size(f.size)+'</small>',`pick(${files.indexOf(f)})`,'arRow '+(selected==f?'arOn':''),f.path)).join('')+'</div>'):'<p class="arHint">No matching files</p>'
 }
 function viewer(){
  if(!selected)return '<div class="arNotice">'+icon('file',24)+'<strong>Select a file</strong>Choose a stored file to see its preview.</div>'
  const f=selected
  return `<div class="arTitle">${icon('chart-line',17)}<strong>${f.path}</strong>${space}<a class="btn" href="${f.src}" download="${leaf(f)}">${icon('download',14)} Download</a>${btn(icon(wide?'panel-left':'maximize-2',15),'expand()','btn',wide?'Show file list':'Expand preview')}</div><div class="arMeta">image/png · ${size(f.size)} <span>·</span> SHA-256 <code title="${f.sha}">${short(f.sha)}</code>${copy(f.sha,'file SHA-256')}</div><div class="arImage"><img src="${f.src}" alt="${f.path}"></div>`
 }
 function explorer(){
  requestAnimationFrame(()=>{const items=$('.acExplorer .arItems'),active=$('.acExplorer .arOn');if(items&&active)items.scrollTop=Math.max(0,active.offsetTop-items.clientHeight*.43)})
  return `<div class="acExplorer ${wide?'acWide':''}"><div class="arNav"><div class="arLabel">Stored files${space}<small>${files.length}</small></div><label class="arSearch">${icon('search',15)}<input aria-label="Filter file paths" placeholder="Filter file paths" value="${escapeText(filter).replaceAll('"','&quot;')}" type="search" oninput="artifactCardStudy.search(this.value)"></label><div class="arItems">${list()}</div></div><div class="arPreview">${viewer()}</div></div>`
 }
 function inventory(){
  return `<div class="acInventory"><div class="acHead"><strong>Stored files</strong>${files.length}${space}${btn('Browse files '+right,'browse()')}</div><table><thead><tr><th>Path</th><th>Content type</th><th>Size</th><th>SHA-256</th></tr></thead><tbody>${files.map((f,i)=>`<tr><td>${btn(icon('chart-line',14)+f.path,`browse(${i})`,'acPath')}</td><td>image/png</td><td>${size(f.size)}</td><td><code>${short(f.sha)}</code>${copy(f.sha,'file SHA-256')}</td></tr>`).join('')}</tbody></table></div>`
 }
 function body(ctx){
  const {view,layout:l,section,available,b,meta}=ctx
  if(version!==view.v){
   const first=version===undefined
   version=view.v;files=plotInventory.slice(0,[36,9,0][version]);total=files.reduce((n,f)=>n+f.size,0)
   selected=first&&version===0&&!q.has('empty')?files[24]:null;filter='';closed=wide=more=false
  }
  if(view.tab=='YAML')return '<div class="pSource">'+promptStudy.source(definition())+'</div>'
  if(view.tab=='Versions')return section('Versions','<div class="versionList">'+available().map(i=>'<div>'+b('v'+versions[i],'switchTo('+i+')','versionName')+'<span>'+meta(view.agent,i).registered+'</span>'+space+(version==i?'<strong>Current</strong>':'')+'</div>').join('')+'</div>')
  if(view.tab=='Files')return version==2?reference():explorer()
  if(version==2)return '<div class="acExt">'+(((summary()+reference()+metadata(ctx,true))))+'</div>'
  {}
  {}
  return '<div class="acWrap">'+summary()+(more?metadata(ctx,true):'')+explorer()+'</div>'
 }
 return {initialAgent,kinds:['Artifact','Artifact'],names,versions,indices,glyph:'package',tabs:['Overview','Versions','Files','YAML'],controls,body,
  details:()=>{more=!more;detailStudy.draw()},
  browse:i=>{selected=files[i];filter='';closed=wide=false;detailStudy.tab('Files')},
  pick:i=>{selected=files[i];$('.arPreview').innerHTML=viewer();document.querySelectorAll('.acExplorer .arRow').forEach(el=>el.classList.toggle('arOn',el.title==selected.path))},
  expand:()=>{wide=!wide;$('.acExplorer').classList.toggle('acWide',wide);$('.arPreview').innerHTML=viewer()},
  search:s=>{filter=s;closed=false;$('.arItems').innerHTML=list();$('.arItems').scrollTop=0},
  toggle:()=>{closed=!closed;$('.arItems').innerHTML=list()},
  copy:async text=>{await navigator.clipboard.writeText(text);$('#detailMsg').textContent='Copied to clipboard'}
 }
})()
