// Fictional workspace. Connection actions only switch between local previews.
const integrationShell=draw
page='execution';variant='c';
const githubStudy=(()=>{
const repos=[
 ['agent-evals',836214701,'1.3.0'],['billing-worker',836214761],['docs-site',836214712,'1.0.0','Not configured'],
 ['event-router',836214703,'1.4.2'],['inference-gateway',836214704,'3.0.1'],['mobile-sdk',836214708],
 ['model-serving',836214706,'0.2.0','Not selected'],['prompt-lab',836214709],['search-index',836214720,'1.2.0'],
 ['support-api',836214729,'1.0.0'],['training-pipeline',836214758,'2.0.0']]
const states={active:'Connected',start:'Not connected',lost:'Access lost',empty:'No repositories',partial:'Partial list',unknown:'Cards unavailable',denied:'Access denied'}
let state=Object.hasOwn(states,q.get('state'))?q.get('state'):'active'
let layout='c'
const button=(label,cmd,cls='btn')=>action(label,'githubStudy.'+cmd,cls)
const disconnect=()=>button('Disconnect','confirm()','btn dangerG')
const manage=()=>button('Manage access on GitHub '+icon('arrow-up-right',15),'external()')
const name=()=>'<div class="titleG"><span class="brandG">'+icon('git-branch',23)+'</span><h1>GitHub</h1>'+status()+'</div>'
const status=()=>state==='lost'?'<span class="lostG">'+icon('triangle-alert',16)+'Access lost</span>':state==='start'?'<span class="mutedG">'+icon('circle',14)+'Not connected</span>':'<span class="okG">'+icon('circle-check',15)+'Connected</span>'
const facts=()=>'<div class="factsG">'+[['Host','github.com'],['GitHub App','wyrd-northstar'],['Installation ID','12847263']].map(([k,v])=>'<div><small>'+k+'</small><code>'+v+'</code></div>').join('')+'</div>'
const notice=(title,text)=>'<div class="noticeG">'+icon('triangle-alert',17)+'<div><b>'+title+'</b><p>'+text+'</p></div></div>'
const loss=()=>state==='lost'?notice('GitHub suspended or removed this installation.','New verification stopped and unfinished executions were cancelled. Repository Cards and recorded evidence remain available.'):''
function row([repo,id,version,word],i){
 const known=state!=='unknown'&&(state!=='partial'||(version&&repo<'service-195'))
 const ready=word||(version?'Ready':'Not declared')
 const ref=version?repo+'<code>v'+version+'</code>':'How to declare'
 const dest=repo==='support-api'?'review-repository':repo==='billing-worker'?'repository-onboarding':''
 const link=dest?'<a href="../'+dest+'/index.html'+(dark?'?dark':'')+'">'+ref+right+'</a>':'<span class="refG">'+ref+right+'</span>'
 return '<div class="rowG"><div class="pathG">'+icon('git-branch',15)+'<span>northstar/<strong>'+repo+'</strong></span>'+icon('arrow-up-right',13)+'</div><code class="idG">'+id+'</code><div class="cardG">'+(known?((version?'':'<span>No Card</span>')+link):'Unavailable')+'</div><span class="'+(known&&ready==='Ready'?'okG':'mutedG')+'">'+(known?icon(ready==='Ready'?'circle-check':'circle',14)+ready:'Unavailable')+'</span></div>'
}
function list(){
 const empty=['empty','lost'].includes(state)
 const visible=state==='partial'?repos.concat(Array.from({length:201},(_,i)=>['service-'+String(i+1).padStart(3,'0'),836215000+i,'1.0.0'])):repos
 const sub=('Repositories')
 return '<section class="listG"><div class="listTitleG"><h2>'+sub+'</h2>'+(!empty?'<span>'+visible.length+' accessible</span>':'')+'</div>'+
 (state==='unknown'?notice('Repository Cards unavailable','GitHub access is visible. Registration and verification readiness could not be checked.'):state==='partial'?notice('Partial Card list','Only the first 200 repository records were returned. Unmatched repositories have unknown registration.'):'')+
 (empty?'<div class="emptyG">'+icon('folder',25)+'<h2>'+(state==='lost'?'No repository access':'No repositories selected')+'</h2><p>'+(state==='lost'?'Check the installation on GitHub to restore access.':'Select repositories in the GitHub App installation to make them available here.')+'</p></div>':
 '<div class="tableG"><div class="rowG headG"><span>GitHub repository</span><span>Repository ID</span><span>Repository Card</span><span>Auto-verification</span></div>'+visible.map(row).join('')+'</div>')+'</section>'
}
const warning=()=>'<section class="endG"><div><h2>Disconnect GitHub</h2><p>Disconnect this workspace from the GitHub App. Repository Cards and recorded evidence stay available.</p></div>'+space+disconnect()+'</section>'
function content(){
 if(state==='denied')return '<div class="emptyG">'+icon('lock',24)+'<h2>GitHub settings are restricted</h2><p>You need permission to manage this workspace’s GitHub connection.</p></div>'
 if(state==='start')return '<div class="startG">'+name()+'<h2>Connect Northstar to GitHub</h2><p>Install the GitHub App and choose repositories on github.com. GitHub will return you here so Wyrd can verify the connection.</p><p>To start automatic reviews, declare a Repository Card with Verifier bindings.</p>'+button('Connect GitHub '+icon('arrow-right',15),'external()','btn primary')+'</div>'
 {}
 {}
 return '<section class="topG">'+name()+space+manage()+'</section>'+loss()+facts()+'<p class="noteG">GitHub controls repository access. Automatic reviews require a selected Repository Card with Verifier bindings.</p>'+list()+warning()
}
function render(){
 if(window.integrationsStudy)return settingsStudy.go(7)
 integrationShell()
 document.querySelectorAll('nav .product').forEach(el=>el.classList.toggle('on',el.title==='Settings'))
 $('#study').innerHTML='<b>GitHub integration</b>'+space+'<select aria-label="Example state" onchange="githubStudy.state(this.value)">'+Object.entries(states).map(([k,v])=>'<option value="'+k+'" '+(state===k?'selected':'')+'>'+v+'</option>').join('')+'</select>'+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
 $('aside').innerHTML=$('aside .org').outerHTML+[['building-2','Workspace'],['user','Account'],['network','People'],['shield-check','Roles'],['server','Service accounts'],['fingerprint','Sign-in'],['key-round','Secrets'],['link-2','Integrations'],['activity','Usage'],['clock','Data expiration']].map(([ic,n])=>'<div class="link '+(n==='Integrations'?'active':'')+'">'+icon(ic,16)+n+'</div>').join('')
 $('main').className='pullList githubG gh-'+layout
 $('main').innerHTML='<div class="barM">'+action(icon('panel-left',17),'fold()','sq','Toggle sidebar')+'Settings'+right+'Integrations'+right+'<b>GitHub</b></div><div class="scrollG">'+content()+'</div><dialog id="modalG" aria-labelledby="dialogTitleG"></dialog>'
 $('footer').innerHTML='<span class="pair">'+icon('eye',14)+' Example workspace</span>Northstar / Settings'+space+'<span>GitHub integration</span>'
}
function modal(title,body,buttons){
 const d=$('#modalG')
 d.innerHTML='<h2 id="dialogTitleG">'+title+'</h2>'+body+'<div class="buttonsG">'+buttons+'</div>'
 d.showModal()
}
const close=()=>$('#modalG').close()
function confirm(){
 const affected=state==='active'?repos.filter(r=>r[2]).length+' Repository Cards have access. ':state==='partial'||state==='unknown'?'The full list of affected Cards is unavailable. ':''
 modal('Disconnect GitHub from Northstar?','<p>'+affected+'Disconnecting stops new verification for every repository in this workspace and cancels unfinished executions.</p><p>Repository Cards, versions, recorded executions, verdicts and evidence stay available.</p><p>The App stays installed on GitHub.</p>',button('Cancel','close()')+button('Disconnect GitHub',"state('start')",'btn destructiveG'))
}
function external(){modal('Continue on GitHub','<p>In Wyrd, GitHub handles authorization and repository selection. This offline study uses fictional data and will stay here.</p>',button('Close','close()'))}
return {render,close,confirm,external,embedded:s=>{state=s;layout='c';return content()},layout:l=>{layout=l;render()},state:s=>{state=s;if(window.integrationsStudy)return integrationsStudy.state(s);render()}}
})()
if(!window.integrationsStudy){
draw=githubStudy.render;change=githubStudy.layout;draw()
if(q.has('confirm')&&$('.dangerG'))githubStudy.confirm()
}
