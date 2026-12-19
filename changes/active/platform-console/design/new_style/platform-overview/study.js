// Offline layout study. All settings and outcomes are illustrative.
const q=new URLSearchParams(location.search),$=s=>document.querySelector(s)
const names=['Overview','Workspaces','Admins','Sign-in providers','Mail','Performance']
const glyphs=['layout-grid','building-2','shield-check','fingerprint','at-sign','activity']
const examples={overview:'Configured',mail:'Mail missing',private:'Self-hosted example',edit:'Edit settings',challenge:'Turnstile',reauth:'Confirm identity',empty:'First setup'}
let layout='c',dark=q.has('dark'),state=q.get('state')||'overview',data,draft,editing,collapsed=false,saved=false
const ic=(n,s=16)=>'<svg width="'+s+'" height="'+s+'" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">'+ICONS[n]+'</svg>'
const brand='<div class="brand"><svg width="28" height="28" viewBox="0 0 100 100" aria-label="Wyrd"><path d="M42 92H30L6 8H22Z M58 92H70L94 8H78Z" fill="#fffcf8"/><path d="M44 8h12v84H44z" fill="#c5e557"/></svg><strong>Wyrd</strong><span>Platform admin</span></div>'
const gap='<i></i>'
const btn=(s,f,c='',title='')=>'<button class="'+c+'" onclick="'+f+'" '+(title?'aria-label="'+title+'" title="'+title+'"':'')+'>'+s+'</button>'
function init(s){
 state=s;saved=false
 const empty=s==='empty',privateMode=s==='private'
 data={count:empty?0:privateMode?1:128,providers:empty||privateMode?0:2,mail:!empty&&s!=='mail',signup:!empty&&!privateMode,password:true,cap:3,challenge:!empty&&!privateMode}
 draft={...data};editing=['edit','challenge','reauth'].includes(s)
 if(editing)draft.cap=5
 if(s==='edit')draft.challenge=false
 draw()
 if(s==='reauth')showProof(q.get('s') || 'prompt')
}
function navigation(current=0){
 const links=names.map((n,i)=>((({1:'Administration',3:'Configuration',5:'Operations'}[i]?'<h4>'+({1:'Administration',3:'Configuration',5:'Operations'}[i])+'</h4>':'')))+btn(ic(glyphs[i])+n,'visit('+i+')',i===current?'active':'')).join('')
 return '<aside>'+brand+btn(ic('x'),'collapsed=false;draw()','closeNav','Close navigation')+'<nav>'+links+'</nav><div class="profile"><b>JD</b><div>Jordan Davis<small>Platform admin</small></div>'+gap+btn(ic('sun'),'dark=!dark;draw()','icon','Change theme')+btn(ic('arrow-right'),'visit(6)','icon','Sign out')+'</div></aside>'
}
function visit(i){
 if(i===5){location.href='../platform-performance/index.html'+(dark?'?dark':'');return}
 if(i>=3&&i<=4){location.href='../platform-config/index.html?layout=c&page='+['providers','mail'][i-3]+(dark?'&dark':'');return}
 if(!i){collapsed=false;draw();return}
 if(i<=2){location.href='../platform-directory/index.html?layout=c'+(i===2?'&admins':'')+(dark?'&dark':'');return}
 const d=$('#confirm')
 d.innerHTML='<h2>'+(names[i]||'Sign out')+'</h2><p>This study covers the overview and navigation only.</p>'+ (i===1?'<a href="../quota/index.html?layout=c">Open the workspace resources study ↗</a>':'')+btn('Back to overview','closeDialog()','btn')
 d.showModal()
}
function summary(){
 const cells=[[1,'Active workspaces',data.count],[3,'Sign-in providers',data.providers+' <em>of 2 enabled</em>'],[4,'Mail relay',data.mail?'Configured':'Not configured']]
 return '<div class="stats">'+cells.map(([i,k,v])=>btn('<span>'+ic(glyphs[i],17)+k+'</span><strong class="'+(i===4?(data.mail?'good':'warn'):'')+'">'+(i===4?ic(data.mail?'circle-check':'triangle-alert',19):'')+v+'</strong>'+ic('chevron-right'),'visit('+i+')')).join('')+'</div>'
}
const fields=[['signup','Allow new workspaces','People can create a workspace from the sign-in page.'],['cap','Workspaces per person','Failed sign-ups count toward this limit. Admin-created workspaces are excluded.'],['password','Password sign-in','Offer username and password on every workspace’s sign-in page.'],['challenge','Human challenge','Require Cloudflare Turnstile when creating a workspace in a browser.']]
function settings(edit){
 const v=edit?draft:data
 return '<section class="settings"><div class="sectionTitle"><h2>Sign-in and sign-up</h2>'+gap+(!edit&&true?btn(ic('sliders-horizontal',14)+' Edit settings','editing=true;draw()','btn'):'')+'</div>'+
 fields.map(([k,n,h])=>'<div class="entry"><div><b>'+n+'</b><small>'+h+'</small></div>'+gap+(edit?(k==='cap'?'<input type="number" aria-label="'+n+'" min="1" max="65535" value="'+v.cap+'" oninput="draft.cap=this.valueAsNumber">':'<button role="switch" aria-checked="'+v[k]+'" aria-label="'+n+'" onclick="draft.'+k+'=!draft.'+k+';draw()"><u></u></button>'):k==='cap'?'<strong>'+v.cap+'</strong>':'<span class="pill '+(v[k]?'on':'')+'">'+ic(v[k]?'check':'minus',13)+(v[k]?'On':'Off')+'</span>')+'</div>').join('')+
 (edit&&v.challenge?'<div class="keys"><label>Site key<input value="'+(data.challenge?'0x4…example':'')+'" id="site"></label><label>Secret key<input type="password" id="secret" autocomplete="off" placeholder="'+(data.challenge?'Leave blank to keep stored secret':'Required')+'"></label></div>':'')+
 (edit?'<div class="actions"><small id="hint">Changes apply across this deployment.</small>'+gap+btn('Cancel','cancelEdit()','btn')+btn('Save settings','confirmChange()','btn primary')+'</div>':'')+'</section>'
}
function paths(){
 const email=data.signup&&data.password&&data.mail,provider=data.signup&&!!data.providers
 return '<section class="paths"><h2>Workspace creation</h2>'+[['Email',email,!data.signup?'Self-service sign-up is off.':!data.mail?'Configure a mail relay to send verification emails.':!data.password?'Requires password sign-in.':'Password sign-in and mail are configured.'],['Sign-in provider',provider,!data.signup?'Self-service sign-up is off.':!data.providers?'Enable at least one provider.':data.providers+' providers enabled.']].map(([n,on,h],j)=>'<div class="path"><div>'+ic(j?'fingerprint':'at-sign')+'<b>'+n+'</b>'+gap+'<span class="'+(on?'good':'muted')+'">'+(on?'Enabled':'Unavailable')+'</span></div><small>'+h+'</small>'+btn((j?'Manage providers':'Manage mail')+ic('arrow-right',14),'visit('+(j?3:4)+')','link')+'</div>').join('')+'</section>'
}
function draw(){
 document.body.className=layout+(dark?' dark':'')+(collapsed?' collapsed':'')
 $('#study').hidden=q.has('clean')
 $('#study').innerHTML='<b>Platform admin</b>'+gap+'<select aria-label="Scenario" onchange="init(this.value)">'+Object.entries(examples).map(([k,v])=>'<option value="'+k+'" '+(state===k?'selected':'')+'>'+v+'</option>').join('')+'</select>'+btn(ic('sun')+(dark?'Light':'Dark'),'dark=!dark;draw()') 
 $('#root').innerHTML=navigation()+'<main><header>'+((btn(ic('panel-left',17),'collapsed=!collapsed;draw()','icon','Toggle navigation')))+'Platform admin '+ic('chevron-right',13)+' <b>Overview</b></header><article><h1>Overview</h1><p>Deployment-wide access and configuration</p>'+summary()+
 (!data.mail?'<div class="notice">'+ic('triangle-alert')+'No mail relay configured. Wyrd cannot send email.'+gap+btn('Configure mail '+ic('arrow-right',14),'visit(4)','link')+'</div>':'')+(saved?'<p class="good">Settings saved in this preview.</p>':'')+
 '<div class="columns">'+settings(false)+((paths()))+'</div></article><footer>'+ic('shield-check',14)+' Platform admin'+gap+'Sample deployment</footer></main>'+
 (editing&&true?'<div class="shade"></div><div class="drawer"><header>Overview '+ic('chevron-right',14)+' Edit settings'+gap+btn(ic('x'),'cancelEdit()','icon','Close')+'</header>'+settings(true)+'</div>':'')
}
function cancelEdit(){draft={...data};editing=false;saved=false;draw()}
function closeDialog(){$('#confirm').close()}
function confirmChange(){
 if(!Number.isInteger(draft.cap)||draft.cap<1||draft.cap>65535||draft.challenge&&(!$('#site').value.trim()||!data.challenge&&!$('#secret').value)){$('#hint').textContent='Check the limit and required keys.';return}
 showProof('prompt')
}
function showProof(step) {
  const dialog = $('#confirm')
  const password = q.get('m') === 'password'
  const changes = fields.filter(([key]) => draft[key] !== data[key])
  const summary = changes.length === 1 && changes[0][0] === 'cap'
    ? 'This changes the workspace limit per person from <b>' + data.cap + '</b> to <b>' + draft.cap + '</b> across this deployment.'
    : 'This saves sign-in and sign-up settings across this deployment.'
  const errors = {
    blocked: 'The sign-in window was blocked. Allow pop-ups for this site and try again.',
    mismatch: 'Sign in as Jordan Davis to continue. No settings changed.',
    invalid: 'Password not accepted. Try again.'
  }
  const error = Object.hasOwn(errors, step) ? '<p class="warning">' + errors[step] + '</p>' : ''
  const proof = password
    ? '<label>Platform password<input readonly type="password" value="sample-only"></label>'
    : '<p>Sign in again with platform SSO in a new window. Once confirmed, Wyrd will save this change.</p>'
  const waiting = step === 'waiting'
  const action = waiting
    ? '<button disabled class="btn primary">Waiting for SSO…</button>'
    : btn(password ? 'Confirm and save' : 'Sign in with SSO',
          password || window === parent ? 'save()' : "showProof('waiting')", 'btn primary')
  dialog.className = 'proof'
  dialog.dataset.step = step
  dialog.innerHTML = '<h2>Confirm and save settings</h2>' +
    '<div class="who"><span>JD</span><b>Jordan Davis</b> · Platform admin</div>' +
    '<p>' + summary + '</p>' + error + proof +
    '<div class="actions">' + gap + btn('Cancel', 'closeDialog()', 'btn') + action + '</div>'
  if (!dialog.open) dialog.showModal()
}
window.addEventListener('message', event => {
  const dialog = $('#confirm')
  if (event.source === parent && event.data === 'complete' && dialog.open &&
      dialog.dataset.step === 'waiting' && editing) save()
})
function save(){data={...draft};closeDialog();editing=false;saved=true;draw()}
if(!document.body.hasAttribute('data-directory'))init(state)
