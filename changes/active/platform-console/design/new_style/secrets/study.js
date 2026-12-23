// Offline design fixtures. No secret inputs, network calls or credential changes.
window.secretStudy=(()=>{
const groups=['Gateway provider keys','Notification connections','Company SSO','Trusted issuers']
const data=[
 [0,'agent-key','OpenAI','Dec 12, 2026','Active','API key','agent-prod'],
 [0,'review-key','Anthropic','Dec 15, 2026','Active','API key','code-review'],
 [0,'index-key','OpenAI','—','Active','Environment','embeddings'],
 [0,'eval-key','OpenAI','Nov 02, 2026','Revoked','API key','eval-judge'],
 [0,'training-key','Google Vertex','—','Active','External secret','training-dev'],
 [1,'engineering-alerts','Slack','—','Active','Bot token'],
 [1,'on-call','PagerDuty','—','Active','Integration key'],
 [1,'incident-hook','HTTP','—','Disabled','Password'],
 [2,'login.northstar.example','Sign-in','—','Active','Client secret'],
 [3,'workload.example','Workload sign-in','—','Active','Client secret']
].map(([group,name,kind,date,state,field,use],id)=>({group,name,kind,date,state,field,use,id,external:['Environment','External secret'].includes(field)}))
let mode='c',selected=Number(q.get('row')??1),tab=0,partial=q.has('partial')
const btn=(s,f,c='btn')=>action(s,'secretStudy.'+f,c)
const refresh=()=>settingsStudy.go(6)
function toolbar(){
 $('#study').innerHTML='<b>Secrets</b>'+space+btn(partial?'Restore reads':'Partial access','partial()','choice')+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
}
const status=a=>'<span class="stateP '+(a.state==='Active'?'':'offP')+'">'+icon(a.state==='Active'?'circle-check':'circle-x',14)+a.state+'</span>'
const detail=(n,v)=>'<div class="grantP"><small>'+n+'</small>'+space+'<b>'+v+'</b></div>'
function controls(a,full){
 if(a.state==='Revoked')return full?'<p>This key cannot be restored or replaced.</p>':''
 const op=(label,verb,note,danger=false)=>'<div class="opK">'+btn(label,'open('+a.id+',\''+verb+'\')','btn '+(danger?'riskP':''))+(full?'<small>'+note+'</small>':'')+'</div>'
 return '<div class="opsK">'+(a.external?(full?'<p>Update the value at its source. Wyrd holds a reference.</p>':''):a.group===2?'<a class="btn" href="../sign-in/index.html?step=2">Replace in Sign-in '+icon('arrow-up-right',14)+'</a>':op('Replace','replace','Use a new '+(a.field==='API key'?a.field:a.field.toLowerCase())+' immediately.'))+(!a.external?op('Renew encryption','renew','Change the encryption key. Keep the same value.'):'')+(a.group===0?op('Revoke','revoke','Permanently stop new calls through this key.',true):'')+'</div>'
}
function inspector(a){
 const use=a.use?'<div class="secP"><b>Gateway deployments</b></div><div class="grantP">'+icon('server',15)+'<a class="plainP" href="../gateway-deployments/index.html">'+a.use+' '+icon('arrow-up-right',13)+'</a></div>':''
 return '<div class="paneP"><div class="personP">'+icon('key-round',16)+'<h2>'+a.name+'</h2>'+space+btn(icon('x',15),'select(-1)','sq')+'</div><div class="metaP">'+groups[a.group]+space+status(a)+'</div>'+detail(a.group===0?'Provider':'Used by',a.kind)+detail('Source',a.external?a.field:'Managed by Wyrd')+(a.group===0&&!a.external?detail('Last rotated',a.date):'')+(a.group===3?detail('Client ID','ci-runner'):'')+use+'<div class="secP"><b>Credential actions</b></div>'+controls(a,true)+'</div>'
}
function line(a){
 const name='<span class="nameK">'+icon('key-round',15)+'<b>'+a.name+'</b></span>'
 const body=name+'<span>'+a.kind+'</span><span>'+a.date+'</span>'+status(a)
 return (btn(body,'select('+a.id+')','rowP '+(selected===a.id?'onP':'')))
}
const unavailable='<div class="errK">'+icon('circle-alert',15)+'Notification connections unavailable. You don’t have permission to list them.</div>'
function content(){
 const a=data[selected],tabs=('')
 const head='<div class="rowP labelP"><span>Name</span><span>Provider or use</span><span>Last rotated</span><span>Status</span>'+((''))+'</div>'
 const list=groups.map((s,i)=>false&&tab!==i?'':(('<div class="groupK">'+s+'</div>'))+(partial&&i===1?unavailable:data.filter(a=>a.group===i).map(line).join(''))).join('')
 return '<div class="peopleP keysK '+mode+'"><div class="topP"><h2>Secrets</h2><small>Stored values are never shown.</small>'+space+btn(icon('plus',14)+'Add provider key','open(0,\'add\')','btn primary')+'</div>'+tabs+'<div class="deskP"><div class="listP">'+head+list+'</div>'+(a?inspector(a):'')+'</div><dialog id="modalP"></dialog></div>'
}
function open(i,op){
 const a=data[i],d=$('#modalP'),add=op==='add',rev=op==='revoke',renew=op==='renew'
 const title=add?'Add provider key':rev?'Revoke '+a.name+'?':renew?'Renew encryption?':'Replace '+a.name
 const field=(n,v)=>'<label>'+n+'<span class="mockK">'+v+'</span></label>'
 const dep=!add&&a.use&&!renew?'<div class="impactK">'+icon('server',16)+'<div><b>'+a.use+'</b><small>'+(rev?'This deployment will stop accepting new calls.':'This deployment will use the replacement key.')+'</small></div></div>':''
 const form=rev?'<p>Revocation is permanent. You cannot restore or replace this key.</p>':renew?'<p>Wyrd will encrypt <b>'+a.name+'</b> with a new data key. The stored value stays the same.</p>':(add?field('Name','support-key')+'<label>Provider<select><option>OpenAI</option><option>Anthropic</option><option>Google Gemini</option><option>Google Vertex</option></select></label>':'')+(a.field==='Password'?field('Username','example-user'):'')+field(add?'API key':'New '+a.field,'••••••••••••')+'<p>Wyrd encrypts the value and never shows it again.</p>'
 d.innerHTML='<div class="formK"><h2>'+title+'</h2>'+dep+form+'<div class="endP"><small>Preview only</small>'+space+btn('Cancel','close()')+btn(add?'Save key':rev?'Revoke key':renew?'Renew encryption':'Replace','close()','btn '+(rev?'dangerP':'primary'))+'</div></div>';d.showModal()
}
return {content,toolbar,open,close:()=>$('#modalP').close(),partial:()=>{partial=!partial;if(partial&&data[selected]?.group===1)selected=-1;refresh()},tab:i=>{tab=i;selected=partial&&i===1?-1:data.find(a=>a.group===i).id;refresh()},select:i=>{selected=selected===i?-1:i;refresh()}}
})()
window.addEventListener('load',()=>{if(q.has('op'))secretStudy.open(Number(q.get('row')??1),q.get('op'))})
