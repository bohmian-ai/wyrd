// Local design fixtures. No account actions, emails or invitation links leave this page.
window.peopleStudy=(()=>{
const names=['Alex Rivera','Amina Shah','Cam Morgan','Dani Chen','Eli Brooks','Eva Santos','Finn Reed','Hana Lee','Ian Ellis','Jane Doe','Kai Park','Leah Thomas','Mo Green','Noor Lewis']
const people=names.map((name,i)=>({name,email:name.toLowerCase().replace(' ','.')+'@example.org',method:['Company SSO','GitHub','Company SSO','Password','Google'][i%5],suspended:[6,12].includes(i),roles:[[['viewer','analyst','reviewer','viewer'][i%4],'Whole workspace','Direct']],keys:[]}))
people[2].roles=[['viewer','Whole workspace','Company sign-in'],['reviewer','Repository / support-api · All versions','Direct'],['analyst','Bifrost schema / traces','Group · Platform']]
people[2].keys=[['4f72','Created Dec 10 · Used today'],['7aa1','Created Nov 28 · Never used']]
let invites=[['mira@example.org','viewer','Not delivered','Dec 18, 09:20'],['sam@example.org','reviewer','Emailed','Dec 18, 08:43'],['lee@example.org','analyst','Emailed','Dec 18, 08:15']]
let layout='c',pending=q.has('pending'),sel=q.has('list')?-1:q.has('suspended')?6:2,term='',role=q.get('role')||'',panel=0
const esc=s=>s.replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('>','&gt;').replaceAll('"','&quot;')
const btn=(s,cmd,c='btn',title='')=>action(s,'peopleStudy.'+cmd,c,title)
const modal=(s,k,c='btn')=>btn(s,"show('"+k+"')",c)
const render=()=>settingsStudy.go(2)
const roles=['viewer','reviewer','analyst']
const options=a=>a.map(s=>'<option>'+s+'</option>').join('')
const avatar=(p,i)=>'<span class="faceP tone'+i%4+'">'+p.name.split(' ').map(n=>n[0]).join('')+'</span>'
const state=p=>'<span class="stateP '+(p.suspended?'offP':'')+'">'+icon(p.suspended?'circle-x':'circle-check',14)+(p.suspended?'Suspended':'Active')+'</span>'
function toolbar(){
 $('#study').innerHTML='<b>People</b>'+space+btn('Reset sample','reset()','choice')+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
}
function members(){
 const rows=people.map((p,i)=>{
 if(![p.name,p.email].some(s=>s.toLowerCase().includes(term.toLowerCase()))||role&&!p.roles.some(r=>r[0]===role))return ''
 const list=p.roles.map(r=>r[0])
 return btn('<span class="personP">'+avatar(p,i)+'<span><b>'+p.name+'</b><small>'+p.email+'</small></span></span><span>'+p.method+'</span><span class="roleP">'+(list[0]||'None')+(list.length>1?' <em>+'+(list.length-1)+'</em>':'')+'</span>'+state(p),'select('+i+')','rowP '+(sel===i?'onP':''),list.join(', '))
 }).join('')
 return '<div class="rowP labelP"><span>Person</span><span>Sign-in</span><span>Roles</span><span>Status</span></div>'+(rows||'<p class="emptyS">No matching members.</p>')
}
function invitations(){
 return '<div class="inviteTableP"><div class="inviteRowP labelP"><span>Email</span><span>Role</span><span>Delivery</span><span>Expires · UTC</span><span></span></div>'+invites.map(([email,r,status,when],i)=>'<div class="inviteRowP"><b>'+email+'</b><span>'+r+'</span><span class="'+(status==='Not delivered'?'warnP':'')+'">'+status+'</span><span>'+when+'</span><div>'+modal('Resend','resend'+i)+modal('Revoke','cancel'+i,'riskP')+'</div></div>').join('')+(!invites.length?'<p class="emptyS">No pending invitations.</p>':'')+'</div>'
}
function inspector(){
 const p=people[sel]
 const heading=(n,extra='')=>'<div class="secP"><b>'+n+'</b>'+space+extra+'</div>'
 const grants=heading('Roles',modal(icon('plus',13)+'Add role','grant'))+(p.roles.map(([r,scope,source],i)=>'<div class="grantP"><div><b>'+r+'</b><small>'+scope+'</small><small>'+source+'</small></div>'+space+(source==='Direct'?modal('Remove','remove'+i,'plainP'):'')+'</div>').join('')||'<p>No roles assigned.</p>')
 const keys=heading('API keys')+(p.keys.map(([k,t,rev],i)=>'<div class="grantP"><div><code>'+k+'…</code><small>'+t+'</small></div>'+space+(rev?'Revoked':modal('Revoke','key'+i,'plainP'))+'</div>').join('')||'<p>No keys.</p>')
 const end=p.suspended?'<p>This account cannot be resumed here.</p>':heading('Account access',modal('Suspend','suspend','btn riskP'))
 return '<div class="paneP"><div class="personP">'+avatar(p,sel)+'<div><h2>'+p.name+'</h2><small>'+p.email+'</small></div>'+space+btn(icon('x',16),'select(-1)','sq','Close person')+'</div><div class="metaP">'+state(p)+space+p.method+'</div>'+((grants+keys+end))+'</div>'
}
function content(){
 const off=people.filter(p=>p.suspended).length,failed=invites.filter(r=>r[2]==='Not delivered').length
 const tabs='<div class="tabsP">'+btn('Members <em>'+people.length+'</em>','tab(false)',pending?'':'tabOnP')+btn('Invitations <em>'+invites.length+'</em>','tab(true)',pending?'tabOnP':'')+space+(failed?btn(icon('triangle-alert',14)+failed+' not delivered','tab(true)','warnP'):'')+'</div>'
 const counts=('')
 const tools='<div class="toolsP"><label>'+icon('search',15)+'<input aria-label="Search members" placeholder="Search by name or email" value="'+esc(term)+'" oninput="peopleStudy.search(this.value)"></label><select aria-label="Filter by role" onchange="peopleStudy.role(this.value)"><option value="">All roles</option>'+[...new Set([...roles,role].filter(Boolean))].map(r=>'<option '+(r===role?'selected':'')+'>'+esc(r)+'</option>').join('')+'</select>'+space+(('<small>'+(people.length-off)+' active · '+off+' suspended</small>'))+'</div>'
 return '<div class="peopleP mode-'+layout+'"><div class="topP"><h2>People</h2>'+space+modal(icon('plus',15)+'Invite people','invite','btn primary')+'</div>'+counts+tabs+'<div class="deskP"><div class="listP">'+(pending?invitations():tools+'<div id="membersP">'+members()+'</div>')+'</div>'+(!pending&&sel>=0?inspector():'')+'</div><dialog id="modalP"></dialog></div>'
}
let operation=''
function show(k){
 operation=k
 const d=$('#modalP'),p=people[sel],i=Number(k.slice(-1))
 let title,body,submit
 const fields='<div class="fieldsP"><label>Role<select id="roleP">'+options(roles)+'</select></label><label>Applies to<select id="scopeP"><option>Whole workspace</option><option>Card family · Repository / support-api</option><option>Bifrost schema / traces</option></select></label></div>'
 if(k==='invite'){title='Invite people';body='<label>Email addresses<textarea required rows="3" placeholder="Separate with commas or new lines">taylor@example.org, robin@example.org</textarea></label>'+fields+'<p>Each person gets a single-use link valid for 24 hours. They choose how to sign in when they accept.</p>';submit='Send invitations'}
 else if(k==='grant'){title='Add role to '+p.name;body=fields;submit='Add role'}
 else if(k==='suspend'){title='Suspend '+p.name+'?';body='<p>Suspending this account ends its sessions, disables its keys and cancels unfinished Verifier executions. Roles are kept. You cannot resume the account here.</p><label>Reason<textarea required maxlength="1024" rows="3" placeholder="Why are you suspending this account?"></textarea></label>';submit='Suspend account'}
 else if(k.startsWith('remove')){title='Remove '+p.roles[i][0]+'?';body='<p>'+p.name+' will lose this direct assignment for '+p.roles[i][1]+'. Other assignments stay in place.</p>';submit='Remove role'}
 else if(k.startsWith('key')){title='Revoke '+p.keys[i][0]+'…?';body='<p>Clients using this key will lose access.</p>';submit='Revoke key'}
 else{const resend=k.startsWith('resend');title=resend?'Resend invitation?':'Revoke invitation?';body='<p>'+invites[i][0]+'</p><p>'+(resend?'The old link will stop working when a new link is issued.':'The pending invitation link will stop working.')+'</p>';submit=resend?'Resend':'Revoke'}
 d.innerHTML='<form onsubmit="event.preventDefault();peopleStudy.apply()"><h2>'+title+'</h2>'+body+'<div class="endP">'+space+'<button type="button" class="btn" onclick="peopleStudy.close()">Cancel</button><button class="btn '+(/^(Suspend|Remove|Revoke)/.test(submit)?'dangerP':'primary')+'">'+submit+'</button></div></form>'
 d.showModal()
}
function apply(){
 const k=operation,i=Number(k.slice(-1)),p=people[sel],d=$('#modalP')
 if(k==='invite'){
 const emails=d.querySelector('textarea').value.split(/[,\n]/).map(s=>s.trim()).filter(Boolean)
 if(!emails.length)return
 const r=$('#roleP').value+($('#scopeP').selectedIndex?' · scoped':'')
 invites.unshift(...emails.map(email=>[esc(email),r,'Emailed','Dec 18, 14:00']))
 pending=true;sel=-1
 d.innerHTML='<form><h2>Invitation preview</h2><p>In Wyrd, each successful invitation link appears once. This sample sends no email and creates no usable links.</p>'+emails.map(e=>'<div>'+esc(e)+' · Sample link</div>').join('')+btn('Done','done()','btn primary')+'</form>';return
 }
 if(k==='grant')p.roles.push([$('#roleP').value,$('#scopeP').value,'Direct'])
 if(k==='suspend'){if(!d.querySelector('textarea').value.trim())return;p.suspended=true;p.keys.forEach(r=>r[2]=true)}
 if(k.startsWith('remove'))p.roles.splice(i,1)
 if(k.startsWith('key'))p.keys[i][2]=true
 if(k.startsWith('cancel'))invites.splice(i,1)
 if(k.startsWith('resend')){invites[i][2]='Emailed';invites[i][3]='Dec 18, 14:00'}
 render()
}
return {content,toolbar,show,apply,close:()=>$('#modalP').close(),done:render,select:i=>{sel=i===sel?-1:i;panel=0;render()},tab:v=>{pending=v;sel=-1;render()},panel:i=>{panel=i;render()},role:r=>{role=r;sel=-1;render()},search:s=>{term=s;sel=-1;$('.paneP')?.remove();$('#membersP').innerHTML=members()},reset:()=>location.reload()}
})()
window.addEventListener('load',()=>{for(const k of ['invite','suspend','grant'])if(q.has(k))peopleStudy.show(k)})
