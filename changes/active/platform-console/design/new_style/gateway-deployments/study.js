// Offline study. Usage examples are deployment aggregates, independent of the Overview model page.
const deploymentsShell=draw
page='execution';variant='c';
const routesStudy=(()=>{
const routes=[
 ['agent-prod','OpenAI',['gpt-4.1','gpt-4.1-mini'],'Open','agent-key',0,80579,208,1.68,19327],
 ['code-review','Anthropic',['claude-sonnet-4'],'Granted only','review-key',1,12417,73,3.82,19316],
 ['embeddings','OpenAI',['text-embedding-3-small'],'Open','index-key',0,63507,22,.26,751],
 ['eval-judge','OpenAI',['gpt-4.1'],'Granted only','eval-key',2,7401,21,2.65,9308],
 ['internal-chat','OpenAI-compatible',[],'Granted only',null,0,3842,6,1.55,null],
 ['sandbox','Google Gemini',[],'Granted only','sandbox-key',0,0,0,null,null],
 ['support','OpenAI-compatible',['claude-haiku-4-5','gpt-4.1-mini'],'Open','support-key',0,52390,608,2.38,7975],
 ['training-dev','Google Vertex',['gemini-2.5-flash'],'Granted only','training-key',0,0,0,null,null]
].map(([name,adapter,models,access,credential,state,count,failed,latency,cost])=>({name,adapter,models,access,credential,state,count,failed,latency,cost}))
const fallbacks=[['code-review/claude-sonnet-4','agent-prod/gpt-4.1','support/gpt-4.1-mini'],['eval-judge/gpt-4.1','agent-prod/gpt-4.1']]
const stateLabels=['Admitting calls','Cooling down','Refusing calls']
let layout='c',selected=q.has('none')?-1:q.has('revoked')?3:1,unavailable=q.has('unavailable')
const btn=(label,cmd,cls='btn')=>action(label,'routesStudy.'+cmd,cls)
const state=r=>'<span class="stateD s'+r.state+'">'+icon(['circle-check','clock','circle-x'][r.state],15)+stateLabels[r.state]+'</span>'
const number=n=>n.toLocaleString('en-US')
const cost=r=>!r.count?'—':r.cost===null?'<span class="s1">Unknown</span>':'$'+(r.cost/100).toFixed(2)
const metrics=r=>[number(r.count),number(r.failed),r.latency===null?'—':r.latency.toFixed(2)+' s',cost(r)]
const proposed=()=>false
function table(){
 const open=selected!==-1
 const full=!open&&true
 const titles=proposed()?['Deployment','Status','Requests','Failed','p95','Known cost']:(full?['Deployment','Status','Allowed models','Access','Credential']:['Deployment','Status','Allowed models','Access'])
 const rows=routes.map((r,i)=>{
  const identity='<div class="identityD">'+((icon('server',16)))+'<div><strong>'+r.name+'</strong>'+(('<small>'+r.adapter+'</small>'))+'</div></div>'
  const models=r.models.length?r.models.map(s=>'<code>'+s+'</code>').join(''):'<span class="subD">Any model</span>'
  const key=r.credential?'<code>'+r.credential+'</code>':'<span class="subD">None</span>'
  const access='<span class="accessD">'+(r.access==='Open'?'':icon('lock',13))+r.access+'</span>'
  const cells=proposed()?[identity,state(r),...(unavailable?['—','—','—','—']:metrics(r))]:([identity,state(r),models,access,...(full?[key]:[])])
  return '<button class="rowD" aria-expanded="'+(selected===i)+'" onclick="routesStudy.select('+i+')">'+cells.map(x=>'<div>'+x+'</div>').join('')+right+'</button>'
 }).join('')
 return '<section class="inventoryD"><div class="listHeadingD"><h2>Deployments</h2><span>'+routes.length+'</span>'+space+(proposed()?'<span class="proposalD">Proposed usage · Last 7 days · USD</span>':'')+'</div>'+(proposed()&&unavailable?'<p class="noticeD">Usage unavailable. Deployment configuration is still visible.</p>':'')+'<div class="tableD"><div class="rowD headersD">'+titles.map(t=>'<div>'+t+'</div>').join('')+'<span></span></div>'+rows+'</div></section>'
}
const link=(name,where)=>btn(name+icon('arrow-up-right',14),"destination('"+where+"')",'linkD')
function panel(r){
 const paths=(r.models.length?r.models:['&lt;model&gt;']).map(m=>'<code>'+r.name+'/'+m+'</code>').join('')
 const rules=fallbacks.filter(rule=>rule.some(s=>s.startsWith(r.name+'/')))
 const access=r.access==='Open'?'Callers need a Gateway invoke grant that covers this deployment.':'Callers need a grant scoped to this deployment or one of its models.'
 const reason=['','After five consecutive qualifying failures, this server tries healthy candidates first for 30 seconds. A successful call clears cooldown.','The credential was revoked. New calls are refused until this deployment uses an active key.'][r.state]
 return '<section class="inspectD"><div class="paneHeadD">'+icon('server',17)+'<h2>'+r.name+'</h2>'+space+action(icon('x',17),'routesStudy.select(-1)','sq','Close deployment')+'</div><div class="paneBodyD">'+
 '<section class="statusD">'+state(r)+(reason?'<p>'+reason+'</p>':'')+'</section>'+
 '<section><h3>Adapter</h3><div>'+r.adapter+'</div><h3>Caller addresses</h3><div class="pathsD">'+paths+'</div></section>'+
 '<section><h3>Access '+space+link('Roles','Roles')+'</h3><strong>'+r.access+'</strong><p>'+access+'</p></section>'+
 '<section><h3>Credential '+space+(r.credential?link('Secrets','Secrets'):'')+'</h3>'+(r.credential?'<div class="keyD">'+icon('key-round',15)+'<code>'+r.credential+'</code><span class="s'+(r.state===2?2:0)+'">'+(r.state===2?'Revoked':'Active')+'</span></div>':'No key required')+'</section>'+
 '<section><h3>Fallback rules '+space+link('Controls','Controls')+'</h3>'+(rules.length?rules.map(rule=>'<div class="chainD">'+rule.map((p,j)=>'<div><span>'+(j||icon('route',15))+'</span><code>'+p+'</code></div>').join('')+'</div>').join(''):'<p>No rules name this deployment.</p>')+'</section>'+
 '<section>'+link('Open calls in Observe','Observe')+'</section></div></section>'
}
function render(){
 deploymentsShell()
 document.querySelectorAll('nav .product').forEach(el=>el.classList.toggle('on',el.title==='Gateway'))
 $('#study').innerHTML='<b>Deployments</b>'+space+(proposed()?btn(unavailable?'Restore usage':'Usage unavailable','fail()','choice'):'')+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
 $('aside').innerHTML=$('aside .org').outerHTML+'<a class="link" href="../gateway-overview/index.html'+(dark?'?dark':'')+'">'+icon('layout-grid',16)+'Overview</a><div class="link active">'+icon('server',16)+'Deployments</div><a class="link" href="../gateway-controls/index.html">'+icon('sliders-horizontal',16)+'Controls</a><div class="link">'+icon('wallet',16)+'Pricing</div>'
 $('main').className='pullList deploymentsD variantD-'+layout+(selected>=0?' openedD':'')+(proposed()?' usageD':'')
 $('main').innerHTML='<div class="barM">'+action(icon('panel-left',17),'fold()','sq','Toggle sidebar')+'Gateway'+right+'<b>Deployments</b></div><div class="deskD">'+table()+(selected>=0?panel(routes[selected]):'')+'</div><dialog id="destinationD"></dialog>'
 $('footer').innerHTML='<span class="pair">'+icon('eye',14)+' Sample deployments</span>Northstar / Gateway'+space+'<span>Cooldown applies to this server</span>'
}
function destination(where){
 if(where==='Controls'){location.href='../gateway-controls/index.html?section=Fallback'+(dark?'&dark':'');return}
 const d=$('#destinationD'),r=routes[selected]
 const summary={Secrets:'Manage the named credential '+r.credential+' in Settings → Secrets.',Roles:'Review deployment and model grants in Settings → Roles.',Controls:'Inspect the Gateway fallback policy in Controls.',Observe:'Open Gateway traces in Observe. The current link scopes traces to the wyrd.gateway service.'}
 d.innerHTML='<h2>'+where+'</h2><p>'+summary[where]+'</p><form method="dialog"><button class="btn">Back to deployment</button></form>'
 d.showModal()
}
function select(i){
 const previous=selected
 selected=selected===i?-1:i;render()
 if(selected>=0)document.querySelector('.paneHeadD button').focus({preventScroll:true})
 else document.querySelectorAll('.inventoryD button')[Math.max(0,previous)]?.focus()
}
document.addEventListener('keydown',e=>{if(e.key==='Escape'&&!$('#destinationD').open&&selected>=0)select(-1)})
return {render,destination,select,layout:l=>{layout=l;unavailable=false;render()},fail:()=>{unavailable=!unavailable;render()}}
})()
draw=routesStudy.render;change=routesStudy.layout;draw()
