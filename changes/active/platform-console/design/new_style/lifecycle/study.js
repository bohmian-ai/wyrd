// Standalone review stories. All dates, quotes and provider events are synthetic.
window.subscriptionStudy=(()=>{
const plans=[
 ['Free',0,5,1,7,'1','Blocked'],
 ['Individual',15,25,10,30,'1','$1'],
 ['Team',49,100,50,30,'No plan limit','$1'],
 ['Growth',249,500,250,90,'No plan limit','$0.75']
]
const states={free:'01 · First purchase',started:'02 · Paid activation',active:'03 · Current plan',upgrade:'04 · Mid-cycle upgrade',pending:'05 · Waiting for confirmation',declined:'06 · Payment declined',confirmed:'07 · Upgraded',second:'08 · Second upgrade',growth:'09 · Growth active',renewed:'10 · Renewal',down:'11 · Downgrade',scheduled:'12 · Downgrade scheduled',limited:'13 · Over limits',cancel:'14 · Cancel plan',ending:'15 · Cancellation scheduled',kept:'16 · Cancellation reversed',expired:'17 · Returned to Free',rejoin:'18 · Resubscribed',credit:'19 · Invoice correction',due:'20 · Renewal failed',restricted:'21 · Restricted',recovered:'22 · Payment recovered',closed:'23 · Subscription closed',review:'24 · Operator review'}
const name=j=>plans[j][0],money=n=>'$'+n.toFixed(2),g=n=>n+' GiB'
let mode='c',state=q.get('state')||'upgrade',p,t,stage,used,stored,members,allowance,when,renew,share,accrued
const btn=(x,f,c='btn')=>action(x,'subscriptionStudy.'+f,c)
const jump=(x,k,c='btn')=>btn(x,"go('"+k+"')",c)
const line=(a,b)=>'<div class="lineV">'+a+space+'<b>'+b+'</b></div>'
const step=(a,b)=>'<div class="stepV"><b>'+a+'</b><p>'+b+'</p></div>'
const link=(text,key)=>'<a class="btn" href="../billing/index.html?layout=c&state='+key+(dark?'&dark':'')+'">'+text+icon('arrow-right',14)+'</a>'
function setup(k){
 state=k;stage='quote';p=1;t=2;used=30;stored=8;members=1;accrued=5;share=.5;when='Nov 16, 2026';renew='Dec 1'
 if(['free','started','expired','rejoin'].includes(k)){
  p=k==='started'||k==='rejoin'?1:0;t=1;used=p?0:5;stored=.8;accrued=0;share=1
  if(k==='expired'||k==='rejoin'){when='Dec 6, 2026';renew=p?'Jan 6':'Jan 1'}else {when='Nov 1, 2026';renew='Dec 1'}
 }
 if(['confirmed','second','growth','renewed'].includes(k)){
  p=['growth','renewed'].includes(k)?3:2;t=3
  if(k!=='confirmed'){when='Nov 23, 12:00 UTC';share=.25}
  if(k==='renewed'){when='Dec 1, 2026';renew='Jan 1';used=0;accrued=0}
 }
 if(['down','scheduled','limited'].includes(k)){p=k==='limited'?1:2;t=1;stored=35;members=8;used=80;accrued=0;if(k==='limited'){when='Dec 1, 2026';renew='Jan 1';used=0}}
 if(['cancel','ending','kept'].includes(k)){t=0;stored=.8;used=12;accrued=0}
 if(['credit','due','restricted','recovered','closed','review'].includes(k)){
  p=2;t=2;used=18.4;stored=32.8;members=8;accrued=0;renew='Jan 15'
  when=({restricted:'Dec 31, 2026',closed:'Jan 15, 2027',review:'Mar 16, 2027'})[k]||'Dec 18, 2026'
 }
 allowance=plans[p][2]
 if(k==='expired')used=0
 if(['confirmed','second'].includes(k))allowance=62.5
 if(k==='growth')allowance=162.5
 if(!['free','expired','upgrade','second','down','cancel','declined'].includes(k))stage='status'
}
setup(state)
const delta=()=>p?(plans[t][2]-plans[p][2])*share:plans[t][2]
function toolbar(){
 $('#study').innerHTML='<b>Subscription lifecycle</b>'+space+'<select aria-label="Lifecycle example" onchange="subscriptionStudy.go(this.value)">'+Object.entries(states).map(([k,v])=>'<option value="'+k+'" '+(state===k?'selected':'')+'>'+v+'</option>').join('')+'</select>'+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
}
function summary(){
 const meter=(title,n,max,caption)=>'<div><small>'+title+'</small><strong>'+g(n)+' <span>· '+max+(title==='Storage'?' limit':title==='Ingress'?' included':' granted')+'</span></strong><div class="meterV '+(n>max?'overV':'')+'"><i style="width:'+(n>max?max/n*100:n/max*100)+'%"></i></div><small>'+caption+'</small></div>'
 const free=p===0,added=['confirmed','second','growth'].includes(state)
 return '<section class="summaryV"><div><small>Current plan</small><strong>'+name(p)+'</strong><small>$'+plans[p][1]+' / month</small></div>'+
 (added?meter('Included ingress',25,allowance,g(allowance-25)+' left · 5 GiB extra'):meter('Ingress',used,allowance,accrued?'5 GiB extra · $5 accrued':free?(used?'At limit · No overage':'5 GiB remaining'):g(allowance-used)+' remaining'))+
 meter('Storage',stored,plans[p][3],stored>plans[p][3]?g(stored-plans[p][3])+' above limit':g(+(plans[p][3]-stored).toFixed(2))+' available')+
 '<div><small>Workspace members</small><strong>'+members+'</strong><small>'+(p<2?'1 member included':'No plan limit')+'</small></div></section>'
}
function compare(){
 const rows=['Monthly base','Included ingress','Extra ingress / GiB','Storage capacity','Eligible retention','Members']
 const vals=a=>['$'+a[1],g(a[2]),a[6],g(a[3]),a[4]+' days',a[5]]
 const indices=[p,t]
 const matrix='<section class="matrixV"><table><thead><tr><th>Plan features</th>'+indices.map(j=>'<th>'+name(j)+'</th>').join('')+'</tr></thead><tbody>'+rows.map((r,k)=>'<tr><td>'+r+'</td>'+indices.map(j=>'<td class="'+(j===t?'selV':'')+'">'+vals(plans[j])[k]+'</td>').join('')+'</tr>').join('')+'<tr><td></td><td>Current plan</td><td class="selV">'+(t===0?'After cancellation':t<p?'At renewal':'Selected plan')+'</td></tr></tbody></table></section>'
 return '<div class="compareL"><h2>'+ (t===0?'Cancel subscription':t<p?'Review downgrade':'Compare plans')+space+btn('Back to plan','back()','backL')+'</h2>'+matrix+'<p>Monthly USD prices per workspace, before tax. Storage is measured separately from ingress.</p></div>'
}
function quote(){
 const title='<h2>'+name(p)+icon('arrow-right',16)+name(t)+'</h2>'
 if(t<p){
 const cancel=t===0
 const impacts=cancel?step('Through Nov 30','Keep Individual access. Previously accepted usage remains billable.')+step('Dec 1 · 00:00 UTC','Free begins with 5 GiB of ingress and 1 GiB of storage. Your workspace stays open.')+step('Retention drops from 30 to 7 days','Older eligible data may be permanently removed during maintenance. Export what you need first.'):
 step('Today · No charge','Keep Team until Dec 1. Current usage remains on Team terms.')+step('Dec 1 · $15/month before tax','Individual includes 25 GiB per cycle. Additional ingress costs $1/GiB.')+step('If usage stays the same','35 GiB exceeds the 10 GiB storage limit. New uploads will stop. With 8 members and 1 seat, the workspace becomes read-only. No members or files are removed.')
 return title+'<div class="stepsL">'+impacts+'</div><div class="payL">'+(cancel?'<label class="ackL"><input type="checkbox" onchange="document.getElementById(\'submitL\').disabled=!this.checked">I understand the shorter retention period.</label>':'<p>Review People and Manage storage before renewal.</p>')+'<button id="submitL" class="btn '+(cancel?'dangerL':'primary')+'" '+(cancel?'disabled':'')+' onclick="subscriptionStudy.schedule()">'+(cancel?'Schedule cancellation':'Schedule downgrade')+'</button></div>'
 }
 const price=(plans[t][1]-plans[p][1])*share
 const terms=p?step('On confirmation','Add '+g(delta())+' of ingress for this cycle. Storage increases to '+g(plans[t][3])+'.')+step('Through Nov 30','The $5 already accrued stays on your bill. Additional usage after the grant costs '+plans[t][6]+'/GiB.')+step('Dec 1 · 00:00 UTC','Renew at $'+plans[t][1]+'/month with '+g(plans[t][2])+' included. Unused ingress expires.'):
 step('On confirmation','A full paid month starts with 25 GiB of ingress and 10 GiB of storage. Earlier usage stays in history.')+step('During this cycle','Extra ingress costs $1/GiB. Eligible retention increases to 30 days.')+step((state==='expired'?'Jan 6':'Dec 1')+' · 00:00 UTC','Renew at $15/month before tax. Unused ingress expires.')
 return title+'<div class="stepsL">'+terms+'</div><div class="payL"><div class="moneyV">'+line(p?'$'+(plans[t][1]-plans[p][1])+' difference × '+share*100+'% remaining':'First month',money(price))+line('Sales tax',money(price*.08))+line('Due today',money(price*1.08))+'</div>'+btn('Continue to checkout '+icon('arrow-up-right',15),'checkout()','btn primary')+'</div>'
}
function status(){
 const cards={
 active:['Individual is active','Renewal · Dec 1','Your 25 GiB allowance is used. Another 5 GiB has accrued at $1/GiB.','Review Team upgrade','upgrade'],
 started:['Individual activated','Next renewal · Dec 1','Paid $16.20 including sample tax. Your new allowance is 25 GiB. Free usage is preserved in history.','View mid-cycle example','upgrade'],
 pending:['Confirming upgrade','Payment submitted','Individual stays active. We will apply Team limits once payment is confirmed. No second checkout is available.','Check payment status','confirmed'],
 confirmed:['Team is active','Paid $18.36 today','37.5 GiB is available now. The $5 accrued earlier remains due. Your next renewal is Dec 1 at $49 before tax.','Review another upgrade','second'],
 growth:['Growth is active','Paid $54.00 today','Added 100 GiB. Your earlier 37.5 GiB is still available. The $5 previously accrued remains due.','View renewal example','renewed'],
 renewed:['Growth renewed','New cycle · Dec 1 – Jan 1','Unused ingress expired. This cycle includes 500 GiB. The previous $5 overage is reconciled separately.'],
 scheduled:['Downgrade scheduled','Individual starts Dec 1','You retain Team through Nov 30. Reduce storage to 10 GiB and membership to 1 to avoid restrictions.','View renewal example','limited'],
 limited:['Workspace read-only','Individual · $15/month','Reduce membership from 8 to 1 to leave read-only mode. Delete more than 25 GiB to make room for uploads. Authorized cleanup and exports remain available.'],
 ending:['Cancellation scheduled','Individual ends Dec 1','Your workspace will switch to Free. Canceling renewal does not delete the workspace.','Keep Individual','kept'],
 kept:['Cancellation reversed','Renewal · Dec 1','Your original date and remaining 13 GiB are unchanged. No new charge or allowance.','Review cancellation','cancel'],
 rejoin:['Individual reactivated','New renewal · Jan 6','Your new purchase started Dec 6. The full 25 GiB allowance was granted once.'],
 credit:['Invoice corrected','Credit note · $2.16','2 GiB of excess usage was counted twice. The original invoice is unchanged. A $2.00 correction and $0.16 tax refund return to the original payment method.'],
 due:['Payment failed','Resolve before Dec 30 · 14:00 UTC','Your Dec 16 invoice for $66.42 remains unpaid. Normal access and metered billing continue during the grace period.'],
 restricted:['Workspace restricted','Payment overdue','Ingestion, uploads, new executions and Gateway calls are paused. Read, export and cleanup remain available.'],
 recovered:['Payment confirmed','Access restored','The $66.42 invoice is paid. No new allowance was issued. Your next renewal stays Jan 15.']
 }
 const [heading,detail,copy,label,next]=cards[state]
 const recovery=['due','restricted'].includes(state)
 return '<h2>'+heading+'</h2>'+step(detail,copy)+(next?jump(label,next,'btn primary'):'')+(state==='active'?jump('Review cancellation example','cancel'):'')+(state==='ending'?jump('View Free example','expired'):'')+(recovery?link('Resolve payment',state):'')+(state==='limited'?'<a class="btn" href="../storage/index.html">Manage storage</a><a class="btn" href="../people/index.html">People</a>':'')
}
function details(){
 const rate=plans[p][6]
 return '<section class="boxB"><h2>'+icon('activity',16)+'Plan details</h2>'+line('Workspace','Northstar')+line(['ending','scheduled'].includes(state)?'Plan changes':'Cycle ends',renew+' · '+(['due','restricted','recovered','credit'].includes(state)?'14':'00')+':00 UTC')+line('Additional ingress',p?rate+'/GiB':'Blocked')+line('Eligible retention',plans[p][4]+' days')+line('Accrued overage before tax',money(accrued))+(['due','restricted','recovered','credit'].includes(state)?link('Billing management',['due','restricted'].includes(state)?state:'paid'):'')+'</section>'
}
function closed(){
 const end=state==='review'
 return '<section class="boxB closeL"><h2>'+icon('lock',17)+(end?'Recovery period ended':'Subscription closed')+'</h2><p>'+(end?'Northstar is awaiting operator review. Self-service recovery ended March 16, 2027. The workspace has not been automatically erased.':'Normal access ended January 15. Administrators can export remaining data and resolve payment through March 16, 2027 at 14:00 UTC. Existing retention policies continue. Resuming service requires a new subscription.')+'</p>'+(end?'':btn('Review outstanding invoice','recovery()','btn primary'))+'</section>'
}
function content(){
 const title=['closed','review'].includes(state)?'<div class="lineV titleB"><b>Northstar</b><h1>Subscription</h1>'+space+'<small>'+when+'</small></div>':'<div class="lineV titleB"><a href="../usage/index.html?layout=c">'+icon('arrow-left',14)+' Usage</a><h1>Subscription</h1>'+space+'<small>Northstar · '+when+'</small></div>'
 const review=stage==='quote',modal=review&&false
 const panel=['closed','review'].includes(state)?'':'<section class="previewV">'+(review?quote():stage==='back'?returnPanel():status())+'</section>'
 const message=state==='declined'?'<div class="noticeB">'+icon('circle-alert',16)+'Payment declined. Your plan and usage are unchanged.</div>':''
 const body=['closed','review'].includes(state)?closed():message+summary()+'<div class="bodyL">'+(review?compare():details())+(modal?btn('Review change','open()','btn primary'):panel)+'</div>'
 return '<div class="subV billB lifeL '+(review?mode:'c')+'Life">'+title+body+'<dialog id="modalP" aria-label="Review plan change"></dialog></div>'
}
function returnPanel(){
 const text=t===0?'Review cancellation':t<p?'Review downgrade':'Review upgrade'
 return '<h2>'+name(p)+' is active</h2>'+step('Current terms','Your plan and allowance are unchanged.')+jump(text,state,'btn primary')
}
function dialog(html){const d=$('#modalP');d.innerHTML=html;if(!d.open)d.showModal()}
function open(){dialog('<section class="previewV">'+quote()+btn('Back','dismiss()')+'</section>')}
function refresh(){settingsStudy.go(8);if(false&&stage==='quote')open()}
function go(k){setup(k);refresh()}
function checkout(){
 dialog('<small>Offline checkout simulation</small><h2>'+name(t)+' · Northstar</h2><p>No payment will be collected. Select a sample result.</p><div class="lineV">'+btn('Back','dismiss()')+space+(state==='upgrade'||state==='declined'?jump('Declined','declined')+jump('Pending','pending'):'')+btn('Confirmed','confirm()','btn primary')+'</div>')
}
return {content,toolbar,go,open,checkout,recovery:()=>dialog('<h2>Northstar · $66.42 outstanding</h2><p>Payment settles the December invoice. To resume service after closure, start a new subscription. This simulation does not send a payment.</p>'+btn('Back','dismiss()')),schedule:()=>go(t?'scheduled':'ending'),confirm:()=>go(({free:'started',expired:'rejoin',second:'growth'})[state]||'confirmed'),dismiss:()=>$('#modalP').close(),back:()=>{stage='back';refresh()}}
})()

