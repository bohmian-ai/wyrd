// Offline registration studies. No requests are sent to these example endpoints.
window.mcpStudy=(()=>{
 const names=['order-tools','catalog-tools','commerce-tools'],versions=['1.0.0','1.2.0','2.1.0']
 const indices=[[6,null,null],[null,50,null],[null,null,51]]
 const examples=[
  {url:'https://orders.example.com/mcp',description:'Look up customer orders, shipment progress and return eligibility for the support team.',
   scopes:['orders:read','shipments:read','returns:read','policies:read'],details:{environment:'production',owner:'order-platform',region:'us-east-1',support_channel:'#orders-support'}},
  {url:'https://catalog.example.com/mcp',scopes:[],details:{}},
  {url:'https://commerce.example.com/integrations/fulfillment/mcp',description:'Order operations for regional fulfillment teams.',
   scopes:['orders','returns','items','shipments','addresses','policies','carriers','inventory','invoices','payments','refunds','warehouses'].flatMap(x=>[x+':read',x+':list']),
   details:{environment:'staging',owner:'commerce-platform',regions:['us-east-1','eu-west-1'],support_channel:'#commerce-platform'}}
 ]
 const initialAgent=Math.max(0,versions.indexOf(q.get('version')))
 let active=-1,term=''
 const btn=(s,f,c='btn',h='')=>action(s,'mcpStudy.'+f,c,h)
 const controls=(l,b,view)=>'<b>Mcp Card</b>'+space+['Order tools','Minimal','24 scopes'].map((x,i)=>b(x,`visit(${i},${i})`,'choice '+(view.agent==i?'picked':''))).join('')+b(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 const copy=()=>btn(icon('copy',14),'copy()','mini','Copy endpoint')
 function yaml(r){
  const y=`apiVersion: wyrd/v1
kind: Mcp
metadata:
  name: ${names[active]}
  version: ${versions[active]}
  labels:
    team: commerce
spec:
${r.description?'  description: '+r.description+'\n':''}  transport: http
  url: ${r.url}`
  const field=v=>Array.isArray(v)?'{type: list, value: ['+v.map(field).join(', ')+']}':'{type: str, value: '+JSON.stringify(v)+'}'
  return y+(r.scopes.length?'\n  scopes:\n'+r.scopes.map(x=>'    - '+x).join('\n'):'')+(Object.keys(r.details).length?'\n  details:\n'+Object.entries(r.details).map(([k,v])=>'    '+k+': '+field(v)).join('\n'):'')
 }
 const declaration=r=>`<div class="mcEndpoint"><span class="aIcon tone2">${icon('network',19)}</span><div><span>Registered endpoint</span><div><code>${r.url}</code>${copy()}</div></div>${space}<div><span>Transport</span><strong>Streamable HTTP</strong></div></div>`
 const diagram=r=>`<div class="composition mcMap"><span class="mapLabel">Declared connection</span><div class="mcPath"><div class="aRoot">${icon('network',20)}<span><strong>${names[active]}</strong><small>Mcp · v${versions[active]}</small></span></div><div class="mcWire"><span>Streamable HTTP</span></div><div class="aNode"><i class="aIcon tone2">${icon('server',18)}</i><span><small>External endpoint</small><code>${r.url}</code></span>${copy()}</div></div></div>`
 const matches=()=>examples[active].scopes.filter(s=>s.includes(term.trim().toLowerCase()))
 function scopes(){
  const list=matches()
  return list.length?list.map(s=>'<div>'+icon('key-round',14)+'<code>'+s+'</code></div>').join(''):'<p class="mcQuiet">'+(term?'No matching scopes':'No scopes declared')+'</p>'
 }
 function scopeList(r){
  const search=r.scopes.length>8
  return `<section class="mcScopes"><div class="mcHead"><h2>Required scopes</h2><span id="mcCount">${search?matches().length+' of ':''}${r.scopes.length}</span>${space}${search?'<label>'+icon('search',14)+'<input type="search" placeholder="Filter scopes" aria-label="Filter scopes" value="'+escapeText(term).replaceAll('"','&quot;')+'" oninput="mcpStudy.search(this.value)"></label>':''}</div><div class="mcList">${scopes()}</div></section>`
 }
 function body({view,layout,section,facts,b,meta}){
  if(active!=view.agent){active=view.agent;term=''}
  const r=examples[active],info=meta()
  if(view.tab=='YAML')return '<div class="pSource">'+promptStudy.source(yaml(r))+'</div>'
  if(view.tab=='Versions')return section('Versions','<div class="versionList"><div><strong>v'+versions[active]+'</strong><span>'+info.registered+'</span>'+space+'Current</div></div>')
  if(view.tab=='Files')return section('Files','No files registered on this version.')
  const metadata=section('Metadata',facts([['UID','<code>'+info.uid+'</code>'+b(icon('copy',14),"copy('uid')",'mini','Copy UID')],['Registered',info.registered],['labels.team','<code>commerce</code>']]))
  const details=Object.entries(r.details).map(([k,v])=>[k,'<code>'+(Array.isArray(v)?JSON.stringify(v):v)+'</code>'])
  const description=r.description?'<p class="mcDescription">'+r.description+'</p>':''
  const table=section('Connection',facts([...(r.description?[['Description',r.description]]:[]),['Transport','Streamable HTTP'],['Endpoint','<code>'+r.url+'</code>'+copy()]]))
  const top=((`<div class="mcIntro">${declaration(r)}${description}</div>`))
  const detail=details.length?section('Declared details',facts(details)):''
  const fields=('<div class="mcPair">'+scopeList(r)+detail+'</div>')
  return `<div class="mcPage agentPage">${top}${fields}${metadata}</div>`
 }
 return {initialAgent,kinds:['Mcp','Mcp','Mcp'],names,versions,indices,glyph:'network',tabs:['Overview','Versions','Files','YAML'],controls,body,
  copy:async()=>{await navigator.clipboard.writeText(examples[active].url);$('#detailMsg').textContent='Endpoint copied'},
  search:s=>{term=s;$('.mcList').innerHTML=scopes();$('#mcCount').textContent=matches().length+' of '+examples[active].scopes.length}
 }
})()
