// Offline policy examples. No platform calls.
const action=btn,icon=ic,space='<i style="flex:1"></i>'
const directoryVisit=visit
visit=i=>{if(!i)location.href='../platform-overview/index.html'+(dark?'?dark':'');else directoryVisit(i)}
page='execution';variant='c'
const quota=(()=>{
const states={full:'At limit',blocked:'Workspace limit',oss:'Self-hosted',stale:'Stale reading',conflict:'Revision conflict',saved:'Saved',remove:'Remove override'}
const titles=['Monthly ingress','Standalone storage'],base=[5,1],used=[5,.75]
let saved=false,layout='c',s=q.get('state')||'full',i=Number(q.has('storage')),draft,limits,edit=true,remove=false
const btn=(label,fn,c='btn')=>action(label,'quota.'+fn,c)
const fmt=x=>x+' GiB'
const current=j=>limits[j]??base[j]
const tighter=j=>s==='blocked'&&!j
const source=j=>tighter(j)?'Workspace budget':limits[j]!=null?'Platform override':s==='oss'?'Platform rule':'Free plan'
const effective=(j,n)=>tighter(j)?Math.min(n,5):n
function init(){
 saved=s==='saved'
 limits=[['saved','remove'].includes(s)?8:null,null];edit=s!=='saved';remove=s==='remove';draft=i?2:8
}
init()
function toolbar(){
 $('#study').innerHTML='<b>Quota overrides</b>'+space+'<select aria-label="Scenario" onchange="quota.state(this.value)">'+Object.entries(states).map(([k,x])=>'<option value="'+k+'" '+(s===k?'selected':'')+'>'+x+'</option>').join('')+'</select>'+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
}
function resource(j){
 const cap=effective(j,current(j)),unknown=s==='stale'&&!j,hit=used[j]>=cap
 return btn('<div class="lineQ">'+icon(j?'database':'activity',17)+'<b>'+titles[j]+'</b>'+space+'<span class="'+(hit?'warnQ':'goodQ')+'">'+(unknown?'Unknown':hit?'At limit':'Within limit')+'</span></div><div class="meterQ"><i style="width:'+(unknown?0:Math.min(100,used[j]/cap*100))+'%"></i></div><div class="lineQ"><span>'+(unknown?'Usage unavailable':fmt(used[j])+' of '+fmt(cap))+'</span>'+space+'<small>'+(unknown?'Last sync 13:43':'Measured 14:02')+' UTC</small></div><div class="lineQ metaQ">'+source(j)+space+(edit&&i===j?'Editing':'Edit limit '+icon('chevron-right',14))+'</div>','pick('+j+')','resourceQ '+(edit&&i===j?'selectedQ':''))
}
function outcome(){
 const n=remove?base[i]:Number(draft),before=effective(i,current(i)),after=effective(i,n)
 const invalid=!remove&&(!Number.isFinite(n)||n<=0||n===current(i)||n<=base[i])
 const stale=s==='stale'&&!i
 const text=invalid?'Enter a higher total than the default and different from the current limit.':stale?'Usage is out of date. Available capacity is unknown.':after<=used[i]?(tighter(i)?'The workspace budget still blocks ingress. A workspace admin can review that budget.':'New writes will be blocked after policy refresh. Existing data stays intact.'):fmt(+(after-used[i]).toFixed(3))+' available after refresh at current usage.'
 return '<div class="previewQ"><div class="lineQ">Effective limit'+space+'<b>'+fmt(before)+'</b>'+icon('arrow-right',16)+'<strong>'+(invalid?'—':fmt(after))+'</strong></div><div class="lineQ '+(invalid||stale||after<=used[i]?'warnQ':'goodQ')+'">'+icon(invalid||stale||after<=used[i]?'circle-alert':'circle-check',16)+text+'</div></div><p>Usage stays unchanged. '+(s==='oss'?'': 'Plan and pricing stay unchanged. ')+(remove?'': 'Applies until removed.')+'</p><div class="lineQ">'+space+btn('Cancel','cancel()')+'<button class="btn primary" '+(invalid?'disabled':'')+' onclick="quota.apply()">'+(remove?'Remove override':'Apply override')+'</button></div>'
}
function editor(){
 const row=(a,b)=>'<div class="lineQ ruleQ">'+a+space+'<b>'+b+'</b></div>'
 return '<div class="editorQ"><div class="lineQ"><h2>'+titles[i]+'</h2>'+space+btn(icon('x',16),'cancel()','sq')+'</div><p>Northstar · '+(i?'Current retained objects':'December 2026 · UTC')+'</p>'+
 row(s==='oss'?'Platform default':'Free plan allowance',fmt(base[i]))+row('Platform override',limits[i]==null?'None':fmt(limits[i]))+row('Workspace budget',tighter(i)?'5 GiB · Reject':'None')+
 (s==='conflict'?'<div class="previewQ warnQ"><b>Policy changed · Nothing saved</b><p>Reload the latest limits and review your change again.</p>'+btn('Reload policy','reload()')+'</div>':
 '<div class="lineQ fieldQ"><b>'+(remove?'Restore default':'New platform limit')+'</b>'+space+(limits[i]!=null?btn(remove?'Edit instead':'Remove override','toggle()','linkQ'):'')+'</div>'+
 (remove?'':'<label class="lineQ inputQ"><input aria-label="New platform limit in GiB" type="number" step="any" min="0" value="'+draft+'" oninput="quota.update(this.value)">GiB</label><small>Enter the total limit, including the existing allowance.</small>')+'<div id="outQ">'+outcome()+'</div>')+'</div>'
}
function render(){
 toolbar()
 $('#study').hidden=q.has('clean')
 document.body.className='c'+(dark?' dark':'')+(collapsed?' collapsed':'')
 $('#root').innerHTML=navigation(1)+'<main><header>'+action(icon('panel-left',17),'collapsed=!collapsed;draw()','icon','Toggle navigation')+'Platform admin　 /　 Workspaces　 /　 Northstar　 /　 <b>Resources</b></header><article></article><footer></footer></main>'
 const resources=resource(0)+resource(1)
 $('article').innerHTML='<div class="scrollS"><div class="quotaQ '+layout+'Q"><div class="lineQ"><h1>Northstar</h1><em>'+(s==='oss'?'Self-hosted':'Free')+'</em>'+space+'<small>Platform administrator</small></div><p>Workspace resources　·　Dec 18, 2026 at 14:03 UTC</p>'+
 (saved?'<div class="savedQ">'+icon('circle-check',16)+' Policy saved. Enforcement updates as replicas refresh.</div>':'')+
 '<div class="gridQ"><div class="resourcesQ"><h2>Effective limits</h2>'+resources+'<p>Monthly ingress resets Jan 1 at 00:00 UTC. Storage reflects the latest measurement.</p></div>'+
 (edit?((editor())):'')+'</div></div></div>'
 if($('#modalP')){$('#modalP').showModal();$('#modalP').oncancel=()=>quota.cancel()}
 $('footer').innerHTML='Platform administration'+space+'Sample workspace · Simulated policy'
}
return {render,state:v=>{s=v;i=0;init();render()},pick:j=>{i=j;edit=true;remove=false;draft=current(j)+(j?1:3);render()},update:v=>{draft=v;$('#outQ').innerHTML=outcome()},cancel:()=>{edit=false;render()},toggle:()=>{remove=!remove;render()},reload:()=>{s='full';limits[0]=6;draft=8;render()},apply:()=>{limits[i]=remove?null:Number(draft);edit=false;saved=true;render()}}
})()
draw=quota.render;draw()
