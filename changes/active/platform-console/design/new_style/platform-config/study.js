// Offline design fixtures. No external requests, real credentials or stored changes.
let smtp=['smtp.example.com','587','STARTTLS','notifications@example.com','wyrd-mail'],recipient='jordan@example.com'
const safeF=s=>s.replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('>','&gt;').replaceAll('"','&quot;')
let variant='c',tab=3,selected=0,panel='',result='',providers,relay
layout='c'
const baseVisit=visit
const scenarios={providers:'Sign-in providers',setup:'Set up GitHub',replace:'Replace Google',tested:'Tested · off',enabled:'Enabled',mail:'Mail',mailEdit:'Replace relay',empty:'No relay',accepted:'Test accepted',rejected:'Test refused'}
const command=(label,fn,c='')=>btn(label,fn,'btn '+c)
const code=s=>'<code>'+s+'</code>'
const tag=(label,kind='')=>'<span class="tag '+kind+'">'+ic(kind==='good'?'circle-check':kind==='warn'?'circle-alert':'circle',14)+label+'</span>'
const line=(label,value)=>'<div class="lineF"><small>'+label+'</small>'+gap+value+'</div>'
const head=(h,extra='')=>'<div class="sectionTitle"><h2>'+h+'</h2>'+gap+extra+'</div>'
const note=(h,t,kind='')=>'<div class="note '+kind+'">'+ic(kind==='good'?'circle-check':kind==='warn'?'triangle-alert':'circle-alert',17)+'<div><b>'+h+'</b><small>'+t+'</small></div></div>'
const field=(k,v,h='')=>'<label>'+k+v+(h?'<small>'+h+'</small>':'')+'</label>'
const textInput=v=>'<input value="'+v+'">'
const provider=()=>providers[selected]
const callback=p=>'https://wyrd.example.com/auth/social/'+p.name.toLowerCase()+'/callback'
function changeState(s){
 state=s;panel='';result='';selected=s==='setup'?1:0
 tab=3+Number(Object.keys(scenarios).indexOf(s)>=5)
 providers=[{name:'Google',rev:4,status:'Untested',id:'803729184.apps.googleusercontent.com'},{name:'GitHub',rev:2,status:'Enabled',id:'Ov23liSampleGitHub'}]
 if(s==='setup')Object.assign(provider(),{rev:0,status:'Not configured',id:''})
 if(s==='tested')provider().status='Tested · off'
 if(s==='enabled'||s==='replace')provider().status='Enabled'
 relay=s!=='empty';
 if(['replace','setup','mailEdit','empty'].includes(s))panel='edit'
 if(['accepted','rejected'].includes(s))result=s
 draw()
}
visit=i=>{
 if(!i){location.href='../platform-overview/index.html?layout=c'+(dark?'&dark':'');return}
 if(i>=3&&i<=4){collapsed=false;changeState(['providers','mail'][i-3]);return}
 baseVisit(i)
}
function toolbarF(){
 $('#study').hidden=q.has('clean')
 $('#study').innerHTML='<b>Platform configuration</b>'+gap+'<select aria-label="Review state" onchange="changeState(this.value)">'+Object.entries(scenarios).map(([k,v])=>'<option value="'+k+'" '+(state===k?'selected':'')+'>'+v+'</option>').join('')+'</select>'+btn(ic('sun')+(dark?'Light':'Dark'),'dark=!dark;draw()')
}
function pickF(i){selected=i;panel='';result='';draw()}
function showF(v){panel=v;draw()}
const tone=p=>p.status==='Enabled'?'good':p.status==='Untested'?'warn':''
const identity=p=>'<span class="markF '+p.name+'">'+(p.name==='Google'?'G':ic('git-branch',19))+'</span><b>'+p.name+'</b>'
function choiceF(p,j){
 return btn(identity(p)+gap+tag(p.status,tone(p))+ic(('chevron-down'),14),'pickF('+j+');'+(('')),'providerChoice '+(selected===j&&true?'selected':''))
}
function testF(){
 const p=provider(),on=p.status==='Enabled',ready=p.status==='Tested · off'
 return '<section>'+head('Sign-in test',p.rev?'<small>Revision '+p.rev+'</small>':'')+'<div class="pad">'+
 (p.rev?'<div class="steps">'+[['Client saved',true],['Sign-in verified',on||ready],['Enabled for workspaces',on]].map(([k,done])=>'<div>'+ic(done?'circle-check':'circle',16)+'<span class="'+(done?'good':'muted')+'">'+k+'</span></div>').join('')+'</div>':'')+
 '<p>'+(on?'Workspaces can offer '+p.name+' sign-in.':ready?'Sign-in succeeded. Turn this revision on when you are ready.':p.rev?'Sign in with '+p.name+' in a new window to verify this revision before enabling it.':'Save a client before testing sign-in.')+'</p>'+
 (p.rev?'<div class="buttons">'+command(ic('arrow-up-right',14)+' Test sign-in','testLogin()',!on&&!ready?'primary':'')+(on||ready?command(on?'Turn off':'Turn on','toggleF()',ready?'primary':''):'<button class="btn" disabled>Turn on</button>')+'</div>':'')+'</div></section>'
}
function testLogin(){dialogF('Test '+provider().name+' sign-in','The live console opens the provider in a new window. Simulate a successful sign-in for revision '+provider().rev+' here.','Simulate success',"if(provider().status!=='Enabled')provider().status='Tested · off';draw()")}
function toggleF(){const p=provider(),on=p.status==='Enabled';dialogF((on?'Turn off ':'Turn on ')+p.name+'?',on?'This removes the shared sign-in option from workspace login pages.':'Workspace sign-in policies still apply.',on?'Turn off':'Turn on',"provider().status='"+(on?'Tested · off':'Enabled')+"';draw()")}
function providerInfo(){
 const p=provider()
 return '<section>'+head(p.name+' OAuth client',command(p.rev?'Replace client':'Set up client',"showF('edit')"))+
 (p.rev?line('Client ID',code(p.id))+line('Client secret',ic('lock',14)+' Stored'):'')+
 '<div class="pad"><h3>Callback URL</h3><div class="url">'+code(callback(p))+btn(ic('copy',15),'copyF(this)','icon','Copy callback URL')+'</div><small>'+(selected?'Register an OAuth App in GitHub Developer settings. Use this URL as the authorization callback. Wyrd requests the public profile only.':'Create a Web application client in Google Cloud and add this authorized redirect URI. Use the openid, email and profile scopes.')+'</small></div></section>'
}
async function copyF(b){try{await navigator.clipboard.writeText(callback(provider()));b.innerHTML=ic('check')}catch{const range=document.createRange();range.selectNodeContents(b.previousElementSibling);getSelection().removeAllRanges();getSelection().addRange(range)}}
function providersF(){
 const list=providers.map(choiceF).join('')
 {}
 return '<div class="choices">'+list+'</div><div class="columns">'+providerInfo()+testF()+'</div>'
}
function mailInfo(){
 return '<section>'+head('SMTP relay',command(relay?'Replace relay':'Set up relay',"showF('edit')"))+(relay?
 line('Host',code(safeF(smtp[0])))+line('Port',code(safeF(smtp[1])))+line('Security',safeF(smtp[2]))+line('Sender',safeF(smtp[3]))+line('Username',code(safeF(smtp[4]||'None')))+line('Password',smtp[4]?ic('lock',14)+' Stored':'None'):
 '<div class="pad">No relay configured. Wyrd cannot send email.</div>')+'</section>'
}
function mailTest(){
 return '<section>'+head('Send test email')+'<div class="pad"><p>Send a message through the saved relay.</p>'+field('Recipient','<input type="email" value="'+safeF(recipient)+'" onchange="recipient=this.value">')+command(ic('at-sign',14)+' Send test email',"result='accepted';draw()",'primary')+
 (result==='accepted'?note('Relay accepted the message','Check the recipient’s inbox to confirm delivery.','good'):result==='rejected'?note('Relay refused the message','Check the relay configuration and recipient before trying again.','warn'):'')+'</div></section>'
}
function mailF(){
 return '<div class="columns">'+mailInfo()+(relay?((mailTest())):'')+'</div>'
}
function editF(){
 const p=provider(),mail=tab===4
 return '<div class="formF"><h2>'+(mail?(relay?'Replace relay':'Set up relay'):(p.rev?'Replace ':'Set up ')+p.name+' client')+'</h2>'+
 (mail?'<div class="fields">'+field('Host',textInput(safeF(smtp[0])))+field('Port',textInput(safeF(smtp[1])))+'</div>'+field('Security','<select><option>STARTTLS</option><option>TLS from first byte</option><option>None · trusted local network only</option></select>')+field('Sender address',textInput(safeF(smtp[3])))+field('Username',textInput(safeF(smtp[4])))+field('Password','<input type="password" readonly placeholder="Sample only">',relay?'Leave blank to keep the stored password. Changing the username requires a new password.':'Enter a password when using a username.')+(relay?'<label class="remove"><input type="checkbox"> Remove the stored username and password</label>':''):
 (p.rev?note('Saving turns off '+p.name+' sign-in','The replacement starts untested. Test and enable the new revision before workspace users can sign in through it again.','warn'):'')+
 field('Callback URL','<div class="url">'+code(callback(p))+btn(ic('copy',15),'copyF(this)','icon','Copy callback URL')+'</div>')+field('Client ID',textInput(p.id||'Ov23liExampleClient'))+field('Client secret','<input type="password" readonly placeholder="Sample only">','Stored securely and never shown again.'))+
 '<div class="buttons">'+command('Cancel',"showF('')")+command(mail?'Save relay':'Save client','saveF()','primary')+'</div><small>Simulated settings · Use sample values only</small></div>'
}
function saveF(){
 if(tab===3){const p=provider();p.rev++;p.status='Untested';p.id=$('.formF input').value.replace(/[^a-zA-Z0-9._-]/g,'');panel=('')}
 else{const f=$('.formF');smtp=[...f.querySelectorAll('input:not([type]),select')].map(x=>x.value);if(f.querySelector('input:checked'))smtp[4]='';relay=true;panel='';result=''}
 draw()
}
function dialogF(h,t,a,f){
 const d=$('#confirm')
 d.innerHTML='<h2>'+h+'</h2><p>'+t+'</p><div class="buttons">'+command('Cancel','closeDialog()')+command(a,'closeDialog();'+f,'primary')+'</div>';d.showModal()
}
draw=()=>{
 document.body.className='c variant'+variant+(dark?' dark':'')+(collapsed?' collapsed':'')
 toolbarF()
 const content=[providersF,mailF][tab-3]()
 const sub=['Google and GitHub sign-in for workspace users across this deployment.','Application email for invitations, sign-up codes and password resets.'][tab-3]
 const drawer=panel==='edit'?editF():panel==='provider'?providerInfo()+testF():panel==='test'?mailTest():''
 $('#root').innerHTML=navigation(tab)+'<main><header>'+btn(ic('panel-left',17),'collapsed=!collapsed;draw()','icon','Toggle navigation')+'Platform admin '+ic('chevron-right',13)+' <b>'+names[tab]+'</b></header><article><h1>'+names[tab]+'</h1><p>'+sub+'</p>'+content+'</article><footer>'+ic('shield-check',14)+' Platform admin'+gap+'Sample deployment · Simulated actions</footer></main>'+
 (drawer?'<div class="shade"></div><div class="drawer"><header>'+names[tab]+ic('chevron-right',14)+(tab===3?provider().name:'SMTP relay')+gap+btn(ic('x'),"showF('')",'icon','Close')+'</header><div class="inside">'+drawer+'</div></div>':'')
 if(tab===4&&panel==='edit')$('.formF select').value=smtp[2]
}
const example=q.get('state')||q.get('page');changeState(Object.hasOwn(scenarios,example)?example:'providers')
if(q.has('open'))showF(['provider','test'][tab-3])
