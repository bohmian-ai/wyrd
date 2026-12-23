// Fictional, local Account screens. No credentials are accepted or generated.
window.accountStudy=(()=>{
let layout='c',tab=q.has('keys')?1:0,sso=q.has('sso'),empty=q.has('empty')
const sample=[
 ['local-dev','7b2a','cards:read, executions:read','Dec 14, 2026','Jan 13, 2027','Today, 13:42','Active'],
 ['analysis','af31','bifrost_query:read','Dec 1, 2026','Mar 1, 2027','Dec 16, 2026','Active'],
 ['registry-export','458d','cards:read','Oct 12, 2026','Nov 11, 2026','Oct 31, 2026','Expired'],
 ['metrics-notebook','2e40','usage:read','Sep 8, 2026','Dec 7, 2026','Sep 14, 2026','Revoked']]
const btn=(label,cmd,c='btn')=>action(label,'accountStudy.'+cmd,c)
const open=(s,k,c)=>btn(s,"show('"+k+"')",c)
const box=(ic,name,body,extra='')=>'<section><div class="headingS">'+icon(ic,16)+'<h2>'+name+'</h2>'+space+extra+'</div>'+body+'</section>'
const row=(name,desc,control)=>'<div class="lineA"><div><b>'+name+'</b><small>'+desc+'</small></div>'+space+control+'</div>'
function toolbar(){
 $('#study').innerHTML='<b>Account</b>'+space+btn(sso?'Password example':'SSO example','sso()','choice')+btn(empty?'Restore keys':'No keys','empty()','choice')+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
}
function content(){
 const identity='<div class="idA"><span class="avatarA">JD</span><div><h1>Jane Doe</h1><small>jane@example.org</small></div>'+space+'<div class="methodA"><small>Signed in to Northstar</small><b>'+icon('fingerprint',15)+(sso?'Single sign-on':'Password')+'</b></div></div>'
 const sign=box('shield-check','Sign-in',sso?row('Company sign-in','Your name updates each time you sign in.','<span>Single sign-on</span>'):row('Password','Changing it ends all sessions using this password.',open('Change password','password'))+row('Recovery email','Verify an address for password resets.',open('Set recovery email','recovery')))
 const session=box('user','Session',(!sso?row('Workspace','Northstar · 2 signed-in workspaces',open('Switch workspace '+down,'switch')):'')+row('Sign out','End this session in Northstar.',open('Sign out','logout')))
 const keys=box('key-round','Personal API keys',empty?'<p class="emptyS">You have no personal API keys in Northstar.</p>':'<div class="tableA"><table><thead><tr>'+['Name / prefix','Permissions','Created','Expires','Last used','Status',''].map(n=>'<th>'+n+'</th>').join('')+'</tr></thead><tbody>'+sample.map(([n,p,perms,created,expires,used,state],i)=>'<tr><td><b>'+n+'</b><code>'+p+'…</code></td><td>'+perms.split(', ').map(v=>'<code>'+v+'</code>').join('')+'</td><td>'+created+'</td><td>'+expires+'</td><td>'+used+'</td><td><span class="stateA '+state+'">'+icon(state==='Active'?'circle-check':state==='Expired'?'clock':'circle-x',14)+state+'</span></td><td>'+(state==='Revoked'?'':open('Revoke','revoke'+i,'revokeA'))+'</td></tr>').join('')+'</tbody></table></div>',open(icon('plus',15)+'Create key','create','btn primary'))
 const tabs='<div class="tabsA">'+['Sign-in & session','Personal API keys'].map((s,i)=>btn(s,'tab('+i+')',i===tab?'selectedA':'')).join('')+'</div>'
 return '<div class="accountA type-'+layout+'">'+identity+((('<div class="pairA">'+sign+session+'</div>'+keys)))+'<dialog id="dialogA"></dialog></div>'
}
function show(k){
 const d=$('#dialogA'),cancel=btn('Cancel','close()'),end=(label,cmd)=>'<div class="endA">'+space+cancel+btn(label,cmd,'btn primary')+'</div>'
 let title='',body=''
 if(k==='create'){
  title='Create personal API key'
  body='<p>Northstar · Jane Doe</p><div class="fieldsA"><label>Name<input value="local-dev-preview" maxlength="64"></label><label>Expires in days<input type="number" value="30" min="1" max="365"></label></div><b>Permissions</b><p>Select at least one. This key can only use permissions you still have.</p><div class="checksA">'+['cards:read','executions:read','bifrost_query:read','usage:read'].map((v,i)=>'<label><input type="checkbox" '+(i<2?'checked':'')+'><code>'+v+'</code></label>').join('')+'</div><p>Requires a sign-in within the last five minutes. The key is shown once.</p><small id="issueA"></small>'+end('Create key','issue()')
 }else if(k==='issued'){
  title='Copy your key now'
  body='<p>After you close this window, only the prefix will be visible.</p><code class="demoA">EXAMPLE-ONLY · No credential generated</code>'+btn('Done','close()','btn primary')
 }else if(k==='switch'){
  title='Switch workspace'
  body='<p>Workspaces signed in on this browser</p>'+row('Northstar','Signed in','Current')+row('Research','Signed in',open('Switch →','destination'))
 }else if(['recovery','pending','recent','expired','verified','code'].includes(k)){
  const s=k==='recovery'?'start':k
  const sampleAddress='jane@northstar.dev'
  const button=(label,target,kind='btn')=>target==='account'?btn(label,'close()',kind):open(label,target==='start'?'recovery':target,kind)
  const actions=(left,right)=>'<div class="endA">'+left+space+right+'</div>'
 const edit=button('Change address','start','subtle')
 const verify=button('Verify email','verified','btn primary')
 const field='<label>Code from email<input readonly value="Sample code" aria-label="Sample code"></label>'
 const check='<p>Open the link in <b>this browser</b> within 15 minutes.</p>'
 const sent='<div class="addr">'+icon('at-sign',17)+sampleAddress+'</div>'
 title='Check your email'
 if(s==='start'){
 title='Set recovery email'
 body='<p>Use this address to find your workspaces and receive password reset codes for Northstar.</p><label>Recovery email<input readonly value="'+sampleAddress+'"></label><p>If you already have a recovery address, we’ll notify it when you verify this one.</p>'+actions(button('Cancel','account'),button('Send verification link','pending','btn primary'))
 }else if(s==='recent'){
 title='Sign in again'
 body='<p>To set a recovery email for Northstar, sign in again and request a link within five minutes.</p>'+actions(button('Cancel','account'),button('Sign in again','start','btn primary'))
 }else if(s==='expired'){
 title='We couldn’t verify this email'
 body='<p>The link may have expired or opened in a different browser. Your recovery email hasn’t changed.</p><p>Try the original browser or request a new link here.</p>'+actions(button('Back to account','account'),button('Start again','start','btn primary'))
 }else if(s==='verified'){
 title='Recovery email verified'
 body='<p>You can now use this address to find Northstar and receive password reset codes for this account.</p><p>If you replaced a recovery email, we notified the previous address.</p>'+actions('',button('Back to account','account','btn primary'))
 }else if(s==='code'){
 title='Verify your recovery email'
 body=sent+'<p>Paste the code here within 15 minutes. You can also open the email link in this browser.</p>'+field+actions(button('Back','pending','subtle'),verify)
 }else{
 body=sent+check+'<p>Reading email on another device? Choose Enter code to paste the code from your email.</p>'+actions(edit,button('Enter code','code'))
  }
 }else if(k==='password'){
  title='Change password'
  body='<p>Changing your password signs you out everywhere you use it.</p><label>Current password<input disabled placeholder="••••••••••"></label><label>New password<input disabled placeholder="••••••••••"></label><p>Fields are disabled in this preview.</p>'+btn('Close','close()')
 }else if(k.startsWith('revoke')){
  const i=Number(k.slice(6))
  title='Revoke '+sample[i][0]+'?'
  body='<p>Clients using this key will no longer be able to authenticate with it.</p>'+end('Revoke key','revoke('+i+')')
 }else{
  title={logout:'Sign out of Northstar',destination:'Research · Home'}[k]
  body='<p>'+({logout:'This would end your Northstar session. The preview keeps you signed in.',destination:'A valid session opens Research Home in this tab. Your other tabs remain in Northstar.'})[k]+'</p>'+btn('Close','close()')
 }
 d.innerHTML='<div class="lineA"><h2>'+title+'</h2>'+space+action(icon('x',16),'accountStudy.close()','sq','Close')+'</div><div class="bodyA">'+body+'</div>'
 if(!d.open)d.showModal()
}
const refresh=()=>settingsStudy.go(0)
return {toolbar,content,show,close:()=>$('#dialogA').close(),tab:i=>{tab=i;refresh()},sso:()=>{sso=!sso;refresh()},empty:()=>{empty=!empty;tab=1;refresh()},revoke:i=>{sample[i][6]='Revoked';refresh()},issue:()=>{const fields=$('#dialogA').querySelectorAll('.fieldsA input');if(!fields[0].value.trim()||!fields[1].value||!fields[1].checkValidity()||!$('#dialogA input:checked')){$('#issueA').textContent='Enter a name, 1–365 days and at least one permission.';return}show('issued')}}
})()
window.addEventListener('load',()=>{for(const k of ['create','switch','recovery','pending','recent','expired','verified','code','issued'])if(q.has(k))accountStudy.show(k)})
