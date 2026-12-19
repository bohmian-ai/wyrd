// Offline design fixture. No requests, credentials or provider calls.
window.notificationStudy=(()=>{
const examples={test:'Test PagerDuty',sent:'Slack test delivered',failed:'Test failed',setup:'Destinations',history:'Delivery history',edit:'Edit Slack',create:'New destination',override:'Slack override',accepted:'PagerDuty accepted',blocked:'Connection disabled'}
const targets=[
 ['payments-on-call','PagerDuty','payments-global','payments-primary','refund-window'],
 ['#returns-alerts','Slack','ops-slack','C0123456789','refund-window'],
 ['#model-quality','Slack','ops-slack','C0246800123','feature-drift'],
 ['platform-on-call','PagerDuty','payments-global','platform-primary','service-health'],
 ['#checkout','Slack','ops-slack','C0397208571','order-ownership'],
 ['#agent-evals','Slack','ops-slack','C0478239012','policy-citation']]
const rows=[
 [0,'Retry scheduled','14:32:10','a714e8','11df27'],
 [1,'Delivered','14:32:09','a714e8','6ae245'],
 [2,'Delivered','14:18:43','b52da7','fd0862'],
 [3,'Failed','14:06:27','820adc','fa8917'],
 [4,'Delivered','13:58:14','21c852','e11c23'],
 [0,'Accepted','13:32:08','33f1de','4f92a1'],
 [1,'Delivered','13:32:07','33f1de','88f21c'],
 [5,'Delivered','13:04:24','79ffea','4e5127']]
let mode='c',state,history,id,filter,outcome,kind
const btn=(s,f,c='btn')=>action(s,'notificationStudy.'+f,c)
const fresh=()=>settingsStudy.go(7)
function init(s){
 state=s;history=['history','accepted','override','blocked'].includes(s)
 id=({accepted:5,override:1,blocked:3,edit:1})[s]??((0))
 if(['create','sent','failed'].includes(s))id=1
 filter=outcome='';kind=targets[Math.max(id,0)][1]
}
init(q.get('state')||'setup')
function toolbar(){
 $('#study').innerHTML='<b>Notifications</b>'+space+'<select aria-label="Example" onchange="notificationStudy.state(this.value)">'+Object.entries(examples).map(([k,v])=>'<option value="'+k+'" '+(state===k?'selected':'')+'>'+v+'</option>').join('')+'</select>'+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
}
const status=s=>'<span class="out N'+s[0]+'">'+icon(({'Retry scheduled':'clock',Failed:'circle-x',Accepted:'circle-check',Delivered:'circle-check'})[s],15)+s+'</span>'
const logo=t=>'<span class="logoN '+t+'">'+icon(t==='Slack'?'hash':'bell',17)+'</span>'
const pair=(k,v)=>'<div class="lineV propN"><small>'+k+'</small>'+space+v+'</div>'
const template=(over=false)=>over?'Check the refund window for {{subject_ref}}. {{summary}}':'{{verifier_ref}} failed on {{subject_ref}}.'
const message=over=>'<div class="msgN">'+template(over).replace(/{{[^}]+}}/g,'<code>$&</code>')+'</div>'
const title=(t,end)=>'<div class="lineV">'+logo(t[1])+'<div><h2>'+t[0]+'</h2><small>'+t[1]+'</small></div>'+space+end+'</div>'
const options=(values,key,first)=>'<select aria-label="'+first+'" onchange="notificationStudy.select(\''+key+'\',this.value)"><option value="">'+first+'</option>'+values.map(x=>'<option '+((key==='target'?filter:outcome)===x?'selected':'')+'>'+x+'</option>').join('')+'</select>'
function testButton(){
 return btn(icon('play',14)+' Test','test()')+'<dialog id="testN"></dialog>'
}
function test(result){
 const box=$('#testN'),form=$('.detailN input'),pd=kind==='PagerDuty'
 const value=form?document.querySelectorAll('.detailN input')[1].value.trim():targets[id][3]
 box.innerHTML='<h2>Test '+kind+' delivery</h2><p id="targetN"></p>'+
 (!value?'<p>Enter a target first.</p>':result==='failed'?'<p class="NF">Delivery failed. Check the connection and channel access before testing again.</p>':result==='sent'?'<p class="ND">'+(pd?'PagerDuty accepted the test event. Paging is managed in PagerDuty.':'Slack confirmed that the test message was posted.')+'</p>':'<p>'+(pd?'This sends a real test event. PagerDuty may create an incident and page the on-call team.':'This posts a real message marked [Wyrd test] to the selected Slack channel.')+'</p><p>No verification runs or settings changes.</p>')+
 '<div class="lineV">'+btn(result||!value?'Close':'Cancel','closeTest()')+space+(result||!value?'':btn('Send test notification',"test('sent')",'btn primary'))+'</div>'
 $('#targetN').textContent=(pd?'Route · ':'Channel ID · ')+value+' · '+(pd?'payments-global':'ops-slack')
 if(!box.open)box.showModal()
}
function form(){
 const add=state==='create',slack=kind==='Slack',t=targets[id]
 const field=(k,v)=>'<label>'+k+v+'</label>'
 return '<h2>'+(add?'New destination':'Edit destination')+'</h2><p>Use an existing workspace connection.</p>'+
 field('Provider',add?'<select onchange="notificationStudy.provider(this.value)"><option>Slack</option><option '+(!slack?'selected':'')+'>PagerDuty</option></select>':'<span>'+kind+'</span>')+
 field('Name','<input value="'+(add?'':t[0])+'" placeholder="'+(slack?'#release-alerts':'release-on-call')+'">')+
 field('Connection','<select><option>'+(slack?'ops-slack':'payments-global')+'</option></select>')+
 field(slack?'Channel ID':'Route','<input value="'+(add?'':t[3])+'" placeholder="'+(slack?'C0123456789':'service-route')+'">')+
 (slack?'':field('Severity','<select><option>Error</option><option>Critical</option><option>Warning</option><option>Info</option></select>')+field('Deduplication key','<input placeholder="Dispatch ID by default">'))+
 field(slack?'Default message':'Default summary','<textarea rows="2">'+template()+'</textarea>')+
 '<p>Bindings can override this text. Changes apply to new dispatches. Pending retries keep their original target and message.</p><div class="lineV">'+testButton()+btn('Cancel','state(\'setup\')')+space+btn('Preview changes','preview()','btn primary')+'</div><small id="previewN"></small>'
}
function inspect(){
 if(['edit','create'].includes(state))return form()
 if(id<0)return ''
 const r=history?rows[id]:null,i=history?r[0]:id,t=targets[i],pd=t[1]==='PagerDuty'
 const route=pd?'Route':'Channel ID'
 const source='<a href="../binding-detail/index.html?layout=c">refund-window · v2.1.0 '+icon('arrow-up-right',14)+'</a>'
 if(!history)return title(t,testButton()+btn('Edit','edit()'))+
 '<h3>Delivery settings</h3>'+pair('Connection',t[2])+pair(route,'<code>'+t[3]+'</code>')+(pd?pair('Severity','Error')+pair('Deduplication key','Dispatch ID'):'')+
 '<h3>Default '+(pd?'summary':'message')+'</h3>'+message(false)+
 '<h3>Used by</h3>'+ (i<2?source:t[4])+'<p>On failure · '+(i===1?'Message override':'Uses default')+'</p>'+
 '<div class="lineV bottomN">'+btn(icon('history',15)+' Delivery history','scope('+i+')')+space+btn('Delete','remove()','blockedN')+'</div><small id="reasonN">Remove the binding reference before deleting.</small>'
 return title(t,status(r[1]))+'<p class="callN">'+(id===0?'The provider timed out. Wyrd will retry PagerDuty automatically. Slack already succeeded.':id===3?'The connection was disabled. Delivery stopped without redirecting the event.':pd?'PagerDuty accepted the event. Incident creation and paging are managed in PagerDuty.':'Slack confirmed the message was posted.')+'</p>'+
 '<h3>Verification</h3>'+(i<2?source:t[4])+pair('Execution','<code>'+r[3]+'</code>')+pair('Dispatch','<code>'+r[4]+'</code>')+
 '<h3>At dispatch</h3>'+pair(route,'<code>'+(id===0?'payments-east':t[3])+'</code>')+(id===0?pair('Current route','<code>payments-primary</code>')+'<p>This retry keeps the original route and summary.</p>':'')+
 '<h3>'+(i===1?'Binding override':'Destination default')+'</h3>'+message(i===1)+
 (i<2?'<h3>Same execution</h3>'+btn((pd?'Slack':'PagerDuty')+space+status(rows[id^1][1])+icon('chevron-right',14),'related('+(id^1)+')','otherN'):'')
}
const matches=r=>(!filter||targets[r[0]][0]===filter)&&(!outcome||r[1]===outcome)
function content(){
 if(['test','sent','failed'].includes(state))queueMicrotask(()=>test(state==='test'?null:state))
 const editing=['edit','create'].includes(state)
 const list=history?rows:targets
 const body=list.map((r,j)=>{
 if(history&&!matches(r))return ''
 const t=history?targets[r[0]]:r,latest=history?r:rows.find(x=>x[0]===j)
 return btn(logo(t[1])+'<span><b>'+t[0]+'</b><small>'+(history?t[4]:t[1])+'</small></span><span class="extraN">'+(history?r[3]:t[2])+'</span>'+status(latest[1])+'<code>'+latest[2]+'</code>'+icon(false&&id===j?'chevron-up':'chevron-right',14),'open('+j+')','rowN '+(id===j&&state!=='create'?'selN':''))+(false&&id===j&&!editing?'<section class="detailN">'+inspect()+'</section>':'')
 }).join('')
 return '<div class="subV notifyN '+mode+'N"><div class="lineV"><a href="../integrations/index.html?layout=c">'+icon('arrow-left',14)+' Integrations</a><h1>Notifications</h1>'+space+(history?'':btn(icon('plus',15)+' New destination','state(\'create\')','btn primary'))+'</div>'+
 '<div class="tabsN">'+btn('Destinations','state(\'setup\')',history?'':'hereN')+btn('Delivery history','state(\'history\')',history?'hereN':'')+space+'<small>Dec 18, 2026 · UTC</small></div>'+
 (history?'<div class="lineV filtersN">'+options(targets.map(t=>t[0]),'target','All destinations')+options([...new Set(rows.map(r=>r[1]))],'status','All outcomes')+'</div>':'<p>Bindings send notifications to these workspace destinations. Select a destination to review its settings.</p>')+
 '<div class="gridN '+(editing?'editingN':'')+'"><div class="listN"><div class="rowN headN"><span>Destination'+(history?' / Verifier':'')+'</span><span class="extraN">'+(history?'Execution':'Connection')+'</span><span>'+(history?'Outcome':'Last outcome')+'</span><span>Time ↓</span></div>'+(body||'<p>No deliveries match these filters.</p>')+'</div>'+
 (false&&!editing||id<0?'':'<section class="detailN">'+inspect()+'</section>')+'</div></div>'
}
return {toolbar,content,test,closeTest(){$('#testN').close();state='setup'}, state(s){init(s);fresh()},open(j){id=false&&id===j&&!['edit','create'].includes(state)?-1:j;state=history?'history':'setup';fresh()},scope(i){init('history');filter=targets[i][0];id=rows.findIndex(matches);fresh()},related(j){filter=outcome='';id=j;fresh()},select(k,v){if(k==='target')filter=v;else outcome=v;id=rows.findIndex(matches);fresh()},edit(){kind=targets[id][1];state='edit';fresh()},provider(k){kind=k;fresh()},remove(){$('#reasonN').textContent='Deletion blocked. This destination is still in use.'},preview(){const [name,target]=$('.detailN').querySelectorAll('input');$('#previewN').textContent=name.value&&target.value?name.value+' · '+kind+' → '+target.value+' · '+$('.detailN textarea').value+' (Preview only)':'Enter a name and target to preview.'}}
})()
