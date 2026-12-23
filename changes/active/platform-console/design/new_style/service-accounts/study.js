// Design fixtures only. All actions are local and no credential is generated.
window.serviceAccounts=(()=>{
const accounts=[
 ['agent-ci','','reviewer','Repository / agent-evals'],
 ['billing-worker','billing','workload','Service / billing'],
 ['code-review-bot','review-worker','gateway_consumer','Gateway / code-review'],
 ['data-publisher','','analyst','Bifrost schema / traces'],
 ['eval-scheduler','evaluations','workload','Service / evaluations'],
 ['feature-export','','',''],
 ['inference-prod','inference','gateway_consumer','Gateway / agent-prod'],
 ['metrics-loader','','analyst','Bifrost schema / metrics'],
 ['model-build','','reviewer','Repository / model-serving'],
 ['search-indexer','search','workload','Service / search'],
 ['staging-legacy','','viewer','Whole workspace',true],
 ['support-agent','support-desk','gateway_consumer','Gateway / support']
].map(([name,family,role,scope,suspended=false],i)=>({name,family,suspended,grants:role?[[role,scope]]:[],keys:[[(0xab12+i*737).toString(16),'Nov 28','Dec 17, 13:42']]}))
accounts[2].grants.push(['reviewer','Repository / support-api'])
accounts[2].keys=[['8fc2','Dec 17','Never used'],['4d9a','Oct 24','Dec 17, 13:42']]
const modes=['Summary','Tabs','Grouped']
let layout='c',selected=q.has('list')?-1:q.has('suspended')?10:2,tab=0,admin=!q.has('limited'),draft
const esc=v=>String(v).replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('>','&gt;').replaceAll('"','&quot;')
const btn=(s,f,c='btn',t='')=>action(s,'serviceAccounts.'+f,c,t).replace('<button ','<button type="button" ')
const refresh=()=>settingsStudy.go(4)
const state=a=>'<span class="stateP '+(a.suspended?'offP':'')+'">'+icon(a.suspended?'circle-x':'circle-check',14)+(a.suspended?'Suspended':'Active')+'</span>'
const heading=(s,extra='')=>'<div class="secP"><b>'+s+'</b>'+space+extra+'</div>'
function toolbar(){
 $('#study').innerHTML='<b>Service accounts</b>'+space+btn(admin?'Credential admin':'Tenant admin','limited()','choice')+btn('Provisioning','start(true)','choice')+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
}
function inspector(a){
 const header='<div class="personP">'+icon('server',18)+'<h2>'+esc(a.name)+'</h2>'+space+btn(icon('x',15),'select(-1)','sq','Close inspector')+'</div>'
 const detail='<div class="metaP">'+state(a)+space+'Service account</div>'
 const runtime=heading('Runtime restriction')+'<div class="grantP"><div><b>'+(a.family?'Service / '+esc(a.family):'No Service restriction')+'</b><small>'+(a.family?'Every release · Grants no permissions':'No runtime family selected')+'</small></div></div>'
 const grants=heading('Roles',admin&&!a.suspended?btn(icon('plus',14)+'Add role','add()'):'')+(a.grants.map(([r,s],i)=>'<div class="grantP"><div><b>'+r+'</b><small>'+s+'</small><small>Direct</small></div>'+space+(admin?btn('Remove',"confirm('remove',"+i+")",'plainP'):'')+'</div>').join('')||'<p>No roles assigned.</p>')
 const keys=heading('API keys',a.suspended?'':btn(icon('plus',14)+'Issue key',"confirm('issue')"))+(a.suspended?'<p>Suspended accounts cannot use their keys.</p>':'')+a.keys.map(([prefix,date,last,rev],i)=>'<div class="grantP"><div><code>'+prefix+'…</code><small>Created '+date+' · '+(last==='Never used'?last:'Used '+last)+'</small></div>'+space+(rev?'<small>Revoked</small>':btn('Revoke',"confirm('revoke',"+i+")",'plainP'))+'</div>').join('')
 const help=a.suspended?'':'<div class="hintSA">'+icon('key-round',15)+'<p>To rotate a key, deploy its replacement and verify it works before revoking the old key.</p></div>'
 const access=a.suspended?'':heading('Account access',btn('Suspend',"confirm('suspend')",'btn riskP'))
 const tabs='<div class="tabsP">'+['Access','API keys'].map((s,i)=>btn(s,'tab('+i+')',i===tab?'tabOnP':'')).join('')+'</div>'
 return '<div class="paneP">'+header+detail+(((runtime+keys+help+grants+access)))+'</div>'
}
function content(){
 const suspended=accounts.filter(a=>a.suspended).length
 const counts=('')
 return '<div class="peopleP saP"><div class="topP"><h2>Service accounts</h2>'+(('<small>'+accounts.length+' accounts · '+suspended+' suspended</small>'))+space+btn(icon('plus',15)+'New service account','start(false)','btn primary')+'</div>'+counts+
 '<div class="deskP"><div class="listP"><div class="rowP labelP"><span>Name</span><span>Runtime family</span><span>Roles</span><span>Status</span></div>'+accounts.map((a,i)=>btn('<span class="nameSA">'+icon('server',15)+'<b>'+esc(a.name)+'</b></span><span>'+(esc(a.family)||'<small>Unrestricted</small>')+'</span><span>'+(a.grants[0]?.[0]||'<small>None</small>')+(a.grants.length>1?' <em>+'+(a.grants.length-1)+'</em>':'')+'</span>'+state(a),'select('+i+')','rowP '+(i===selected?'onP':''))).join('')+'</div>'+(selected<0?'':inspector(accounts[selected]))+'</div><dialog id="modalP"></dialog></div>'
}
const scopes=[['Gateway deployment / support','gateway'],['Agent / support-agent · All versions','card'],['Verifier / response-quality · All versions','verifier'],['Whole workspace','all']]
const operations={gateway_consumer:['gateway:invoke'],verification_engineer:['cards:read','executions:read','verifier:run','gateway:invoke']}
function preview(){
 const ops=operations[draft.role]||[],type=scopes[draft.scope][1]
 const fits=o=>type==='all'||(o==='gateway:invoke'?type==='gateway':o==='verifier:run'?type==='verifier':['card','verifier'].includes(type))
 const active=ops.filter(fits),other=ops.filter(o=>!fits(o))
 const line=(o,ok)=>'<div class="opSA">'+icon(ok?'circle-check':'circle-x',14)+'<code>'+o+'</code>'+(!ok?'<small>'+ (o.startsWith('gateway')?'Needs a Gateway scope':o.startsWith('verifier')?'Needs a Verifier':'Needs a Card scope')+'</small>':'')+'</div>'
 return '<div class="previewSA"><b>'+(active.length?'Granted by this assignment':'No applicable permissions')+'</b>'+active.map(o=>line(o,true)).join('')+(other.length?'<small>Excluded at this scope</small>'+other.map(o=>line(o,false)).join(''):'')+'</div>'
}
const input=(s,key,placeholder,max)=>'<label>'+s+'<input maxlength="'+max+'" '+(key==='name'?'required':'')+' value="'+esc(draft[key])+'" placeholder="'+placeholder+'" oninput="serviceAccounts.field(\''+key+'\',this.value)"></label>'
function editor(){
 const d=$('#modalP'),creating=!draft.add,steps=creating&&false&&admin
 const account=input('Name','name','support-worker',128)+input('Description (optional)','desc','What uses this account?',256)+(admin?'<div class="familySA">'+input('Runtime family (optional)','family','Service Card name',128)+'<p>Restricts the runtime to this Service across every release. It grants no permissions.</p></div>':'<p>Only a tenant admin can restrict the runtime or assign roles. This account will start without roles.</p>')
 const grant=(creating?'<label class="checkSA"><input type="checkbox" '+(draft.enabled?'checked':'')+' onchange="serviceAccounts.set(\'enabled\',this.checked)">Assign an initial role</label>':'')+(draft.enabled?'<label>Role<select onchange="serviceAccounts.set(\'role\',this.value)">'+Object.keys(operations).map(s=>'<option '+(draft.role===s?'selected':'')+'>'+s+'</option>').join('')+'</select></label><label>Applies to<select onchange="serviceAccounts.set(\'scope\',this.selectedIndex)">'+scopes.map(([s],i)=>'<option '+(draft.scope===i?'selected':'')+'>'+s+'</option>').join('')+'</select></label>'+preview():'<p>This account will have no roles. You can grant access later.</p>')
 const showIdentity=creating&&(!steps||!draft.step),showGrant=admin&&(!steps||draft.step)
 const blocked=showGrant&&draft.enabled&&preview().includes('No applicable')
 d.className='editorSA '+(showIdentity&&showGrant?'wideSA':'')
 d.innerHTML='<form onsubmit="event.preventDefault();serviceAccounts.submit()"><div class="titleSA"><h2>'+(creating?'New service account':'Add role to '+esc(accounts[selected].name))+'</h2>'+space+(steps?'<small>Step '+(draft.step+1)+' of 2</small>':'')+'</div>'+
 (steps&&draft.step?'<p>'+esc(draft.name)+' · '+(draft.family?'Service / '+esc(draft.family):'Unrestricted runtime')+'</p>':'')+
 '<div class="bodySA">'+(showIdentity?'<div class="fieldsSA">'+account+'</div>':'')+(showGrant?'<div class="fieldsSA">'+grant+'</div>':'')+'</div><p id="errorSA"></p>'+
 (creating?'<p class="noticeSA">'+icon('key-round',15)+'The first API key is shown once after creation.</p>':'')+'<div class="endP">'+(steps&&draft.step?btn('Back',"set('step',0)"):'')+space+btn('Cancel','close()')+'<button class="btn primary" '+(blocked?'disabled':'')+'>'+(steps&&!draft.step?'Continue':creating?'Create account':'Add role')+'</button></div></form>'
 if(!d.open)d.showModal()
}
function start(filled){
 draft={name:filled?'support-worker':'',desc:filled?'Routes support requests through the Gateway':'',family:filled&&admin?'support-api':'',role:'gateway_consumer',scope:0,enabled:admin&&filled,step:0}
 if(q.has('conflict')&&filled)draft.family='review-worker'
 editor()
}
function add(){draft={add:true,enabled:true,role:'verification_engineer',scope:1};editor()}
function submit(){
 if(!draft.add&&false&&admin&&!draft.step){draft.step=1;editor();return}
 const grant=[draft.role,scopes[draft.scope][0]]
 if(draft.add){accounts[selected].grants.push(grant);refresh();return}
 if(!draft.name.trim()||accounts.some(a=>a.name===draft.name)){$('#errorSA').textContent='Enter a unique account name.';return}
 if(draft.family&&accounts.some(a=>!a.suspended&&a.family===draft.family)){$('#errorSA').textContent='Another active account already uses this Service family. Nothing was created.';return}
 accounts.unshift({name:draft.name,family:draft.family,grants:draft.enabled?[grant]:[],keys:[['72ab','Today','Never used']]})
 selected=0;refresh();reveal(true)
}
function reveal(created){
 const d=$('#modalP')
 d.innerHTML='<form><h2>'+(created?'Account created':'New API key')+'</h2><p>'+esc(accounts[selected].name)+' · This key is shown once. Save it in your secret manager.</p><code class="sampleSA">EXAMPLE ONLY · No credential generated</code>'+(created?'':'<p>Existing keys remain valid. Update the workload and verify the new key before revoking the old one.</p>')+'<div class="endP">'+space+btn('Done','close()','btn primary')+'</div></form>'
 d.showModal()
}
let op,index
function confirm(k,i){
 op=k;index=i
 const a=accounts[selected],d=$('#modalP')
 const text={issue:['Issue another key?','Existing keys stay active. The new key will appear only once.','Issue key'],revoke:['Revoke '+a.keys[i]?.[0]+'…?','Any workload still using this key will lose access.','Revoke key'],remove:['Remove '+a.grants[i]?.[0]+'?','Only this direct assignment will be removed.','Remove role'],suspend:['Suspend '+esc(a.name)+'?','This ends sessions, disables key access and cancels unfinished Verifier executions. Roles are kept. You cannot resume this account here.','Suspend']}[k]
 d.innerHTML='<form onsubmit="event.preventDefault();serviceAccounts.apply()"><h2>'+text[0]+'</h2><p>'+text[1]+'</p>'+(k==='suspend'?'<label>Reason<textarea required maxlength="1024" rows="3"></textarea></label>':'')+'<div class="endP">'+space+btn('Cancel','close()')+'<button class="btn '+(k==='issue'?'primary':'dangerP')+'">'+text[2]+'</button></div></form>'
 d.className='';d.showModal()
}
function apply(){
 const a=accounts[selected]
 if(op==='remove')a.grants.splice(index,1)
 if(op==='revoke')a.keys[index][3]=true
 if(op==='suspend')a.suspended=true
 if(op==='issue')a.keys.unshift(['demo','Today','Never used'])
 refresh();if(op==='issue')reveal(false)
}
return {toolbar,content,select:i=>{selected=i===selected?-1:i;tab=0;refresh()},tab:i=>{tab=i;refresh()},limited:()=>{admin=!admin;refresh()},start,add,field:(k,v)=>draft[k]=v,set:(k,v)=>{draft[k]=v;editor()},submit,confirm,apply,close:()=>$('#modalP').close()}
})()
window.addEventListener('load',()=>{
 if(q.has('create')||q.has('conflict'))serviceAccounts.start(true)
 if(q.has('step'))serviceAccounts.set('step',1)
 if(q.has('conflict')||q.has('issued')){if(q.has('issued'))serviceAccounts.start(true);serviceAccounts.submit()}
 if(q.has('grant'))serviceAccounts.add()
 if(q.has('rotate')){serviceAccounts.confirm('issue');serviceAccounts.apply()}
})
