// Offline large-declaration variant of the Agent study.
window.bindingStudy=(()=>{
 const names=['follows-policy','refund-window','order-ownership','return-reason-present','refund-amount-limit','payment-method-match','no-refund-promise','item-condition','duplicate-refund','currency-consistency','policy-citation','return-label-eligibility','escalation-required','shipping-cost-policy','partial-refund-limit','customer-data-redaction','no-unsupported-claims','order-status-valid','return-address-check','output-format','regional-policy','exchange-eligibility','refund-explanation','confirmation-required']
 const items=names.map((name,i)=>({name,i,v:['1.0.0','2.1.0','1.3.2','1.1.0','2.0.1'][i%5],
   when:['Explicit only','Hourly','Daily','Explicit only','Every 15 minutes'][i%5],
   count:[0,2,1,0,1,2,1,0][i%8]}))
 let mode='c',selected=1,search='',filter=''

 function controls(b){
   return '<b>Binding detail</b>'+space+b(icon('sun',15)+(dark?'Light':'Dark'),'theme()','choice')
 }
 function detail(x){
   const cron={'Hourly':'0 * * * *','Daily':'0 0 * * *','Every 15 minutes':'*/15 * * * *'}[x.when]
   const time=cron?'<code>'+cron+'</code> · UTC':'Caller initiated'
   const channels=[['hash','#returns-alerts','Slack',x.i===1?'Override':'Default',x.i===1?'Check the refund window for {{subject_ref}}. {{summary}}':'{{verifier_ref}} failed on {{subject_ref}}.'],['bell','payments-on-call','PagerDuty','Default','{{verifier_ref}} failed on {{subject_ref}}']].slice(0,x.count)
   const msg=t=>t.replace(/{{[^}]+}}/g,'<code>$&</code>')
   const compact=false
   const destinations=channels.map(([glyph,name,provider,source,body])=>compact?
     '<div class="plain"><b>'+provider+'</b> '+name+' · '+source+'<span>'+msg(body)+'</span></div>':
     '<div class="target"><div class="line1">'+icon(glyph,15)+'<strong>'+name+'</strong><small>'+provider+'</small><em class="'+source+'">'+source+'</em></div><div class="message">'+msg(body)+'</div></div>').join('')||'<span class="muted">No destinations configured</span>'
   if(compact)return '<div class="flat"><div><b>Activation</b> '+x.when+' · '+time+'</div>'+destinations+'</div>'
   return '<div class="explainer">'+((''))+
     '<div class="timing"><b>'+icon('clock',15)+' Activation</b><strong>'+x.when+'</strong><span>'+time+'</span></div><div class="notify"><b>'+icon('bell',15)+' On failure</b>'+destinations+'</div></div>'
 }
 function rows(){
   const shown=items.filter(x=>(!filter||filter===x.when)&&(x.name+' v'+x.v).includes(search.toLowerCase().trim()))
   const current=shown.find(x=>x.i===selected)
   const split=false&&current
   return '<div class="pairing '+(split?'split':'')+'"><div class="list"><div class="bindHead"><span>Verifier</span><span>Version</span><span>Activation</span><span>On failure</span></div>'+ (shown.map(x=>{
     const open=x===current
     return '<button class="bindLine" data-i="'+x.i+'" aria-expanded="'+open+'" onclick="bindingStudy.toggle('+x.i+')"><span>'+(open&&!split?down:right)+x.name+'</span><code>v'+x.v+'</code><span>'+(x.when==='Explicit only'?'<span class="muted">Explicit only</span>':icon('clock',14)+x.when)+'</span><span data-count="'+(x.count||'—')+'">'+(x.count?icon('bell',14)+x.count+' destination'+(x.i===1?'s':''):'—')+'</span></button>'+(open&&!split?detail(x):'')
   }).join('')||'<div class="bindEmpty">No matching Verifiers. <button onclick="bindingStudy.clear()">Clear filters</button></div>')+'</div>'+(split?detail(current):'')+'</div>'
 }
 function panel(){
   requestAnimationFrame(()=>{if($('#part3')){document.querySelectorAll('.aParts details').forEach(el=>el.open=el.id==='part3');update()}})
   return '<div class="bindings"><div class="bindBar"><label class="findDashboard">'+icon('search',15)+'<input type="search" placeholder="Filter Verifiers…" aria-label="Filter Verifiers" oninput="bindingStudy.search(this.value)"></label><select aria-label="Activation" onchange="bindingStudy.filter(this.value)"><option value="">All activations</option>'+[...new Set(items.map(x=>x.when))].map(s=>'<option>'+s+'</option>').join('')+'</select><span id="bindCount"></span></div><div id="bindRows">'+rows()+'</div></div>'
 }
 function update(){
   $('#bindRows').innerHTML=rows()
   $('#bindCount').textContent=(search||filter?document.querySelectorAll('.bindLine').length+' of ':'')+items.length+' bindings'
 }
 function clear(){search=filter='';$('.bindings input').value='';$('.bindings select').value='';update()}
 return {count:items.length,controls,panel,reset(){search=filter=''},relationships:()=>'',clear,
   search:s=>{search=s;update()},filter:s=>{filter=s;update()},toggle:i=>{selected=selected===i?-1:i;update();document.querySelector('[data-i="'+i+'"]')?.focus({preventScroll:true})},
   }
})()
