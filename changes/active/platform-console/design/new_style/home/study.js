// Local fixtures only. Destination previews use the corresponding design studies.
const homeShell=draw
page='execution';variant='c';
const homeStudy=(()=>{
let layout='c',partial=q.has('partial'),hours=6,removed=q.has('empty')?[0,1]:[]
const destinations=['registry','executions','review-navigation','overview','gateway-overview','workbench']
const failures=[
 ['refund-window','support-desk','Agent/refund-agent@2.4.1',[4,18,62,98]],
 ['grounded-answer','search-api','Prompt/answer@3.1.0',[16,74,151]],
 ['pii-redaction','support-desk','Agent/support@1.8.2',[29,127]],
 ['checkout-contract','checkout','Service/checkout@4.2.0',[48]]]
const services=[['support-desk',8354,76,842],['search-api',6782,38,316],['checkout',3920,12,481],['review-bot',2476,0,934],['embeddings',1980,0,117]]
const kinds=[['Agent',14],['Artifact',27],['Data',12],['Experiment',31],['Mcp',3],['Model',8],['Prompt',24],['Repository',6],['Service',5],['Verifier',18]]
const recentCards=[['refund-agent','Agent','2.4.1'],['answer','Prompt','3.1.0'],['checkout','Service','4.2.0'],['routing-v2','Model','1.3.0-rc.1']]
const paths=['agents','prompts','services','models']
const btn=(s,f,c='btn',t='')=>action(s,'homeStudy.'+f,c,t)
const href=(d,s,c='')=>'<a class="'+c+'" href="../'+d+'/index.html'+(dark?'?dark':'')+'">'+s+'</a>'
const scale=n=>Math.round(n*hours/6)
const scaleText=v=>v<1?'15m':v===168?'7d':v+'h'
const age=m=>m<60?m+'m ago':Math.floor(m/60)+'h '+m%60+'m ago'
function heading(title,n='',end=''){return '<div class="hline"><h2>'+title+'</h2><small>'+n+'</small>'+space+end+'</div>'}
function issues(groups){
 return '<section>'+heading('Failed verifications','Up to 10',href('executions','Verify '+right))+
 groups.map(([name,svc,subject,times])=>'<div class="incident">'+href('executions',icon('circle-x',16)+'<div><b>'+name+'</b><small>'+svc+' · '+subject+'</small></div>'+space+'<small>'+age(times[0])+'</small>','failLink')+
 (times.length>1?'<details><summary>'+times.length+'× '+down+'</summary><div>'+times.map(t=>href('executions','Failed · '+age(t)+right)).join('')+'</div></details>':'')+'</div>').join('')+'</section>'
}
function spark(idx){
 const points=Array.from({length:24},(_,i)=>i*3+','+(14+5*Math.sin(i*.42+idx)+4*Math.cos(i*2+idx)+2*Math.sin(i*3.42+hours)-i*.18)).join(' ')
 return '<svg viewBox="0 0 70 24" width="70" height="24"><polyline points="'+points+'" fill="none" stroke="currentColor" stroke-width="1.5"/></svg>'
}
function observed(){
 return '<section>'+heading('Observed Services','Up to 12',href('overview','Observe '+right))+
 (partial?'<div class="retryH">'+icon('triangle-alert',18)+'<b>Couldn’t load Services</b>Operations, errors and latency are unavailable.'+btn('Retry Services','retry()')+'</div>':
 '<div class="svc labelsH"><span>Service</span><span>Operations</span><span>Trend</span><span>Errors</span><span>Error rate</span><span>p95</span></div>'+
 services.map(([s,n,e,p],i)=>href('workbench','<b>'+s+'</b><span>'+scale(n).toLocaleString('en-US')+'</span>'+spark(i)+'<span class="'+(e?'badH':'')+'">'+scale(e)+'</span><span>'+(scale(e)/scale(n)*100).toFixed(2)+'%</span><span>'+p+' ms</span>','svc')).join(''))+'</section>'
}
function plot(j){
 const counts=Array.from({length:36},(_,i)=>Math.round((j?4:350)+(j?4:330)*(.5+.35*Math.sin(i*.43+j)+.27*Math.sin(i*2.41)+.53*Math.exp(-Math.pow((i-23)/4,2)))) )
 const total=services.reduce((s,r)=>s+scale(r[1]),0)
 const sum=counts.reduce((a,b)=>a+b,0)
 if(!j){counts.forEach((x,i)=>counts[i]=Math.round(x*total/sum));counts[35]+=total-counts.reduce((a,b)=>a+b,0)}
 const max=j?10:Math.ceil(Math.max(...counts)/10)*10
 const failed=failures.flatMap(r=>r[3]).filter(t=>t<hours*60).map(t=>35-Math.floor(t*36/(hours*60)))
 const bars=counts.map((x,i)=>{
 const f=j?failed.filter(k=>k===i).length:0
 return '<i title="'+x+(j?' completions · '+f+' failed':' operations')+'" style="height:'+x/max*100+'%"><em style="height:'+100*f/x+'%"></em></i>'
 }).join('')
 return '<article class="plotH '+(j?'verH':'')+'"><div class="hline"><b>'+(j?'Verification completions':'Service operations')+'</b>'+space+(j?'<small><i></i>Passed　<i></i>Failed</small>':'<small>All named Services</small>')+btn(icon('x',14),'remove('+j+')','sq','Remove chart')+'</div><div class="graphH"><div><span>'+max.toLocaleString('en-US')+'</span><span>'+max/2+'</span><span>0</span></div><div class="barsH">'+bars+'</div></div><div class="ticksH">'+Array.from({length:5},(_,i)=>'<span>'+new Date(Date.UTC(2026,11,17,14)-hours*3600000*(1-i/4)).toISOString().slice(hours>=24?5:11,16).replace('T',' ')+'</span>').join('')+'</div></article>'
}
function charts(){
 return '<section class="chartsH">'+heading(removed.length?'Your charts':'Charts',removed.length?'Saved layout':'Starters',removed.length?btn('Reset to starters','reset()'):'<small>UTC</small>')+'<div class="plotsH">'+([0,1].filter(i=>!removed.includes(i)).map(plot).join('')||'<p>Your saved layout is empty.</p>')+'</div></section>'
}
function inventory(){
 return '<section class="cardsH">'+heading('Cards','All time · Includes prereleases',href('registry','Registry '+right))+'<div class="inventoryH"><div class="kindsH">'+kinds.map(([k,n])=>href('registry',k+space+'<b>'+n+'</b>')).join('')+'</div><div class="registeredH"><b>Recently registered</b>'+recentCards.map(([n,k,v],i)=>href(paths[i],n+space+'<small>'+k+' · '+v+'</small>')).join('')+'</div></div></section>'
}
function render(){
 homeShell()
 document.querySelectorAll('nav .product').forEach(el=>el.classList.toggle('on',el.title==='Home'))
 $('#study').innerHTML='<b>Home</b>'+space+btn(partial?'Restore Services':'Services unavailable','retry()','choice')+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
 $('aside').innerHTML=$('aside .org').outerHTML+navItems.slice(1).map(([ic,n],i)=>href(destinations[i],icon(ic,16)+n,'link')).join('')
 const groups=failures.map(([n,s,v,t])=>[n,s,v,t.filter(m=>m<hours*60)]).filter(r=>r[3].length)
 const n=groups.flatMap(r=>r[3]).length
 const summary='<div class="summaryH">'+icon('circle-x',19)+'<b>'+(n===10?'Latest ':'')+n+' failed verification'+(n===1?'':'s')+'</b><span>'+(partial?'Service summary unavailable':'3 of 5 Services shown have errors')+'</span></div>'
 const lists='<div class="listsH">'+issues(groups)+observed()+'</div>'
 $('main').className='pullList homeH home-'+layout
 $('main').innerHTML='<div class="barM">'+action(icon('panel-left',17),'fold()','sq','Toggle sidebar')+'Northstar'+right+'<b>Home</b>'+space+'<small>Checked at 14:00 UTC</small><select aria-label="Time range" onchange="homeStudy.range(this.value)">'+[.25,1,6,24,168].map(h=>'<option value="'+h+'" '+(hours===h?'selected':'')+'>Last '+scaleText(h)+'</option>').join('')+'</select></div><div class="scrollH">'+summary+(((lists+charts()+inventory())))+'</div>'
 $('footer').innerHTML='<span class="pair">'+icon('eye',14)+' Sample workspace</span>Northstar / Home'+space+'<span>Dec 17, 2026 · UTC</span>'
}
return {render,range:h=>{hours=Number(h);render()},retry:()=>{partial=!partial;render()},remove:i=>{removed.push(i);render()},reset:()=>{removed=[];render()}}
})()
draw=homeStudy.render;change=l=>homeStudy.layout('abc'.indexOf(l));draw()
