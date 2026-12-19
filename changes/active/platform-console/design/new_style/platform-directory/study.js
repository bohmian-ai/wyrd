// Offline directory study. Reuse the approved platform navigation and theme.
const initialLayout=layout,otherPage=visit
layout='c'
let workspaceDraft=['Cedar Labs','cedar-labs','casey@example.org']
let mode=initialLayout,admins=q.has('admins'),selected=-1,view='',term='',statusFilter='',notice='',pageIndex=0
const work=[
 ['Northstar','northstar','Active'],['Atlas Research','atlas-research','Active'],['Meridian Labs','meridian-labs','Provisioning'],['Fieldstone','fieldstone','Suspended'],['Kepler Robotics','kepler-robotics','Active'],['Orchard Health','orchard-health','Active'],['Cascade','cascade','Failed'],['Oak & Finch','oak-finch','Active'],['Solstice','solstice','Active'],['Wyrd System','wyrd-system','Active']]
const people=[['Maya Chen','Platform SSO','Active'],['Jordan Davis','Platform SSO','Active'],['Alex Kim','Platform SSO','Active'],['Samuel Ortiz','Password','Active'],['Nora Patel','Password','Suspended'],['Robin Ellis','Password','Active'],['Platform root','Root key','Active']]
const menu={list:'Directory',detail:'Selection',provision:'Create workspace',pending:'Invitation sent',offline:'Mail off',failed:'Mail failed',suspend:'Suspend workspace',resume:'Resume workspace',system:'Protected workspace',add:'Add admin',sso:'Register SSO',self:'Current admin',root:'Root key',blocked:'Last access refused',reset:'Set password'}
const rows=()=>admins?people:work
const current=()=>rows()[selected]
const title=()=>admins?'Admins':'Workspaces'
const esc=s=>String(s).replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('>','&gt;').replaceAll('"','&quot;')
const click=(t,f,c='btn')=>btn(t,f,c)
function start(s){
 if(!['detail','list'].includes(s))admins=['add','sso','self','root','blocked','reset'].includes(s)
 if(s==='blocked')people[6][2]='Active'
 state=s;term=statusFilter=notice='';pageIndex=0
 view=['detail','list','self','root','system'].includes(s)?'':s
 selected=({self:1,system:9,root:6,blocked:6,resume:3,reset:3})[s]??(s==='list'||['add','sso','provision','pending','offline','failed'].includes(s)?-1:0)
 if(['suspend','resume'].includes(s)&&selected<0)selected=0
 draw()
}
visit=i=>{
 if(!i){location.href='../platform-overview/index.html?layout=c'+(dark?'&dark':'');return}
 if(i<=2){admins=i===2;collapsed=false;start('list');return}
 otherPage(i)
}
const dot=s=>'<span class="labelD '+s+'">'+ic(({Active:'circle-check',Suspended:'pause',Provisioning:'clock',Failed:'circle-x'})[s],14)+s+'</span>'
const emblem=r=>'<span class="avatar '+(admins?'round':'')+'">'+(admins&&r!==people[6]?r[0].split(' ').map(w=>w[0]).join(''):ic(admins?'key-round':r===work[9]?'shield-check':'building-2',16))+'</span>'
const nameD=r=>emblem(r)+'<span><b>'+r[0]+'</b>'+(r===people[1]?' <em>You</em>':'')+(r===people[2]?'<small>Awaiting first sign-in</small>':'')+'</span>'
const actionD=r=>r===people[1]?'Sign out':r===work[9]||['Failed','Provisioning'].includes(r[2])?'':r[2]==='Active'?'Suspend':admins?'Restore':'Resume'
function manage(r,j){
 const a=actionD(r)
 return (admins&&r!==people[6]?click('Set password','openD('+j+",'reset')"):'')+(a?click(a,'openD('+j+",'"+a.toLowerCase()+"')",'btn '+(a==='Suspend'?'danger':'')):'')
}
function openD(j,v){selected=j;view=v;notice='';draw()}
function pick(j){openD(j===selected?-1:j,'')}
function detail(r,j){
 const root=r===people[6],self=r===people[1],sys=r===work[9]
 const text=admins?(root?'Emergency access for the CLI and API only. This key cannot sign in to the browser.':self?'This is your current platform session. You can sign out here.':r===people[2]?'The first matching SSO sign-in will link this identity.':r[2]==='Suspended'?'Restore this account to allow platform sign-in again.':'This account can administer the deployment. Workspace data access is separate.'):(sys?'Wyrd reserves this workspace for system operations. Suspension is unavailable.':({Active:'Suspending blocks workspace access and preserves data, grants and credentials.',Suspended:'Resuming restores access under the existing grants and credentials.',Provisioning:'Setup is in progress. Access changes are unavailable until the workspace is active.',Failed:'Provisioning did not complete. This workspace cannot be resumed.'})[r[2]])
 return '<section class="inspect"><div class="item">'+nameD(r)+gap+btn(ic('x'),'pick('+j+')','icon','Close details')+'</div><div class="props"><div>Status'+gap+dot(r[2])+'</div><div>'+(admins?'Sign-in method':'Workspace key')+gap+'<code>'+r[1]+'</code></div></div>'+
 (!admins&&r[2]==='Active'&&!sys?'<div class="resource">'+ic('gauge',17)+'<div><b>Resources</b><small>Usage and quota overrides</small></div>'+gap+(r===work[0]?'<a class="btn" href="../quota/index.html?layout=c'+(dark?'&dark':'')+'">Open '+ic('arrow-right',13)+'</a>':click('Open',"infoD('Resources','The resource study uses Northstar as its example.')"))+'</div>':'')+
 '<div class="access"><h3>'+(admins?'Platform access':'Workspace access')+'</h3><p>'+text+'</p><div>'+manage(r,j)+'</div></div></section>'
}
function tableD(){
 const filtered=rows().map((r,j)=>({r,j})).filter(({r,j})=>(state!=='blocked'||j===6)&&(!statusFilter||r[2]===statusFilter)&&r.slice(0,2).join(' ').toLowerCase().includes(term.toLowerCase()))
 const isCompact=selected>=0
 const list=filtered.map(({r,j})=>'<div class="lineD '+(j===selected?'chosen':'')+'">'+btn(nameD(r),'pick('+j+')','identity')+'<span class="secondary">'+r[1]+'</span>'+dot(r[2])+((btn(ic(false&&selected===j?'chevron-down':'chevron-right',15),'pick('+j+')','icon','Inspect '+r[0])))+'</div>'+(false&&j===selected?detail(r,j):'')).join('')
 return '<div class="split '+(isCompact?'splitOn':'')+'"><div class="records"><div class="lineD headings"><span>'+(admins?'Administrator':'Workspace')+'</span><span class="secondary">'+(admins?'Sign-in method':'Key')+'</span><span>Status</span><span>'+((''))+'</span></div>'+(list||'<p>No matching entries.</p>')+'<div class="endD">'+filtered.length+' shown'+gap+'Newest first</div></div>'+(selected>=0&&true?detail(current(),selected):'')+'</div>'
}
function filterD(){
 term=$('#findD').value;statusFilter=$('#statusD').value;selected=-1;$('#resultsD').innerHTML=tableD()
}
function fieldsD(){
 const pwd='<label>Initial password<input type="password" placeholder="15–128 characters" autocomplete="new-password" readonly></label>'
 const add=view==='add'||view==='sso'
 if(view==='provision')return '<h2>Create workspace</h2><p>Invite the first administrator to finish setup.</p><label>Workspace name<input value="Cedar Labs"></label><label>Workspace key<input value="cedar-labs"></label><label>First administrator’s email<input type="email" value="casey@example.org"></label><small>This person will administer only the new workspace. Your platform account stays separate.</small>'
 if(add)return '<h2>Add platform admin</h2><p>This grants deployment-wide administration.</p><label>Name<input value="Taylor Park"></label><label>Sign-in method<select onchange="view=this.value;draw()"><option value="sso">Platform SSO</option><option value="add" '+(view==='add'?'selected':'')+'>Password</option></select></label>'+(view==='sso'?'<label>Matching claim value<input value="taylor@example.org"></label><small>Use the value expected by the platform identity provider. The first matching login links the account.</small>':pwd+'<small>The account and password are saved together. Share the initial password securely.</small>')
 return '<h2>Set password</h2><p>Replace the platform password for '+current()[0]+'. Sessions using the previous password will end.</p>'+pwd.replace('Initial','New')
}
function overlayD(){
 if(!view)return ''
 const delivery=['pending','offline','failed'].includes(view),create=view==='provision'
 const heading={pending:'Invitation accepted by mail relay',offline:'Invitation ready',failed:'Mail relay declined the invitation'}
 return '<div class="shade"></div><div class="drawer"><header>'+title()+ic('chevron-right',14)+' '+(delivery?'Invitation':create?'New workspace':view==='reset'?'Password':'New admin')+gap+btn(ic('x'),'closeD()','icon','Close')+'</header><div class="formD">'+
 (delivery?'<h2>'+heading[view]+'</h2><p>'+esc(workspaceDraft[0])+' · '+esc(workspaceDraft[1])+'</p><div class="notice">'+ic('clock')+'Awaiting first administrator</div><b>'+esc(workspaceDraft[2])+'</b><p>'+({pending:'The workspace activates when the recipient finishes setup. Relay acceptance does not confirm inbox delivery.',offline:'Mail is off. Share the one-time setup link securely with the intended recipient.',failed:'The invitation is still pending. Check the relay, then resend the invitation.'})[view]+'</p>'+(view==='pending'?'':click(view==='offline'?'Copy setup link':'Resend invitation',view==='offline'?"infoD('Preview only','No real link was copied.')":"view='pending';draw()",'btn primary'))+click('Done','closeD()'):fieldsD()+'<div class="actions">'+click('Cancel','closeD()')+gap+click(create?'Create and invite':view==='reset'?'Save password':view==='sso'?'Register admin':'Create admin','previewD()','btn primary')+'</div>')+'<small>Design preview · Sample values only</small></div></div>'
}
function previewD(){if(view==='provision'){workspaceDraft=[...document.querySelectorAll('.formD input')].map(x=>x.value);view='pending';draw()}else infoD('Preview only','This study does not save credentials or grant access.')}
function closeD(){closeDialog();view='';draw()}
function infoD(h,p){
 const d=$('#confirm');d.innerHTML='<h2>'+h+'</h2><p>'+p+'</p>'+click('Close','closeDialog()');d.showModal()
}
function guardD(){
 const r=current(),a=actionD(r)
 if(view==='blocked'){infoD('Cannot suspend this administrator','This change would leave the deployment without administrative access. Set up another working administrator first.');view='';return}
 if(a==='Sign out'){view='';infoD('Sign out','The preview keeps your sample session open.');return}
 const d=$('#confirm')
 d.innerHTML='<h2>'+a+' '+r[0]+'?</h2><p>'+(admins?(a==='Suspend'?'This account will lose platform access.':'This account will regain platform access.'):(a==='Suspend'?'This blocks access to '+r[1]+'. Data, grants and credentials are preserved.':'This restores workspace access with the existing grants and credentials.'))+'</p><div class="actions">'+click('Cancel','closeD()')+gap+click(a,'applyD()','btn '+(a==='Suspend'?'red':'primary'))+'</div>'
 d.showModal()
}
function applyD(){closeDialog();if(state==='blocked'){view='blocked';draw();return}current()[2]=current()[2]==='Active'?'Suspended':'Active';notice=current()[0]+' is now '+current()[2].toLowerCase()+'.';view='';statusFilter='';draw()}
draw=()=>{
 document.body.className='c mode'+mode+(dark?' dark':'')+(collapsed?' collapsed':'')
 $('#study').hidden=q.has('clean')
 $('#study').innerHTML='<b>Platform directories</b>'+gap+'<select aria-label="Scenarios" onchange="start(this.value)">'+Object.entries(menu).map(([k,n])=>'<option value="'+k+'" '+(k===state?'selected':'')+'>'+n+'</option>').join('')+'</select>'+click(ic('sun'),'dark=!dark;draw()','icon')
 const modal=['suspend','resume','restore','sign out','blocked'].includes(view)
 $('#root').innerHTML=navigation(admins?2:1)+'<main><header>'+btn(ic('panel-left',17),'collapsed=!collapsed;draw()','icon','Toggle navigation')+'Platform admin '+ic('chevron-right',13)+' <b>'+title()+'</b></header><article><div class="item"><h1>'+title()+'</h1>'+gap+click(ic('plus',15)+(admins?'Add admin':'Create workspace'),"start('"+(admins?'sso':'provision')+"')",'btn primary')+'</div><p>'+(admins?'Manage who can administer this deployment.':'Manage access and resources across this deployment.')+'</p>'+
 '<div class="tools"><label>'+ic('search',15)+'<input id="findD" type="search" placeholder="Search '+title().toLowerCase()+'…" aria-label="Search directory" oninput="filterD()" value="'+esc(term)+'"></label><select aria-label="Filter by status" onchange="filterD()" id="statusD"><option value="">All statuses</option>'+[...new Set(rows().map(r=>r[2]))].map(s=>'<option '+(statusFilter===s?'selected':'')+'>'+s+'</option>').join('')+'</select>'+gap+'</div>'+(notice?'<p class="good">'+notice+'</p>':'')+'<div id="resultsD">'+tableD()+'</div></article><footer>'+ic('shield-check',14)+' Platform admin'+gap+'Sample deployment · Proposed workflow</footer></main>'+(modal?'':overlayD())
 if(modal)guardD()
}
$('#confirm').oncancel=()=>{view=''}
start(q.get('state')||(('detail')))
