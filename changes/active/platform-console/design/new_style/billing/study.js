// Offline study using Subscription C's Settings slot. No network or payment data.
window.subscriptionStudy=(()=>{
const examples={due:'Past due',paid:'Paid',checking:'Confirming payment',restricted:'Restricted',offline:'Portal unavailable',tax:'Tax pending'}
let recovering=false
let mode='c',state=q.get('state')||'due',tab=1
const btn=(s,f,c='btn')=>action(s,'subscriptionStudy.'+f,c)
const refresh=()=>settingsStudy.go(8)
const out=icon('arrow-up-right',15)
const line=(a,b)=>'<div class="lineV">'+a+space+'<b>'+b+'</b></div>'
function toolbar(){
 $('#study').innerHTML='<b>Billing</b>'+space+'<select aria-label="Billing example" onchange="subscriptionStudy.state(this.value)">'+Object.entries(examples).map(([k,x])=>'<option value="'+k+'" '+(state===k?'selected':'')+'>'+x+'</option>').join('')+'</select>'+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
}
const portal=(name,method=0,style='btn')=>state==='offline'?'<button class="'+style+'" disabled>'+name+out+'</button>':btn(name+out,'portal('+method+')',style)
function notice(){
 const notes={
 due:['Payment failed','Resolve by Dec 30 at 14:00 UTC to avoid restrictions. Usage continues to accrue.'],
 restricted:['Workspace restricted','New ingestion, uploads, executions and Gateway calls are paused. Reads and exports remain available.'],
 checking:['Verifying payment',recovering?'Restrictions remain until Stripe confirms payment.':'Waiting for confirmation from Stripe. Your invoice is still open.'],
 offline:['Billing portal unavailable','Last confirmed payment failed. Try again later. Your workspace status is unchanged.'],
 tax:['Tax calculation pending','The invoice total will appear once tax is confirmed.']
 }
 if(!notes[state])return ''
 const [title,body]=notes[state]
 return '<div class="noticeB">'+icon(state==='checking'?'clock':'circle-alert',17)+'<div><b>'+title+'</b><p>'+body+'</p></div>'+space+(state==='checking'?btn(icon('refresh-cw',14)+' Check status','settle()'):false&&!tab?btn('View billing','tab(1)'):'')+'</div>'
}
function summary(){
 const meter=(title,n,max,foot)=>'<div><small>'+title+'</small><strong>'+n+' <span>of '+max+' GiB</span></strong><div class="meterV"><i style="width:'+n/max*100+'%"></i></div><small>'+foot+'</small></div>'
 return '<section class="summaryV"><div><small>Current plan</small><strong>Team</strong><small>$49 / month</small></div>'+meter('Ingress this cycle',18.4,100,'$1/GiB above allowance')+meter('Storage now',32.8,50,'17.2 GiB available')+'<div><small>This cycle so far</small><strong>$49.00</strong><small>Base fee · $0 extra · Pre-tax</small></div></section>'
}
function plan(){
 return '<section class="boxB"><h2>'+icon('activity',16)+'Current subscription</h2>'+line('Workspace','Northstar')+line('Billing period','Dec 15 – Jan 15 · 14:00 UTC')+line('Eligible retention','30 days')+line('Members','No plan limit')+'<div class="lineV"><a href="../usage/index.html?layout=c">View usage '+icon('arrow-right',14)+'</a>'+space+btn('Compare plans','plans()')+'</div></section>'
}
function invoice(){
 const [status,tone]=state==='paid'?['Paid','goodV']:state==='tax'?['Draft','']:state==='checking'?['Checking','']:['Past due','warnV']
 const total=state==='tax'?'Pending':'$66.42'
 return '<section class="boxB invoiceB"><h2>'+icon('file-text',16)+'Latest invoice'+space+'<em class="'+tone+'">'+status+'</em></h2><small>Dec 16, 2026 · Northstar · USD</small>'+
 line('Team · Dec 15 – Jan 15','$49.00')+line('Previous cycle · 12.5 GiB extra','$12.50')+line('Subtotal','$61.50')+line('Sales tax',state==='tax'?'Pending':'$4.92')+
 '<div class="lineV totalB">'+(state==='paid'?'Amount paid':state==='tax'?'Invoice total':'Amount due')+space+'<strong>'+total+'</strong></div>'+
 (('<div class="actionsB">'+portal(state==='checking'?'View billing':state==='paid'||state==='tax'?'Manage billing':'Resolve payment',0,'btn primary')+'<small>Stripe handles invoices, receipts and tax details.</small>'+portal('Update payment method',1,'linkB')+'</div>'))+'</section>'
}
function billing(){
 return '<section class="boxB"><h2>'+icon('wallet',16)+'Billing portal</h2><p>Stripe manages billing for Northstar.</p>'+line('Invoices and receipts','Stripe')+line('Billing address and tax IDs','Stripe')+portal('Update payment method',1,'linkB')+'<p>Plan changes stay in Wyrd.</p>'+portal(state==='checking'?'View billing':state==='paid'||state==='tax'?'Manage billing':'Resolve payment',0,'btn primary')+'</section>'
}
function usage(){
 return '<section class="boxB"><h2>'+icon('chart-column',16)+'Previous cycle usage</h2><small>Nov 15 – Dec 15, 2026 · UTC</small>'+line('Accepted ingress','112.5 GiB')+'<div class="meterV priorB"><i></i></div><div class="legendB"><span>100 GiB included</span>'+space+'<span>12.5 GiB extra</span></div>'+line('Overage rate','$1.00 / GiB')+line(state==='tax'?'Estimated overage':'Billed on Dec 16','$12.50')+'</section>'
}
function content(){
 const header='<div class="lineV titleB"><a href="../usage/index.html?layout=c">'+icon('arrow-left',14)+' Usage</a><h1>Subscription</h1>'+space+(('<small>Northstar · '+(state==='restricted'||recovering?'Dec 31':'Dec 18')+', 2026</small>'))+'</div>'
 const tabs=('')
 const body=(('<div>'+plan()+usage()+'</div>'+invoice()))
 return '<div class="subV billB '+mode+'Bill">'+header+notice()+summary()+tabs+'<div class="columnsB">'+body+'</div><dialog id="modalP" aria-label="Billing preview"></dialog></div>'
}
function dialog(html){const d=$('#modalP');d.innerHTML=html;d.showModal()}
function portalDemo(method){
 dialog('<small>Offline simulation · Northstar</small><h2>'+icon('shield-check',18)+(method?'Update payment method':'Stripe customer portal')+'</h2><p>'+(method?'The hosted form collects payment details. Changing a card alone does not settle an open invoice.':'In Stripe, admins can pay open invoices, download invoices and receipts, and edit billing details or tax IDs.')+'</p><p>This preview sends no data and collects no payment.</p><div class="lineV">'+btn('Return unchanged','cancel()')+space+(['due','restricted'].includes(state)&&!method?btn('Simulate payment','pay()','btn primary'):'')+'</div>')
}
function plans(){dialog('<h2>Compare plans</h2>'+line('Team · Current','$49 / month')+line('Growth','$249 / month')+line('Included ingress','100 → 500 GiB')+line('Storage capacity','50 → 250 GiB')+'<p>This study covers billing access. Plan changes use the Wyrd subscription flow.</p>'+btn('Back to subscription','cancel()'))}
return {content,toolbar,plans,portal:portalDemo,state:v=>{state=v;recovering=false;tab=1;refresh()},tab:j=>{tab=j;refresh()},cancel:()=>$('#modalP').close(),pay:()=>{recovering=state==='restricted';state='checking';refresh()},settle:()=>{state='paid';refresh()}}
})()
window.addEventListener('load',()=>{if(q.has('portal'))subscriptionStudy.portal(0)})
