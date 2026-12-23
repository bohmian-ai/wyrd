// Offline review. Reuses the grouped Settings overview. No credentials or requests.
window.overviewStudy=(()=>{
const grouped=window.overviewStudy
const examples={entry:'Overview',auth:'Verify identity',confirm:'Review deletion',typed:'Name confirmed',scheduled:'Northstar deletion scheduled',pending:'Recovery window',restore:'Restore confirmation',restored:'Restored',expired:'Recovery ended',erasing:'Removing Northstar',blocked:'Access changed'}
let mode=window.deletionLayout,state=q.get('state')||'confirm',hosted=!q.has('oss')

const btn=(s,f,c='btn')=>action(s,'overviewStudy.'+f,c)
const jump=(s,k,c='btn')=>btn(s,"go('"+k+"')",c)
const row=(ic,title,body)=>'<div class="pointD">'+icon(ic,17)+'<div><b>'+title+'</b><p>'+body+'</p></div></div>'
const link=(area,title)=>'<a href="../'+area+'/index.html?layout=c'+(dark?'&dark':'')+'" target="_blank" rel="noopener">'+title+icon('arrow-up-right',13)+'</a>'
const home=()=>jump(icon('arrow-left',14)+' Overview','entry','backD')
function toolbar(){
 $('#study').innerHTML='<b>Workspace deletion</b>'+space+'<select aria-label="Review step" onchange="overviewStudy.go(this.value)">'+Object.entries(examples).map(([k,x])=>'<option value="'+k+'" '+(k===state?'selected':'')+'>'+x+'</option>').join('')+'</select>'+btn(hosted?'Hosted':'Self-hosted','toggle()','choice')+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
}
function overview(data){
 const html=grouped.content(data)
 const entry='<div class="entryD"><div><b>Delete workspace</b><p>Review the impact on Northstar and the 30-day recovery window.</p></div>'+space+jump('Review deletion '+icon('arrow-right',14),'auth','btn warnD')+'</div>'
 return html+entry
}
function impact(){
 return '<section class="impactD"><h2>What happens next</h2>'+
 row('lock','Immediately · Access stops','Members lose access. API calls, ingestion and executions stop. We’ll notify all workspace admins.')+
 (hosted?row('wallet','Team renewals stop','Charges already incurred remain due. Restoring Northstar won’t restart paid billing.'):'')+
 row('clock','For 30 days · Admins can restore','Only workspace admins can recover Northstar. Normal data expiration continues, so older records may be lost during recovery.')+
 row('database','After Jan 17, 2027 · 14:00 UTC','Recovery ends. Eligible data enters permanent removal after final checks. Protected records and backups follow their own retention schedules.')+'</section>'+
 '<section class="exportD"><h2>'+icon('download',16)+'Save what you need first</h2><p>Download individual files or export usage before access stops.</p><div class="linksD">'+link('artifacts','Artifact files')+link('usage','Usage CSV')+'</div></section>'
}
function form(){
 const ready=state==='typed'
 return '<section class="confirmD"><h2>Confirm deletion</h2><div class="targetD"><div class="avatarD">N</div><div><b>Northstar</b><p>northstar'+(hosted?' · Team':' · Self-hosted')+'</p></div></div>'+
 '<div class="deadlineD"><small>Restore before</small><b>Jan 17, 2027 · 14:00 UTC</b></div>'+
 '<label for="typedD">Type <b>Northstar</b> to confirm</label><input id="typedD" autocomplete="off" spellcheck="false" value="'+(ready?'Northstar':'')+'" oninput="overviewStudy.check(this.value)">'+
 '<div class="verifiedD">'+icon('shield-check',15)+'Identity verified</div><div class="buttonsD">'+jump('Cancel','entry')+'<button id="deleteD" class="btn dangerD" onclick="overviewStudy.request()" '+(ready?'':'disabled')+'>Schedule deletion</button></div></section>'
}
function page(){
 return '<div class="titleD">'+home()+'<h1>Delete workspace</h1>'+space+'<small>Dec 18, 2026 · 14:00 UTC</small></div>'+
 '<div class="alertD">'+icon('triangle-alert',18)+'<div><b>Northstar will stop accepting work immediately.</b><p>'+(hosted?'Only want to stop renewals? '+link('lifecycle','Cancel the subscription').replace('layout=c','layout=c&state=cancel')+' instead.':'To reclaim space without closing Northstar, '+link('storage','manage storage')+'.')+'</p></div></div>'+
 '<div class="gridD"><div>'+impact()+'</div>'+form()+'</div>'
}
function auth(){
 return '<div class="titleD">'+home()+'<h1>Delete workspace</h1></div><section class="authD">'+icon('fingerprint',26)+'<h2>Verify your identity</h2><p>Sign in again to review deletion of <b>Northstar</b>. Only a workspace administrator can continue.</p><div class="buttonsD">'+jump('Cancel','entry')+jump('Continue with company SSO '+icon('arrow-right',14),'confirm','btn primary')+'</div><small>Simulated sign-in · No credentials required</small></section>'
}
function recovery(){
 const ended=state==='expired'||state==='erasing',done=state==='restored'
 const title={scheduled:'Northstar deletion scheduled',pending:'Northstar is scheduled for deletion',restore:'Restore Northstar?',restored:'Northstar was restored',expired:'Recovery window ended for Northstar',erasing:'Removing Northstar',blocked:'Administrator access required'}[state]
 const mark='<div class="wordD"><span>'+brand+'</span> Wyrd</div>'
 const head='<div class="recoverD">'+mark+'<h1>'+title+'</h1>'
 if(state==='blocked')return head+'<p>Your access changed. No deletion was scheduled. Contact a current workspace administrator.</p></div>'
 if(ended)return head+'<p>Self-service recovery ended on January 17, 2027 at 14:00 UTC. '+(state==='expired'?'Final checks are underway.':'Eligible workspace data is being permanently removed. Protected records and backups follow separate retention schedules.')+'</p></div>'
 if(done)return head+'<p>Deletion was canceled. Sign in again to access remaining data. Items that expired during recovery cannot be restored.</p>'+(hosted?row('wallet','Paid billing remains off','Review your plan in Subscription. Restoring the workspace did not issue a new allowance.'):'')+'</div>'
 const restoring=state==='restore',fresh=state==='scheduled'||justScheduled
 return head+'<p>'+(restoring?'Cancel deletion and make the remaining workspace data available again.':'Normal access and workloads are stopped. Workspace admins were notified and can still cancel deletion.')+'</p>'+
 '<section class="windowD"><div><b>'+(fresh?'30':'14')+' days remaining</b>'+space+'<small>As of '+(fresh?'Dec 18, 2026':'Jan 3, 2027')+' · 14:00 UTC</small></div><div class="trackD"><i style="width:'+(fresh?'0':'53.333%')+'"></i></div><div><span>Scheduled Dec 18</span>'+space+'<b>Restore before Jan 17 · 14:00 UTC</b></div></section>'+
 row('database','Normal expiration continues','Records that expire during this window cannot be recovered.')+
 (hosted?row('wallet','Subscription renewals are off','Restoring Northstar won’t restart charges or reset allowances. Previously incurred charges remain due.'):'')+
 '<div class="buttonsD">'+(restoring?jump('Go back',fresh?'scheduled':'pending')+jump('Confirm restore','restored','btn primary'):jump('Restore workspace','restore','btn primary'))+'</div></div>'
}
function content(data){
 const review=['confirm','typed'].includes(state)
 const standalone=!review&&!['entry','auth'].includes(state)
 const html=standalone?recovery():state==='auth'?auth():state==='entry'||false?overview(data):page()
 if(review&&false)queueMicrotask(()=>{const d=$('#dialogD');if(d&&!d.open)d.showModal()})
 return '<div class="deleteStudy '+mode+'D '+(standalone?'soloD':'')+'">'+html+(review&&false?'<dialog id="dialogD" aria-label="Delete workspace" oncancel="overviewStudy.go(\'entry\')"><h1>Delete Northstar?</h1>'+impact()+form()+'</dialog>':'')+'</div>'
}
let justScheduled=state==='scheduled'
function go(k){
 if(k==='scheduled')justScheduled=true
 else if(k!=='restore')justScheduled=false
 state=k;settingsStudy.go(1)
}
return {content,toolbar,go,toggle:()=>{hosted=!hosted;go(state)},check:v=>{$('#deleteD').disabled=v!=='Northstar'},request:()=>{if($('#typedD').value==='Northstar')go('scheduled')}}
})()
