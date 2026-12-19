// Offline navigation study. Destination excerpts give context for selection only.
const settingsShell=draw
page='execution';variant='c';
const settingsStudy=(()=>{
const labels=['Account','Overview','People','Roles','Service accounts','Sign-in','Secrets','Integrations','Usage','Data expiration']
const glyphs=['user','layout-grid','network','shield-check','server','fingerprint','key-round','link-2','activity','clock']
let layout='c',current=window.notificationStudy?7:window.subscriptionStudy?8:window.storageStudy?8:window.expirationStudy?9:window.usageStudy?8:window.integrationsStudy?7:window.secretStudy?6:window.signStudy?5:window.serviceAccounts?4:window.rolesStudy?3:(window.accountStudy||q.has('account'))?0:(window.peopleStudy||q.has('people'))?2:1,restricted=q.has('restricted')
const btn=(s,cmd,c='btn',t='')=>action(s,'settingsStudy.'+cmd,c,t)
const link=(s,id,c='')=>typeof id==='number'?btn(s,'go('+id+')',c):'<a class="'+c+'" href="../'+id+'/index.html'+(dark?'?dark':'')+'">'+s+'</a>'
function sidebar(){
 const entry=i=>link(icon(glyphs[i],16)+labels[i],i,'link'+(i===current?' active':''))
 const groups=[['Access',[2,3,4]],['Security',[5,6]],['Connections',[7]],['Data',[8,9]]]
 const group=groups.map(([title,ids])=>((('<div class="sepS"></div>')))+ids.map(entry).join('')).join('')
 return '<div class="org line"><strong>Wyrd</strong><span class="muted">/</span>Northstar</div>'+btn(icon('search')+' Jump to…'+space+'<kbd>⌘ K</kbd>','jump()','link finder')+
 '<h3>Account</h3>'+entry(0)+'<h3>Workspace</h3>'+entry(1)+group+
 '<h3>Recent</h3>'+link(icon('circle-x')+'refund-window','executions','link')+link(icon('activity')+'support-desk.request','traces','link')
}
const access=[['People','42 active · 2 suspended',2],['Invitations','3 pending · 1 not delivered',2],['Roles','6',3],['Service accounts','12',4]]
const security=[['Company SSO','Enabled',5],['Require SSO','No',5],['Password sign-in','Enabled',5]]
const usage=[['Accepted this month','20.86 GiB'],['Traces','11.92 GiB'],['Logs','5.77 GiB'],['Metrics','1.40 GiB'],['Verification evidence','801.09 MiB'],['Gateway','114.44 MiB'],['Custom data','724.79 MiB'],['Other managed data','171.66 MiB'],['Storage now · All periods','116.04 GiB']]
const expiry=[['datasets.agent_events','30 days',9],['datasets.evaluations','90 days',9]]
const github=[['GitHub','Connected','github-integration']]
const gateway=[['Requests','220,136','gateway-overview'],['Failed','0.43%','gateway-overview'],['Refused by policy','411','gateway-overview'],['Known cost','$566.77','gateway-overview'],['Unpriced calls','3,828','gateway-overview']]
const deployments=[['agent-prod','Admitting calls'],['code-review','Cooling down'],['embeddings','Admitting calls'],['eval-judge','Refusing calls'],['internal-chat','Admitting calls'],['sandbox','Admitting calls'],['support','Admitting calls'],['training-dev','Admitting calls']].map(([s,t])=>[s,t,'gateway-deployments'])
const section=(ic,title,body,context='')=>'<section><div class="headingS">'+icon(ic,16)+'<h2>'+title+'</h2>'+space+'<small>'+context+'</small></div>'+body+'</section>'
const rows=arr=>arr.map(([key,v,to])=>link('<span>'+key+'</span>'+space+'<b class="'+(['Refusing calls','Cooling down'].includes(v)?'warnS':'')+'">'+v+'</b>'+right,to,'rowS')).join('')
const unavailable=(s,ic)=>'<p class="emptyS">'+icon(ic,15)+s+'</p>'
function usageRows(){
 return restricted?unavailable('Requires usage:read','lock'):usage.map(([s,n],i)=>'<a href="../usage/index.html" class="rowS" style="'+(i===8?'background:var(--sub)':i?'padding-left:30px;color:var(--muted)':'')+'">'+s+space+'<b>'+n+'</b>'+right+'</a>').join('')
}
function overview(){
 if(window.overviewStudy)return overviewStudy.content({link,access,security,usageRows,expiry,github,gateway,deployments,rows,section,unavailable,restricted})
 const alert=link(icon('user',15)+'1 invitation was not delivered'+space+'People'+right,2,'rowS')+link(icon('server',15)+'eval-judge is refusing calls'+space+'Deployments'+right,'gateway-deployments','rowS')+link(icon('clock',15)+'code-review is cooling down'+space+'Deployments'+right,'gateway-deployments','rowS')
 return '<div class="attentionS">'+section('triangle-alert','Needs attention',alert)+'</div><div class="colsS"><div>'+
 section('network','Access',rows(access))+section('shield-check','Security',rows(security))+section('link-2','Integrations',restricted?unavailable('GitHub status unavailable','circle-alert'):rows(github))+section('clock','Data expiration',rows(expiry),'First page')+'</div><div>'+
 section('waypoints','LLM Gateway',rows(gateway)+'<div class="titlesS">Deployments · First page</div>'+rows(deployments),'Last 7 days')+section('activity','Usage',usageRows(),'UTC calendar month')+'</div></div>'
}
function detail(){
 if(current===9&&window.expirationStudy)return expirationStudy.content()
 if(current===8&&window.subscriptionStudy)return subscriptionStudy.content()
 if(current===8&&window.storageStudy)return storageStudy.content()
 if(current===8&&window.usageStudy)return usageStudy.content()
 if(current===7&&window.notificationStudy)return notificationStudy.content()
 if(current===7&&window.integrationsStudy)return integrationsStudy.content()
 if(current===6&&window.secretStudy)return secretStudy.content()
 if(current===5&&window.signStudy)return signStudy.content()
 if(current===4&&window.serviceAccounts)return serviceAccounts.content()
 if(current===3&&window.rolesStudy)return rolesStudy.content()
 if(current===2&&window.peopleStudy)return peopleStudy.content()
 if(current===0&&window.accountStudy)return accountStudy.content()
 const excerpts=[rows([['Signed in as','Jane Doe',0],['Sign-in method','Company SSO',0],['Recovery email','Configured',0],['API keys','2',0]]),'',rows(access.slice(0,2)),rows([access[2]]),rows([access[3]]),rows(security),'<p class="emptyS">Workspace secrets</p>',restricted?unavailable('GitHub status unavailable','circle-alert'):rows(github),usageRows(),rows(expiry)]
 return '<div class="previewS">'+section(glyphs[current],labels[current],excerpts[current],'Navigation preview')+'</div>'
}
function render(){
 settingsShell()
 document.querySelectorAll('nav .product').forEach(el=>el.classList.toggle('on',el.title==='Settings'))
 $('nav [title="Settings"]').onclick=()=>settingsStudy.go(1)
 $('#study').innerHTML='<b>Settings navigation</b>'+space+btn(restricted?'Restore reads':'Restricted view','restrict()','choice')+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
 if(window.overviewStudy){layout='c';overviewStudy.toolbar(restricted)}
 if(window.accountStudy){layout='c';accountStudy.toolbar()}
 if(window.peopleStudy){layout='c';peopleStudy.toolbar()}
 if(window.expirationStudy){layout='c';expirationStudy.toolbar()}
 if(window.subscriptionStudy){layout='c';subscriptionStudy.toolbar()}
 if(window.storageStudy){layout='c';storageStudy.toolbar()}
 if(window.usageStudy){layout='c';usageStudy.toolbar()}
 if(window.notificationStudy){layout='c';notificationStudy.toolbar()}
 if(window.integrationsStudy){layout='c';integrationsStudy.toolbar()}
 if(window.secretStudy){layout='c';secretStudy.toolbar()}
 if(window.signStudy){layout='c';signStudy.toolbar()}
 if(window.serviceAccounts){layout='c';serviceAccounts.toolbar()}
 if(window.rolesStudy){layout='c';rolesStudy.toolbar()}
 $('aside').className='settingsNavS nav-'+layout
 $('aside').innerHTML=sidebar()
 $('aside .active').setAttribute('aria-current','page')
 $('main').className='pullList settingsS'
 $('main').innerHTML='<div class="barM">'+action(icon('panel-left',17),'fold()','sq','Toggle sidebar')+link('Settings',1,'crumbS')+right+(current?'Workspace'+right:'')+'<b>'+labels[current]+'</b></div><div class="scrollS">'+(current===1?overview():detail())+'</div>'
 $('footer').innerHTML='<span class="pair">'+icon('eye',14)+' Sample workspace</span>Northstar / Settings'+space+'<span>'+(current===9&&window.expirationStudy?'Data expiration · Sample data':current===8&&window.subscriptionStudy?'Subscription · Simulation':current===8&&window.storageStudy?'Storage · Sample data':current===8&&window.usageStudy?'Usage · Sample data':current===7&&window.notificationStudy?'Notifications · Sample data':current===7&&window.integrationsStudy?'Integrations · Sample data':current===6&&window.secretStudy?'Secrets · Sample data':current===5&&window.signStudy?'Sign-in · Sample data':current===4&&window.serviceAccounts?'Service accounts · Sample data':current===3&&window.rolesStudy?'Roles · Sample data':current===2&&window.peopleStudy?'People · Sample data':current===1?'Read-only overview':current===0&&window.accountStudy?'Account preview · Sample data':'Destination preview')+'</span>'
}
function jump(){
 const d=$('#jump')
 d.innerHTML='<input aria-label="Find settings" placeholder="Find a settings page…" autofocus><div></div>'
 const input=d.querySelector('input')
 input.oninput=()=>d.querySelector('div').innerHTML=labels.map((name,i)=>name.toLowerCase().includes(input.value.toLowerCase())?link(icon(glyphs[i])+name,i,'link'):'').join('')
 input.oninput();d.showModal()
}
return {render,jump,go:i=>{if($('#jump').open)$('#jump').close();current=i;render()},restrict:()=>{restricted=!restricted;current=1;render()}}
})()
palette=settingsStudy.jump;draw=settingsStudy.render;change=l=>settingsStudy.layout('abc'.indexOf(l));draw()
if(q.has('sidebar'))$('footer').textContent='Northstar / Settings'
