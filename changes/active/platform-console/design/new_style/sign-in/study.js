// Offline review only. No secret entry or identity provider traffic.
window.signStudy=(()=>{
let mode='c',required=q.has('required'),step=Number(q.get('step')),live=!step&&!q.has('empty')
const btn=(text,cmd,c='btn')=>action(text,'signStudy.'+cmd,c)
const refresh=()=>settingsStudy.go(5)
function toolbar(){
 $('#study').innerHTML='<b>Sign-in</b>'+space+btn('Setup','setup(1)','choice')+btn('Optional','policy(false)','choice')+btn('Required','policy(true)','choice')+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
}
const row=(glyph,name,detail,extra='')=>'<div class="siRow">'+(glyph==='globe'?'<b class="gSI">G</b>':icon(glyph==='github'?'git-branch':glyph,17))+'<div><b>'+name+'</b><p>'+detail+'</p></div>'+space+extra+'</div>'
const status=(on,label)=>'<span class="siStatus '+(on?'yes':'')+'">'+icon(on?'circle-check':'minus',14)+label+'</span>'
const section=(name,body,extra='')=>'<section><div class="headingS"><h2>'+name+'</h2>'+space+extra+'</div>'+body+'</section>'
function content(){
 const company=row('building-2','Company SSO',live?'login.northstar.example · OpenID Connect':step?'Setup in progress':'Connect your identity provider',live?status(true,'Active')+btn('Details','modal("details")'):btn(step?'Continue':'Set up','setup('+(step||1)+')','btn primary'))
 const methods=[['key-round','Password','Email and password'],['globe','Google','Google account'],['github','GitHub','GitHub account']].map(([g,n,d])=>row(g,n,required?'Blocked by workspace policy':d,status(!required,required?'Off':'Available'))).join('')
 const policy=section('Workspace policy',row('shield-check','Require company SSO',required?'Members must sign in through your company.':live?'Optional · Members can use any available method.':'Set up and test a company connection first.',live?btn(required?'Allow other methods':'Require SSO','modal("confirm")'):'<small>Requires active SSO</small>')+(live&&!required?'<div class="siWarn">'+icon('triangle-alert',17)+'<div><b>3 people could lose access</b><p>They haven’t linked a company identity. A matching email address won’t link their accounts.</p></div>'+space+'<a href="../people/index.html">Review people '+icon('arrow-up-right',14)+'</a></div>':''))
 const risk=live?'<details><summary>Connection management</summary>'+row('power','Deactivate company SSO',required?'Turn off the requirement first.':'Ends existing company sessions.',required?'':btn('Deactivate','modal("deactivate")','btn risk'))+row('trash-2','Remove connection','Deletes the connection and its client secret.',btn('Remove','modal("remove")','btn risk'))+'</details>':''
 const main=((section('Sign-in methods',company+methods,'<small>Northstar</small>')+policy))
 return '<div class="si '+mode+'"><div class="siTitle"><h1>Sign-in</h1><p>'+ (required?'Northstar requires company SSO.':'Manage how people sign in to Northstar.')+'</p></div>'+(step?wizard():main+risk)+'<dialog id="siDialog"></dialog></div>'
}
function wizard(){
 const names=['Register','Connection','Test sign-in','Activate']
 const field=(n,v)=>'<label>'+n+'<code>'+v+'</code></label>'
 const body=[
 '<p>Register Wyrd as an OpenID Connect application with your identity provider. Use the redirect URI supplied by this deployment.</p>'+field('Redirect URI','https://wyrd.example/…/callback'),
 field('Issuer URL','https://login.northstar.example')+field('Client ID','northstar-console')+field('Client secret','••••••••••••')+'<details open><summary>Claims and group roles</summary>'+field('Client authentication','SecretBasic')+field('Email claim','email')+field('Groups claim','groups')+field('Group → roles','engineering = reviewer')+'</details>',
 row('building-2','login.northstar.example','Client ID · northstar-console',status(false,'Not tested'))+'<p>Sign in at your provider to verify these details. The test does not create a Wyrd session.</p>',
 row('building-2','login.northstar.example','Client ID · northstar-console',status(true,'Test passed'))+field('Recovery API key','••••••••••••')+'<p>Use a Northstar service account key with permission to manage sign-in. Wyrd checks it and discards it.</p><p>Activation adds company SSO. Other sign-in methods stay available.</p>'
 ][step-1]
 return section('Set up company SSO','<div class="siSteps">'+names.map((n,i)=>'<span class="'+(i+1===step?'now':'')+'">'+(i+1)+'　'+n+'</span>').join('')+'</div><div class="siForm">'+body+'<div class="siEnd">'+btn('Close','setup(0)')+space+(step>1?btn(step>2?'Edit details':'Back','setup('+(step>2?2:1)+')'):'')+btn(['I’ve registered it','Save details','Test sign-in','Activate company SSO'][step-1],step===4?'policy(false)':'setup('+(step+1)+')','btn primary')+'</div></div>','<small>Sample walkthrough</small>')
}
function modal(type){
 const d=$('#siDialog'),confirm=type==='confirm',info=type==='details'
 const title=info?'Company SSO':confirm?(required?'Allow other sign-in methods?':'Require company SSO?'):type==='remove'?'Remove company SSO?':'Deactivate company SSO?'
 const message=info?row('building-2','login.northstar.example','OpenID Connect',status(true,'Active'))+row('key-round','Client ID','northstar-console')+row('users','Group mapping','engineering → reviewer'):confirm?(required?'<p>Available password and social methods will work again. Previously ended sessions stay closed.</p>':'<div class="siWarn">'+icon('triangle-alert',16)+'<b>3 people will lose access to Northstar.</b></div><p>Password, Google and GitHub sign-in will stop. Existing sessions using these methods will end. API keys are unaffected.</p><p>If the provider goes offline, other methods stay blocked.</p>')+'<p>You must have signed in through company SSO within the last five minutes.</p><label><input type="checkbox" onchange="this.closest(\'dialog\').querySelector(\'.approve\').disabled=!this.checked"> '+(required?'I understand other methods will be available.':'I understand that 3 people will lose access.')+'</label>':'<p>Company sessions end immediately. '+(type==='remove'?'The connection and its client secret will be deleted. ':'')+(required?'Company SSO remains required. Members will be unable to sign in.':'')+'</p>'
 d.innerHTML='<h2>'+title+'</h2>'+message+'<div class="siEnd">'+space+btn(info?'Done':'Cancel','close()')+(info?'':btn(title.slice(0,-1),confirm?'policy('+!required+')':'close()','btn approve '+(required&&confirm?'primary':'dangerSI')))+'</div>'
 if(confirm)d.querySelector('.approve').disabled=true
 d.showModal()
}
return {content,toolbar,modal,close:()=>$('#siDialog').close(),setup:n=>{step=n;live=false;required=false;refresh()},policy:v=>{step=0;live=true;required=v;refresh()}}
})()
window.addEventListener('load',()=>{if(q.has('confirm'))signStudy.modal('confirm')})
