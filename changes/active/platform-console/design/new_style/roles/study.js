// Offline comparison. Only the local examples change.
window.rolesStudy=(()=>{
const list=builtinsR.map(([name,desc,ops],i)=>({name,desc,ops,builtin:true,count:[2,4,3,11,2,1,4,3,1][i]}))
list.push({name:'verification_engineer',desc:'Inspect evidence, run Verifiers and invoke Gateway models',count:5,ops:[...exampleR]},{name:'analyst',desc:'Explore traces and read verification results',count:5,ops:['cards:read','executions:read','bifrost_table:read','bifrost_query:read']},{name:'gateway_reader',desc:'Inspect gateway configuration without invoking models',ops:['gateway:read'],count:0},{name:'reviewer',desc:'Inspect Cards and run verification for code review',ops:['cards:read','executions:read','artifacts:read','verifier:run'],count:3})
const byId=Object.fromEntries(catalogR.flatMap(g=>g[2]).map(o=>[o[0],o]))
let group=0
let layout='c',expanded=q.has('builtin')?'approver':'verification_engineer',term='',editing=null,checked=new Set(),filter='',only=false
const safe=s=>s.replaceAll('&','&amp;').replaceAll('<','&lt;').replaceAll('>','&gt;').replaceAll('"','&quot;')
const btn=(s,cmd,c='btn',t='')=>action(s,'rolesStudy.'+cmd,c,t)
const run=(s,cmd,name,c)=>btn(s,cmd+"('"+name+"')",c)
const refresh=()=>settingsStudy.go(3)
function toolbar(){
 $('#study').innerHTML='<b>Roles</b>'+space+btn('Edit role','edit(\'verification_engineer\')','choice')+action(icon('sun',15)+(dark?'Light':'Dark'),'dark=!dark;draw()','choice')
}
function rows(){
 return list.sort((a,b)=>a.name.localeCompare(b.name)).filter(r=>r.name.startsWith(term.toLowerCase())).map(r=>{
 const shown=expanded===r.name
 return '<div class="lineR '+(shown?'activeR':'')+'">'+run((shown?down:right)+'<code>'+r.name+'</code>','expand',r.name,'nameR')+'<span class="'+(r.builtin?'':'customR')+'">'+(r.builtin?'Built-in':'Custom')+'</span><span>'+safe(r.desc)+'</span>'+run(r.ops[0]==='*'?'All operations':r.ops.length+(r.ops.length===1?' operation':' operations'),'expand',r.name,'opR')+(r.count?'<a href="../people/index.html?role='+r.name+'&list">'+r.count+'</a>':'<span>0</span>')+'<div class="optsR">'+(r.builtin?'':run('Edit','edit',r.name,'btn')+run('Delete','remove',r.name,'delR'))+'</div></div>'+(shown?'<div class="detailR">'+r.ops.map(o=>'<code>'+(o==='*'?'All tenant operations':o)+'</code>').join('')+'</div>':'')
 }).join('')||'<p>No role matches this prefix.</p>'
}
function content(){
 return '<div class="rolesR"><div class="topR"><h2>Roles</h2>'+space+btn(icon('plus',15)+'New role','edit()','btn primary')+'</div><div class="topR"><label class="searchR">'+icon('search',15)+'<input aria-label="Search roles" placeholder="Name starts with…" value="'+safe(term)+'" oninput="rolesStudy.search(this.value)"></label>'+space+'<small>Set scope when assigning a role.</small></div><div class="tableR"><div class="lineR labelR"><span>Role</span><span>Type</span><span>Description</span><span>Permissions</span><span>Members</span><span></span></div><div id="rowsR">'+rows()+'</div></div><dialog id="dialogR"></dialog></div>'
}
function modeBar(){
 return '<div class="modeBar">'+'<a href="grant.html">Assignment preview →</a></div>'
}
function permissionRow([id,label,hint]){
 return '<label class="permR"><input type="checkbox" aria-label="'+id+'" '+(checked.has(id)?'checked':'')+' onchange="rolesStudy.toggle(\''+id+'\',this.checked)"><span><b>'+label+'</b><small>'+hint+'</small></span><code>'+id+'</code></label>'
}
function options(){
 const groups=catalogR.map(([name,ic,ops])=>[name,ic,ops.filter(o=>(name+' '+o.slice(0,3).join(' ')).toLowerCase().includes(filter.toLowerCase())&&(!only||checked.has(o[0])))])
 if(!groups.some(g=>g[2].length))return '<p>No matching permissions.</p>'
 {}
 if(false&&!groups[group][2].length)group=groups.findIndex(g=>g[2].length)
 return groups.map(([name,ic,ops],i)=>!ops.length||(false&&i!==group)?'':'<div class="categoryR">'+icon(ic,15)+name+space+'<small>'+ops.filter(o=>checked.has(o[0])).length+' of '+ops.length+' selected</small></div>'+ops.map(permissionRow).join('')).join('')
}
function update(){
 const desk=$('.deskR')
 let aux=''
 const contents=options()
 {}
 const scroll=$('#choicesR')?.scrollTop||0
 aux='<div id="reviewR"><b>Selected permissions</b>'+[...checked].map(id=>'<div class="chosenR"><span>'+byId[id][1]+'<code>'+id+'</code></span>'+space+'<button type="button" aria-label="Remove '+id+'" onclick="rolesStudy.toggle(\''+id+'\',false)">'+icon('x',14)+'</button></div>').join('')+(!checked.size?'<small>Choose at least one permission.</small>':'')+'</div>'
 desk.innerHTML=((''))+'<div id="choicesR">'+contents+'</div>'+((aux))
 $('#choicesR').scrollTop=scroll
 $('#countR').textContent=checked.size+' selected'
 $('#saveR').disabled=!checked.size
 $('#onlyR').textContent=only?'Show all':'Selected only'
}
function edit(name){
 editing=list.find(r=>r.name===name)
 if(editing?.builtin)return
 group=q.has('notifications')?2:0;checked=new Set(editing?.ops||[]);filter=q.has('notifications')?'Notifications':'';only=false
 const d=$('#dialogR')
 d.className='editR layout-'+layout
 d.innerHTML=modeBar()+'<form onsubmit="event.preventDefault();rolesStudy.save()"><div class="headR"><h2>'+(editing?'Edit '+name:'New role')+'</h2>'+space+'<small>Northstar</small></div><div class="infoR">'+(editing?.count?'<div class="warningR">'+icon('triangle-alert',16)+'Changes will affect '+editing.count+' accounts.</div>':'')+'<div class="fieldsR">'+(!editing?'<label>Name<input id="newR" placeholder="role_name" maxlength="64" pattern="[a-z0-9_]+" required></label>':'')+'<label>Description<input id="descR" maxlength="200" value="'+safe(editing?.desc||'')+'"></label></div><div class="topR"><label class="searchR">'+icon('search',15)+'<input placeholder="Search permissions…" value="'+safe(filter)+'" aria-label="Find a permission" oninput="rolesStudy.filter(this.value)"></label>'+btn('Selected only','only()','btn').replace('<button','<button type="button" id="onlyR"')+space+'<b id="countR"></b></div></div><div class="deskR"><div id="choicesR"></div>'+(('<div id="reviewR"></div>'))+'</div><div class="footR"><small id="hintR">Choose the scope when assigning this role.</small>'+space+'<button class="btn" type="button" onclick="rolesStudy.close()">Cancel</button><button id="saveR" class="btn primary">'+(editing?'Save changes':'Create role')+'</button></div></form>'
 update();d.showModal()
}
function save(){
 const name=editing?.name||$('#newR').value
 if(!editing&&list.some(r=>r.name===name)){$('#hintR').textContent='That name is already in use.';return}
 const target=editing||{name,count:0}
 target.desc=$('#descR').value;target.ops=[...checked]
 if(!editing)list.push(target)
 expanded=name;term='';refresh()
}
function remove(name){
 const r=list.find(r=>r.name===name)
 if(!r||r.builtin)return
 const d=$('#dialogR')
 d.className='deleteR'
 d.innerHTML='<h2>Delete '+name+'?</h2><p>'+(r.count?r.count+' accounts hold this role. Remove their assignments before deleting it.':'No accounts hold this role. Deletion cannot be undone.')+'</p><div class="topR">'+space+btn('Cancel','close()')+run('Delete role','confirm',name,'btn delR').replace('<button',r.count?'<button disabled':'<button')+'</div>'
 d.showModal()
}
return {content,toolbar,edit,save,remove,group:i=>{group=i;filter='';only=false;$('.infoR .searchR input').value='';update();$('#choicesR').scrollTop=0},confirm:n=>{const i=list.findIndex(r=>!r.builtin&&!r.count&&r.name===n);if(i>=0)list.splice(i,1);refresh()},expand:n=>{expanded=expanded===n?'':n;$('#rowsR').innerHTML=rows()},close:()=>$('#dialogR').close(),only:()=>{only=!only;update()},filter:s=>{filter=s;update()},toggle:(o,on)=>{on?checked.add(o):checked.delete(o);update();const next=$('#choicesR input[aria-label="'+o+'"]');if(next)next.focus({preventScroll:true})},search:s=>{term=s;$('#rowsR').innerHTML=rows()}}
})()
window.addEventListener('load',()=>{if(q.has('new'))rolesStudy.edit();else if(q.has('delete'))rolesStudy.remove('verification_engineer');else if(!q.has('list')&&!q.has('builtin'))rolesStudy.edit('verification_engineer')})
